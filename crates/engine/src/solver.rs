//! Memoized expectimax solver, root ranking, and multi-threaded reload sweep.

use std::cmp::{Ordering, Reverse};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

use crate::actions::{apply, legal_actions, Action, ActionKind, OutcomeList};
use crate::dealer::{dealer_step, DealerBranchList};
use crate::memo_key::{encode_canonical, encode_reload_leaf, MemoKey, MemoTable};
use crate::reload_model::{CarryWinModel, KeyRackModel, RackReloadTable, TopupConfig};
use crate::rules::Rules;
use crate::state::{BeliefInterner, GameState, Item, ItemRack, Player};

pub const WASTE_EPSILON: f64 = 1e-12;

/// Poll the cancel hook on the first memo miss and every `CANCEL_CHECK_INTERVAL`
/// memo misses thereafter.
const CANCEL_CHECK_INTERVAL: u64 = 4096;

#[inline(always)]
pub fn is_wasted_adrenaline(action: Action) -> bool {
    action.item == Some(Item::Adrenaline) && action.steal.is_none()
}

/// True iff using the item changed nothing other than the mover's own rack.
pub fn is_no_op(state: &GameState, outcomes: &OutcomeList) -> bool {
    if outcomes.len() != 1 {
        return false;
    }
    let mover = state.turn;
    let mut succ = outcomes.as_slice()[0].1;
    succ.items[mover.idx()] = state.items_of(mover);
    succ.canonical() == *state
}

#[inline(always)]
pub fn tie_penalty(action: Action, no_op: bool) -> f64 {
    if is_wasted_adrenaline(action) || no_op {
        return 1e-9;
    }
    if action.kind == ActionKind::Use {
        return 2e-10;
    }
    if action.kind == ActionKind::ShootSelf {
        1e-10
    } else {
        0.0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ChildEval {
    pub action: Action,
    pub value: f64,
    pub wasted: bool,
}

#[derive(Clone, Debug)]
pub struct EvalResult {
    pub value: f64,
    pub children: Vec<ChildEval>,
    pub nodes: u64,
}

pub enum EvalAbort<E> {
    Cancelled,
    Error(E),
}

pub trait EvalHooks {
    type Error;
    const HAS_CANCEL: bool;

    fn check_cancelled(&mut self) -> Result<bool, Self::Error>;
    fn report_progress(
        &mut self,
        done: usize,
        total: usize,
        nodes: u64,
    ) -> Result<(), Self::Error>;
    fn fetch_reload(
        &mut self,
        hp_p: u8,
        hp_d: u8,
        max_hp: u8,
        sawed: bool,
        p_rack: ItemRack,
        d_rack: ItemRack,
    ) -> Result<f64, Self::Error>;
    fn fetch_carry_win(
        &mut self,
        p_rack: ItemRack,
        d_rack: ItemRack,
    ) -> Result<f64, Self::Error>;
}

pub struct SolverCore {
    pub memo: MemoTable,
    pub reload_leaf_memo: MemoTable,
    pub carry_reload_leaf_memo: MemoTable,
    pub carry_win_leaf_memo: MemoTable,
    pub beliefs: BeliefInterner,
    pub nodes: u64,
    pub reload_table: RackReloadTable,
    pub carry_reload_table: RackReloadTable,
    pub carry_win_model: CarryWinModel,
}

impl SolverCore {
    pub fn new(
        reload_table: RackReloadTable,
        carry_reload_table: RackReloadTable,
        carry_win_model: CarryWinModel,
    ) -> Self {
        SolverCore {
            memo: MemoTable::new(),
            reload_leaf_memo: MemoTable::new(),
            carry_reload_leaf_memo: MemoTable::new(),
            carry_win_leaf_memo: MemoTable::new(),
            beliefs: BeliefInterner::new(),
            nodes: 0,
            reload_table,
            carry_reload_table,
            carry_win_model,
        }
    }

    /// One bounded state cache shared by both live objectives.
    pub fn new_bounded(
        reload_table: RackReloadTable,
        carry_reload_table: RackReloadTable,
        carry_win_model: CarryWinModel,
    ) -> Self {
        const STATE_SLOTS: usize = 1 << 22;
        const LEAF_SLOTS: usize = 1 << 17;
        const BELIEF_BYTES: usize = 24 * 1024 * 1024;
        Self {
            memo: MemoTable::bounded(STATE_SLOTS),
            reload_leaf_memo: MemoTable::bounded(LEAF_SLOTS),
            carry_reload_leaf_memo: MemoTable::bounded(LEAF_SLOTS),
            carry_win_leaf_memo: MemoTable::bounded(LEAF_SLOTS),
            beliefs: BeliefInterner::bounded(BELIEF_BYTES),
            ..Self::new(reload_table, carry_reload_table, carry_win_model)
        }
    }

    pub fn clear_memo(&mut self) {
        self.memo.clear();
        self.reload_leaf_memo.clear();
        self.carry_reload_leaf_memo.clear();
        self.carry_win_leaf_memo.clear();
        self.beliefs.clear();
        self.nodes = 0;
    }

    pub fn set_reload_table(
        &mut self,
        reload_table: RackReloadTable,
        carry_reload_table: RackReloadTable,
        carry_win_model: CarryWinModel,
    ) {
        self.reload_table = reload_table;
        self.carry_reload_table = carry_reload_table;
        self.carry_win_model = carry_win_model;
        self.memo.clear();
        self.reload_leaf_memo.clear();
        self.carry_reload_leaf_memo.clear();
        self.carry_win_leaf_memo.clear();
    }

    /// Evaluate `state`, returning root value, ranked children, and non-leaf node count.
    pub fn evaluate<H: EvalHooks, const CARRY_WIN: bool>(
        &mut self,
        state: GameState,
        rules: &Rules,
        hooks: &mut H,
    ) -> Result<EvalResult, EvalAbort<H::Error>> {
        let mark = self.beliefs.checkpoint();
        let result = self.evaluate_root::<H, CARRY_WIN>(state, rules, hooks);
        self.beliefs.restore(mark);
        result
    }

    fn evaluate_root<H: EvalHooks, const CARRY_WIN: bool>(
        &mut self,
        state: GameState,
        rules: &Rules,
        hooks: &mut H,
    ) -> Result<EvalResult, EvalAbort<H::Error>> {
        let state = state.normalize_for_rules(rules, &mut self.beliefs);
        let nodes_before = self.nodes;
        let mut cancel_countdown: u64 = 0;

        let live = state.winner().is_none() && !state.chamber.is_empty();
        let player_node = live && state.turn == Player::Player;
        let actions = if player_node {
            let a = legal_actions(&state, rules);
            debug_assert!(a.len() > 0, "player node with no legal actions");
            Some(a)
        } else {
            None
        };
        let dealer_branches: Option<DealerBranchList> = if live && !player_node {
            Some(dealer_step(state, rules, &mut self.beliefs))
        } else {
            None
        };

        let total = if let Some(ref a) = actions {
            a.len()
        } else if let Some(ref db) = dealer_branches {
            if !db.is_empty() {
                db.len()
            } else {
                1
            }
        } else {
            1
        };

        hooks
            .report_progress(0, total, self.nodes - nodes_before)
            .map_err(EvalAbort::Error)?;

        let mut scored: Vec<(Action, f64, bool)> = Vec::new();
        if let Some(ref acts) = actions {
            scored.reserve(acts.len());
            for (idx, &action) in acts.as_slice().iter().enumerate() {
                let (v, no_op) = self.score_action::<H, CARRY_WIN, true>(
                    state, action, rules, hooks, &mut cancel_countdown,
                )?;
                scored.push((action, v, no_op));
                hooks
                    .report_progress(idx + 1, total, self.nodes - nodes_before)
                    .map_err(EvalAbort::Error)?;
            }
        } else if let Some(ref db) = dealer_branches {
            for (idx, &(_, _, successor)) in db.as_slice().iter().enumerate() {
                self.expectimax::<H, CARRY_WIN>(
                    successor,
                    rules,
                    hooks,
                    &mut cancel_countdown,
                )?;
                hooks
                    .report_progress(idx + 1, total, self.nodes - nodes_before)
                    .map_err(EvalAbort::Error)?;
            }
        }

        let root_val = self.expectimax::<H, CARRY_WIN>(
            state,
            rules,
            hooks,
            &mut cancel_countdown,
        )?;
        if scored.is_empty() {
            hooks
                .report_progress(total, total, self.nodes - nodes_before)
                .map_err(EvalAbort::Error)?;
        }

        let mut children = Vec::new();
        if !scored.is_empty() {
            let mut best_value = scored[0].1;
            for &(_, v, _) in &scored[1..] {
                if v > best_value {
                    best_value = v;
                }
            }
            scored.sort_by(|a, b| {
                let ka = a.1 - tie_penalty(a.0, a.2);
                let kb = b.1 - tie_penalty(b.0, b.2);
                kb.partial_cmp(&ka).unwrap_or(Ordering::Equal)
            });
            let threshold = best_value - WASTE_EPSILON;
            children.reserve(scored.len());
            for (action, value, _) in scored {
                children.push(ChildEval {
                    action,
                    value,
                    wasted: value < threshold,
                });
            }
        }

        Ok(EvalResult {
            value: root_val,
            children,
            nodes: self.nodes - nodes_before,
        })
    }

    fn expectimax<H: EvalHooks, const CARRY_WIN: bool>(
        &mut self,
        state: GameState,
        rules: &Rules,
        hooks: &mut H,
        cancel_countdown: &mut u64,
    ) -> Result<f64, EvalAbort<H::Error>> {
        // Fast-path terminal & reload leaves without polluting main `memo`.
        if state.hp[Player::Dealer.idx()] == 0 {
            if !CARRY_WIN {
                return Ok(1.0);
            }
            let p_rack = state.items[Player::Player.idx()];
            let d_rack = state.items[Player::Dealer.idx()];
            if let Some(v) = self.carry_win_model.eval(
                p_rack,
                d_rack,
                &mut self.carry_win_leaf_memo,
            ) {
                return Ok(v);
            }
            let lkey = encode_reload_leaf(0, 0, 0, false, p_rack, d_rack);
            if let Some(cached) = self.carry_win_leaf_memo.get(lkey) {
                return Ok(cached);
            }
            let v = hooks
                .fetch_carry_win(p_rack, d_rack)
                .map_err(EvalAbort::Error)?;
            self.carry_win_leaf_memo.insert(lkey, v);
            return Ok(v);
        }
        if state.hp[Player::Player.idx()] == 0 {
            return Ok(0.0);
        }
        if state.chamber.is_empty() {
            let hp_p = state.hp[Player::Player.idx()];
            let hp_d = state.hp[Player::Dealer.idx()];
            let max_hp = state.max_hp;
            let sawed = state.sawed;
            let p_rack = state.items[Player::Player.idx()];
            let d_rack = state.items[Player::Dealer.idx()];
            if CARRY_WIN {
                if let Some(v) = self.carry_reload_table.eval(
                    hp_p,
                    hp_d,
                    max_hp,
                    sawed,
                    p_rack,
                    d_rack,
                    &mut self.carry_reload_leaf_memo,
                ) {
                    return Ok(v);
                }
                if self.carry_reload_table.is_empty() {
                    let base_v = if let Some(v) = self.reload_table.eval(
                        hp_p,
                        hp_d,
                        max_hp,
                        sawed,
                        p_rack,
                        d_rack,
                        &mut self.reload_leaf_memo,
                    ) {
                        v
                    } else {
                        let lkey = encode_reload_leaf(hp_p, hp_d, max_hp, sawed, p_rack, d_rack);
                        if let Some(cached) = self.reload_leaf_memo.get(lkey) {
                            cached
                        } else {
                            let v = hooks
                                .fetch_reload(hp_p, hp_d, max_hp, sawed, p_rack, d_rack)
                                .map_err(EvalAbort::Error)?;
                            self.reload_leaf_memo.insert(lkey, v);
                            v
                        }
                    };
                    let w_empty = if let Some(w0) = self.carry_win_model.eval_empty() {
                        w0
                    } else {
                        let empty_key = encode_reload_leaf(
                            0,
                            0,
                            0,
                            false,
                            ItemRack::default(),
                            ItemRack::default(),
                        );
                        if let Some(cached) = self.carry_win_leaf_memo.get(empty_key) {
                            cached
                        } else {
                            let w0 = hooks
                                .fetch_carry_win(ItemRack::default(), ItemRack::default())
                                .map_err(EvalAbort::Error)?;
                            self.carry_win_leaf_memo.insert(empty_key, w0);
                            w0
                        }
                    };
                    return Ok(base_v * w_empty);
                }
                let v = hooks
                    .fetch_reload(hp_p, hp_d, max_hp, sawed, p_rack, d_rack)
                    .map_err(EvalAbort::Error)?;
                return Ok(v);
            }
            if let Some(v) = self.reload_table.eval(
                hp_p,
                hp_d,
                max_hp,
                sawed,
                p_rack,
                d_rack,
                &mut self.reload_leaf_memo,
            ) {
                return Ok(v);
            }
            // Fallback for custom reload_fn overrides (cached per reload leaf).
            let lkey = encode_reload_leaf(hp_p, hp_d, max_hp, sawed, p_rack, d_rack);
            if let Some(cached) = self.reload_leaf_memo.get(lkey) {
                return Ok(cached);
            }
            let v = hooks
                .fetch_reload(hp_p, hp_d, max_hp, sawed, p_rack, d_rack)
                .map_err(EvalAbort::Error)?;
            self.reload_leaf_memo.insert(lkey, v);
            return Ok(v);
        }

        debug_assert_eq!(state, state.canonical());
        // Transient IDs may be reused after the parent restores its scope.
        let key = (!BeliefInterner::is_transient(state.belief_id)).then(|| {
            let MemoKey(w0, w1) = encode_canonical(&state);
            // Canonical state keys leave their high bit free.
            MemoKey(w0 | ((CARRY_WIN as u64) << 63), w1)
        });
        if let Some(val) = key.and_then(|key| self.memo.get(key)) {
            return Ok(val);
        }

        if H::HAS_CANCEL {
            if *cancel_countdown == 0 {
                match hooks.check_cancelled() {
                    Ok(true) => return Err(EvalAbort::Cancelled),
                    Ok(false) => *cancel_countdown = CANCEL_CHECK_INTERVAL - 1,
                    Err(e) => return Err(EvalAbort::Error(e)),
                }
            } else {
                *cancel_countdown -= 1;
            }
        }

        self.nodes += 1;

        let mark = self.beliefs.checkpoint();
        let result = if state.turn == Player::Player {
            self.player_node::<H, CARRY_WIN>(state, rules, hooks, cancel_countdown)
        } else {
            self.dealer_node::<H, CARRY_WIN>(state, rules, hooks, cancel_countdown)
        };
        self.beliefs.restore(mark);
        let result = result?;

        if let Some(key) = key {
            self.memo.insert(key, result);
        }
        Ok(result)
    }

    fn score_action<H: EvalHooks, const CARRY_WIN: bool, const CHECK_NO_OP: bool>(
        &mut self,
        state: GameState,
        action: Action,
        rules: &Rules,
        hooks: &mut H,
        cancel_countdown: &mut u64,
    ) -> Result<(f64, bool), EvalAbort<H::Error>> {
        let mark = self.beliefs.checkpoint();
        let outcomes = apply(state, action, rules, &mut self.beliefs);
        let no_op = CHECK_NO_OP && action.kind == ActionKind::Use && is_no_op(&state, &outcomes);
        let result = (|| {
            let mut value = 0.0;
            for &(weight, successor) in outcomes.as_slice() {
                let child = self.expectimax::<H, CARRY_WIN>(
                    successor, rules, hooks, cancel_countdown,
                )?;
                value += weight * child;
            }
            Ok((value, no_op))
        })();
        self.beliefs.restore(mark);
        result
    }

    fn player_node<H: EvalHooks, const CARRY_WIN: bool>(
        &mut self,
        state: GameState,
        rules: &Rules,
        hooks: &mut H,
        cancel_countdown: &mut u64,
    ) -> Result<f64, EvalAbort<H::Error>> {
        let actions = legal_actions(&state, rules);
        debug_assert!(actions.len() > 0, "player node with no legal actions");
        let mut best_value = f64::NEG_INFINITY;

        for &action in actions.as_slice() {
            let (v, _) = self.score_action::<H, CARRY_WIN, false>(
                state, action, rules, hooks, cancel_countdown,
            )?;
            if v > best_value {
                best_value = v;
            }
        }

        Ok(best_value)
    }

    fn dealer_node<H: EvalHooks, const CARRY_WIN: bool>(
        &mut self,
        state: GameState,
        rules: &Rules,
        hooks: &mut H,
        cancel_countdown: &mut u64,
    ) -> Result<f64, EvalAbort<H::Error>> {
        let branches = dealer_step(state, rules, &mut self.beliefs);
        let mut total = 0.0_f64;

        for &(weight, _, successor) in branches.as_slice() {
            let cv = self.expectimax::<H, CARRY_WIN>(
                successor,
                rules,
                hooks,
                cancel_countdown,
            )?;
            total += weight * cv;
        }

        Ok(total)
    }
}

// ---------------------------------------------------------------------------
// Frozen-table batch evaluator for parallel reload-table sweeps
// ---------------------------------------------------------------------------

pub struct WorkerScratch {
    pub memo: MemoTable,
    pub reload_leaf_memo: MemoTable,
    pub carry_win_leaf_memo: MemoTable,
    pub beliefs: BeliefInterner,
}

impl WorkerScratch {
    pub fn new() -> Self {
        WorkerScratch {
            memo: MemoTable::new(),
            reload_leaf_memo: MemoTable::new(),
            carry_win_leaf_memo: MemoTable::new(),
            beliefs: BeliefInterner::new(),
        }
    }

    pub fn clear(&mut self) {
        self.memo.clear();
        self.reload_leaf_memo.clear();
        self.carry_win_leaf_memo.clear();
        self.beliefs.clear();
    }
}

pub enum SweepAbort<E> {
    MissingReload {
        hp_p: u8,
        hp_d: u8,
        max_hp: u8,
        sawed: bool,
    },
    Callback(E),
}

/// LPT work order that puts heaviest states first (preventing straggler tail) and
/// keeps `sawed=false`/`sawed=true` pairs of the same sample adjacent on the same thread.
pub fn build_schedule(states: &[GameState]) -> Vec<usize> {
    let mut schedule: Vec<usize> = (0..states.len()).collect();
    schedule.sort_by_key(|&i| {
        let s = &states[i];
        Reverse((
            s.max_hp,
            s.chamber.len,
            (s.items[0].len() + s.items[1].len()) as u8,
            s.hp[0] + s.hp[1],
            s.items[0].0,
            s.items[1].0,
            s.hp[0],
            s.hp[1],
            s.chamber.unknown_live,
        ))
    });
    schedule
}

/// Build a `RackReloadTable` from parsed entries (used by both `RustSolver` and `ReloadBatch`).
pub fn build_reload_table(
    topup: TopupConfig,
    use_carried_racks: bool,
    entries: Vec<(u8, u8, u8, bool, KeyRackModel)>,
) -> RackReloadTable {
    let mut table = RackReloadTable::new(topup, use_carried_racks);
    for (hp_p, hp_d, max_hp, sawed, model) in entries {
        table.insert(hp_p, hp_d, max_hp, sawed, model);
    }
    table
}

/// Minimal-overhead expectimax against a frozen `&RackReloadTable` and optional `&CarryWinModel`.
fn eval_frozen(
    state: GameState,
    rules: &Rules,
    reload_table: &RackReloadTable,
    carry_win: Option<&CarryWinModel>,
    scratch: &mut WorkerScratch,
) -> Result<f64, (u8, u8, u8, bool)> {
    if state.hp[Player::Dealer.idx()] == 0 {
        if let Some(cwm) = carry_win {
            if let Some(v) = cwm.eval(
                state.items[Player::Player.idx()],
                state.items[Player::Dealer.idx()],
                &mut scratch.carry_win_leaf_memo,
            ) {
                return Ok(v);
            }
        }
        return Ok(1.0);
    }
    if state.hp[Player::Player.idx()] == 0 {
        return Ok(0.0);
    }
    if state.chamber.is_empty() {
        let hp_p = state.hp[Player::Player.idx()];
        let hp_d = state.hp[Player::Dealer.idx()];
        return reload_table
            .eval(
                hp_p,
                hp_d,
                state.max_hp,
                state.sawed,
                state.items[Player::Player.idx()],
                state.items[Player::Dealer.idx()],
                &mut scratch.reload_leaf_memo,
            )
            .ok_or((hp_p, hp_d, state.max_hp, state.sawed));
    }

    debug_assert_eq!(state, state.canonical());
    let key = encode_canonical(&state);
    if let Some(cached) = scratch.memo.get(key) {
        return Ok(cached);
    }

    let result = if state.turn == Player::Player {
        let actions = legal_actions(&state, rules);
        let mut best_value = f64::NEG_INFINITY;
        for &action in actions.as_slice() {
            let mut v = 0.0_f64;
            let outcomes = apply(state, action, rules, &mut scratch.beliefs);
            for &(weight, successor) in outcomes.as_slice() {
                let cv = eval_frozen(successor, rules, reload_table, carry_win, scratch)?;
                v += weight * cv;
            }
            if v > best_value {
                best_value = v;
            }
        }
        best_value
    } else {
        let branches = dealer_step(state, rules, &mut scratch.beliefs);
        let mut total = 0.0_f64;
        for &(weight, _, successor) in branches.as_slice() {
            let cv = eval_frozen(successor, rules, reload_table, carry_win, scratch)?;
            total += weight * cv;
        }
        total
    };

    scratch.memo.insert(key, result);
    Ok(result)
}

/// Evaluate all `states` against a frozen `reload_table` (and optional `carry_win` model),
/// returning values in exact input order plus total memo entries built across threads.
pub fn eval_reload_sweep<E, F>(
    rules: &Rules,
    states: &[GameState],
    schedule: &[usize],
    reload_table: &RackReloadTable,
    carry_win: Option<&CarryWinModel>,
    workers: usize,
    scratches: &mut Vec<WorkerScratch>,
    mut on_progress: Option<F>,
) -> Result<(Vec<f64>, u64), SweepAbort<E>>
where
    F: FnMut(usize, usize) -> Result<(), E>,
{
    let total = states.len();
    if total == 0 {
        return Ok((Vec::new(), 0));
    }

    let num_threads = if workers == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    } else {
        workers
    }
    .max(1)
    .min(total);

    while scratches.len() < num_threads {
        scratches.push(WorkerScratch::new());
    }
    scratches.truncate(num_threads);
    for sc in scratches.iter_mut() {
        sc.clear();
    }

    if num_threads == 1 {
        let sc = &mut scratches[0];
        let mut out = vec![0.0_f64; total];
        let report_step = (total / 64).max(1);
        let mut next_report = report_step;
        for (done, &orig_idx) in schedule.iter().enumerate() {
            let val = eval_frozen(states[orig_idx], rules, reload_table, carry_win, sc).map_err(
                |(hp_p, hp_d, max_hp, sawed)| SweepAbort::MissingReload {
                    hp_p,
                    hp_d,
                    max_hp,
                    sawed,
                },
            )?;
            out[orig_idx] = val;
            let completed = done + 1;
            if let Some(ref mut cb) = on_progress {
                if completed >= next_report || completed == total {
                    cb(completed, total).map_err(SweepAbort::Callback)?;
                    next_report = completed + report_step;
                }
            }
        }
        return Ok((out, sc.memo.len() as u64));
    }

    const CHUNK: usize = 2;
    let cursor = AtomicUsize::new(0);
    let completed = AtomicUsize::new(0);
    let aborted = AtomicBool::new(false);

    let (sc0, rest_scratches) = scratches.split_first_mut().unwrap();
    let mut out = vec![0.0_f64; total];
    let mut first_err: Option<SweepAbort<E>> = None;

    std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(num_threads - 1);
        for worker_sc in rest_scratches.iter_mut() {
            let cursor = &cursor;
            let completed = &completed;
            let aborted = &aborted;
            handles.push(s.spawn(move || -> Result<Vec<(usize, f64)>, (u8, u8, u8, bool)> {
                let mut local = Vec::with_capacity(total / num_threads + 64);
                loop {
                    if aborted.load(AtomicOrdering::Relaxed) {
                        return Ok(local);
                    }
                    let start = cursor.fetch_add(CHUNK, AtomicOrdering::Relaxed);
                    if start >= total {
                        break;
                    }
                    let end = (start + CHUNK).min(total);
                    for &orig_idx in &schedule[start..end] {
                        match eval_frozen(
                            states[orig_idx],
                            rules,
                            reload_table,
                            carry_win,
                            worker_sc,
                        ) {
                            Ok(val) => local.push((orig_idx, val)),
                            Err(missing) => {
                                aborted.store(true, AtomicOrdering::Relaxed);
                                return Err(missing);
                            }
                        }
                    }
                    completed.fetch_add(end - start, AtomicOrdering::Relaxed);
                }
                Ok(local)
            }));
        }

        let report_step = (total / 64).max(1);
        let mut next_report = report_step;
        let mut local0 = Vec::with_capacity(total / num_threads + 64);

        loop {
            if aborted.load(AtomicOrdering::Relaxed) {
                break;
            }
            let start = cursor.fetch_add(CHUNK, AtomicOrdering::Relaxed);
            if start >= total {
                break;
            }
            let end = (start + CHUNK).min(total);
            for &orig_idx in &schedule[start..end] {
                match eval_frozen(states[orig_idx], rules, reload_table, carry_win, sc0) {
                    Ok(val) => local0.push((orig_idx, val)),
                    Err((hp_p, hp_d, max_hp, sawed)) => {
                        aborted.store(true, AtomicOrdering::Relaxed);
                        first_err = Some(SweepAbort::MissingReload {
                            hp_p,
                            hp_d,
                            max_hp,
                            sawed,
                        });
                        break;
                    }
                }
            }
            if first_err.is_some() {
                break;
            }
            let done = completed.fetch_add(end - start, AtomicOrdering::Relaxed) + (end - start);
            if let Some(ref mut cb) = on_progress {
                if done >= next_report && done < total {
                    if let Err(e) = cb(done, total) {
                        aborted.store(true, AtomicOrdering::Relaxed);
                        first_err = Some(SweepAbort::Callback(e));
                        break;
                    }
                    next_report = done + report_step;
                }
            }
        }

        for (idx, val) in local0 {
            out[idx] = val;
        }
        for handle in handles {
            match handle.join().expect("reload worker thread panicked") {
                Ok(local) => {
                    for (idx, val) in local {
                        out[idx] = val;
                    }
                }
                Err((hp_p, hp_d, max_hp, sawed)) => {
                    if first_err.is_none() {
                        first_err = Some(SweepAbort::MissingReload {
                            hp_p,
                            hp_d,
                            max_hp,
                            sawed,
                        });
                    }
                }
            }
        }
    });

    if let Some(err) = first_err {
        return Err(err);
    }
    if let Some(ref mut cb) = on_progress {
        cb(total, total).map_err(SweepAbort::Callback)?;
    }

    let total_memo: u64 = scratches.iter().map(|sc| sc.memo.len() as u64).sum();
    Ok((out, total_memo))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reload_model::BatchStartEntry;
    use crate::state::ChamberState;
    use crate::table_loader::{
        belief_from_chamber_and_phones, default_don_rules, default_don_topup,
        fallback_flat_reload_table, NoCancelHooks,
    };

    #[test]
    fn transient_beliefs_preserve_scores_in_both_modes() {
        fn solve<const CARRY: bool>(bounded: bool) -> EvalResult {
            let rules = default_don_rules();
            let topup = default_don_topup();
            let carry_win = CarryWinModel::new(
                vec![BatchStartEntry {
                    topup: topup.clone(),
                    model: KeyRackModel::constant(0.75),
                }],
                true,
            );
            let mut core = SolverCore::new(
                fallback_flat_reload_table(),
                RackReloadTable::new(topup, true),
                carry_win,
            );
            if bounded {
                core.beliefs = BeliefInterner::bounded(0);
                core.memo = MemoTable::bounded(256);
            }
            let mut state = GameState {
                chamber: ChamberState::new_unknown(2, 2),
                hp: [2, 2],
                max_hp: 2,
                items: [
                    ItemRack::from_raw(&[Item::Beer as u8, Item::MagnifyingGlass as u8]).unwrap(),
                    ItemRack::from_raw(&[Item::BurnerPhone as u8, Item::Handsaw as u8]).unwrap(),
                ],
                ..GameState::DUMMY
            };
            let (chamber, id) = belief_from_chamber_and_phones(
                &state.chamber,
                &[[(Some(1), 0.5), (Some(2), 0.5)].into()],
                0,
                state.turn,
                state.dealer_target,
                &rules,
                &mut core.beliefs,
            );
            assert_ne!(id, 0);
            assert_eq!(BeliefInterner::is_transient(id), bounded);
            state.chamber = chamber;
            state.belief_id = id;
            let mark = core.beliefs.checkpoint();
            let result = core
                .evaluate::<_, CARRY>(state, &rules, &mut NoCancelHooks)
                .ok()
                .unwrap();
            assert_eq!(core.beliefs.checkpoint(), mark);
            core.beliefs.restore(0);
            result
        }

        fn assert_same(expected: EvalResult, actual: EvalResult) {
            assert_eq!(expected.value.to_bits(), actual.value.to_bits());
            assert_eq!(expected.children.len(), actual.children.len());
            for (expected, actual) in expected.children.iter().zip(actual.children) {
                assert_eq!(expected.action, actual.action);
                assert_eq!(expected.value.to_bits(), actual.value.to_bits());
                assert_eq!(expected.wasted, actual.wasted);
            }
        }

        assert_same(solve::<false>(false), solve::<false>(true));
        assert_same(solve::<true>(false), solve::<true>(true));
    }
}
