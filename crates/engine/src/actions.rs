//! Action generation and state transitions for both the compact `ChamberState`
//! fast path (`belief_id == 0`) and exact `BeliefState` (`belief_id != 0`).

use crate::rules::Rules;
use crate::state::{
    normalize_particles_u128, pack_particle, particle_mask, particle_seq, BeliefInterner,
    GameState, Item, Player, Shell, Slot, CUFF_ACTIVE, CUFF_FREE, CUFF_SPENT,
    DEALER_TARGET_NONE, MAX_CHAMBER_LEN,
};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActionKind {
    ShootSelf = 0,
    ShootOpponent = 1,
    Use = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Action {
    pub kind: ActionKind,
    pub item: Option<Item>,
    pub steal: Option<Item>,
}

impl Action {
    #[inline(always)]
    pub const fn shoot_self() -> Self {
        Action {
            kind: ActionKind::ShootSelf,
            item: None,
            steal: None,
        }
    }

    #[inline(always)]
    pub const fn shoot_opponent() -> Self {
        Action {
            kind: ActionKind::ShootOpponent,
            item: None,
            steal: None,
        }
    }

    #[inline(always)]
    pub const fn use_item(item: Item) -> Self {
        Action {
            kind: ActionKind::Use,
            item: Some(item),
            steal: None,
        }
    }

    #[inline(always)]
    pub const fn use_adrenaline(steal: Option<Item>) -> Self {
        Action {
            kind: ActionKind::Use,
            item: Some(Item::Adrenaline),
            steal,
        }
    }
}

/// Stack-allocated list of legal actions (max: 2 shots + 9 items + 9 steals = 20).
#[derive(Clone, Copy, Debug)]
pub struct ActionList {
    buf: [Action; 20],
    len: usize,
}

impl ActionList {
    #[inline(always)]
    pub const fn new() -> Self {
        ActionList {
            buf: [Action::shoot_self(); 20],
            len: 0,
        }
    }

    #[inline(always)]
    pub fn push(&mut self, action: Action) {
        debug_assert!(self.len < 20);
        self.buf[self.len] = action;
        self.len += 1;
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[Action] {
        &self.buf[..self.len]
    }

    #[inline(always)]
    pub const fn len(&self) -> usize {
        self.len
    }
}

pub type Outcome = (f64, GameState);

/// Inline-optimized list of action outcomes (zero heap allocation except Burner Phone).
#[derive(Clone, Debug)]
pub enum OutcomeList {
    One([Outcome; 1]),
    Two([Outcome; 2]),
    Many(Vec<Outcome>),
}

impl OutcomeList {
    #[inline(always)]
    pub fn as_slice(&self) -> &[Outcome] {
        match self {
            OutcomeList::One(a) => a.as_slice(),
            OutcomeList::Two(a) => a.as_slice(),
            OutcomeList::Many(v) => v.as_slice(),
        }
    }

    #[inline(always)]
    pub fn as_mut_slice(&mut self) -> &mut [Outcome] {
        match self {
            OutcomeList::One(a) => a.as_mut_slice(),
            OutcomeList::Two(a) => a.as_mut_slice(),
            OutcomeList::Many(v) => v.as_mut_slice(),
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }
}

// ---------------------------------------------------------------------------
// Shared raw helpers (caller invokes `normalize_for_rules` once on the final state)
// ---------------------------------------------------------------------------

#[inline]
pub fn pop_slot0_raw(mut state: GameState, shell: Shell, beliefs: &mut BeliefInterner) -> GameState {
    if state.belief_id != 0 {
        let bit = shell as u32;
        let (n, popped): (u8, Vec<(u32, u128)>) = {
            let b = beliefs.get(state.belief_id);
            let mut v = Vec::with_capacity(b.particles.len());
            for &(p, w) in &b.particles {
                if (p & 1) == bit {
                    let seq = particle_seq(p) >> 1;
                    let mask = particle_mask(p) >> 1;
                    v.push((pack_particle(seq, mask, false, DEALER_TARGET_NONE), w as u128));
                }
            }
            (b.n, v)
        };
        // Rule-independent normalization with turn=Dealer so mask bit 0 is preserved
        // until `end_turn_raw` determines the true successor turn.
        let (ch, bid) =
            normalize_particles_u128(n - 1, &popped, Player::Dealer, false, false, false, beliefs);
        state.chamber = ch;
        state.belief_id = bid;
        state.dealer_knows = 0;
        state.dealer_target = DEALER_TARGET_NONE;
        state.sawed = false;
        return state;
    }

    state.chamber = state.chamber.resolve_and_pop(shell);
    state.dealer_knows >>= 1;
    state.sawed = false;
    state
}

#[inline(always)]
pub fn end_turn_raw(state: &mut GameState) {
    let next_player = state.turn.other();
    let np = next_player.idx();
    let cuff = state.cuffed[np];
    state.dealer_used_medicine = false;
    state.dealer_target = DEALER_TARGET_NONE;
    if cuff == CUFF_ACTIVE {
        state.cuffed[np] = CUFF_SPENT;
        return;
    }
    if cuff == CUFF_SPENT {
        state.cuffed[np] = CUFF_FREE;
    }
    state.turn = next_player;
}

#[inline]
fn slot0_probs(state: &GameState, beliefs: &BeliefInterner) -> (bool, bool, f64) {
    if state.belief_id != 0 {
        let b = beliefs.get(state.belief_id);
        let mut total: u128 = 0;
        let mut live: u128 = 0;
        for &(p, w) in &b.particles {
            let wu = w as u128;
            total += wu;
            if (p & 1) != 0 {
                live += wu;
            }
        }
        return (live < total, live > 0, (live as f64) / (total as f64));
    }
    let p_live = state.chamber.p_live();
    (p_live < 1.0, p_live > 0.0, p_live)
}

// ---------------------------------------------------------------------------
// Legality (bitmask scan in exact `Item` enum order)
// ---------------------------------------------------------------------------

pub fn legal_actions(state: &GameState, rules: &Rules) -> ActionList {
    let mut actions = ActionList::new();
    actions.push(Action::shoot_self());
    actions.push(Action::shoot_opponent());

    let player = state.turn;
    let opp = player.other();
    let held_mask = state.items_of(player).present_mask();
    if held_mask == 0 {
        return actions;
    }

    let mut blocked: u16 = 0;
    if state.is_cuffed(opp) {
        blocked |= 1u16 << (Item::Handcuffs as u8);
    }
    if state.sawed {
        blocked |= 1u16 << (Item::Handsaw as u8);
    }

    let mut bits = held_mask & !blocked;
    while bits != 0 {
        let code = bits.trailing_zeros() as u8;
        bits &= bits - 1;
        let item = Item::from_u8(code).unwrap();
        if item == Item::Adrenaline {
            let mut stealable = state.items_of(opp).present_mask()
                & !(blocked | (1u16 << (Item::Adrenaline as u8)));
            if stealable != 0 {
                while stealable != 0 {
                    let s_code = stealable.trailing_zeros() as u8;
                    stealable &= stealable - 1;
                    actions.push(Action::use_adrenaline(Some(Item::from_u8(s_code).unwrap())));
                }
            } else if rules.items.adrenaline_usable_with_nothing_to_steal {
                actions.push(Action::use_adrenaline(None));
            }
        } else {
            actions.push(Action::use_item(item));
        }
    }

    actions
}

// ---------------------------------------------------------------------------
// apply()
// ---------------------------------------------------------------------------

#[inline]
pub fn apply(
    state: GameState,
    action: Action,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> OutcomeList {
    match action.kind {
        ActionKind::ShootSelf => apply_shoot_self(state, rules, beliefs),
        ActionKind::ShootOpponent => apply_shoot_opponent(state, rules, beliefs),
        ActionKind::Use => {
            let item = action.item.expect("ActionKind::Use requires item");
            if item == Item::Adrenaline {
                apply_adrenaline(state, action.steal, rules, beliefs)
            } else {
                apply_use(state, item, rules, beliefs)
            }
        }
    }
}

#[inline(always)]
const fn damage(state: &GameState, rules: &Rules) -> u8 {
    if state.sawed {
        rules.items.handsaw_damage
    } else {
        rules.base_damage
    }
}

#[inline]
fn live_shot_outcome(
    state: GameState,
    target: Player,
    dmg: u8,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> GameState {
    let mut s = pop_slot0_raw(state, Shell::Live, beliefs);
    let ti = target.idx();
    s.hp[ti] = s.hp[ti].saturating_sub(dmg);
    if s.winner().is_none() {
        end_turn_raw(&mut s);
    } else {
        s.dealer_used_medicine = false;
        s.dealer_target = DEALER_TARGET_NONE;
    }
    s.normalize_for_rules(rules, beliefs)
}

fn apply_shoot_self(
    state: GameState,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> OutcomeList {
    let shooter = state.turn;
    let (has_blank, has_live, p_live) = slot0_probs(&state, beliefs);
    let dmg = damage(&state, rules);

    if has_blank && has_live {
        let mut sb = pop_slot0_raw(state, Shell::Blank, beliefs);
        if shooter == Player::Dealer && !sb.chamber.is_empty() {
            sb.sawed = state.sawed;
        }
        sb.dealer_used_medicine = false;
        sb.dealer_target = DEALER_TARGET_NONE;
        let sb = sb.normalize_for_rules(rules, beliefs);
        let sl = live_shot_outcome(state, shooter, dmg, rules, beliefs);
        OutcomeList::Two([(1.0 - p_live, sb), (p_live, sl)])
    } else if has_blank {
        let mut sb = pop_slot0_raw(state, Shell::Blank, beliefs);
        if shooter == Player::Dealer && !sb.chamber.is_empty() {
            sb.sawed = state.sawed;
        }
        sb.dealer_used_medicine = false;
        sb.dealer_target = DEALER_TARGET_NONE;
        OutcomeList::One([(1.0 - p_live, sb.normalize_for_rules(rules, beliefs))])
    } else {
        let sl = live_shot_outcome(state, shooter, dmg, rules, beliefs);
        OutcomeList::One([(p_live, sl)])
    }
}

fn apply_shoot_opponent(
    state: GameState,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> OutcomeList {
    let (has_blank, has_live, p_live) = slot0_probs(&state, beliefs);
    let target = state.turn.other();
    let dmg = damage(&state, rules);

    if has_blank && has_live {
        let mut sb = pop_slot0_raw(state, Shell::Blank, beliefs);
        end_turn_raw(&mut sb);
        let sb = sb.normalize_for_rules(rules, beliefs);
        let sl = live_shot_outcome(state, target, dmg, rules, beliefs);
        OutcomeList::Two([(1.0 - p_live, sb), (p_live, sl)])
    } else if has_blank {
        let mut sb = pop_slot0_raw(state, Shell::Blank, beliefs);
        end_turn_raw(&mut sb);
        OutcomeList::One([(1.0 - p_live, sb.normalize_for_rules(rules, beliefs))])
    } else {
        let sl = live_shot_outcome(state, target, dmg, rules, beliefs);
        OutcomeList::One([(p_live, sl)])
    }
}

fn apply_item_effect(
    state: GameState,
    item: Item,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> OutcomeList {
    let mut outcomes = match item {
        Item::Cigarettes => {
            let mut s = state;
            let p = s.turn.idx();
            s.hp[p] = ((s.hp[p] as u16) + (rules.items.cigarettes_heal as u16))
                .min(s.max_hp as u16) as u8;
            OutcomeList::One([(1.0, s)])
        }
        Item::Handcuffs => {
            let mut s = state;
            s.cuffed[s.turn.other().idx()] = CUFF_ACTIVE;
            OutcomeList::One([(1.0, s)])
        }
        Item::Beer => use_beer(state, rules, beliefs),
        Item::Handsaw => {
            let mut s = state;
            s.sawed = true;
            OutcomeList::One([(1.0, s)])
        }
        Item::MagnifyingGlass => use_magnifying_glass(state, beliefs),
        Item::BurnerPhone => use_burner_phone(state, rules, beliefs),
        Item::Inverter => use_inverter(state, beliefs),
        Item::ExpiredMedicine => use_expired_medicine(state, rules),
        Item::Adrenaline => OutcomeList::One([(1.0, state)]),
        Item::Remote => panic!("apply_item_effect: unhandled item Remote"),
    };

    let retains_turn = rules.items.retains_turn(item);
    for (_, successor) in outcomes.as_mut_slice() {
        if !retains_turn && successor.winner().is_none() {
            end_turn_raw(successor);
        }
        *successor = successor.normalize_for_rules(rules, beliefs);
    }
    outcomes
}

fn apply_use(
    mut state: GameState,
    item: Item,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> OutcomeList {
    let p = state.turn.idx();
    state.items[p] = state.items[p].remove_first(item);
    apply_item_effect(state, item, rules, beliefs)
}

fn use_beer(state: GameState, rules: &Rules, beliefs: &mut BeliefInterner) -> OutcomeList {
    let (has_blank, has_live, p_live) = slot0_probs(&state, beliefs);
    let keep = !rules.items.beer_clears_sawed;
    let p_blank = 1.0 - p_live;
    let do_blank = has_blank && p_blank > 0.0;
    let do_live = has_live && p_live > 0.0;

    if do_blank && do_live {
        let mut sb = pop_slot0_raw(state, Shell::Blank, beliefs);
        if keep {
            sb.sawed = state.sawed;
        }
        let mut sl = pop_slot0_raw(state, Shell::Live, beliefs);
        if keep {
            sl.sawed = state.sawed;
        }
        OutcomeList::Two([(p_blank, sb), (p_live, sl)])
    } else if do_blank {
        let mut sb = pop_slot0_raw(state, Shell::Blank, beliefs);
        if keep {
            sb.sawed = state.sawed;
        }
        OutcomeList::One([(p_blank, sb)])
    } else {
        let mut sl = pop_slot0_raw(state, Shell::Live, beliefs);
        if keep {
            sl.sawed = state.sawed;
        }
        OutcomeList::One([(p_live, sl)])
    }
}

#[inline]
fn state_with_particles(
    mut state: GameState,
    n: u8,
    particles: &[(u32, u128)],
    beliefs: &mut BeliefInterner,
) -> GameState {
    let (ch, bid) =
        normalize_particles_u128(n, particles, state.turn, false, false, false, beliefs);
    state.chamber = ch;
    state.belief_id = bid;
    state.dealer_knows = 0;
    state.dealer_target = DEALER_TARGET_NONE;
    state
}

fn use_magnifying_glass(state: GameState, beliefs: &mut BeliefInterner) -> OutcomeList {
    if state.belief_id != 0 {
        let (n, blank_p, live_p, w_total, w_live) = {
            let b = beliefs.get(state.belief_id);
            let mut bp: Vec<(u32, u128)> = Vec::with_capacity(b.particles.len());
            let mut lp: Vec<(u32, u128)> = Vec::with_capacity(b.particles.len());
            let mut wt: u128 = 0;
            let mut wl: u128 = 0;
            for &(p, w) in &b.particles {
                let wu = w as u128;
                wt += wu;
                if (p & 1) != 0 {
                    lp.push((p, wu));
                    wl += wu;
                } else {
                    bp.push((p, wu));
                }
            }
            (b.n, bp, lp, wt, wl)
        };
        if blank_p.is_empty() || live_p.is_empty() {
            return OutcomeList::One([(1.0, state)]);
        }
        let p_live = (w_live as f64) / (w_total as f64);
        let sb = state_with_particles(state, n, &blank_p, beliefs);
        let sl = state_with_particles(state, n, &live_p, beliefs);
        return OutcomeList::Two([(1.0 - p_live, sb), (p_live, sl)]);
    }

    let chamber = state.chamber;
    if chamber.slot(0) != Slot::Unresolved {
        return OutcomeList::One([(1.0, state)]);
    }
    let p_live = chamber.p_live();
    let has_blank = p_live < 1.0;
    let has_live = p_live > 0.0;

    let with_res = |shell: Shell| -> GameState {
        let mut s = state;
        s.chamber = chamber.resolve(0, shell);
        s
    };

    if has_blank && has_live {
        OutcomeList::Two([
            (1.0 - p_live, with_res(Shell::Blank)),
            (p_live, with_res(Shell::Live)),
        ])
    } else if has_blank {
        OutcomeList::One([(1.0 - p_live, with_res(Shell::Blank))])
    } else {
        OutcomeList::One([(p_live, with_res(Shell::Live))])
    }
}

fn use_burner_phone(
    state: GameState,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> OutcomeList {
    let n = state.chamber.len;
    if n < 2 {
        return OutcomeList::One([(1.0, state)]);
    }

    let cut = rules.items.burner_phone_player_index_decrement_from;
    let p_raw = 1.0_f64 / ((n - 1) as f64);

    let mut keys = [0u8; MAX_CHAMBER_LEN];
    let mut weights = [0.0_f64; MAX_CHAMBER_LEN];
    let mut num_keys: usize = 0;

    for raw in 1..n {
        let idx = if (raw as i32) >= cut { raw - 1 } else { raw };
        if let Some(pos) = keys[..num_keys].iter().position(|&k| k == idx) {
            weights[pos] += p_raw;
        } else {
            keys[num_keys] = idx;
            weights[num_keys] = p_raw;
            num_keys += 1;
        }
    }

    if state.belief_id != 0 {
        let particles = beliefs.get(state.belief_id).particles.clone();
        let mut w_total: u128 = 0;
        for &(_, w) in &particles {
            w_total += w as u128;
        }
        let w_total_f = w_total as f64;
        let mut outcomes = Vec::with_capacity(num_keys * 2);
        let mut live_p: Vec<(u32, u128)> = Vec::with_capacity(particles.len());
        let mut blank_p: Vec<(u32, u128)> = Vec::with_capacity(particles.len());

        for k in 0..num_keys {
            let idx = keys[k];
            let p_slot = weights[k];
            let bit = 1u32 << idx;
            live_p.clear();
            blank_p.clear();
            let mut w_live: u128 = 0;
            let mut w_blank: u128 = 0;
            for &(p, w) in &particles {
                let wu = w as u128;
                if (p & bit) != 0 {
                    live_p.push((p, wu));
                    w_live += wu;
                } else {
                    blank_p.push((p, wu));
                    w_blank += wu;
                }
            }
            if live_p.is_empty() || blank_p.is_empty() {
                outcomes.push((p_slot, state));
                continue;
            }
            let sl = state_with_particles(state, n, &live_p, beliefs);
            let sb = state_with_particles(state, n, &blank_p, beliefs);
            outcomes.push((p_slot * ((w_live as f64) / w_total_f), sl));
            outcomes.push((p_slot * ((w_blank as f64) / w_total_f), sb));
        }
        return OutcomeList::Many(outcomes);
    }

    let chamber = state.chamber;
    let mut outcomes = Vec::with_capacity(num_keys * 2);
    for k in 0..num_keys {
        let idx = keys[k];
        let p_slot = weights[k];
        if chamber.slot(idx) != Slot::Unresolved {
            outcomes.push((p_slot, state));
            continue;
        }
        let total = (chamber.unknown_live + chamber.unknown_blank) as f64;
        if chamber.unknown_live > 0 {
            let mut s = state;
            s.chamber = chamber.resolve(idx, Shell::Live);
            outcomes.push((p_slot * ((chamber.unknown_live as f64) / total), s));
        }
        if chamber.unknown_blank > 0 {
            let mut s = state;
            s.chamber = chamber.resolve(idx, Shell::Blank);
            outcomes.push((p_slot * ((chamber.unknown_blank as f64) / total), s));
        }
    }
    OutcomeList::Many(outcomes)
}

fn use_inverter(mut state: GameState, beliefs: &mut BeliefInterner) -> OutcomeList {
    if state.belief_id != 0 {
        let (n, flipped): (u8, Vec<(u32, u128)>) = {
            let b = beliefs.get(state.belief_id);
            (
                b.n,
                b.particles.iter().map(|&(p, w)| (p ^ 1, w as u128)).collect(),
            )
        };
        return OutcomeList::One([(1.0, state_with_particles(state, n, &flipped, beliefs))]);
    }

    let chamber = state.chamber;
    if let Some(shell) = chamber.slot(0).as_shell() {
        state.chamber =
            chamber.set_slot0(shell.other(), chamber.unknown_live, chamber.unknown_blank);
    } else {
        state.chamber.inverted0 = !chamber.inverted0;
    }
    OutcomeList::One([(1.0, state)])
}

fn use_expired_medicine(state: GameState, rules: &Rules) -> OutcomeList {
    let p = state.turn.idx();
    let p_heal = rules.items.expired_medicine_heal_probability;
    let has_heal = p_heal > 0.0;
    let has_harm = p_heal < 1.0;

    let make_heal = || -> GameState {
        let mut s = state;
        s.hp[p] = ((s.hp[p] as u16) + (rules.items.expired_medicine_heal as u16))
            .min(s.max_hp as u16) as u8;
        s
    };
    let make_harm = || -> GameState {
        let mut s = state;
        s.hp[p] = s.hp[p].saturating_sub(rules.items.expired_medicine_harm);
        s
    };

    if has_heal && has_harm {
        OutcomeList::Two([(p_heal, make_heal()), (1.0 - p_heal, make_harm())])
    } else if has_heal {
        OutcomeList::One([(p_heal, make_heal())])
    } else {
        OutcomeList::One([(1.0 - p_heal, make_harm())])
    }
}

fn apply_adrenaline(
    mut state: GameState,
    steal: Option<Item>,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> OutcomeList {
    let Some(stolen) = steal else {
        return apply_use(state, Item::Adrenaline, rules, beliefs);
    };
    let player = state.turn;
    let opp = player.other();
    state.items[player.idx()] = state.items[player.idx()].remove_first(Item::Adrenaline);
    state.items[opp.idx()] = state.items[opp.idx()].remove_first(stolen);
    if player == Player::Player && stolen == Item::Cigarettes && state.dealer_prev_cigs > 0 {
        state.dealer_prev_cigs -= 1;
    }
    apply_item_effect(state, stolen, rules, beliefs)
}
