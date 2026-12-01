//! Overnight supervisor (`buckshot supervise`): every 30 s checks cashout,
//! HUD alive, game alive, AUTO on, and game progress, recovering whatever stalled.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::controller::{format_local_time, unix_to_utc_ymdhms};
use crate::live_bridge::{json_truthy, now_unix_secs};

/// Seconds without game progress while AUTO is on -> relaunch the game.
pub const STALL_SECS: f64 = 360.0;
/// Never relaunch the game more often than this.
pub const MIN_GAP_SECS: f64 = 600.0;

/// Game progress bot events (solves, sends, and failed retries don't count).
const PROGRESS_BOT: [&str; 5] = ["act", "done", "doubled", "cashed_out", "cashout_saved"];
/// Matches the Steam install path under Wine/CrossOver regardless of drive letter.
const GAME_PROC_PATTERN: &str = "steamapps.common.Buckshot";

#[derive(Clone, Debug, PartialEq)]
pub struct ScanResult {
    pub progress: f64,
    pub auto: Option<bool>,
    pub cashed: bool,
}

fn local_hms() -> String {
    if let Some(s) = format_local_time("+%H:%M:%S") {
        if s.len() == 8 {
            return s;
        }
    }
    let (_, _, _, hh, mm, ss) = unix_to_utc_ymdhms(now_unix_secs() as i64);
    format!("{hh:02}:{mm:02}:{ss:02}")
}

fn say(logs_dir: &Path, msg: &str) {
    let _ = fs::create_dir_all(logs_dir);
    let line = format!("{} {msg}\n", local_hms());
    if let Ok(mut fh) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs_dir.join("supervisor.log"))
    {
        let _ = fh.write_all(line.as_bytes());
    }
}

fn sh_stdout(cmd: &str) -> String {
    Command::new("sh")
        .args(["-c", cmd])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

/// Scan every `session-*.jsonl` modified since `start_ts` -> `(progress, auto, cashed)`.
pub fn scan_logs(logs_dir: &Path, start_ts: f64) -> ScanResult {
    let mut progress = start_ts;
    let mut auto: Option<bool> = None;
    let mut auto_ts = 0.0f64;
    let mut cashed = false;

    let Ok(rd) = fs::read_dir(logs_dir) else {
        return ScanResult {
            progress,
            auto,
            cashed,
        };
    };

    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("session-") || !name.ends_with(".jsonl") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if mtime < start_ts {
            continue;
        }
        let Ok(fh) = File::open(&path) else {
            continue;
        };
        for line in BufReader::new(fh).lines().flatten() {
            let Ok(r) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let ts = r.get("_ts").and_then(Value::as_f64).unwrap_or(0.0);
            if ts < start_ts {
                continue;
            }
            let k = r.get("kind").and_then(Value::as_str).unwrap_or("");
            let ev = r
                .get("event")
                .and_then(Value::as_object)
                .and_then(|e| e.get("ev"))
                .and_then(Value::as_str);

            if k == "event"
                || (k == "auto_event" && ev.is_some_and(|e| PROGRESS_BOT.contains(&e)))
            {
                if ts > progress {
                    progress = ts;
                }
            }
            if k == "auto" && ts >= auto_ts {
                auto = Some(json_truthy(r.get("on")));
                auto_ts = ts;
            }
            if k == "auto_event" && matches!(ev, Some("cashed_out") | Some("cashout_saved")) {
                cashed = true;
            }
        }
    }

    ScanResult {
        progress,
        auto,
        cashed,
    }
}

pub fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub fn pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Check if a `buckshot` HUD instance (not a CLI subcommand) is currently alive.
pub fn overlay_alive(base_dir: &Path) -> bool {
    let my_pid = std::process::id();
    if let Some(pid) = read_pid(&base_dir.join("logs").join("hud.pid")) {
        if pid != my_pid && pid_alive(pid) {
            return true;
        }
    }
    // Fallback: inspect process table for another `buckshot` binary not running a subcommand.
    let out = Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "buckshot".to_string());
    for line in out.lines() {
        let trimmed = line.trim();
        let Some((pid_s, cmd)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let cmd = cmd.trim();
        let is_buckshot = cmd
            .split_whitespace()
            .next()
            .is_some_and(|arg0| arg0.ends_with(&exe_name));
        if is_buckshot
            && !cmd.contains(" supervise")
            && !cmd.contains(" replay")
            && !cmd.contains(" stop")
            && !cmd.contains(" solve-json")
        {
            return true;
        }
    }
    false
}

fn game_alive() -> bool {
    Command::new("pgrep")
        .args(["-f", GAME_PROC_PATTERN])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn auto_on(base_dir: &Path) {
    let _ = fs::write(
        base_dir.join("control.json"),
        json!({"auto": true}).to_string(),
    );
}

fn launch_overlay(base_dir: &Path, table_path: Option<&Path>) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let log_fh = OpenOptions::new()
        .create(true)
        .append(true)
        .open(base_dir.join("overlay.log"));
    let mut cmd = Command::new(exe);
    cmd.arg("--dir").arg(base_dir);
    if let Some(tp) = table_path {
        cmd.arg("--table").arg(tp);
    }
    cmd.stdin(Stdio::null());
    if let Ok(fh) = log_fh {
        if let Ok(fh2) = fh.try_clone() {
            cmd.stdout(Stdio::from(fh));
            cmd.stderr(Stdio::from(fh2));
        }
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let _ = cmd.spawn();
}

fn relaunch_game(logs_dir: &Path, last_relaunch: &mut f64, why: &str) -> bool {
    let now = now_unix_secs();
    if now - *last_relaunch < MIN_GAP_SECS {
        return false;
    }
    *last_relaunch = now;
    say(logs_dir, &format!("relaunching game: {why}"));
    let _ = sh_stdout(&format!(
        "pkill -f '{GAME_PROC_PATTERN}'; sleep 3; \
         pkill -f 'bridgeplay-proton-winecx.*Buckshot Roulette'; \
         pkill -f 'launchers/2835570'; \
         pkill -f 'steam.exe .*Buckshot Roulette'; sleep 8"
    ));
    let _ = sh_stdout("open 'steam://rungameid/2835570'");
    thread::sleep(Duration::from_secs(60));
    true
}

/// Written when the user quits (HUD X button or `buckshot stop`): the supervisor exits instead of
/// relaunching the overlay. A fresh `buckshot` or `buckshot supervise` start clears it.
pub fn stop_marker(base_dir: &Path) -> PathBuf {
    base_dir.join("logs").join("stopped")
}

/// Run the overnight supervisor loop until cashed out at the stop target or the user quits.
pub fn run_supervise(base_dir: PathBuf, table_path: Option<PathBuf>) {
    let logs_dir = base_dir.join("logs");
    let start_ts = now_unix_secs();
    let mut last_relaunch = 0.0f64;

    let _ = std::fs::remove_file(stop_marker(&base_dir));
    say(
        &logs_dir,
        &format!("supervisor started for {}", base_dir.display()),
    );

    loop {
        if stop_marker(&base_dir).exists() {
            say(&logs_dir, "quit by the user (X / buckshot stop) - stopping supervisor");
            break;
        }
        let scan = scan_logs(&logs_dir, start_ts);
        if scan.cashed {
            say(&logs_dir, "CASHED OUT at the target - stopping supervisor");
            break;
        }
        if !overlay_alive(&base_dir) {
            say(&logs_dir, "overlay not running: starting it");
            launch_overlay(&base_dir, table_path.as_deref());
            thread::sleep(Duration::from_secs(15));
            auto_on(&base_dir);
        } else if !game_alive() {
            if relaunch_game(&logs_dir, &mut last_relaunch, "game process gone") {
                auto_on(&base_dir);
            }
        } else if !scan.auto.unwrap_or(false) {
            say(&logs_dir, "AUTO was off - turning it back on");
            auto_on(&base_dir);
        } else {
            let idle = now_unix_secs() - scan.progress;
            if idle > STALL_SECS {
                let why = format!("no game progress for {} s", idle as i64);
                if relaunch_game(&logs_dir, &mut last_relaunch, &why) {
                    auto_on(&base_dir);
                }
            }
        }
        thread::sleep(Duration::from_secs(30));
    }
}
