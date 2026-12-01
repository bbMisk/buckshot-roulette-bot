//! Pure-Rust Double-or-Nothing rules, reload table JSON loader, belief builder,
//! and cancellation hooks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use serde_json::Value;

use crate::reload_model::{
    BatchStartEntry, CarryWinModel, KeyRackModel, RackReloadTable, TopupConfig, NUM_DON_ITEMS,
    NUM_RACK_FEATURES,
};
use crate::rules::{DealerRules, ItemRules, Rules};
use crate::solver::{build_reload_table, EvalHooks};
use crate::state::{
    expand_chamber_seqs, gcd_u128, lcm_u128, normalize_particles_u128, pack_particle,
    BeliefInterner, ChamberState, Item, ItemRack, Player, DEALER_TARGET_NONE, NUM_ITEMS,
};

/// Steam v2.2.0.6 Double or Nothing rules (`rules.toml`, schema v2).
pub const fn default_don_rules() -> Rules {
    Rules {
        is_endless: true,
        base_damage: 1,
        items: ItemRules {
            cigarettes_heal: 1,
            beer_clears_sawed: false,
            handsaw_damage: 2,
            adrenaline_usable_with_nothing_to_steal: true,
            expired_medicine_heal: 2,
            expired_medicine_harm: 1,
            expired_medicine_heal_probability: 0.5,
            burner_phone_player_index_decrement_from: 7,
            burner_phone_dealer_index_decrement_at: 8,
            retains_turn: [true; NUM_ITEMS],
            all_retain_turn: true,
        },
        dealer: DealerRules {
            knows_shell_after_own_magnifying_glass: true,
            knows_shell_when_one_remains: true,
            unknown_shell_more_live_shoots_player: true,
            unknown_shell_more_blank_shoots_self: true,
            unknown_shell_equal_coinflip: 0.5,
            always_uses_handcuffs: true,
            handcuffs_requires_min_shells_remaining: 2,
            uses_cigarettes_below_max_hp: true,
            medicine_requires_below_max_hp: true,
            medicine_requires_hp_at_least: 2,
            medicine_requires_no_cigarettes_held: true,
            medicine_once_per_turn: true,
            medicine_checks_previous_scan_cigs: true,
            uses_handsaw_only_when_shooting_player: true,
            uses_beer_when_knows_blank_or_not_knows_live: true,
            beer_requires_min_shells_remaining: 2,
            beer_keeps_known_blank_target: true,
            uses_inverter_only_when_knows_blank: true,
            uses_glass_when_chambered_shell_unknown: true,
            glass_requires_min_shells_remaining: 2,
            burner_phone_min_shells_remaining: 3,
        },
    }
}

/// Default Steam v2.2.0.6 Double or Nothing top-up configuration.
pub fn default_don_topup() -> TopupConfig {
    TopupConfig {
        max_slots: 8,
        dealt_min: 2,
        dealt_max: 5,
        shared_deal_count: true,
        item_mask: 0x1FF,
        caps: [1, 1, 2, 3, 3, 2, 1, 1, 8],
        cfg_weights: vec![1.0 / 7.0; 7],
    }
}

pub struct ReloadModels {
    pub reload: RackReloadTable,
    pub carry_reload: RackReloadTable,
    pub carry_win: CarryWinModel,
}

const LIVE_TABLE_PREFIX: &str = "reload_v5_double_or_nothing_ed138821874294b3c_";

/// Load v5 or legacy reload tables, matching the live Double or Nothing rules.
pub fn load_reload_table_str(
    json_str: &str,
    use_carried_racks: bool,
) -> Result<ReloadModels, String> {
    let raw: Value =
        serde_json::from_str(json_str).map_err(|e| format!("invalid reload table JSON: {e}"))?;
    let obj = raw
        .as_object()
        .ok_or_else(|| "reload table JSON root must be an object".to_string())?;

    let topup = match obj.get("topup").and_then(Value::as_object) {
        Some(t) => parse_topup_json(t)?,
        None => default_don_topup(),
    };

    let reload = parse_table_section(&raw, "table", "rack_model", &topup, use_carried_racks)?;
    let carry_reload = if obj.contains_key("carry_table") {
        parse_table_section(&raw, "carry_table", "carry_rack_model", &topup, use_carried_racks)?
    } else {
        RackReloadTable::new(topup.clone(), use_carried_racks)
    };
    let mut batch_start = Vec::new();
    if obj.get("version").and_then(Value::as_u64) == Some(5) {
        let batch = obj.get("batch_start").and_then(Value::as_object);
        // The live rules pick the next set's max HP uniformly from this list.
        for max_hp in 2..=4 {
            let mut batch_topup = topup.clone();
            if max_hp == 2 {
                batch_topup.item_mask &= !(1 << Item::Handsaw as u8);
            }
            let model = if let Some(entry) = batch.and_then(|b| b.get(&max_hp.to_string())) {
                let base = entry["base"]
                    .as_f64()
                    .ok_or_else(|| format!("batch_start[{max_hp}].base: expected float"))?;
                if entry.get("theta").is_some() {
                    parse_rack_model(base, entry, &batch_topup, &format!("batch_start[{max_hp}]"))?
                } else {
                    KeyRackModel::constant(base)
                }
            } else {
                reload.get(max_hp, max_hp, max_hp, false)
                    .cloned()
                    .ok_or_else(|| format!("batch_start: missing full-HP reload model for {max_hp}"))?
            };
            batch_start.push(BatchStartEntry { topup: batch_topup, model });
        }
    }
    Ok(ReloadModels {
        reload,
        carry_reload,
        carry_win: CarryWinModel::new(batch_start, use_carried_racks),
    })
}

fn parse_table_section(
    raw: &Value,
    table_field: &str,
    model_field: &str,
    topup: &TopupConfig,
    use_carried_racks: bool,
) -> Result<RackReloadTable, String> {
    let raw_table = raw[table_field]
        .as_object()
        .ok_or_else(|| format!("reload table JSON missing '{table_field}' object"))?;
    let raw_rm = raw[model_field].as_object();

    let mut entries: Vec<(u8, u8, u8, bool, KeyRackModel)> = Vec::with_capacity(raw_table.len());
    for (k_str, base_v) in raw_table {
        let base = base_v
            .as_f64()
            .ok_or_else(|| format!("reload table[{k_str}]: expected float"))?;
        let parts: Vec<&str> = k_str.split(',').collect();
        if parts.len() != 4 {
            return Err(format!("reload table key {k_str:?}: expected 4 comma-separated ints"));
        }
        let hp_p: u8 = parts[0]
            .trim()
            .parse()
            .map_err(|_| format!("invalid hp_p in key {k_str:?}"))?;
        let hp_d: u8 = parts[1]
            .trim()
            .parse()
            .map_err(|_| format!("invalid hp_d in key {k_str:?}"))?;
        let max_hp: u8 = parts[2]
            .trim()
            .parse()
            .map_err(|_| format!("invalid max_hp in key {k_str:?}"))?;
        let sawed = match parts[3].trim() {
            "0" | "false" | "False" => false,
            "1" | "true" | "True" => true,
            other => return Err(format!("invalid sawed {other:?} in key {k_str:?}")),
        };

        let model = if let Some(rm_val) = raw_rm.and_then(|rm| rm.get(k_str)) {
            parse_rack_model(base, rm_val, topup, &format!("{model_field}[{k_str}]"))?
        } else {
            KeyRackModel::constant(base)
        };

        entries.push((hp_p, hp_d, max_hp, sawed, model));
    }

    Ok(build_reload_table(topup.clone(), use_carried_racks, entries))
}

fn parse_rack_model(
    base: f64,
    raw: &Value,
    topup: &TopupConfig,
    field: &str,
) -> Result<KeyRackModel, String> {
    let theta = parse_f64_vec(raw.get("theta"), &format!("{field}.theta"))?;
    let cfg_bias = parse_f64_vec(raw.get("cfg_bias"), &format!("{field}.cfg_bias"))?;
    let anchor = raw["anchor"]
        .as_f64()
        .ok_or_else(|| format!("{field}.anchor: expected float"))?;
    if theta.len() != NUM_RACK_FEATURES || cfg_bias.len() != topup.cfg_weights.len() {
        return Err(format!("{field}: invalid theta or cfg_bias length"));
    }
    KeyRackModel::from_parts(base, &theta, cfg_bias, anchor)
}

/// Load a reload table JSON file from disk.
pub fn load_reload_table_file(
    path: &Path,
    use_carried_racks: bool,
) -> Result<ReloadModels, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read reload table {}: {e}", path.display()))?;
    load_reload_table_str(&text, use_carried_racks)
}

/// Build a flat fallback reload table (`hp_p / (hp_p + hp_d)`) for unit tests when no
/// disk reload table is supplied. Never used in live play unless explicitly constructed.
pub fn fallback_flat_reload_table() -> RackReloadTable {
    let mut entries = Vec::new();
    for max_hp in 2u8..=4 {
        for hp_p in 1..=max_hp {
            for hp_d in 1..=max_hp {
                let v = (hp_p as f64) / ((hp_p + hp_d) as f64);
                entries.push((hp_p, hp_d, max_hp, false, KeyRackModel::constant(v)));
                entries.push((hp_p, hp_d, max_hp, true, KeyRackModel::constant(v)));
            }
        }
    }
    build_reload_table(default_don_topup(), false, entries)
}

/// Locate a cached/bundled live v5 Double or Nothing reload table JSON file.
///
/// An explicit path can also select a legacy table for regression tests.
pub fn find_reload_table_path(explicit: Option<&Path>, search_dirs: &[PathBuf]) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Some(p) = std::env::var_os("BUCKSHOT_RELOAD_TABLE") {
        return Some(PathBuf::from(p));
    }
    for dir in search_dirs {
        if let Some(p) = newest_matching_json(dir, LIVE_TABLE_PREFIX) {
            return Some(p);
        }
    }
    buckshotcalc_cache_dir().and_then(|dir| newest_matching_json(&dir, LIVE_TABLE_PREFIX))
}

pub fn buckshotcalc_cache_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("buckshotcalc"));
        }
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".cache").join("buckshotcalc"))
}

fn newest_matching_json(dir: &Path, prefix: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with(prefix) || !name.ends_with(".json") {
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if best.as_ref().map_or(true, |(t, _)| mtime > *t) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
}

fn parse_topup_json(t: &serde_json::Map<String, Value>) -> Result<TopupConfig, String> {
    let get_u8 = |k: &str| -> Result<u8, String> {
        let v = t
            .get(k)
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("topup.{k}: expected unsigned int"))?;
        u8::try_from(v).map_err(|_| format!("topup.{k}: value {v} out of u8 range"))
    };
    let max_slots = get_u8("max_slots")?;
    let dealt_min = get_u8("dealt_min")?;
    let dealt_max = get_u8("dealt_max")?;
    let shared_deal_count = t
        .get("shared_deal_count")
        .and_then(Value::as_bool)
        .ok_or_else(|| "topup.shared_deal_count: expected bool".to_string())?;
    let item_mask_u64 = t
        .get("item_mask")
        .and_then(Value::as_u64)
        .ok_or_else(|| "topup.item_mask: expected unsigned int".to_string())?;
    let item_mask = u16::try_from(item_mask_u64)
        .map_err(|_| format!("topup.item_mask: value {item_mask_u64} out of u16 range"))?;

    let caps_arr = t
        .get("caps")
        .and_then(Value::as_array)
        .ok_or_else(|| "topup.caps: expected array".to_string())?;
    if caps_arr.len() < NUM_DON_ITEMS {
        return Err(format!(
            "topup.caps length {} < {NUM_DON_ITEMS}",
            caps_arr.len()
        ));
    }
    let mut caps = [0u8; NUM_DON_ITEMS];
    for i in 0..NUM_DON_ITEMS {
        let v = caps_arr[i]
            .as_u64()
            .ok_or_else(|| format!("topup.caps[{i}]: expected unsigned int"))?;
        caps[i] = u8::try_from(v).map_err(|_| format!("topup.caps[{i}]: out of u8 range"))?;
    }
    let cfg_weights = parse_f64_vec(t.get("cfg_weights"), "topup.cfg_weights")?;

    Ok(TopupConfig {
        max_slots,
        dealt_min,
        dealt_max,
        shared_deal_count,
        item_mask,
        caps,
        cfg_weights,
    })
}

fn parse_f64_vec(val: Option<&Value>, field: &str) -> Result<Vec<f64>, String> {
    let arr = val
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{field}: expected float array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, v) in arr.iter().enumerate() {
        let f = v
            .as_f64()
            .ok_or_else(|| format!("{field}[{i}]: expected float"))?;
        out.push(f);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Exact `dealer_phones` -> `BeliefState` interning
// ---------------------------------------------------------------------------

/// Exact rational approximation `Fraction(q).limit_denominator(max_denom)` matching CPython.
pub fn limit_denominator(q: f64, max_denom: u128) -> (u128, u128) {
    if !q.is_finite() || q <= 0.0 {
        return (0, 1);
    }
    let bits = q.to_bits();
    let raw_exp = ((bits >> 52) & 0x7FF) as i32;
    if raw_exp == 0 {
        // Subnormal: < 2^-1022, rounds to 0/1 for max_denom <= 10_000.
        return (0, 1);
    }
    let exp = raw_exp - 1023;
    let mut mant = (bits & ((1u64 << 52) - 1)) | (1u64 << 52);
    let (orig_n, orig_d): (u128, u128) = if exp >= 52 {
        let shift = (exp - 52) as u32;
        if shift >= 64 {
            return (1, 1);
        }
        ((mant as u128) << shift, 1)
    } else {
        let mut shift = (52 - exp) as u32;
        while shift > 0 && (mant & 1) == 0 {
            mant >>= 1;
            shift -= 1;
        }
        if shift > 90 {
            return (0, 1);
        }
        (mant as u128, 1u128 << shift)
    };

    if orig_d <= max_denom {
        let g = gcd_u128(orig_n, orig_d);
        return (orig_n / g, orig_d / g);
    }

    let (mut p0, mut q0, mut p1, mut q1) = (0u128, 1u128, 1u128, 0u128);
    let (mut n, mut d) = (orig_n, orig_d);
    loop {
        let a = n / d;
        let q2 = q0 + a * q1;
        if q2 > max_denom {
            break;
        }
        let p2 = p0 + a * p1;
        p0 = p1;
        q0 = q1;
        p1 = p2;
        q1 = q2;
        let rem = n - a * d;
        if rem == 0 {
            return (p1, q1);
        }
        n = d;
        d = rem;
    }

    let k = (max_denom - q0) / q1;
    let b1n = p0 + k * p1;
    let b1d = q0 + k * q1;

    // Compare |orig_n/orig_d - p1/q1| <= |orig_n/orig_d - b1n/b1d|
    // Cross-multiplied safely (orig_d <= 2^90, q1 & b1d <= 10_000 -> products < 2^118 < u128::MAX).
    let lhs = (orig_n * q1).abs_diff(p1 * orig_d) * b1d;
    let rhs = (orig_n * b1d).abs_diff(b1n * orig_d) * q1;
    if lhs <= rhs {
        (p1, q1)
    } else {
        (b1n, b1d)
    }
}

#[derive(Clone, Copy)]
struct Frac {
    n: u128,
    d: u128,
}

impl Frac {
    fn new(n: u128, d: u128) -> Self {
        if n == 0 {
            return Frac { n: 0, d: 1 };
        }
        let g = gcd_u128(n, d);
        Frac { n: n / g, d: d / g }
    }

    fn mul(self, rhs: Self) -> Self {
        if self.n == 0 || rhs.n == 0 {
            return Frac { n: 0, d: 1 };
        }
        let g1 = gcd_u128(self.n, rhs.d);
        let g2 = gcd_u128(rhs.n, self.d);
        Frac {
            n: (self.n / g1) * (rhs.n / g2),
            d: (self.d / g2) * (rhs.d / g1),
        }
    }

    fn add(self, rhs: Self) -> Self {
        if self.n == 0 {
            return rhs;
        }
        if rhs.n == 0 {
            return self;
        }
        let g = gcd_u128(self.d, rhs.d);
        let num = self.n * (rhs.d / g) + rhs.n * (self.d / g);
        let den = (self.d / g) * rhs.d;
        Frac::new(num, den)
    }
}

/// Convert overlay `dealer_phones` distributions to exact GCD-reduced integer weights over
/// `dealer_knows` bitmasks.
pub fn phone_dists_to_mask_weights(
    dealer_phones: &[BTreeMap<Option<u8>, f64>],
    n: u8,
) -> BTreeMap<u8, u128> {
    let mut cases: BTreeMap<u8, Frac> = BTreeMap::new();
    cases.insert(0, Frac { n: 1, d: 1 });

    for dist in dealer_phones {
        let mut nxt: BTreeMap<u8, Frac> = BTreeMap::new();
        for (&mask, &p) in &cases {
            for (&slot, &q) in dist {
                if q <= 0.0 {
                    continue;
                }
                let (fn_, fd_) = limit_denominator(q, 10_000);
                if fn_ == 0 {
                    continue;
                }
                let fq = Frac::new(fn_, fd_);
                let m2 = match slot {
                    Some(s) if s < n => mask | (1u8 << s),
                    _ => mask,
                };
                let prod = p.mul(fq);
                nxt.entry(m2)
                    .and_modify(|cur| *cur = cur.add(prod))
                    .or_insert(prod);
            }
        }
        if !nxt.is_empty() {
            cases = nxt;
        }
    }

    let mut denom: u128 = 1;
    for f in cases.values() {
        denom = lcm_u128(denom, f.d);
    }
    let mut out: BTreeMap<u8, u128> = BTreeMap::new();
    let mut g: u128 = 0;
    for (&m, f) in &cases {
        if f.n > 0 {
            let w = f.n * (denom / f.d);
            g = gcd_u128(g, w);
            out.insert(m, w);
        }
    }
    if g > 1 {
        for w in out.values_mut() {
            *w /= g;
        }
    }
    out
}

/// Build and intern a `BeliefState` (or collapse to fast-path `ChamberState`) from a
/// `ChamberState` and overlay `dealer_phones` distributions.
pub fn belief_from_chamber_and_phones(
    chamber: &ChamberState,
    dealer_phones: &[BTreeMap<Option<u8>, f64>],
    dealer_knows_mask: u8,
    turn: Player,
    dealer_target: u8,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> (ChamberState, u32) {
    let n = chamber.len;
    if n == 0 {
        return (ChamberState::placeholder(0), 0);
    }
    let n_mask = ((1u16 << (n as u32)) - 1) as u8;
    let base_mask = dealer_knows_mask & n_mask;
    let mut mask_weights = phone_dists_to_mask_weights(dealer_phones, n);
    if base_mask != 0 {
        let mut merged: BTreeMap<u8, u128> = BTreeMap::new();
        for (m, w) in mask_weights {
            *merged.entry(m | base_mask).or_insert(0) += w;
        }
        mask_weights = merged;
    }

    let seqs = expand_chamber_seqs(chamber);
    let ks = (base_mask & 1) != 0 && turn == Player::Dealer;
    let dt = if turn == Player::Dealer {
        dealer_target
    } else {
        DEALER_TARGET_NONE
    };
    let mut raw: Vec<(u32, u128)> = Vec::with_capacity(seqs.len() * mask_weights.len());
    for &seq in &seqs {
        for (&mask, &w) in &mask_weights {
            if w > 0 {
                raw.push((pack_particle(seq, mask, ks, dt), w));
            }
        }
    }

    normalize_particles_u128(
        n,
        &raw,
        turn,
        rules.is_endless,
        rules.dealer.knows_shell_when_one_remains,
        rules.items.all_retain_turn,
        beliefs,
    )
}

// ---------------------------------------------------------------------------
// Pure-Rust `EvalHooks` implementations (no Python GIL or callbacks)
// ---------------------------------------------------------------------------

/// Zero-overhead `EvalHooks` with no cancellation check.
pub struct NoCancelHooks;

impl EvalHooks for NoCancelHooks {
    type Error = String;
    const HAS_CANCEL: bool = false;

    fn check_cancelled(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }

    fn report_progress(&mut self, _done: usize, _total: usize, _nodes: u64) -> Result<(), Self::Error> {
        Ok(())
    }

    fn fetch_reload(
        &mut self,
        hp_p: u8,
        hp_d: u8,
        max_hp: u8,
        sawed: bool,
        _p_rack: ItemRack,
        _d_rack: ItemRack,
    ) -> Result<f64, Self::Error> {
        Err(format!(
            "reload_value: ({hp_p}, {hp_d}, {max_hp}, {sawed}) is outside the reload table"
        ))
    }
    fn fetch_carry_win(&mut self, _p_rack: ItemRack, _d_rack: ItemRack) -> Result<f64, Self::Error> {
        Err("carry_win_value: carry-win model is missing".to_string())
    }

}

/// Pure-Rust `EvalHooks` polling an `AtomicBool` every 4096 memo misses.
pub struct AtomicCancelHooks<'a> {
    pub cancel: &'a AtomicBool,
}

impl<'a> EvalHooks for AtomicCancelHooks<'a> {
    type Error = String;
    const HAS_CANCEL: bool = true;

    fn check_cancelled(&mut self) -> Result<bool, Self::Error> {
        Ok(self.cancel.load(Ordering::Relaxed))
    }

    fn report_progress(&mut self, _done: usize, _total: usize, _nodes: u64) -> Result<(), Self::Error> {
        Ok(())
    }

    fn fetch_reload(
        &mut self,
        hp_p: u8,
        hp_d: u8,
        max_hp: u8,
        sawed: bool,
        _p_rack: ItemRack,
        _d_rack: ItemRack,
    ) -> Result<f64, Self::Error> {
        Err(format!(
            "reload_value: ({hp_p}, {hp_d}, {max_hp}, {sawed}) is outside the reload table"
        ))
    }
    fn fetch_carry_win(&mut self, _p_rack: ItemRack, _d_rack: ItemRack) -> Result<f64, Self::Error> {
        Err("carry_win_value: carry-win model is missing".to_string())
    }

}
