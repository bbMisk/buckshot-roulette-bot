//! `buckshot` — Buckshot Roulette exact solver HUD, autoplay bot, and replay verifier.
//!
//! Usage:
//!   buckshot [--headless] [--dir <path>] [--table <reload.json>]  Launch bot + TCP links
//!   buckshot stop [--dir <path>]                                  Stop running HUD instance
//!   buckshot supervise [--dir <path>] [--table <reload.json>]     Overnight supervisor
//!   buckshot replay [--table <reload.json>] [-q] <file>...        Replay & verify session logs
//!   buckshot solve-json [--table <reload.json>]                   Solve JSON requests on stdin

mod controller;
mod eta;
mod hud;
mod live_bridge;
mod net;
mod picker;
mod replay;
mod supervise;

#[cfg(test)]
mod tests;

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use bsc_rs::table_loader::{find_reload_table_path, load_reload_table_file};
use serde_json::{json, Value};

use crate::controller::{BotController, UiMsg};
use crate::live_bridge::now_unix_secs;
use crate::net::{start_auto_link, start_live_bridge, AUTO_PORT, PROBE_PORT};
use crate::picker::Picker;

const USAGE: &str = "\
buckshot — Buckshot Roulette exact solver HUD & autoplay bot

USAGE:
  buckshot [--headless] [--dir <path>] [--table <reload.json>]
      Start the macOS HUD overlay and Calc-Probe (47600) / Calc-Auto (47601) TCP servers.
      --headless runs the same controller and TCP servers without opening a HUD.
  buckshot stop [--dir <path>]
      Stop a running buckshot process.
  buckshot supervise [--dir <path>] [--table <reload.json>]
      Run the overnight supervisor.
  buckshot replay [--table <reload.json>] [--quiet|-q] <session.jsonl> [<session2.jsonl> ...]
      Verify tracker syncs and compare picks against a Python reference.
      Override its paths with BUCKSHOT_REFERENCE_PYTHON and BUCKSHOT_REFERENCE_DIR.
  buckshot solve-json [--table <reload.json>]
      Read one solve request per stdin line and write its commands and IEEE-754 value bits.
";

fn default_base_dir() -> PathBuf {
    if let Ok(d) = std::env::var("BUCKSHOT_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn load_picker(
    explicit_table: Option<&Path>,
    base_dir: &Path,
    diagnostics: bool,
) -> Result<Arc<Picker>, String> {
    let mut search_dirs = vec![base_dir.to_path_buf()];
    if let Ok(cwd) = std::env::current_dir() {
        if cwd != base_dir {
            search_dirs.push(cwd);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            search_dirs.push(parent.to_path_buf());
        }
    }

    let table_path = find_reload_table_path(explicit_table, &search_dirs).ok_or_else(|| {
        "reload table JSON not found (pass --table <path>, set BUCKSHOT_RELOAD_TABLE, \
         or install the v5 Double or Nothing table)"
            .to_string()
    })?;
    let table = load_reload_table_file(&table_path, true)?;
    let uncapped = diagnostics && std::env::var("BUCKSHOT_MEMO").as_deref() == Ok("uncapped");
    Ok(Arc::new(Picker::new(table, uncapped)))
}

fn stop_overlay(base_dir: &Path) {
    let _ = fs::write(supervise::stop_marker(base_dir), b"quit via buckshot stop\n");
    let pid_path = base_dir.join("logs").join("hud.pid");
    if let Some(pid) = supervise::read_pid(&pid_path) {
        if supervise::pid_alive(pid) {
            let ok = Command::new("kill")
                .arg(pid.to_string())
                .status()
                .is_ok_and(|s| s.success());
            let _ = fs::remove_file(&pid_path);
            if ok {
                println!("overlay closed (pid {pid})");
                return;
            }
        }
    }
    eprintln!("overlay not running");
}

fn solve_json(picker: &Picker) -> Result<(), String> {
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let result = (|| {
            let args: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            let req = replay::request_from_args(&args, &live_bridge::GameTracker::new())?;
            let out = picker.solve_sync(&req)?;
            Ok::<_, String>(out.comparison_record())
        })();
        let record = result.unwrap_or_else(|error| json!({"error": error}));
        writeln!(stdout, "{record}").map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(
        args.first().map(String::as_str),
        Some("-h" | "--help" | "help")
    ) {
        print!("{USAGE}");
        return;
    }

    let mut base_dir = default_base_dir();
    let mut table_path: Option<PathBuf> = None;

    match args.first().map(String::as_str) {
        Some("solve-json") => {
            match &args[1..] {
                [] => {}
                [flag, path] if flag == "--table" => table_path = Some(PathBuf::from(path)),
                _ => {
                    eprintln!("usage: buckshot solve-json [--table <reload.json>]");
                    process::exit(2);
                }
            }
            let result = load_picker(table_path.as_deref(), &base_dir, true)
                .and_then(|picker| solve_json(&picker));
            if let Err(e) = result {
                eprintln!("solve-json: {e}");
                process::exit(1);
            }
        }
        Some("stop") => {
            let mut i = 1;
            while i < args.len() {
                if args[i] == "--dir" && i + 1 < args.len() {
                    base_dir = PathBuf::from(&args[i + 1]);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            stop_overlay(&base_dir);
        }
        Some("supervise") => {
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--dir" if i + 1 < args.len() => {
                        base_dir = PathBuf::from(&args[i + 1]);
                        i += 2;
                    }
                    "--table" if i + 1 < args.len() => {
                        table_path = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    other => {
                        eprintln!("unknown argument for supervise: {other}");
                        process::exit(2);
                    }
                }
            }
            supervise::run_supervise(base_dir, table_path);
        }
        Some("replay") => {
            let mut quiet = false;
            let mut files: Vec<PathBuf> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--table" if i + 1 < args.len() => {
                        table_path = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    "-q" | "--quiet" => {
                        quiet = true;
                        i += 1;
                    }
                    "-h" | "--help" => {
                        print!("{USAGE}");
                        return;
                    }
                    other if other.starts_with('-') => {
                        eprintln!("unknown option for replay: {other}");
                        process::exit(2);
                    }
                    path => {
                        files.push(PathBuf::from(path));
                        i += 1;
                    }
                }
            }
            if files.is_empty() {
                eprintln!(
                    "usage: buckshot replay [--table <reload.json>] [--quiet] <session.jsonl>..."
                );
                process::exit(2);
            }
            let picker = match load_picker(table_path.as_deref(), &base_dir, true) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {e}");
                    process::exit(2);
                }
            };
            let mut reference = match replay::ReferencePicker::spawn() {
                Ok(reference) => reference,
                Err(e) => {
                    eprintln!("replay: {e}");
                    process::exit(2);
                }
            };
            let mut total = replay::ReplaySummary::default();
            let mut all_ok = true;
            for f in &files {
                match replay::replay_file(f, &picker, &mut reference, quiet) {
                    Ok(summary) => total.add(summary),
                    Err(e) => {
                        eprintln!("error replaying {}: {e}", f.display());
                        all_ok = false;
                    }
                }
            }
            if let Err(e) = reference.finish() {
                eprintln!("replay: {e}");
                all_ok = false;
            }
            total.print("all files");
            if !all_ok || !total.ok() {
                process::exit(1);
            }
        }
        _ => {
            let mut headless = false;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--headless" => {
                        headless = true;
                        i += 1;
                    }
                    "--dir" if i + 1 < args.len() => {
                        base_dir = PathBuf::from(&args[i + 1]);
                        i += 2;
                    }
                    "--table" if i + 1 < args.len() => {
                        table_path = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    other => {
                        eprintln!("unknown argument: {other}\n\n{USAGE}");
                        process::exit(2);
                    }
                }
            }

            let picker = match load_picker(table_path.as_deref(), &base_dir, false) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("[ENGINE] {e}");
                    process::exit(1);
                }
            };

            let log_dir = base_dir.join("logs");
            let _ = fs::create_dir_all(&log_dir);
            let pid_file = log_dir.join("hud.pid");
            let _ = fs::write(&pid_file, process::id().to_string());
            let _ = fs::remove_file(supervise::stop_marker(&base_dir)); // a fresh start clears a previous quit

            let (ui_tx, ui_rx) = mpsc::channel();
            let btx = ui_tx.clone();
            let bridge = start_live_bridge(PROBE_PORT, move |m| {
                let _ = btx.send(UiMsg::LiveEvent(m));
            });
            let atx = ui_tx.clone();
            let auto = start_auto_link(AUTO_PORT, move |m| {
                let _ = atx.send(UiMsg::AutoEvent(m));
            });
            let mut ctl = BotController::with_channel(
                Some(&base_dir),
                picker,
                Arc::new(bridge),
                Arc::new(auto),
                ui_tx,
                ui_rx,
            );

            if headless {
                println!("[BUCKSHOT] headless controller running");
                loop {
                    ctl.tick(now_unix_secs());
                    thread::sleep(Duration::from_millis(40));
                }
            }

            if let Err(e) = hud::run_hud(ctl, Some(pid_file.clone())) {
                let _ = fs::remove_file(&pid_file);
                eprintln!("{e}");
                process::exit(1);
            }
            let _ = fs::remove_file(&pid_file);
        }
    }
}
