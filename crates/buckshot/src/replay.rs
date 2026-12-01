//! Audit recorded tracker snapshots and compare solves against a reference picker.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

use crate::live_bridge::{
    apply_event_at, json_as_i64, json_truthy, parse_item_order, parse_items, GameTracker,
    PhoneBelief,
};
use crate::picker::{Picker, SolveRequest};

type Counts = BTreeMap<&'static str, usize>;

#[derive(Debug, Default)]
pub struct ReplaySummary {
    events: usize,
    syncs: usize,
    sync_mismatches: usize,
    known_desyncs: usize,
    solves: usize,
    move_matches: usize,
    bit_matches: usize,
    corrections: Counts,
    failures: Counts,
    request_sources: Counts,
}

fn increment(counts: &mut Counts, kind: &'static str) {
    *counts.entry(kind).or_default() += 1;
}

impl ReplaySummary {
    pub fn ok(&self) -> bool {
        self.failures.is_empty()
    }

    pub fn add(&mut self, other: Self) {
        self.events += other.events;
        self.syncs += other.syncs;
        self.sync_mismatches += other.sync_mismatches;
        self.known_desyncs += other.known_desyncs;
        self.solves += other.solves;
        self.move_matches += other.move_matches;
        self.bit_matches += other.bit_matches;
        for (into, from) in [
            (&mut self.corrections, other.corrections),
            (&mut self.failures, other.failures),
            (&mut self.request_sources, other.request_sources),
        ] {
            for (kind, count) in from {
                *into.entry(kind).or_default() += count;
            }
        }
    }

    pub fn print(&self, label: &str) {
        println!(
            "SUMMARY {label}: events={} syncs={} sync_mismatches={} known_desyncs={} solves={} move_matches={} bit_matches={}",
            self.events, self.syncs, self.sync_mismatches, self.known_desyncs, self.solves, self.move_matches, self.bit_matches,
        );
        println!("  sync corrections={:?}", self.corrections);
        println!("  failures={:?}", self.failures);
        println!("  solve request sources={:?}", self.request_sources);
    }
}

pub struct ReferencePicker {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl ReferencePicker {
    pub fn spawn() -> Result<Self, String> {
        let reference = std::env::var_os("BUCKSHOT_REFERENCE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("../buckshot-overlay"));
        let python = std::env::var_os("BUCKSHOT_REFERENCE_PYTHON")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let venv = reference.join(".venv/bin/python");
                if venv.is_file() {
                    venv
                } else {
                    PathBuf::from("python3")
                }
            });

        let mut child = Command::new(&python)
            .current_dir(&reference)
            .args([
                "-B",
                "-c",
                include_str!("../../../tools/reference_picker.py"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "cannot start {} in {} (set BUCKSHOT_REFERENCE_DIR / BUCKSHOT_REFERENCE_PYTHON): {e}",
                    python.display(),
                    reference.display()
                )
            })?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("piped oracle stdout"));
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    fn compare_record(&mut self, args: &Value) -> Result<Value, String> {
        let stdin = self.stdin.as_mut().expect("open oracle stdin");
        writeln!(stdin, "{args}").map_err(|e| format!("send reference request: {e}"))?;
        stdin
            .flush()
            .map_err(|e| format!("flush reference request: {e}"))?;
        let mut line = String::new();
        if self
            .stdout
            .read_line(&mut line)
            .map_err(|e| e.to_string())?
            == 0
        {
            return Err("the Python reference exited without a response".into());
        }
        serde_json::from_str(&line).map_err(|e| format!("invalid reference response: {e}"))
    }

    pub fn finish(mut self) -> Result<(), String> {
        self.stdin.take();
        let status = self.child.wait().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("the Python reference exited with {status}"));
        }
        Ok(())
    }
}

pub fn replay_file(
    path: &Path,
    picker: &Picker,
    reference: &mut ReferencePicker,
    quiet: bool,
) -> Result<ReplaySummary, String> {
    let fh = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut tracker = GameTracker::new();
    let mut history = VecDeque::with_capacity(24);
    let mut summary = ReplaySummary::default();

    for (line_idx, line) in BufReader::new(fh).lines().enumerate() {
        let location = || format!("{}:{}", path.display(), line_idx + 1);
        let line = line.map_err(|e| format!("{}: {e}", location()))?;
        if line.trim().is_empty() {
            continue;
        }
        let rec = match serde_json::from_str::<Value>(&line) {
            Ok(rec) if rec.is_object() => rec,
            _ => {
                eprintln!("{}: malformed JSON record", location());
                increment(&mut summary.failures, "malformed_log");
                continue;
            }
        };
        let kind = rec.get("kind").and_then(Value::as_str);
        let raw_probe = rec.get("ev").is_some();
        if kind == Some("event") || raw_probe {
            let event = if raw_probe { &rec } else { &rec["event"] };
            let Some(name) = event["ev"].as_str() else {
                eprintln!("{}: malformed probe event", location());
                increment(&mut summary.failures, "malformed_event");
                continue;
            };
            let ts = rec["_ts"].as_f64().unwrap_or_default();
            summary.events += 1;
            let mut before = Vec::new();
            if name == "sync" {
                summary.syncs += 1;
                before = sync_differences(&tracker, event);
            }
            if let Err(e) = apply_event_at(&mut tracker, event, ts) {
                eprintln!("{}: {name}: {e}", location());
                increment(&mut summary.failures, "apply_event");
            }
            if name == "sync" {
                let after = sync_differences(&tracker, event);
                for &field in &before {
                    if !after.contains(&field) {
                        increment(&mut summary.corrections, field);
                    }
                }
                if !after.is_empty() {
                    summary.sync_mismatches += 1;
                    if known_desync(path, event, &after) {
                        summary.known_desyncs += 1;
                    } else {
                        for &field in &after {
                            increment(&mut summary.failures, field);
                        }
                    }
                    println!(
                        "{} SYNC seq={} mismatches={after:?} left={} tracked={} pool={}L/{}B",
                        location(),
                        event["seq"],
                        event["left"],
                        tracker.shell_sequence.len(),
                        tracker.live_shells,
                        tracker.blank_shells,
                    );
                } else if !quiet {
                    println!(
                        "{} SYNC seq={} OK corrections={before:?}",
                        location(),
                        event["seq"]
                    );
                }
            }
            if history.len() == 24 {
                history.pop_front();
            }
            history.push_back(tracker.clone());
        } else if kind == Some("auto_event") && rec["event"]["ev"] == "cashed_out" {
            tracker.rounds_won = 0;
        } else if kind == Some("solve") {
            summary.solves += 1;
            let req = match build_replay_request(&tracker, &history, rec.get("args")) {
                Ok((req, source)) => {
                    increment(&mut summary.request_sources, source);
                    req
                }
                Err(e) => {
                    eprintln!("{}: invalid solve request: {e}", location());
                    increment(&mut summary.failures, "solve_request");
                    continue;
                }
            };
            let expected = reference
                .compare_record(&req.to_log_args_json())
                .map_err(|e| format!("{}: {e}", location()))?;
            let actual = match picker.solve_sync(&req) {
                Ok(out) => out.comparison_record(),
                Err(error) => json!({"error": error}),
            };
            let mismatch = match (expected.get("error"), actual.get("error")) {
                (Some(_), Some(_)) => Some("both_picker_errors"),
                (Some(_), None) => Some("python_picker_error"),
                (None, Some(_)) => Some("rust_picker_error"),
                (None, None) => {
                    let same_move = expected["commands"] == actual["commands"];
                    let same_bits = expected["value_bits"] == actual["value_bits"];
                    summary.move_matches += usize::from(same_move);
                    summary.bit_matches += usize::from(same_bits);
                    if same_move && same_bits {
                        None
                    } else if same_move {
                        Some("solve_value")
                    } else {
                        Some("solve_move")
                    }
                }
            };
            if let Some(kind) = mismatch {
                increment(&mut summary.failures, kind);
                println!(
                    "{} SOLVE {kind} rust={actual} python={expected} args={}",
                    location(),
                    req.to_log_args_json()
                );
            } else if !quiet {
                println!("{} SOLVE OK {actual}", location());
            }
        }
    }

    summary.print(&path.display().to_string());
    Ok(summary)
}

fn known_desync(path: &Path, event: &Value, fields: &[&str]) -> bool {
    if path.file_name().and_then(|s| s.to_str()) != Some("session-20261201-014138.jsonl") {
        return false;
    }
    // The historical bot sent an action during the dealer's eject animation.
    match event["seq"].as_u64() {
        Some(20 | 22) => event["left"] == 4 && fields == ["sync_shell_count"],
        Some(25) => event["left"] == 3 && fields == ["sync_shell_count", "sync_shell_pool"],
        _ => false,
    }
}

fn sync_differences(t: &GameTracker, m: &Value) -> Vec<&'static str> {
    let mut diffs = Vec::new();
    if m["left"]
        .as_i64()
        .is_some_and(|left| left != t.shell_sequence.len() as i64)
    {
        diffs.push("sync_shell_count");
    }
    if t.live_shells + t.blank_shells != t.shell_sequence.len() as i32 {
        diffs.push("sync_shell_pool");
    }
    if let Some(hp) = m["hp"].as_array() {
        if hp.len() >= 2
            && (json_as_i64(&hp[0]) != Some(i64::from(t.player_hp))
                || json_as_i64(&hp[1]) != Some(i64::from(t.enemy_hp)))
        {
            diffs.push("sync_hp");
        }
    }
    for (field, tracked, label) in [
        ("max_hp", Some(i64::from(t.max_hp_round)), "sync_max_hp"),
        (
            "dealer_cuff",
            Some(i64::from(t.cuff_state)),
            "sync_dealer_cuff",
        ),
        (
            "prev_cigs",
            t.dealer_prev_cigs.map(i64::from),
            "sync_prev_cigs",
        ),
    ] {
        if let Some(value) = m.get(field).and_then(json_as_i64) {
            if Some(value) != tracked {
                diffs.push(label);
            }
        }
    }
    if m.get("sawed").is_some() && json_truthy(m.get("sawed")) != t.saw_active {
        diffs.push("sync_sawed");
    }
    // Turn/cuff-skip context is sent separately; a sync snapshot never assigns the turn.
    if let Some(items) = m.get("items").filter(|items| json_truthy(Some(items))) {
        if parse_items(items.get("player")) != t.player_items {
            diffs.push("sync_player_items");
        }
        if parse_items(items.get("dealer")) != t.enemy_items {
            diffs.push("sync_dealer_items");
        }
        for (side, tracked, label) in [
            ("player", &t.player_order, "sync_player_order"),
            ("dealer", &t.enemy_order, "sync_dealer_order"),
        ] {
            if items["order"][side].is_array() {
                let expected = parse_item_order(Some(&items["order"][side]));
                if tracked.as_ref().is_none_or(|order| *order != expected) {
                    diffs.push(label);
                }
            }
        }
    }
    diffs
}

fn tracker_matches_args(t: &GameTracker, args: &Value) -> bool {
    let Some(obj) = args.as_object() else {
        return false;
    };
    let eq_i32 = |k: &str, v: i32| obj.get(k).and_then(json_as_i64).is_none_or(|x| x as i32 == v);
    let eq_bool = |k: &str, v: bool| obj.get(k).and_then(Value::as_bool).is_none_or(|x| x == v);
    let eq_u32_9 = |k: &str, v: &[u32; 9]| {
        obj.get(k).and_then(Value::as_array).is_none_or(|arr| {
            arr.len() == 9
                && arr
                    .iter()
                    .enumerate()
                    .all(|(i, x)| json_as_i64(x).is_some_and(|n| n as u32 == v[i]))
        })
    };
    let eq_shells = || {
        obj.get("shells").and_then(Value::as_array).is_none_or(|arr| {
            arr.len() == t.shell_sequence.len()
                && arr
                    .iter()
                    .enumerate()
                    .all(|(i, x)| json_as_i64(x).is_some_and(|n| n as u8 == t.shell_sequence[i]))
        })
    };

    eq_i32("player_hp", t.player_hp)
        && eq_i32("enemy_hp", t.enemy_hp)
        && eq_i32("live_count", t.live_shells)
        && eq_i32("blank_count", t.blank_shells)
        && eq_i32("max_hp", t.max_hp_round)
        && eq_i32("cuff_state", t.cuff_state)
        && eq_bool("saw_active", t.saw_active)
        && eq_bool("front_inverted", t.front_inverted)
        && eq_u32_9("player_items", &t.player_items)
        && eq_u32_9("enemy_items", &t.enemy_items)
        && eq_shells()
}

fn build_replay_request(
    current: &GameTracker,
    history: &VecDeque<GameTracker>,
    args: Option<&Value>,
) -> Result<(SolveRequest, &'static str), String> {
    let Some(args) = args else {
        return Ok((SolveRequest::from_tracker(current, None), "unlogged"));
    };
    // A worker can finish after the tracker has advanced. Use recorded inputs
    // for the solve and recover older unlogged supplements from a matching state.
    let (snapshot, source) = if args.get("load_key").is_some() {
        (current, "complete_args")
    } else if tracker_matches_args(current, args) {
        (current, "current")
    } else if let Some(snapshot) = history
        .iter()
        .rev()
        .find(|snap| tracker_matches_args(snap, args))
    {
        (snapshot, "history")
    } else {
        (current, "legacy_args")
    };
    Ok((request_from_args(args, snapshot)?, source))
}

pub(crate) fn request_from_args(
    args: &Value,
    fallback: &GameTracker,
) -> Result<SolveRequest, String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "solve args is not an object".to_string())?;
    let get_i32 = |k: &str, d: i32| obj.get(k).and_then(json_as_i64).map_or(d, |v| v as i32);
    let get_arr9 = |k: &str| -> [u32; 9] {
        let mut out = [0u32; 9];
        if let Some(arr) = obj.get(k).and_then(Value::as_array) {
            for (i, v) in arr.iter().take(9).enumerate() {
                if let Some(n) = json_as_i64(v) {
                    out[i] = n.max(0) as u32;
                }
            }
        }
        out
    };
    let shells: Vec<u8> = obj
        .get("shells")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(json_as_i64)
                .map(|v| v.clamp(0, 2) as u8)
                .collect()
        })
        .unwrap_or_default();

    Ok(SolveRequest {
        player_hp: get_i32("player_hp", fallback.player_hp),
        enemy_hp: get_i32("enemy_hp", fallback.enemy_hp),
        player_items: get_arr9("player_items"),
        enemy_items: get_arr9("enemy_items"),
        shells,
        live_count: get_i32("live_count", fallback.live_shells),
        blank_count: get_i32("blank_count", fallback.blank_shells),
        max_hp: get_i32("max_hp", fallback.max_hp_round),
        saw_active: json_truthy(obj.get("saw_active")),
        cuff_state: get_i32("cuff_state", 0),
        front_inverted: json_truthy(obj.get("front_inverted")),
        player_order: read_order(args, "player_order", &fallback.player_order)?,
        enemy_order: read_order(args, "enemy_order", &fallback.enemy_order)?,
        dealer_phones: read_phones(args)?.unwrap_or_else(|| fallback.dealer_phone_belief()),
        dealer_prev_cigs: obj
            .get("dealer_prev_cigs")
            .map_or(fallback.dealer_prev_cigs, |v| {
                json_as_i64(v).map(|v| v as i32)
            }),
        items_carry: obj
            .get("items_carry")
            .and_then(Value::as_bool)
            .unwrap_or(fallback.rounds_won % 3 == 2),
        load_key: obj
            .get("load_key")
            .map_or(Some(fallback.load_id), Value::as_u64),
        gen: None,
    })
}

fn read_order(
    args: &Value,
    field: &str,
    fallback: &Option<Vec<String>>,
) -> Result<Option<Vec<String>>, String> {
    match args.get(field) {
        None => Ok(fallback.clone()),
        Some(value) => {
            serde_json::from_value(value.clone()).map_err(|e| format!("invalid {field}: {e}"))
        }
    }
}

fn read_phones(args: &Value) -> Result<Option<PhoneBelief>, String> {
    let Some(value) = args.get("dealer_phones") else {
        return Ok(None);
    };
    let dists: Option<Vec<Vec<(Option<u8>, f64)>>> =
        serde_json::from_value(value.clone()).map_err(|e| format!("invalid dealer_phones: {e}"))?;
    Ok(Some(
        dists
            .unwrap_or_default()
            .into_iter()
            .map(|dist| dist.into_iter().collect())
            .collect(),
    ))
}
