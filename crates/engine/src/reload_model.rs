//! Carried-rack reload continuation model.

use std::collections::HashMap;

use crate::memo_key::{encode_reload_leaf, MemoTable};
use crate::state::{Item, ItemRack};

pub const NUM_DON_ITEMS: usize = 9;
pub const NUM_RACK_FEATURES: usize = 46;
const MULTI_CAP_ITEMS: [usize; 5] = [2, 3, 4, 5, 8];
const MAX_DRAWS: usize = 8;

const FAST_HP_DIM: usize = 9; // covers hp and max_hp in 0..=8
const FAST_TABLE_LEN: usize = 2 * FAST_HP_DIM * FAST_HP_DIM * FAST_HP_DIM;

// Deterministic IEEE-754 Taylor/range-reduction constants (avoids platform libm drift)
const LN2: f64 = 0.6931471805599453;
const INV_LN2: f64 = 1.4426950408889634;
const C2: f64 = 1.0 / 2.0;
const C3: f64 = 1.0 / 6.0;
const C4: f64 = 1.0 / 24.0;
const C5: f64 = 1.0 / 120.0;
const C6: f64 = 1.0 / 720.0;
const C7: f64 = 1.0 / 5040.0;
const C8: f64 = 1.0 / 40320.0;
const C9: f64 = 1.0 / 362880.0;
const C10: f64 = 1.0 / 3628800.0;
const C11: f64 = 1.0 / 39916800.0;
const C12: f64 = 1.0 / 479001600.0;

/// Bit-identical logistic sigmoid using only IEEE-754 `+, -, *, /`.
#[inline]
pub fn sigmoid_ieee(mut z: f64) -> f64 {
    if z > 36.0 {
        z = 36.0;
    } else if z < -36.0 {
        z = -36.0;
    }
    let x = if z >= 0.0 { -z } else { z };
    let k_neg = ((-x) * INV_LN2 + 0.5) as u32;
    let r = x + (k_neg as f64) * LN2;
    let p = 1.0
        + r * (1.0
            + r * (C2
                + r * (C3
                    + r * (C4
                        + r * (C5
                            + r * (C6
                                + r * (C7
                                    + r * (C8
                                        + r * (C9 + r * (C10 + r * (C11 + r * C12)))))))))));
    let e = p / ((1u64 << k_neg) as f64);
    if z >= 0.0 {
        1.0 / (1.0 + e)
    } else {
        e / (1.0 + e)
    }
}

#[derive(Clone, Debug)]
pub struct TopupConfig {
    pub max_slots: u8,
    pub dealt_min: u8,
    pub dealt_max: u8,
    pub shared_deal_count: bool,
    pub item_mask: u16,
    pub caps: [u8; NUM_DON_ITEMS],
    pub cfg_weights: Vec<f64>,
}

impl Default for TopupConfig {
    fn default() -> Self {
        TopupConfig {
            max_slots: 8,
            dealt_min: 2,
            dealt_max: 5,
            shared_deal_count: true,
            item_mask: 0x1FF,
            caps: [1, 1, 2, 3, 3, 2, 1, 1, 8],
            cfg_weights: vec![1.0],
        }
    }
}

#[derive(Clone, Debug)]
pub struct KeyRackModel {
    pub base: f64,
    pub theta: Option<[f64; NUM_RACK_FEATURES]>,
    pub cfg_bias: Vec<f64>,
    pub anchor: f64,
}

impl KeyRackModel {
    pub fn constant(base: f64) -> Self {
        KeyRackModel {
            base,
            theta: None,
            cfg_bias: Vec::new(),
            anchor: 0.0,
        }
    }

    pub fn from_parts(
        base: f64,
        theta_vec: &[f64],
        cfg_bias: Vec<f64>,
        anchor: f64,
    ) -> Result<Self, String> {
        if theta_vec.is_empty() {
            return Ok(KeyRackModel::constant(base));
        }
        if theta_vec.len() != NUM_RACK_FEATURES {
            return Err(format!(
                "KeyRackModel: expected {} theta weights, got {}",
                NUM_RACK_FEATURES,
                theta_vec.len()
            ));
        }
        let mut theta = [0.0_f64; NUM_RACK_FEATURES];
        theta.copy_from_slice(theta_vec);
        Ok(KeyRackModel {
            base,
            theta: Some(theta),
            cfg_bias,
            anchor,
        })
    }
}

/// Stack-allocated marginal top-up moments for `g = 0..=g_max` (`g_max <= 8`).
struct TopupMoments {
    means: [[f64; NUM_DON_ITEMS]; MAX_DRAWS + 1],
    quads: [[f64; NUM_DON_ITEMS]; MAX_DRAWS + 1],
    has1s: [[f64; NUM_DON_ITEMS]; MAX_DRAWS + 1],
    vars: [[f64; NUM_DON_ITEMS]; MAX_DRAWS + 1],
}

fn marginal_topup(
    c_init: &[u8; NUM_DON_ITEMS],
    g_max: usize,
    item_mask: u16,
    caps: &[u8; NUM_DON_ITEMS],
) -> TopupMoments {
    let g_lim = g_max.min(MAX_DRAWS);
    let mut q = [[0.0_f64; MAX_DRAWS + 1]; NUM_DON_ITEMS];
    let mut rooms = [0usize; NUM_DON_ITEMS];
    for i in 0..NUM_DON_ITEMS {
        q[i][0] = 1.0;
        if (item_mask & (1u16 << i)) != 0 && caps[i] > 0 {
            rooms[i] = (caps[i] as usize).saturating_sub(c_init[i] as usize);
        }
    }

    let mut out = TopupMoments {
        means: [[0.0; NUM_DON_ITEMS]; MAX_DRAWS + 1],
        quads: [[0.0; NUM_DON_ITEMS]; MAX_DRAWS + 1],
        has1s: [[0.0; NUM_DON_ITEMS]; MAX_DRAWS + 1],
        vars: [[0.0; NUM_DON_ITEMS]; MAX_DRAWS + 1],
    };

    let record = |step: usize, q: &[[f64; MAX_DRAWS + 1]; NUM_DON_ITEMS], out: &mut TopupMoments| {
        for i in 0..NUM_DON_ITEMS {
            let ci = c_init[i] as usize;
            let qi = &q[i];
            let mut mu = 0.0_f64;
            let mut qd = 0.0_f64;
            for d in 0..=step {
                let prob = qi[d];
                if prob == 0.0 {
                    continue;
                }
                let cnt = (ci + d) as f64;
                mu += cnt * prob;
                qd += cnt * (cnt - 1.0) * 0.5 * prob;
            }
            let mut vv = 0.0_f64;
            for d in 0..=step {
                let prob = qi[d];
                if prob == 0.0 {
                    continue;
                }
                let diff = ((ci + d) as f64) - mu;
                vv += diff * diff * prob;
            }
            out.means[step][i] = mu;
            out.quads[step][i] = qd;
            out.has1s[step][i] = if ci > 0 { 1.0 } else { 1.0 - qi[0] };
            out.vars[step][i] = if vv > 0.0 { vv } else { 0.0 };
        }
    };

    record(0, &q, &mut out);

    for step in 1..=g_lim {
        let mut elig_prob = [0.0_f64; NUM_DON_ITEMS];
        let mut e_sum = 0.0_f64;
        for i in 0..NUM_DON_ITEMS {
            let rm = rooms[i];
            if rm == 0 {
                continue;
            }
            let lim = if step < rm { step } else { rm };
            let mut ep = 0.0_f64;
            for d in 0..lim {
                ep += q[i][d];
            }
            elig_prob[i] = ep;
            e_sum += ep;
        }

        if e_sum > 1e-15 {
            let mut p_step = 1.0 / e_sum;
            if p_step > 1.0 {
                p_step = 1.0;
            }
            let q_stay = 1.0 - p_step;
            for i in 0..NUM_DON_ITEMS {
                if elig_prob[i] == 0.0 {
                    continue;
                }
                let rm = rooms[i];
                let mut nq = [0.0_f64; MAX_DRAWS + 1];
                for d in 0..step {
                    let prob = q[i][d];
                    if prob == 0.0 {
                        continue;
                    }
                    if d < rm {
                        nq[d] += prob * q_stay;
                        nq[d + 1] += prob * p_step;
                    } else {
                        nq[d] += prob;
                    }
                }
                q[i] = nq;
            }
        }

        record(step, &q, &mut out);
    }

    out
}

#[inline]
fn zero_sum_linear_var(
    theta: &[f64; NUM_RACK_FEATURES],
    offset: usize,
    s: &[f64; NUM_DON_ITEMS],
) -> f64 {
    let mut s_sum = 0.0_f64;
    let mut s2_sum = 0.0_f64;
    for i in 0..NUM_DON_ITEMS {
        let si = s[i];
        s_sum += si;
        s2_sum += si * si;
    }
    let denom = s_sum * s_sum - s2_sum;
    if denom <= 1e-15 {
        return 0.0;
    }
    let alpha = s_sum / denom;
    let mut ws = 0.0_f64;
    let mut acc = 0.0_f64;
    for i in 0..NUM_DON_ITEMS {
        let wi = theta[offset + i];
        let si = s[i];
        ws += wi * si;
        acc += wi * wi * (si + alpha * si * si);
    }
    let v = acc - alpha * ws * ws;
    if v > 0.0 {
        v
    } else {
        0.0
    }
}

/// Evaluate carried-rack reload continuation value.
pub fn eval_key_model(
    entry: &KeyRackModel,
    topup: &TopupConfig,
    p_rack: ItemRack,
    d_rack: ItemRack,
) -> f64 {
    let Some(ref theta) = entry.theta else {
        return entry.base;
    };
    if p_rack.is_empty() && d_rack.is_empty() {
        return entry.base;
    }

    let cp = p_rack.don_counts();
    let cd = d_rack.don_counts();

    let lp_init = p_rack.len();
    let ld_init = d_rack.len();
    let max_slots = topup.max_slots as usize;
    let room_p = max_slots.saturating_sub(lp_init);
    let room_d = max_slots.saturating_sub(ld_init);
    let dealt_min = topup.dealt_min as usize;
    let dealt_max = topup.dealt_max as usize;
    let gp_max = dealt_max.min(room_p).min(MAX_DRAWS);
    let gd_max = dealt_max.min(room_d).min(MAX_DRAWS);

    let mp = marginal_topup(&cp, gp_max, topup.item_mask, &topup.caps);
    let md = marginal_topup(&cd, gd_max, topup.item_mask, &topup.caps);

    let d_has_beer_init = cd[2] > 0;
    let d_has_glass_init = cd[4] > 0;
    let d_has_inv_init = cd[8] > 0;
    let d_bg_init = if d_rack.first_precedes(Item::Beer, Item::MagnifyingGlass) {
        1.0
    } else {
        0.0
    };
    let d_bi_init = if d_rack.first_precedes(Item::Beer, Item::Inverter) {
        1.0
    } else {
        0.0
    };

    let cfg_bias = entry.cfg_bias.as_slice();
    let cfg_weights = topup.cfg_weights.as_slice();
    let num_cfgs = cfg_weights.len();
    let anchor = entry.anchor;

    let eval_pair_g = |gp: usize, gd: usize| -> f64 {
        let gp = gp.min(MAX_DRAWS);
        let gd = gd.min(MAX_DRAWS);
        let mp_g = &mp.means[gp];
        let qp_g = &mp.quads[gp];
        let hp_g = &mp.has1s[gp];
        let vp_g = &mp.vars[gp];
        let md_g = &md.means[gd];
        let qd_g = &md.quads[gd];
        let hd_g = &md.has1s[gd];
        let vd_g = &md.vars[gd];

        let mut lp_sum = 0.0_f64;
        let mut ld_sum = 0.0_f64;
        for i in 0..NUM_DON_ITEMS {
            lp_sum += mp_g[i];
            ld_sum += md_g[i];
        }
        let lp = lp_sum * 0.25;
        let ld = ld_sum * 0.25;

        let d_bg = if d_has_beer_init && d_has_glass_init {
            d_bg_init
        } else if d_has_beer_init {
            hd_g[4]
        } else if d_has_glass_init {
            0.0
        } else {
            0.5 * hd_g[2] * hd_g[4]
        };

        let d_bi = if d_has_beer_init && d_has_inv_init {
            d_bi_init
        } else if d_has_beer_init {
            hd_g[8]
        } else if d_has_inv_init {
            0.0
        } else {
            0.5 * hd_g[2] * hd_g[8]
        };

        let mut feat = [0.0_f64; NUM_RACK_FEATURES];
        feat[0] = 1.0;
        for i in 0..NUM_DON_ITEMS {
            feat[1 + i] = mp_g[i];
            feat[10 + i] = md_g[i];
        }
        for (j, &idx) in MULTI_CAP_ITEMS.iter().enumerate() {
            feat[19 + j] = qp_g[idx];
            feat[24 + j] = qd_g[idx];
        }

        feat[29] = hp_g[3] * hp_g[4];
        feat[30] = hp_g[3] * hp_g[8];
        feat[31] = hp_g[3] * hp_g[1];
        feat[32] = hp_g[4] * hp_g[8];
        feat[33] = hp_g[0] * hp_g[6];
        feat[34] = hp_g[5] * ld;
        feat[35] = hd_g[5] * lp;
        feat[36] = hd_g[3] * hd_g[4];
        feat[37] = hd_g[4] * hd_g[8];
        feat[38] = hd_g[0] * hd_g[6];
        feat[39] = d_bg;
        feat[40] = d_bi;
        feat[41] = hd_g[2] * hd_g[4];
        feat[42] = hd_g[2] * hd_g[8];
        feat[43] = lp * lp;
        feat[44] = ld * ld;
        feat[45] = lp * ld;

        let mut mean_z = anchor;
        for j in 0..NUM_RACK_FEATURES {
            mean_z += theta[j] * feat[j];
        }

        let var_p = zero_sum_linear_var(theta, 1, vp_g);
        let var_d = zero_sum_linear_var(theta, 10, vd_g);
        let sd = (var_p + var_d).sqrt();

        let mut cfg_sum = 0.0_f64;
        for c in 0..num_cfgs {
            let zc = mean_z + cfg_bias[c];
            let s_lo = sigmoid_ieee(zc - sd);
            let s_hi = sigmoid_ieee(zc + sd);
            cfg_sum += cfg_weights[c] * (0.5 * (s_lo + s_hi));
        }
        cfg_sum
    };

    let n_k = dealt_max - dealt_min + 1;
    if topup.shared_deal_count {
        let w_k = 1.0 / (n_k as f64);
        let mut total = 0.0_f64;
        for k in dealt_min..=dealt_max {
            let gp = if k < room_p { k } else { room_p };
            let gd = if k < room_d { k } else { room_d };
            total += w_k * eval_pair_g(gp, gd);
        }
        total
    } else {
        let w_pair = 1.0 / ((n_k * n_k) as f64);
        let mut total = 0.0_f64;
        for kp in dealt_min..=dealt_max {
            let gp = if kp < room_p { kp } else { room_p };
            for kd in dealt_min..=dealt_max {
                let gd = if kd < room_d { kd } else { room_d };
                total += w_pair * eval_pair_g(gp, gd);
            }
        }
        total
    }
}

/// Fast O(1) lookup table for `(hp_p, hp_d, max_hp, sawed) -> KeyRackModel`.
pub struct RackReloadTable {
    pub topup: TopupConfig,
    pub use_carried_racks: bool,
    has_entries: bool,
    fast: Vec<Option<KeyRackModel>>,
    extra: HashMap<(u8, u8, u8, bool), KeyRackModel>,
}

impl RackReloadTable {
    pub fn new(topup: TopupConfig, use_carried_racks: bool) -> Self {
        RackReloadTable {
            topup,
            use_carried_racks,
            has_entries: false,
            fast: vec![None; FAST_TABLE_LEN],
            extra: HashMap::new(),
        }
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        !self.has_entries
    }

    #[inline(always)]
    fn fast_index(hp_p: u8, hp_d: u8, max_hp: u8, sawed: bool) -> Option<usize> {
        if (hp_p as usize) < FAST_HP_DIM
            && (hp_d as usize) < FAST_HP_DIM
            && (max_hp as usize) < FAST_HP_DIM
        {
            let saw_offset = if sawed {
                FAST_HP_DIM * FAST_HP_DIM * FAST_HP_DIM
            } else {
                0
            };
            Some(
                saw_offset
                    + (max_hp as usize) * (FAST_HP_DIM * FAST_HP_DIM)
                    + (hp_p as usize) * FAST_HP_DIM
                    + (hp_d as usize),
            )
        } else {
            None
        }
    }

    pub fn insert(&mut self, hp_p: u8, hp_d: u8, max_hp: u8, sawed: bool, model: KeyRackModel) {
        self.has_entries = true;
        if let Some(idx) = Self::fast_index(hp_p, hp_d, max_hp, sawed) {
            self.fast[idx] = Some(model);
        } else {
            self.extra.insert((hp_p, hp_d, max_hp, sawed), model);
        }
    }

    #[inline(always)]
    pub fn get(&self, hp_p: u8, hp_d: u8, max_hp: u8, sawed: bool) -> Option<&KeyRackModel> {
        if let Some(idx) = Self::fast_index(hp_p, hp_d, max_hp, sawed) {
            self.fast[idx].as_ref()
        } else {
            self.extra.get(&(hp_p, hp_d, max_hp, sawed))
        }
    }

    #[inline]
    pub fn eval(
        &self,
        hp_p: u8,
        hp_d: u8,
        max_hp: u8,
        sawed: bool,
        p_rack: ItemRack,
        d_rack: ItemRack,
        leaf_memo: &mut MemoTable,
    ) -> Option<f64> {
        let entry = self.get(hp_p, hp_d, max_hp, sawed)?;
        if !self.use_carried_racks
            || entry.theta.is_none()
            || (p_rack.is_empty() && d_rack.is_empty())
        {
            return Some(entry.base);
        }
        let lkey = encode_reload_leaf(hp_p, hp_d, max_hp, sawed, p_rack, d_rack);
        if let Some(cached) = leaf_memo.get(lkey) {
            return Some(cached);
        }
        let val = eval_key_model(entry, &self.topup, p_rack, d_rack);
        leaf_memo.insert(lkey, val);
        Some(val)
    }
}

/// Per-`max_hp` fresh batch-start model (`currentRound == 0`, full HP, barrel regrown).
#[derive(Clone, Debug)]
pub struct BatchStartEntry {
    pub topup: TopupConfig,
    pub model: KeyRackModel,
}

/// Dealer-death continuation `W(p_rack, d_rack) = P(win next set's 1st kill | carried racks)`.
#[derive(Clone, Debug, Default)]
pub struct CarryWinModel {
    pub entries: Vec<BatchStartEntry>,
    pub use_carried_racks: bool,
}

impl CarryWinModel {
    pub fn new(entries: Vec<BatchStartEntry>, use_carried_racks: bool) -> Self {
        CarryWinModel {
            entries,
            use_carried_racks,
        }
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn eval_empty(&self) -> Option<f64> {
        if self.entries.is_empty() {
            return None;
        }
        let w_hp = 1.0 / (self.entries.len() as f64);
        let mut total = 0.0_f64;
        for e in &self.entries {
            total += w_hp * e.model.base;
        }
        Some(total)
    }

    #[inline]
    pub fn eval(
        &self,
        p_rack: ItemRack,
        d_rack: ItemRack,
        leaf_memo: &mut MemoTable,
    ) -> Option<f64> {
        if self.entries.is_empty() {
            return None;
        }
        let w_hp = 1.0 / (self.entries.len() as f64);
        if !self.use_carried_racks || (p_rack.is_empty() && d_rack.is_empty()) {
            let mut total = 0.0_f64;
            for e in &self.entries {
                total += w_hp * e.model.base;
            }
            return Some(total);
        }
        let lkey = encode_reload_leaf(0, 0, 0, false, p_rack, d_rack);
        if let Some(cached) = leaf_memo.get(lkey) {
            return Some(cached);
        }
        let mut total = 0.0_f64;
        for e in &self.entries {
            total += w_hp * eval_key_model(&e.model, &e.topup, p_rack, d_rack);
        }
        leaf_memo.insert(lkey, total);
        Some(total)
    }
}
