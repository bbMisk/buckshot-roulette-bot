//! Platform-independent overlay controller: event handling, autoplay gating,
//! backoff/resync rules, ETA tracking, run_state.json, control.json, and session logging.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use bsc_rs::actions::Action;
use serde_json::{json, Value};

use crate::eta;
use crate::live_bridge::{
    apply_event_at, json_as_i64, json_truthy, now_unix_secs, GameTracker, Turn,
};
use crate::net::TcpLink;
use crate::picker::{action_commands, action_str, Picker, SolveError, SolveOutput, SolveRequest};

pub const STOP_LADDER: [i64; 14] = [
    0,
    100_000,
    200_000,
    500_000,
    1_000_000,
    2_000_000,
    5_000_000,
    10_000_000,
    20_000_000,
    50_000_000,
    100_000_000,
    200_000_000,
    500_000_000,
    1_000_000_000,
];

pub trait BridgeControl: Send + Sync {
    fn drop_conn(&self);
}

pub trait AutoControl: Send + Sync {
    fn is_connected(&self) -> bool;
    fn send(&self, cmd: Value) -> bool;
}

impl BridgeControl for TcpLink {
    fn drop_conn(&self) {
        TcpLink::drop_conn(self);
    }
}

impl AutoControl for TcpLink {
    fn is_connected(&self) -> bool {
        TcpLink::is_connected(self)
    }

    fn send(&self, cmd: Value) -> bool {
        TcpLink::send(self, cmd)
    }
}

/// Live record for the ETA (EWMA timings, kill/death counts).
#[derive(Clone, Debug)]
pub struct RunStats {
    pub kills: u64,
    pub deaths: u64,
    pub t_kill: f64,
    pub t_restart: f64,
    pub s0: f64,
}

impl Default for RunStats {
    fn default() -> Self {
        RunStats {
            kills: 0,
            deaths: 0,
            t_kill: 148.0,
            t_restart: 56.0,
            s0: 40_000.0,
        }
    }
}

/// Messages posted from background threads (TCP servers, solver worker, name prompt)
/// to the UI main thread.
pub enum UiMsg {
    LiveEvent(Value),
    AutoEvent(Value),
    SolveDone {
        ver: u64,
        req: SolveRequest,
        secs: f64,
        result: Result<SolveOutput, SolveError>,
    },
    SetName(String),
}

/// Format stop/banked score for HUD labels (`<= 0` -> `"NEVER"`).
pub fn fmt_score(n: i64) -> String {
    if n <= 0 {
        return "NEVER".to_string();
    }
    for (div, suf) in [(1_000_000_000i64, "B"), (1_000_000, "M"), (1_000, "K")] {
        if n >= div {
            let v = (n as f64) / (div as f64);
            if v == v.trunc() {
                return format!("{:.0}{suf}", v);
            }
            return format!("{:.1}{suf}", v);
        }
    }
    n.to_string()
}

/// Format an integer with thousands commas.
pub fn fmt_commas(n: i64) -> String {
    let neg = n < 0;
    let s = n.unsigned_abs().to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    for (i, &b) in bytes.iter().enumerate() {
        let rem = bytes.len() - i;
        if i > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Waiver signature machine has A-Z buttons and 6 slots (`SignatureManager.gd`).
pub fn clean_name(raw: &str) -> String {
    raw.to_ascii_uppercase()
        .chars()
        .filter(|c| c.is_ascii_uppercase())
        .take(6)
        .collect()
}

fn round_decimals(val: f64, scale: f64) -> f64 {
    (val * scale).round() / scale
}

/// Run `date <fmt>` for local wall-clock formatting without a timezone crate.
pub fn format_local_time(fmt: &str) -> Option<String> {
    let out = Command::new("date").arg(fmt).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Generate `session-YYYYMMDD-HHMMSS.jsonl` in local time (falling back to UTC).
pub fn session_filename() -> String {
    if let Some(s) = format_local_time("+session-%Y%m%d-%H%M%S.jsonl") {
        if s.starts_with("session-") && s.ends_with(".jsonl") {
            return s;
        }
    }
    let (y, m, d, hh, mm, ss) = unix_to_utc_ymdhms(now_unix_secs() as i64);
    format!("session-{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}.jsonl")
}

/// Pure-Rust civil date from Unix timestamp (Howard Hinnant's algorithm, zero deps).
pub fn unix_to_utc_ymdhms(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m, d, hh, mm, ss)
}

pub struct BotController {
    pub tracker: GameTracker,
    pub bot_name: String,
    pub cashed: bool,
    pub score: i64,
    pub stats: RunStats,
    pub last_kill_ts: Option<f64>,
    pub death_ts: Option<f64>,

    // HUD, solver, and autoplay state
    pub tasks: Vec<String>,
    pub tasks_scroll: f64,
    pub autoplay: bool,
    pub stop_target: i64,
    pub state_ver: u64,
    pub auto_sent_ver: Option<u64>,
    pub auto_fails: u32,
    pub resync_at: f64,
    pub resyncs: Vec<f64>,
    pub needs_redraw: bool,

    // Scheduled timer deadlines (seconds since epoch)
    pub ai_due: Option<f64>,
    pub hold_timeout: Option<(f64, f64)>, // (fire_at, expected stealing_since)
    pub turn_recheck: Option<f64>,
    pub auto_retry_due: Option<f64>,

    // Runtime plumbing
    pub picker: Arc<Picker>,
    pub bridge: Arc<dyn BridgeControl>,
    pub auto: Arc<dyn AutoControl>,
    pub ui_tx: Sender<UiMsg>,
    ui_rx: Receiver<UiMsg>,
    pub log_path: Option<PathBuf>,
    pub run_state_path: Option<PathBuf>,
    pub control_path: Option<PathBuf>,
    pub last_poll: Option<f64>,
    pub ctl_t: f64,
}

impl BotController {
    pub fn new(
        base_dir: Option<&Path>,
        picker: Arc<Picker>,
        bridge: Arc<dyn BridgeControl>,
        auto: Arc<dyn AutoControl>,
    ) -> Self {
        let (ui_tx, ui_rx) = mpsc::channel();
        Self::with_channel(base_dir, picker, bridge, auto, ui_tx, ui_rx)
    }

    pub fn with_channel(
        base_dir: Option<&Path>,
        picker: Arc<Picker>,
        bridge: Arc<dyn BridgeControl>,
        auto: Arc<dyn AutoControl>,
        ui_tx: Sender<UiMsg>,
        ui_rx: Receiver<UiMsg>,
    ) -> Self {
        let (log_path, run_state_path, control_path) = if let Some(base) = base_dir {
            let logdir = base.join("logs");
            let _ = fs::create_dir_all(&logdir);
            (
                Some(logdir.join(session_filename())),
                Some(logdir.join("run_state.json")),
                Some(base.join("control.json")),
            )
        } else {
            (None, None, None)
        };

        let mut ctl = BotController {
            tracker: GameTracker::new(),
            bot_name: "PLAYER".to_string(),
            cashed: false,
            score: 0,
            stats: RunStats::default(),
            last_kill_ts: None,
            death_ts: None,
            tasks: Vec::new(),
            tasks_scroll: 0.0,
            autoplay: false,
            stop_target: 0,
            state_ver: 0,
            auto_sent_ver: None,
            auto_fails: 0,
            resync_at: 0.0,
            resyncs: Vec::new(),
            needs_redraw: true,
            ai_due: None,
            hold_timeout: None,
            turn_recheck: None,
            auto_retry_due: None,
            picker,
            bridge,
            auto,
            ui_tx,
            ui_rx,
            log_path,
            run_state_path,
            control_path,
            last_poll: None,
            ctl_t: 0.0,
        };
        ctl.load_run_state();
        ctl
    }

    pub fn load_run_state(&mut self) {
        let Some(ref path) = self.run_state_path else {
            return;
        };
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        let Ok(st) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        if let Some(rw) = st.get("rounds_won").and_then(json_as_i64) {
            self.tracker.rounds_won = rw.max(0) as u64;
        }
        if let Some(t) = st.get("stop_target").and_then(json_as_i64) {
            self.stop_target = t.max(0);
        }
        if let Some(sc) = st.get("score").and_then(json_as_i64) {
            self.score = sc;
        }
        if let Some(c) = st.get("cashed").and_then(Value::as_bool) {
            self.cashed = c;
        }
        if let Some(raw_name) = st.get("name").and_then(Value::as_str) {
            let cleaned = clean_name(raw_name);
            if !cleaned.is_empty() {
                self.bot_name = cleaned;
            }
        }
        if let Some(s) = st.get("stats").and_then(Value::as_object) {
            if let Some(v) = s.get("kills").and_then(json_as_i64) {
                self.stats.kills = v.max(0) as u64;
            }
            if let Some(v) = s.get("deaths").and_then(json_as_i64) {
                self.stats.deaths = v.max(0) as u64;
            }
            if let Some(v) = s.get("t_kill").and_then(Value::as_f64) {
                self.stats.t_kill = v;
            }
            if let Some(v) = s.get("t_restart").and_then(Value::as_f64) {
                self.stats.t_restart = v;
            }
            if let Some(v) = s.get("s0").and_then(Value::as_f64) {
                self.stats.s0 = v;
            }
        }
    }

    pub fn save_run_state(&self) {
        let Some(ref path) = self.run_state_path else {
            return;
        };
        let payload = json!({
            "rounds_won": self.tracker.rounds_won,
            "stop_target": self.stop_target,
            "score": self.score,
            "cashed": self.cashed,
            "stats": {
                "kills": self.stats.kills,
                "deaths": self.stats.deaths,
                "t_kill": self.stats.t_kill,
                "t_restart": self.stats.t_restart,
                "s0": self.stats.s0,
            },
            "name": self.bot_name,
        });
        if let Ok(s) = serde_json::to_string(&payload) {
            let _ = fs::write(path, s);
        }
    }

    pub fn log(&self, mut rec: Value, now: f64) {
        let Some(ref path) = self.log_path else {
            return;
        };
        if let Some(obj) = rec.as_object_mut() {
            obj.insert("_ts".to_string(), json!(round_decimals(now, 1000.0)));
        }
        let Ok(mut line) = serde_json::to_string(&rec) else {
            return;
        };
        line.push('\n');
        if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = fh.write_all(line.as_bytes());
        }
    }

    pub fn set_tasks(&mut self, lines: Vec<String>) {
        self.tasks = lines;
        self.tasks_scroll = 0.0;
        self.needs_redraw = true;
    }

    pub fn eta_text(&self) -> String {
        let p = eta::win_chance(self.stats.kills, self.stats.deaths);
        let kills_in_prompt = (self.tracker.rounds_won % eta::KILLS_PER_PROMPT) as i64;
        let sec = eta::eta_seconds(
            self.score,
            kills_in_prompt,
            self.stop_target,
            p,
            self.stats.t_kill,
            self.stats.t_restart,
            self.stats.s0,
        );
        let score_s = if self.score != 0 {
            fmt_score(self.score)
        } else {
            "0".to_string()
        };
        format!("SCORE {score_s}  ETA {}", eta::fmt_duration(sec))
    }

    /// Periodic 40ms tick: stall watchdog, drain UI queue, poll control.json, fire due timers.
    pub fn tick(&mut self, now: f64) {
        self.check_stall(now);
        self.drain_ui(now);
        self.poll_control(now);
        self.fire_timers(now);
    }

    pub fn check_stall(&mut self, now: f64) {
        if let Some(last) = self.last_poll {
            let dt = now - last;
            if dt > 2.0 && self.log_path.is_some() {
                self.log(
                    json!({"kind": "stall", "secs": round_decimals(dt, 100.0)}),
                    now,
                );
                println!("[STALL] main loop paused {:.1}s", dt);
            }
        }
        self.last_poll = Some(now);
    }

    pub fn drain_ui(&mut self, now: f64) {
        while let Ok(msg) = self.ui_rx.try_recv() {
            match msg {
                UiMsg::LiveEvent(m) => self.on_live_event(m, now),
                UiMsg::AutoEvent(m) => self.on_auto_event(m, now),
                UiMsg::SolveDone {
                    ver,
                    req,
                    secs,
                    result,
                } => self.on_solve_done(ver, req, secs, result, now),
                UiMsg::SetName(raw) => self.set_name(&raw, now),
            }
        }
    }

    fn fire_timers(&mut self, now: f64) {
        if let Some((fire_at, t0)) = self.hold_timeout {
            if now >= fire_at {
                self.hold_timeout = None;
                if self.tracker.stealing_since == Some(t0) {
                    self.tracker.stealing_since = None;
                    self.tracker.awaiting_ev = None;
                    self.state_ver += 1;
                    self.schedule_auto_ai(now);
                }
            }
        }
        if let Some(fire_at) = self.turn_recheck {
            if now >= fire_at {
                self.turn_recheck = None;
                if self.tracker.turn == Some(Turn::Dealer) && !self.tracker.dealer_seen {
                    self.tracker.turn = Some(Turn::Player);
                    self.state_ver += 1;
                    self.schedule_auto_ai(now);
                }
            }
        }
        if let Some(fire_at) = self.auto_retry_due {
            if now >= fire_at {
                self.auto_retry_due = None;
                self.state_ver += 1;
                self.auto_sent_ver = None;
                self.schedule_auto_ai(now);
            }
        }
        if let Some(fire_at) = self.ai_due {
            if now >= fire_at {
                self.ai_due = None;
                self.on_ai_click();
            }
        }
    }

    pub fn poll_control(&mut self, now: f64) {
        if now - self.ctl_t < 0.5 {
            return;
        }
        self.ctl_t = now;
        let Some(ref path) = self.control_path else {
            return;
        };
        if !path.exists() {
            return;
        }
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        let _ = fs::remove_file(path);
        let Ok(ctl) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let Some(obj) = ctl.as_object() else {
            return;
        };
        self.log(json!({"kind": "control", "ctl": ctl}), now);
        if let Some(t_val) = obj.get("target") {
            match json_as_i64(t_val) {
                Some(score) => self.set_target(score),
                None => return,
            }
        }
        if let Some(name_val) = obj.get("name").and_then(Value::as_str) {
            self.set_name(name_val, now);
        }
        if let Some(auto_val) = obj.get("auto") {
            let on = json_truthy(Some(auto_val));
            self.set_autoplay(on, now);
        }
    }

    pub fn on_live_event(&mut self, m: Value, now: f64) {
        self.log(json!({"kind": "event", "event": m}), now);
        let before = self.tracker.solver_inputs_key();
        let hold_before = self.tracker.stealing_since;
        let was_holding = hold_before.is_some();

        let msg = match apply_event_at(&mut self.tracker, &m, now) {
            Ok(msg) => msg,
            Err(e) => {
                let ev = m.get("ev").and_then(Value::as_str).unwrap_or("?");
                eprintln!("[BRIDGE] {ev}: {e}");
                return;
            }
        };

        let ev = m.get("ev").and_then(Value::as_str).unwrap_or("");
        if ev == "end"
            || (ev == "load" && m.get("kind").and_then(Value::as_str) == Some("new_round"))
        {
            self.track_run(&m, now);
            self.save_run_state();
        }

        let released = was_holding && self.tracker.stealing_since.is_none();
        if self.tracker.solver_inputs_key() == before && msg.is_none() && !released {
            return;
        }
        self.state_ver += 1;

        if let Some(t0) = self.tracker.stealing_since {
            if self.tracker.stealing_since != hold_before {
                self.hold_timeout = Some((now + 8.2, t0));
            }
        }
        if self.tracker.turn_check {
            self.tracker.turn_check = false;
            self.turn_recheck = Some(now + 5.0);
        }

        if let Some(text) = msg {
            self.set_tasks(vec![text]);
        } else if ev == "turn" && self.tracker.turn == Some(Turn::Dealer) {
            self.set_tasks(vec!["Dealer's turn...".to_string()]);
        }

        let not_ours = self.tracker.turn != Some(Turn::Player) || self.tracker.round_over;
        if not_ours {
            self.picker.cancel();
        }
        if self.autoplay && (self.tracker.stealing_since.is_none() || not_ours) {
            self.auto.send(json!({"cmd": "cancel"}));
        }
        if self.tracker.desync {
            self.resync(now);
            return;
        }
        if ev == "end"
            && m.get("who").and_then(Value::as_str) == Some("player")
            && self.autoplay
        {
            self.auto.send(json!({"cmd": "restart"}));
            self.set_tasks(vec!["Lost - auto restarting a new run".to_string()]);
        }
        self.needs_redraw = true;
        self.schedule_auto_ai(now);
    }

    pub fn track_run(&mut self, m: &Value, now: f64) {
        let ev = m.get("ev").and_then(Value::as_str).unwrap_or("");
        if ev == "load" {
            if self.cashed && m.get("kind").and_then(Value::as_str) == Some("new_round") {
                self.score = 0;
                self.cashed = false;
            }
            if let Some(dt) = self.death_ts {
                if now - dt < 900.0 {
                    self.stats.t_restart = 0.9 * self.stats.t_restart + 0.1 * (now - dt);
                }
            }
            self.death_ts = None;
            self.last_kill_ts = Some(now);
        } else if m.get("who").and_then(Value::as_str) == Some("dealer") {
            self.stats.kills += 1;
            if let Some(lk) = self.last_kill_ts {
                if now - lk < 900.0 {
                    self.stats.t_kill = 0.9 * self.stats.t_kill + 0.1 * (now - lk);
                }
            }
            self.last_kill_ts = Some(now);
        } else {
            self.stats.deaths += 1;
            self.score = 0;
            self.death_ts = Some(now);
            self.last_kill_ts = None;
        }
    }

    pub fn resync(&mut self, now: f64) {
        if now - self.resync_at < 10.0 {
            return;
        }
        self.resyncs.retain(|&t| now - t < 120.0);
        if self.resyncs.len() >= 3 {
            if self.autoplay {
                self.set_tasks(vec![
                    "Auto paused: still out of sync after 3 re-reads".to_string(),
                ]);
                self.set_autoplay(false, now);
            }
            return;
        }
        self.resyncs.push(now);
        self.resync_at = now;
        self.log(json!({"kind": "resync"}), now);
        self.set_tasks(vec![
            "Out of sync - re-reading the table from the game".to_string(),
        ]);
        if self.autoplay {
            self.auto.send(json!({"cmd": "cancel"}));
        }
        self.bridge.drop_conn();
    }

    pub fn set_autoplay(&mut self, on: bool, now: f64) {
        self.autoplay = on;
        self.auto_sent_ver = None;
        self.auto_fails = 0;
        self.auto_retry_due = None;
        self.auto
            .send(json!({"cmd": "target", "score": self.stop_target}));
        self.auto.send(json!({"cmd": "auto", "on": self.autoplay}));
        if !self.autoplay {
            self.auto.send(json!({"cmd": "cancel"}));
        }
        self.log(json!({"kind": "auto", "on": self.autoplay}), now);
        if self.autoplay && !self.tracker.in_run {
            self.auto.send(json!({"cmd": "restart"}));
            self.set_tasks(vec!["Auto: starting a new run".to_string()]);
        }
        self.needs_redraw = true;
        if self.autoplay {
            self.schedule_auto_ai(now);
        }
    }

    pub fn set_target(&mut self, score: i64) {
        self.stop_target = score.max(0);
        self.save_run_state();
        self.auto
            .send(json!({"cmd": "target", "score": self.stop_target}));
        self.needs_redraw = true;
    }

    pub fn step_target(&mut self, delta: i32, now: f64) {
        let mut idx = 0usize;
        for (k, &v) in STOP_LADDER.iter().enumerate() {
            if v <= self.stop_target {
                idx = k;
            }
        }
        let next = ((idx as i32) + delta).clamp(0, (STOP_LADDER.len() - 1) as i32) as usize;
        self.set_target(STOP_LADDER[next]);
        self.log(json!({"kind": "target", "score": self.stop_target}), now);
    }

    pub fn set_name(&mut self, raw: &str, now: f64) {
        let name = clean_name(raw);
        if name.is_empty() || name == self.bot_name {
            return;
        }
        self.bot_name = name.clone();
        self.save_run_state();
        self.auto.send(json!({"cmd": "name", "name": name}));
        self.log(json!({"kind": "name", "name": name}), now);
        self.set_tasks(vec![format!("Bot will sign the waiver as {name}")]);
    }

    /// Show a non-blocking macOS dialog (sits above fullscreen game windows) to edit `bot_name`.
    pub fn ask_name_async(&self) {
        let current = self.bot_name.clone();
        let tx = self.ui_tx.clone();
        thread::spawn(move || {
            let script = format!(
                "text returned of (display dialog \"Name the bot signs the waiver with (letters A-Z, up to 6):\" default answer \"{current}\" with title \"Buckshot bot\")"
            );
            let Ok(out) = Command::new("osascript").args(["-e", &script]).output() else {
                return;
            };
            if !out.status.success() {
                return;
            }
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !text.is_empty() {
                let _ = tx.send(UiMsg::SetName(text));
            }
        });
    }

    pub fn on_auto_event(&mut self, m: Value, now: f64) {
        self.log(json!({"kind": "auto_event", "event": m}), now);
        let ev = m.get("ev").and_then(Value::as_str).unwrap_or("");
        match ev {
            "connected" => {
                self.auto_sent_ver = None;
                self.state_ver += 1;
                self.schedule_auto_ai(now);
                self.auto
                    .send(json!({"cmd": "target", "score": self.stop_target}));
                self.auto
                    .send(json!({"cmd": "name", "name": self.bot_name}));
                if self.autoplay {
                    self.auto.send(json!({"cmd": "auto", "on": true}));
                }
            }
            "cashed_out" => {
                self.autoplay = false;
                let score = m.get("score").and_then(json_as_i64).unwrap_or(0);
                self.score = score;
                self.tracker.rounds_won = 0;
                self.cashed = true;
                self.save_run_state();
                let target = m.get("target").and_then(json_as_i64).unwrap_or(0);
                self.set_tasks(vec![format!(
                    "Cashed out at {} (target {}) - no leaderboard upload",
                    fmt_commas(score),
                    fmt_score(target)
                )]);
                self.log(
                    json!({"kind": "auto", "on": false, "why": "cashed_out"}),
                    now,
                );
            }
            "cashout_saved" => {
                let score = m.get("score").and_then(json_as_i64).unwrap_or(0);
                self.set_tasks(vec![format!(
                    "Cash-out saved: {} (briefcase opened)",
                    fmt_commas(score)
                )]);
            }
            "doubled" => {
                let score = m.get("score").and_then(json_as_i64).unwrap_or(0);
                if self.score <= 0 && score > 0 {
                    self.stats.s0 = 0.8 * self.stats.s0 + 0.2 * (score as f64);
                }
                self.score = score;
                self.save_run_state();
                self.set_tasks(vec![format!("Doubled at {}", fmt_commas(score))]);
            }
            "failed" => {
                self.auto_fails += 1;
                if self.auto_fails >= 3 {
                    let cmd = m.get("cmd").and_then(Value::as_str).unwrap_or("");
                    let item = m.get("item").and_then(Value::as_str).unwrap_or("");
                    self.set_tasks(vec![format!(
                        "Auto: couldn't {cmd} {item} 3x - paused"
                    )]);
                    self.set_autoplay(false, now);
                    return;
                }
                self.auto_retry_due = Some(now + 1.5 * (self.auto_fails as f64));
                return;
            }
            "done" => {
                self.auto_fails = 0;
            }
            _ => {}
        }
        self.needs_redraw = true;
    }

    pub fn autoplay_move(&mut self, ver: u64, action: Option<Action>, now: f64) {
        let Some(action) = action else {
            return;
        };
        if !self.autoplay
            || self.state_ver != ver
            || self.auto_sent_ver == Some(ver)
            || !self.tracker.loaded
        {
            return;
        }
        if self.tracker.desync {
            self.resync(now);
            return;
        }
        if !self.tracker.can_solve(now) {
            return;
        }
        let mut ok = self.auto.send(json!({"cmd": "cancel"}));
        for cmd in action_commands(action) {
            ok = self.auto.send(cmd) && ok;
        }
        if !ok {
            return;
        }
        self.auto_sent_ver = Some(ver);
        self.log(
            json!({"kind": "auto_send", "ver": ver, "action": action_str(action)}),
            now,
        );
    }

    pub fn schedule_auto_ai(&mut self, now: f64) {
        self.ai_due = self.tracker.can_solve(now).then_some(now + 0.35);
    }

    pub fn on_ai_click(&mut self) {
        self.ai_due = None;
        self.set_tasks(vec!["Calculating...".to_string()]);
        let ver = self.state_ver;
        let req = SolveRequest::from_tracker(&self.tracker, Some(ver as i64));

        let picker = Arc::clone(&self.picker);
        let tx = self.ui_tx.clone();
        thread::spawn(move || {
            let t0 = now_unix_secs();
            let result = picker.solve(&req);
            let secs = round_decimals(now_unix_secs() - t0, 1000.0);
            let _ = tx.send(UiMsg::SolveDone {
                ver,
                req,
                secs,
                result,
            });
        });
    }

    fn on_solve_done(
        &mut self,
        ver: u64,
        req: SolveRequest,
        secs: f64,
        result: Result<SolveOutput, SolveError>,
        now: f64,
    ) {
        let (tasks, action, error) = match result {
            Err(SolveError::Cancelled) => return,
            Err(SolveError::Message(err)) => {
                let short: String = err.chars().take(60).collect();
                (vec![format!("Solver error: {short}")], None, Value::String(err))
            }
            Ok(out) => (out.tasks, out.action, Value::Null),
        };
        let stale = self.state_ver != ver;
        self.log(
            json!({
                "kind": "solve",
                "engine": "calc",
                "args": req.to_log_args_json(),
                "plan": tasks,
                "secs": secs,
                "error": error,
                "stale": stale,
            }),
            now,
        );
        if !stale {
            self.set_tasks(tasks);
            self.autoplay_move(ver, action, now);
        }
    }
}
