//! Expected time until Double or Nothing banks the stop target.

pub const KILLS_PER_PROMPT: u64 = 3;
/// Baseline per-kill win chance against the real dealer (40k-seed benchmark).
pub const P_MODEL: f64 = 0.948;
/// Weight of `P_MODEL` against the live record.
pub const PRIOR_KILLS: f64 = 100.0;

/// Per-kill win chance: the model's rate blended with the live record.
pub fn win_chance(kills: u64, deaths: u64) -> f64 {
    (kills as f64 + PRIOR_KILLS * P_MODEL) / (kills as f64 + deaths as f64 + PRIOR_KILLS)
}

fn prompts_needed(score: f64, target: f64) -> i64 {
    if score < target {
        ((target / score).log2().ceil() as i64).max(0)
    } else {
        0
    }
}

/// Expected seconds a run spends on its next `n` kills (stops at the first death).
fn run_time(n: i64, p: f64, t_kill: f64) -> f64 {
    if p >= 1.0 {
        t_kill * (n as f64)
    } else {
        t_kill * (1.0 - p.powi(n as i32)) / (1.0 - p)
    }
}

/// Expected seconds until a prompt shows a banked score >= `target`. `None` = never.
pub fn eta_seconds(
    score: i64,
    kills_in_prompt: i64,
    target: i64,
    p: f64,
    t_kill: f64,
    t_restart: f64,
    s0: f64,
) -> Option<f64> {
    if target <= 0 {
        return None;
    }
    if score >= target {
        return Some(0.0);
    }
    if p <= 0.0 {
        return None;
    }
    let fresh = (KILLS_PER_PROMPT as i64) * (1 + prompts_needed(s0.max(10.0), target as f64));
    let n = if score > 0 {
        (KILLS_PER_PROMPT as i64) * prompts_needed(score as f64, target as f64) - kills_in_prompt
    } else {
        fresh - kills_in_prompt
    }
    .max(0);
    let q0 = p.powi(fresh as i32);
    let scratch = (run_time(fresh, p, t_kill) + t_restart * (1.0 - q0)) / q0;
    Some(run_time(n, p, t_kill) + (1.0 - p.powi(n as i32)) * (t_restart + scratch))
}

pub fn fmt_duration(sec: Option<f64>) -> String {
    match sec {
        None => "--".to_string(),
        Some(s) if s <= 0.0 => "DONE".to_string(),
        Some(s) if s < 3600.0 => {
            let mins = (s / 60.0).round_ties_even() as i64;
            format!("{}m", mins.max(1))
        }
        Some(s) if s < 48.0 * 3600.0 => format!("{:.1}h", s / 3600.0),
        Some(s) => format!("{:.1}d", s / 86400.0),
    }
}
