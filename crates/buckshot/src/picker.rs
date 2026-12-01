//! Overlay state -> `bsc_rs` exact solver adapter and tie-breaker.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bsc_rs::actions::{apply, legal_actions, Action, ActionKind};
use bsc_rs::memo_key::validate_bounds;
use bsc_rs::rules::Rules;
use bsc_rs::solver::{is_no_op, EvalAbort, EvalHooks, EvalResult, SolverCore};
use bsc_rs::state::{BeliefInterner, ChamberState, GameState, Item, ItemRack, Player};
use bsc_rs::table_loader::{
    belief_from_chamber_and_phones, default_don_rules, AtomicCancelHooks, NoCancelHooks, ReloadModels,
};
use serde_json::{json, Value};

use crate::live_bridge::{GameTracker, PhoneBelief, BLANK, LIVE};

/// Overlay slot order: glass, pills, phone, cuffs, adrenaline, saw, ciggs, beer, inverter.
const OVERLAY_ITEMS: [Item; 9] = [
    Item::MagnifyingGlass,
    Item::ExpiredMedicine,
    Item::BurnerPhone,
    Item::Handcuffs,
    Item::Adrenaline,
    Item::Handsaw,
    Item::Cigarettes,
    Item::Beer,
    Item::Inverter,
];

const TIE_EPS: f64 = 1e-12;
const CERTAIN_THRESH: f64 = 1.0 - 1e-9;
const NO_WIN: u8 = 9;

/// Game's own item name (what Calc-Auto clicks and Calc-Probe reports).
fn game_name(item: Item) -> &'static str {
    match item {
        Item::MagnifyingGlass => "magnifying glass",
        Item::ExpiredMedicine => "expired medicine",
        Item::BurnerPhone => "burner phone",
        Item::Handcuffs => "handcuffs",
        Item::Adrenaline => "adrenaline",
        Item::Handsaw => "handsaw",
        Item::Cigarettes => "cigarettes",
        Item::Beer => "beer",
        Item::Inverter => "inverter",
        Item::Remote => "remote",
    }
}

fn name_to_item(name: &str) -> Option<Item> {
    match name {
        "magnifying glass" => Some(Item::MagnifyingGlass),
        "expired medicine" => Some(Item::ExpiredMedicine),
        "burner phone" => Some(Item::BurnerPhone),
        "handcuffs" => Some(Item::Handcuffs),
        "adrenaline" => Some(Item::Adrenaline),
        "handsaw" => Some(Item::Handsaw),
        "cigarettes" => Some(Item::Cigarettes),
        "beer" => Some(Item::Beer),
        "inverter" => Some(Item::Inverter),
        "remote" => Some(Item::Remote),
        _ => None,
    }
}

fn item_enum_upper(item: Item) -> &'static str {
    match item {
        Item::Cigarettes => "CIGARETTES",
        Item::Handcuffs => "HANDCUFFS",
        Item::Beer => "BEER",
        Item::Handsaw => "HANDSAW",
        Item::MagnifyingGlass => "MAGNIFYING_GLASS",
        Item::Adrenaline => "ADRENALINE",
        Item::ExpiredMedicine => "EXPIRED_MEDICINE",
        Item::BurnerPhone => "BURNER_PHONE",
        Item::Inverter => "INVERTER",
        Item::Remote => "REMOTE",
    }
}

/// Compact action label for `auto_send` logs.
pub fn action_str(action: Action) -> String {
    match action.kind {
        ActionKind::ShootSelf => "SHOOT SELF".to_string(),
        ActionKind::ShootOpponent => "SHOOT OPPONENT".to_string(),
        ActionKind::Use => {
            let item = action.item.expect("ActionKind::Use requires item");
            if item == Item::Adrenaline {
                match action.steal {
                    None => "ADRENALINE (nothing to take)".to_string(),
                    Some(st) => format!("ADRENALINE -> {}", item_enum_upper(st)),
                }
            } else {
                format!("USE {}", item_enum_upper(item))
            }
        }
    }
}

/// Human-readable HUD label for an action.
fn action_label(action: Action) -> String {
    match action.kind {
        ActionKind::ShootSelf => "Shoot YOURSELF".to_string(),
        ActionKind::ShootOpponent => "Shoot DEALER".to_string(),
        ActionKind::Use => {
            let item = action.item.expect("ActionKind::Use requires item");
            if item == Item::Adrenaline {
                match action.steal {
                    None => "Use ADRENALINE (nothing worth taking)".to_string(),
                    Some(st) => {
                        format!(
                            "Use ADRENALINE -> take dealer's {}",
                            game_name(st).to_uppercase()
                        )
                    }
                }
            } else {
                format!("Use {}", game_name(item).to_uppercase())
            }
        }
    }
}

/// Executor commands for one solver action (adrenaline = use + steal).
pub fn action_commands(action: Action) -> Vec<Value> {
    match action.kind {
        ActionKind::ShootSelf => vec![json!({"cmd": "shoot", "target": "self"})],
        ActionKind::ShootOpponent => vec![json!({"cmd": "shoot", "target": "dealer"})],
        ActionKind::Use => {
            let item = action.item.expect("ActionKind::Use requires item");
            let mut cmds = vec![json!({"cmd": "use", "item": game_name(item)})];
            if item == Item::Adrenaline {
                if let Some(st) = action.steal {
                    cmds.push(json!({"cmd": "steal", "item": game_name(st)}));
                }
            }
            cmds
        }
    }
}

/// Build ordered `ItemRack` in dealer scan order; falls back to overlay count order when absent or mismatched.
fn build_rack(counts: &[u32; 9], order: Option<&[String]>) -> Result<ItemRack, String> {
    let mut by_count: Vec<Item> = Vec::new();
    for (i, &item) in OVERLAY_ITEMS.iter().enumerate() {
        for _ in 0..counts[i] {
            by_count.push(item);
        }
    }
    if let Some(ord) = order {
        let mut ord_sorted: Vec<&str> = ord.iter().map(String::as_str).collect();
        ord_sorted.sort_unstable();
        let mut cnt_sorted: Vec<&str> = by_count.iter().map(|&it| game_name(it)).collect();
        cnt_sorted.sort_unstable();
        if ord_sorted == cnt_sorted {
            let mut raw = Vec::with_capacity(ord.len());
            for name in ord {
                let it = name_to_item(name)
                    .ok_or_else(|| format!("unknown item in order: {name:?}"))?;
                raw.push(it as u8);
            }
            return ItemRack::from_raw(&raw);
        }
    }
    let raw: Vec<u8> = by_count.iter().map(|&it| it as u8).collect();
    ItemRack::from_raw(&raw)
}

/// All arguments needed to build a `GameState` and evaluate a position.
#[derive(Clone, Debug)]
pub struct SolveRequest {
    pub player_hp: i32,
    pub enemy_hp: i32,
    pub player_items: [u32; 9],
    pub enemy_items: [u32; 9],
    pub shells: Vec<u8>,
    pub live_count: i32,
    pub blank_count: i32,
    pub max_hp: i32,
    pub saw_active: bool,
    pub cuff_state: i32,
    pub front_inverted: bool,
    pub player_order: Option<Vec<String>>,
    pub enemy_order: Option<Vec<String>>,
    pub dealer_phones: PhoneBelief,
    pub dealer_prev_cigs: Option<i32>,
    pub items_carry: bool,
    pub load_key: Option<u64>,
    pub gen: Option<i64>,
}

impl SolveRequest {
    pub fn from_tracker(t: &GameTracker, gen: Option<i64>) -> Self {
        SolveRequest {
            player_hp: t.player_hp,
            enemy_hp: t.enemy_hp,
            player_items: t.player_items,
            enemy_items: t.enemy_items,
            shells: t.shell_sequence.clone(),
            live_count: t.live_shells,
            blank_count: t.blank_shells,
            max_hp: t.max_hp_round,
            saw_active: t.saw_active,
            cuff_state: t.cuff_state,
            front_inverted: t.front_inverted,
            player_order: t.player_order.clone(),
            enemy_order: t.enemy_order.clone(),
            dealer_phones: t.dealer_phone_belief(),
            dealer_prev_cigs: t.dealer_prev_cigs,
            items_carry: t.rounds_won % 3 == 2,
            load_key: Some(t.load_id),
            gen,
        }
    }

    /// Serialize solver inputs for the `solve` JSONL log record.
    pub fn to_log_args_json(&self) -> Value {
        json!({
            "player_hp": self.player_hp,
            "enemy_hp": self.enemy_hp,
            "player_items": self.player_items,
            "enemy_items": self.enemy_items,
            "shells": self.shells,
            "live_count": self.live_count,
            "blank_count": self.blank_count,
            "max_hp": self.max_hp,
            "saw_active": self.saw_active,
            "cuff_state": self.cuff_state,
            "front_inverted": self.front_inverted,
            "player_order": self.player_order,
            "enemy_order": self.enemy_order,
            "dealer_phones": self.dealer_phones.iter().map(|dist| {
                dist.iter().map(|(&slot, &p)| (slot, p)).collect::<Vec<_>>()
            }).collect::<Vec<_>>(),
            "dealer_prev_cigs": self.dealer_prev_cigs,
            "items_carry": self.items_carry,
            "load_key": self.load_key,
        })
    }
}

#[derive(Clone, Debug)]
pub struct SolveOutput {
    pub tasks: Vec<String>,
    pub action: Option<Action>,
    pub value: Option<f64>,
}

impl SolveOutput {
    pub fn comparison_record(&self) -> Value {
        json!({
            "commands": self.action.map(action_commands),
            "value_bits": self.value.map(|v| format!("{:016x}", v.to_bits())),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SolveError {
    Cancelled,
    Message(String),
}

/// Build a canonical fast-path `GameState` (no dealer phone belief).
pub fn build_fast_state(req: &SolveRequest, dealer_knows_mask: u8) -> Result<GameState, String> {
    let raw_slots: Vec<i8> = req
        .shells
        .iter()
        .map(|&s| match s {
            LIVE => 1i8,
            BLANK => 0i8,
            _ => -1i8,
        })
        .collect();
    let known_live = req.shells.iter().filter(|&&s| s == LIVE).count() as i32;
    let known_blank = req.shells.iter().filter(|&&s| s == BLANK).count() as i32;
    let ul = req.live_count - known_live;
    let ub = req.blank_count - known_blank;
    if ul < 0 || ub < 0 {
        return Err(format!(
            "negative unknown shell pool: unknown_live={ul}, unknown_blank={ub}"
        ));
    }
    let inv0 = req.front_inverted && !req.shells.is_empty() && req.shells[0] == 0;
    let chamber = ChamberState::from_raw(&raw_slots, ul as u8, ub as u8, inv0)?.deduce();

    let rack_p = build_rack(&req.player_items, req.player_order.as_deref())?;
    let rack_d = build_rack(&req.enemy_items, req.enemy_order.as_deref())?;
    let hp_p = req.player_hp.max(0);
    let hp_d = req.enemy_hp.max(0);
    if hp_p > 255 || hp_d > 255 || req.max_hp < 0 || req.max_hp > 255 {
        return Err(format!(
            "HP out of range: ({hp_p}, {hp_d}, max={})",
            req.max_hp
        ));
    }
    let prev_cigs = match req.dealer_prev_cigs {
        Some(v) => v.clamp(0, 255) as u8,
        None => rack_d.count(Item::Cigarettes),
    };
    let n_mask = if chamber.len >= 8 {
        0xFFu8
    } else {
        ((1u16 << (chamber.len as u32)) - 1) as u8
    };

    let state = GameState {
        chamber,
        dealer_knows: dealer_knows_mask & n_mask,
        hp: [hp_p as u8, hp_d as u8],
        max_hp: req.max_hp as u8,
        sawed: req.saw_active,
        cuffed: [0, req.cuff_state.clamp(0, 255) as u8],
        turn: Player::Player,
        dealer_used_medicine: false,
        dealer_target: 0,
        dealer_prev_cigs: prev_cigs,
        items: [rack_p, rack_d],
        belief_id: 0,
    }
    .canonical();
    validate_bounds(&state)?;
    Ok(state)
}

/// Build a `GameState` incorporating `dealer_phones` into an exact in-engine `BeliefState`.
fn build_belief_state(
    req: &SolveRequest,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> Result<GameState, String> {
    let mut state = build_fast_state(req, 0)?;
    if !req.dealer_phones.is_empty() && !state.chamber.is_empty() {
        let (ch, bid) = belief_from_chamber_and_phones(
            &state.chamber,
            &req.dealer_phones,
            0,
            Player::Player,
            0,
            rules,
            beliefs,
        );
        state.chamber = ch;
        state.belief_id = bid;
        state.dealer_knows = 0;
        state.dealer_target = 0;
    }
    let state = state.normalize_for_rules(rules, beliefs);
    validate_bounds(&state)?;
    Ok(state)
}

/// Collapse per-use dealer phone distributions into merged, sorted `(known_slots, probability)` cases.
pub fn knowledge_cases(dealer_phones: &[BTreeMap<Option<u8>, f64>]) -> Vec<(Vec<u8>, f64)> {
    let mut cases: BTreeMap<Vec<u8>, f64> = BTreeMap::new();
    cases.insert(Vec::new(), 1.0);
    for dist in dealer_phones {
        let mut nxt: BTreeMap<Vec<u8>, f64> = BTreeMap::new();
        for (known, &p) in &cases {
            for (&slot, &q) in dist {
                let mut k = known.clone();
                if let Some(s) = slot {
                    if !k.contains(&s) {
                        k.push(s);
                        k.sort_unstable();
                    }
                }
                *nxt.entry(k).or_insert(0.0) += p * q;
            }
        }
        cases = nxt;
    }
    let mut out: Vec<(Vec<u8>, f64)> = cases.into_iter().collect();
    out.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
    out
}

/// Fewest of our own actions (`<= depth`) that win with certainty from `state` (our turn),
/// else `NO_WIN`.
fn wins_within(state: GameState, rules: &Rules, depth: u8, beliefs: &mut BeliefInterner) -> u8 {
    if state.winner() == Some(Player::Player) {
        return 0;
    }
    if depth == 0
        || state.winner().is_some()
        || state.turn != Player::Player
        || state.chamber.is_empty()
    {
        return NO_WIN;
    }
    let mut best = NO_WIN;
    let acts = legal_actions(&state, rules);
    for &a in acts.as_slice() {
        let mut worst = 0u8;
        let outs = apply(state, a, rules, beliefs);
        for &(_w, succ) in outs.as_slice() {
            worst = worst.max(wins_within(succ, rules, depth - 1, beliefs));
            if worst >= best - 1 {
                break;
            }
        }
        best = best.min(1 + worst);
        if best == 1 {
            break;
        }
    }
    best
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TieKey {
    Fast {
        noop: bool,
        hp_risk: bool,
        speed: u8,
        uses_item: bool,
        burns: bool,
        passes: bool,
    },
    Normal {
        noop: bool,
        hp_risk: bool,
        uses_item: bool,
        burns: bool,
        speed: u8,
        passes: bool,
    },
}

/// Lexicographic tie-break key (lower is preferred).
fn tie_key(
    state: GameState,
    rules: &Rules,
    action: Action,
    items_carry: bool,
    certain: bool,
    carry_in_engine: bool,
) -> TieKey {
    let mut beliefs = BeliefInterner::new();
    let outs = apply(state, action, rules, &mut beliefs);
    let worst = outs
        .as_slice()
        .iter()
        .map(|&(_w, succ)| wins_within(succ, rules, 2, &mut beliefs))
        .max()
        .unwrap_or(0);
    let speed = if worst < NO_WIN { 1 + worst } else { NO_WIN };
    let passes = outs
        .as_slice()
        .iter()
        .any(|&(_w, succ)| succ.winner().is_none() && succ.turn == Player::Dealer);
    let rack_matters =
        state.items[1].count(Item::Adrenaline) > 0 && action.item != Some(Item::Adrenaline);
    let noop = action.kind == ActionKind::Use && !rack_matters && is_no_op(&state, &outs);
    let hp_risk = outs
        .as_slice()
        .iter()
        .any(|&(w, succ)| w > 0.0 && succ.hp[0] < state.hp[0]);
    let uses_item = action.kind == ActionKind::Use;
    let burns = action.kind == ActionKind::ShootOpponent
        && state.cuffed[1] == 1
        && !state.chamber.is_empty()
        && state.chamber.p_live() == 0.0;

    if carry_in_engine || (certain && !items_carry) {
        TieKey::Fast {
            noop,
            hp_risk,
            speed,
            uses_item,
            burns,
            passes,
        }
    } else {
        TieKey::Normal {
            noop,
            hp_risk,
            uses_item,
            burns,
            speed,
            passes,
        }
    }
}

/// Reorder top actions within `TIE_EPS` by secondary preferences (speed, item conservation).
fn reorder_ties(
    canon_state: GameState,
    rules: &Rules,
    mut kids: Vec<(Action, f64)>,
    items_carry: bool,
    carry_in_engine: bool,
) -> Vec<(Action, f64)> {
    if kids.is_empty() {
        return kids;
    }
    // Stable sort descending by value.
    kids.sort_by(|a, b| b.1.total_cmp(&a.1));
    let top = kids[0].1;
    let tied_len = kids
        .iter()
        .take_while(|&&(_, v)| v >= top - TIE_EPS)
        .count();
    if tied_len < 2 {
        return kids;
    }
    let certain = top >= CERTAIN_THRESH;
    let mut keyed: Vec<(TieKey, usize, (Action, f64))> = kids[..tied_len]
        .iter()
        .enumerate()
        .map(|(idx, &pair)| (tie_key(canon_state, rules, pair.0, items_carry, certain, carry_in_engine), idx, pair))
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut out: Vec<(Action, f64)> = Vec::with_capacity(kids.len());
    out.extend(keyed.into_iter().map(|(_, _, pair)| pair));
    out.extend_from_slice(&kids[tied_len..]);
    out
}

struct CancelState {
    active: Option<Arc<AtomicBool>>,
    latest_gen: i64,
}

struct CoreHolder {
    core: SolverCore,
    load_key: Option<u64>,
}

/// Thread-safe exact picker wrapping `bsc_rs::solver::SolverCore`.
///
/// Serializes solves, handles generation-based cancellation, and clears memo on load change.
pub struct Picker {
    rules: Rules,
    phone_in_engine: bool,
    carry_win_enabled: bool,
    solve_lock: Mutex<CoreHolder>,
    cancel_lock: Mutex<CancelState>,
}

impl Picker {
    pub fn new(models: ReloadModels, uncapped: bool) -> Self {
        let phone_in_engine = std::env::var("BSC_PHONE")
            .map(|v| v != "avg")
            .unwrap_or(true);
        Self::with_rules(default_don_rules(), models, phone_in_engine, uncapped)
    }

    pub fn with_rules(
        rules: Rules,
        models: ReloadModels,
        phone_in_engine: bool,
        uncapped: bool,
    ) -> Self {
        let carry_win_enabled = !models.carry_win.is_empty()
            && std::env::var("BSC_CARRY_WIN").as_deref() != Ok("off");
        let core = if uncapped {
            SolverCore::new(models.reload, models.carry_reload, models.carry_win)
        } else {
            SolverCore::new_bounded(models.reload, models.carry_reload, models.carry_win)
        };
        Picker {
            rules,
            phone_in_engine,
            carry_win_enabled,
            solve_lock: Mutex::new(CoreHolder {
                core,
                load_key: None,
            }),
            cancel_lock: Mutex::new(CancelState {
                active: None,
                latest_gen: -1,
            }),
        }
    }

    /// Abort any search in flight (e.g. turn passed to the dealer).
    pub fn cancel(&self) {
        let prev = {
            let mut guard = self.cancel_lock.lock().unwrap();
            guard.active.take()
        };
        if let Some(flag) = prev {
            flag.store(true, Ordering::Release);
        }
    }

    /// Solve one position with exact cancellation and generation rejection.
    pub fn solve(&self, req: &SolveRequest) -> Result<SolveOutput, SolveError> {
        let me = Arc::new(AtomicBool::new(false));
        let prev = {
            let mut guard = self.cancel_lock.lock().unwrap();
            if let Some(g) = req.gen {
                if g < guard.latest_gen {
                    return Err(SolveError::Cancelled);
                }
                guard.latest_gen = g;
            }
            guard.active.replace(Arc::clone(&me))
        };
        if let Some(p) = prev {
            p.store(true, Ordering::Release);
        }

        let mut holder = self.solve_lock.lock().unwrap();
        if me.load(Ordering::Acquire) {
            return Err(SolveError::Cancelled);
        }
        self.solve_locked(&mut holder, req, &mut AtomicCancelHooks { cancel: &me })
    }

    /// Synchronous, non-cancellable solve helper for replay and unit tests.
    pub fn solve_sync(&self, req: &SolveRequest) -> Result<SolveOutput, String> {
        let mut holder = self.solve_lock.lock().unwrap();
        self.solve_locked(&mut holder, req, &mut NoCancelHooks)
            .map_err(|e| match e {
                SolveError::Cancelled => "cancelled".to_string(),
                SolveError::Message(msg) => msg,
            })
    }

    fn solve_locked<H: EvalHooks<Error = String>>(
        &self,
        holder: &mut CoreHolder,
        req: &SolveRequest,
        hooks: &mut H,
    ) -> Result<SolveOutput, SolveError> {
        if holder.load_key != req.load_key {
            holder.core.clear_memo();
            holder.load_key = req.load_key;
        }
        let fast_state = build_fast_state(req, 0).map_err(SolveError::Message)?;
        let cases = knowledge_cases(&req.dealer_phones);
        let carry_in_engine = self.carry_win_enabled && req.items_carry;
        let mut evaluate = |core: &mut SolverCore, st| -> Result<EvalResult, SolveError> {
            if carry_in_engine {
                core.evaluate::<_, true>(st, &self.rules, hooks)
            } else {
                core.evaluate::<_, false>(st, &self.rules, hooks)
            }
            .map_err(map_abort)
        };

        let raw_kids: Vec<(Action, f64)> = if self.phone_in_engine && cases.len() > 1 {
            let mark = holder.core.beliefs.checkpoint();
            let result = build_belief_state(req, &self.rules, &mut holder.core.beliefs)
                .map_err(SolveError::Message)
                .and_then(|st| evaluate(&mut holder.core, st));
            holder.core.beliefs.restore(mark);
            let res = result?;
            res.children.into_iter().map(|c| (c.action, c.value)).collect()
        } else if cases.len() == 1 && cases[0].0.is_empty() {
            let res = evaluate(&mut holder.core, fast_state)?;
            res.children.into_iter().map(|c| (c.action, c.value)).collect()
        } else {
            // Root-averaging path (also handles single non-empty dealer_knows case like `[{1: 1.0}]`).
            let mut order: Vec<Action> = Vec::new();
            let mut acc: Vec<f64> = Vec::new();
            for (known, prob) in &cases {
                let mut dk_mask = 0u8;
                for &idx in known {
                    if idx < 8 {
                        dk_mask |= 1u8 << idx;
                    }
                }
                let st = build_fast_state(req, dk_mask).map_err(SolveError::Message)?;
                let res = evaluate(&mut holder.core, st)?;
                for c in res.children {
                    if let Some(pos) = order.iter().position(|&a| a == c.action) {
                        acc[pos] += prob * c.value;
                    } else {
                        order.push(c.action);
                        acc.push(prob * c.value);
                    }
                }
            }
            order.into_iter().zip(acc).collect()
        };

        let kids = reorder_ties(fast_state.canonical(), &self.rules, raw_kids, req.items_carry, carry_in_engine);
        if kids.is_empty() {
            return Ok(SolveOutput {
                tasks: vec!["No move to make right now".to_string()],
                action: None,
                value: None,
            });
        }
        let (best_action, best_val) = kids[0];
        let line = format!(
            "{}  -  win {:.1}%",
            action_label(best_action),
            best_val * 100.0
        );
        Ok(SolveOutput {
            tasks: vec![line],
            action: Some(best_action),
            value: Some(best_val),
        })
    }
}

fn map_abort(a: EvalAbort<String>) -> SolveError {
    match a {
        EvalAbort::Cancelled => SolveError::Cancelled,
        EvalAbort::Error(msg) => SolveError::Message(msg),
    }
}
