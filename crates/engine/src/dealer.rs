//! Exact Steam v2.2.0.6 Dealer policy (`DealerIntelligence.gd`), including exact
//! Bayesian belief updates over private Dealer Burner Phone knowledge (`BeliefState`).

use std::collections::BTreeMap;

use crate::actions::{apply, end_turn_raw, pop_slot0_raw, Action};
use crate::rules::Rules;
use crate::state::{
    expand_chamber_seqs, gcd_u64, lcm_u128, normalize_particles_u128, pack_particle,
    particle_dealer_target, particle_knows_shell, particle_mask, particle_seq, BeliefInterner,
    ChamberState, GameState, Item, Player, Shell, Slot, CUFF_ACTIVE, DEALER_TARGET_NONE,
    DEALER_TARGET_PLAYER, DEALER_TARGET_SELF, MAX_CHAMBER_LEN,
};

pub type DealerBranch = (f64, Action, GameState);

const DUMMY_BRANCH: DealerBranch = (0.0, Action::shoot_self(), GameState::DUMMY);

/// Inline-optimized list of Dealer branches.
#[derive(Clone, Debug)]
pub enum DealerBranchList {
    One([DealerBranch; 1]),
    Two([DealerBranch; 2]),
    Four { buf: [DealerBranch; 4], len: u8 },
    Many(Vec<DealerBranch>),
}

impl DealerBranchList {
    #[inline(always)]
    pub fn as_slice(&self) -> &[DealerBranch] {
        match self {
            DealerBranchList::One(a) => a.as_slice(),
            DealerBranchList::Two(a) => a.as_slice(),
            DealerBranchList::Four { buf, len } => &buf[..(*len as usize)],
            DealerBranchList::Many(v) => v.as_slice(),
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Incremental branch merger preserving first-appearance and floating-point sum order.
enum BranchBuilder {
    Inline { buf: [DealerBranch; 4], len: u8 },
    Many(Vec<DealerBranch>),
}

impl BranchBuilder {
    #[inline(always)]
    fn new() -> Self {
        BranchBuilder::Inline {
            buf: [DUMMY_BRANCH; 4],
            len: 0,
        }
    }

    #[inline]
    fn push_merged(&mut self, weight: f64, action: Action, state: GameState) {
        match self {
            BranchBuilder::Inline { buf, len } => {
                let n = *len as usize;
                for b in &mut buf[..n] {
                    if b.1 == action && b.2 == state {
                        b.0 += weight;
                        return;
                    }
                }
                if n < 4 {
                    buf[n] = (weight, action, state);
                    *len = (n + 1) as u8;
                } else {
                    let mut v = Vec::with_capacity(8);
                    v.extend_from_slice(buf);
                    v.push((weight, action, state));
                    *self = BranchBuilder::Many(v);
                }
            }
            BranchBuilder::Many(v) => {
                for b in v.iter_mut() {
                    if b.1 == action && b.2 == state {
                        b.0 += weight;
                        return;
                    }
                }
                v.push((weight, action, state));
            }
        }
    }

    #[inline]
    fn finish(self) -> DealerBranchList {
        match self {
            BranchBuilder::Inline { buf, len: 1 } => DealerBranchList::One([buf[0]]),
            BranchBuilder::Inline { buf, len: 2 } => DealerBranchList::Two([buf[0], buf[1]]),
            BranchBuilder::Inline { buf, len } => DealerBranchList::Four { buf, len },
            BranchBuilder::Many(v) => DealerBranchList::Many(v),
        }
    }
}

#[inline]
fn two_merged(b0: DealerBranch, b1: DealerBranch) -> DealerBranchList {
    if b0.1 == b1.1 && b0.2 == b1.2 {
        DealerBranchList::One([(b0.0 + b1.0, b0.1, b0.2)])
    } else {
        DealerBranchList::Two([b0, b1])
    }
}

#[inline]
fn rational_prob(p: f64) -> (u128, u128) {
    if p <= 0.0 {
        return (0, 1);
    }
    if p >= 1.0 {
        return (1, 1);
    }
    if p == 0.5 {
        return (1, 2);
    }
    if p == 0.25 {
        return (1, 4);
    }
    if p == 0.75 {
        return (3, 4);
    }
    const SCALE: u64 = 1_000_000;
    let num = (p * (SCALE as f64) + 0.5) as u64;
    let g = gcd_u64(num, SCALE);
    ((num / g) as u128, (SCALE / g) as u128)
}

#[inline(always)]
fn obs_key(action: Action, sub_obs: u8) -> u32 {
    let item_code = match action.item {
        Some(it) => (it as u32) + 1,
        None => 0,
    };
    let steal_code = match action.steal {
        Some(it) => (it as u32) + 1,
        None => 0,
    };
    ((action.kind as u32) << 20) | (item_code << 12) | (steal_code << 4) | ((sub_obs & 0xF) as u32)
}

#[inline]
fn eligible_items_mask(
    rules: &Rules,
    n: u8,
    dealer_hp: u8,
    max_hp: u8,
    sawed: bool,
    player_cuffed: bool,
    dealer_used_medicine: bool,
    has_cigs: bool,
    known_shell: Option<Shell>,
) -> u16 {
    let d = &rules.dealer;
    let dealer_knows_shell = known_shell.is_some();
    let mut elig: u16 = 0;
    if d.uses_glass_when_chambered_shell_unknown
        && !dealer_knows_shell
        && n >= d.glass_requires_min_shells_remaining
    {
        elig |= 1u16 << (Item::MagnifyingGlass as u8);
    }
    if d.uses_cigarettes_below_max_hp && dealer_hp < max_hp {
        elig |= 1u16 << (Item::Cigarettes as u8);
    }
    if d.medicine_requires_below_max_hp
        && dealer_hp < max_hp
        && (!d.medicine_requires_no_cigarettes_held || !has_cigs)
        && (!d.medicine_once_per_turn || !dealer_used_medicine)
        && dealer_hp >= d.medicine_requires_hp_at_least
    {
        elig |= 1u16 << (Item::ExpiredMedicine as u8);
    }
    if d.uses_beer_when_knows_blank_or_not_knows_live
        && known_shell != Some(Shell::Live)
        && n >= d.beer_requires_min_shells_remaining
    {
        elig |= 1u16 << (Item::Beer as u8);
    }
    if d.always_uses_handcuffs && !player_cuffed && n >= d.handcuffs_requires_min_shells_remaining
    {
        elig |= 1u16 << (Item::Handcuffs as u8);
    }
    if d.uses_handsaw_only_when_shooting_player && !sawed && known_shell == Some(Shell::Live) {
        elig |= 1u16 << (Item::Handsaw as u8);
    }
    if n >= d.burner_phone_min_shells_remaining {
        elig |= 1u16 << (Item::BurnerPhone as u8);
    }
    if d.uses_inverter_only_when_knows_blank
        && dealer_knows_shell
        && known_shell == Some(Shell::Blank)
    {
        elig |= 1u16 << (Item::Inverter as u8);
    }
    elig
}

// ---------------------------------------------------------------------------
// CoinFlip (DealerIntelligence.gd:421-431)
// ---------------------------------------------------------------------------

struct TargetDist {
    buf: [(f64, u8); 2],
    len: usize,
}

impl TargetDist {
    #[inline(always)]
    fn as_slice(&self) -> &[(f64, u8)] {
        &self.buf[..self.len]
    }
}

#[inline]
fn coin_flip_dist(chamber: &ChamberState, rules: &Rules) -> TargetDist {
    let d = &rules.dealer;
    if rules.is_endless {
        let c_live = chamber.total_live();
        let c_blank = chamber.total_blank();
        if c_live > c_blank && d.unknown_shell_more_live_shoots_player {
            return TargetDist {
                buf: [(1.0, DEALER_TARGET_PLAYER), (0.0, DEALER_TARGET_NONE)],
                len: 1,
            };
        }
        if c_blank > c_live && d.unknown_shell_more_blank_shoots_self {
            return TargetDist {
                buf: [(1.0, DEALER_TARGET_SELF), (0.0, DEALER_TARGET_NONE)],
                len: 1,
            };
        }
    }

    let p = d.unknown_shell_equal_coinflip;
    let mut buf = [(0.0, DEALER_TARGET_NONE); 2];
    let mut len = 0;
    if p > 0.0 {
        buf[len] = (p, DEALER_TARGET_PLAYER);
        len += 1;
    }
    if p < 1.0 {
        buf[len] = (1.0 - p, DEALER_TARGET_SELF);
        len += 1;
    }
    TargetDist { buf, len }
}

// ---------------------------------------------------------------------------
// Helpers: item consumption & lazy slot-0 resolution
// ---------------------------------------------------------------------------

#[inline]
fn consume_dealer_item(
    mut state: GameState,
    want: Item,
    stealing: bool,
    rebuilt_cigs: u8,
) -> (Action, GameState) {
    let action = if stealing {
        state.items[Player::Dealer.idx()] =
            state.items[Player::Dealer.idx()].remove_first(Item::Adrenaline);
        state.items[Player::Player.idx()] = state.items[Player::Player.idx()].remove_first(want);
        Action::use_adrenaline(Some(want))
    } else {
        state.items[Player::Dealer.idx()] = state.items[Player::Dealer.idx()].remove_first(want);
        Action::use_item(want)
    };
    state.dealer_prev_cigs = if want == Item::Cigarettes {
        rebuilt_cigs.saturating_sub(1)
    } else {
        rebuilt_cigs
    };
    (action, state)
}

#[inline]
fn branch_resolve0(
    state: GameState,
    has_blank: bool,
    p_blank: f64,
    has_live: bool,
    p_live: f64,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> DealerBranchList {
    let chamber = state.chamber;
    let mut builder = BranchBuilder::new();
    if has_blank {
        let mut s = state;
        s.chamber = chamber.resolve(0, Shell::Blank);
        let sub = dealer_step(s.canonical(), rules, beliefs);
        for &(w, a, next) in sub.as_slice() {
            builder.push_merged(w * p_blank, a, next);
        }
    }
    if has_live {
        let mut s = state;
        s.chamber = chamber.resolve(0, Shell::Live);
        let sub = dealer_step(s.canonical(), rules, beliefs);
        for &(w, a, next) in sub.as_slice() {
            builder.push_merged(w * p_live, a, next);
        }
    }
    builder.finish()
}

// ---------------------------------------------------------------------------
// dealer_step — exact single-iteration DealerChoice
// ---------------------------------------------------------------------------

pub fn dealer_step(
    state: GameState,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> DealerBranchList {
    debug_assert_eq!(state.turn, Player::Dealer);
    debug_assert!(!state.chamber.is_empty());

    if state.belief_id != 0 {
        return dealer_step_belief(state, rules, beliefs);
    }

    let chamber = state.chamber;
    let n = chamber.len;
    let dealer_knows = state.dealer_knows;
    let d = &rules.dealer;

    // 1. Resolve unseen player Inverter flip (`inverted0`) so true shell counts are known.
    if chamber.inverted0 && chamber.slot(0) == Slot::Unresolved {
        let p_live = chamber.p_live();
        return branch_resolve0(
            state,
            p_live < 1.0,
            1.0 - p_live,
            p_live > 0.0,
            p_live,
            rules,
            beliefs,
        );
    }

    // 2. Knowledge resolution on fast path (`dealer_knows` is only ever 0 or 1).
    let known_shell: Option<Shell>;
    let cur_target: u8;

    if n == 1 {
        if d.knows_shell_when_one_remains {
            let slot0 = chamber
                .slot(0)
                .as_shell()
                .expect("single-shell canonical chamber must be resolved");
            known_shell = Some(slot0);
            cur_target = if slot0 == Shell::Live {
                DEALER_TARGET_PLAYER
            } else {
                DEALER_TARGET_SELF
            };
        } else {
            known_shell = None;
            cur_target = state.dealer_target;
        }
    } else if (dealer_knows & 1) != 0 {
        if chamber.slot(0) == Slot::Unresolved {
            let p_live = chamber.p_live();
            return branch_resolve0(
                state,
                p_live < 1.0,
                1.0 - p_live,
                p_live > 0.0,
                p_live,
                rules,
                beliefs,
            );
        }
        let slot0 = chamber.slot(0).as_shell().unwrap();
        known_shell = Some(slot0);
        cur_target = if slot0 == Shell::Live {
            DEALER_TARGET_PLAYER
        } else {
            DEALER_TARGET_SELF
        };
    } else if rules.is_endless {
        if chamber.unknown_live != 0 {
            known_shell = None;
            cur_target = state.dealer_target;
        } else if (chamber.slots & 0xAAAAu16) == 0 || (chamber.slots & 0x5555u16) == 0 {
            let slot0 = chamber.slot(0).as_shell().unwrap();
            known_shell = Some(slot0);
            cur_target = if slot0 == Shell::Live {
                DEALER_TARGET_PLAYER
            } else {
                DEALER_TARGET_SELF
            };
        } else {
            known_shell = None;
            cur_target = state.dealer_target;
        }
    } else {
        known_shell = None;
        cur_target = state.dealer_target;
    }

    // 3. Stale `hasCigs` read and rebuild `itemArray_dealer`.
    let p_rack = state.items[Player::Player.idx()];
    let d_rack = state.items[Player::Dealer.idx()];
    let has_cigs = if d.medicine_checks_previous_scan_cigs {
        state.dealer_prev_cigs > 0
    } else {
        d_rack.contains(Item::Cigarettes)
    };
    let using_adrenaline = d_rack.contains(Item::Adrenaline);
    let rebuilt_cigs = d_rack.count(Item::Cigarettes)
        + if using_adrenaline {
            p_rack.count(Item::Cigarettes)
        } else {
            0
        };

    let dealer_hp = state.hp[Player::Dealer.idx()];
    let player_cuffed = state.is_cuffed(Player::Player);

    // 4. Main rack scan loop — first eligible instance.
    let elig = eligible_items_mask(
        rules,
        n,
        dealer_hp,
        state.max_hp,
        state.sawed,
        player_cuffed,
        state.dealer_used_medicine,
        has_cigs,
        known_shell,
    );

    let found = if elig == 0 {
        None
    } else if let Some(item) = d_rack.first_in_mask(elig) {
        Some((item, false))
    } else if using_adrenaline {
        p_rack.first_in_mask(elig).map(|item| (item, true))
    } else {
        None
    };

    // 5. Execute matched main-scan item.
    if let Some((want_item, stealing)) = found {
        let (action, mut consumed) = consume_dealer_item(state, want_item, stealing, rebuilt_cigs);

        match want_item {
            Item::MagnifyingGlass => {
                if d.knows_shell_after_own_magnifying_glass {
                    consumed.dealer_knows |= 1u8;
                    consumed.dealer_target = DEALER_TARGET_NONE;
                } else {
                    consumed.dealer_target = cur_target;
                }
                return DealerBranchList::One([(
                    1.0,
                    action,
                    consumed.normalize_for_rules(rules, beliefs),
                )]);
            }
            Item::Cigarettes => {
                consumed.hp[Player::Dealer.idx()] =
                    ((dealer_hp as u16) + (rules.items.cigarettes_heal as u16))
                        .min(state.max_hp as u16) as u8;
                consumed.dealer_target = cur_target;
                return DealerBranchList::One([(
                    1.0,
                    action,
                    consumed.normalize_for_rules(rules, beliefs),
                )]);
            }
            Item::ExpiredMedicine => {
                let p_heal = rules.items.expired_medicine_heal_probability;
                let has_heal = p_heal > 0.0;
                let has_harm = p_heal < 1.0;

                if has_heal && has_harm {
                    let mut sh = consumed;
                    sh.hp[Player::Dealer.idx()] =
                        ((dealer_hp as u16) + (rules.items.expired_medicine_heal as u16))
                            .min(state.max_hp as u16) as u8;
                    sh.dealer_used_medicine = true;
                    sh.dealer_target = cur_target;
                    let sh = sh.normalize_for_rules(rules, beliefs);

                    let mut sd = consumed;
                    sd.hp[Player::Dealer.idx()] =
                        dealer_hp.saturating_sub(rules.items.expired_medicine_harm);
                    sd.dealer_used_medicine = true;
                    sd.dealer_target = cur_target;
                    let sd = sd.normalize_for_rules(rules, beliefs);

                    return two_merged((p_heal, action, sh), (1.0 - p_heal, action, sd));
                } else if has_heal {
                    let mut sh = consumed;
                    sh.hp[Player::Dealer.idx()] =
                        ((dealer_hp as u16) + (rules.items.expired_medicine_heal as u16))
                            .min(state.max_hp as u16) as u8;
                    sh.dealer_used_medicine = true;
                    sh.dealer_target = cur_target;
                    return DealerBranchList::One([(
                        p_heal,
                        action,
                        sh.normalize_for_rules(rules, beliefs),
                    )]);
                } else {
                    let mut sd = consumed;
                    sd.hp[Player::Dealer.idx()] =
                        dealer_hp.saturating_sub(rules.items.expired_medicine_harm);
                    sd.dealer_used_medicine = true;
                    sd.dealer_target = cur_target;
                    return DealerBranchList::One([(
                        1.0 - p_heal,
                        action,
                        sd.normalize_for_rules(rules, beliefs),
                    )]);
                }
            }
            Item::Beer => {
                let p_live = consumed.chamber.p_live();
                let keep_saw = !rules.items.beer_clears_sawed;
                let next_target = if d.beer_keeps_known_blank_target && rules.is_endless {
                    cur_target
                } else {
                    DEALER_TARGET_NONE
                };
                let p_blank = 1.0 - p_live;
                if p_blank > 0.0 && p_live > 0.0 {
                    let mut sb = pop_slot0_raw(consumed, Shell::Blank, beliefs);
                    sb.sawed = if keep_saw { consumed.sawed } else { false };
                    sb.dealer_target = next_target;
                    let sb = sb.normalize_for_rules(rules, beliefs);

                    let mut sl = pop_slot0_raw(consumed, Shell::Live, beliefs);
                    sl.sawed = if keep_saw { consumed.sawed } else { false };
                    sl.dealer_target = next_target;
                    let sl = sl.normalize_for_rules(rules, beliefs);

                    return two_merged((p_blank, action, sb), (p_live, action, sl));
                } else if p_blank > 0.0 {
                    let mut sb = pop_slot0_raw(consumed, Shell::Blank, beliefs);
                    sb.sawed = if keep_saw { consumed.sawed } else { false };
                    sb.dealer_target = next_target;
                    return DealerBranchList::One([(
                        p_blank,
                        action,
                        sb.normalize_for_rules(rules, beliefs),
                    )]);
                } else {
                    let mut sl = pop_slot0_raw(consumed, Shell::Live, beliefs);
                    sl.sawed = if keep_saw { consumed.sawed } else { false };
                    sl.dealer_target = next_target;
                    return DealerBranchList::One([(
                        p_live,
                        action,
                        sl.normalize_for_rules(rules, beliefs),
                    )]);
                }
            }
            Item::Handcuffs => {
                consumed.cuffed[Player::Player.idx()] = CUFF_ACTIVE;
                consumed.dealer_target = cur_target;
                return DealerBranchList::One([(
                    1.0,
                    action,
                    consumed.normalize_for_rules(rules, beliefs),
                )]);
            }
            Item::Handsaw => {
                consumed.sawed = true;
                consumed.dealer_target = cur_target;
                return DealerBranchList::One([(
                    1.0,
                    action,
                    consumed.normalize_for_rules(rules, beliefs),
                )]);
            }
            Item::BurnerPhone => {
                if n < 2 {
                    consumed.dealer_target = cur_target;
                    return DealerBranchList::One([(
                        1.0,
                        action,
                        consumed.normalize_for_rules(rules, beliefs),
                    )]);
                }
                // Enter exact BeliefState: Player sees Phone used, NOT which slot Dealer learned.
                let dec_at = rules.items.burner_phone_dealer_index_decrement_at;
                let mut mask_keys = [0u8; MAX_CHAMBER_LEN];
                let mut mask_weights = [0u128; MAX_CHAMBER_LEN];
                let mut num_masks: usize = 0;

                for raw in 1..n {
                    let idx = if (raw as i32) == dec_at { raw - 1 } else { raw };
                    let m = 1u8 << idx;
                    if let Some(pos) = mask_keys[..num_masks].iter().position(|&k| k == m) {
                        mask_weights[pos] += 1;
                    } else {
                        mask_keys[num_masks] = m;
                        mask_weights[num_masks] = 1;
                        num_masks += 1;
                    }
                }

                let seqs = expand_chamber_seqs(&consumed.chamber);
                let ks = known_shell.is_some();
                let mut raw_particles = Vec::with_capacity(seqs.len() * num_masks);
                for &seq in &seqs {
                    for k in 0..num_masks {
                        raw_particles.push((
                            pack_particle(seq, mask_keys[k], ks, cur_target),
                            mask_weights[k],
                        ));
                    }
                }
                let (ch, bid) = normalize_particles_u128(
                    n,
                    &raw_particles,
                    Player::Dealer,
                    rules.is_endless,
                    d.knows_shell_when_one_remains,
                    rules.items.all_retain_turn,
                    beliefs,
                );
                consumed.chamber = ch;
                consumed.belief_id = bid;
                if bid == 0 {
                    consumed.dealer_knows = if ks { 1 } else { 0 };
                    consumed.dealer_target = cur_target;
                } else {
                    consumed.dealer_knows = 0;
                    consumed.dealer_target = DEALER_TARGET_NONE;
                }
                return DealerBranchList::One([(
                    1.0,
                    action,
                    consumed.normalize_for_rules(rules, beliefs),
                )]);
            }
            Item::Inverter => {
                consumed.chamber = consumed.chamber.set_slot0(
                    Shell::Live,
                    consumed.chamber.unknown_live,
                    consumed.chamber.unknown_blank,
                );
                consumed.dealer_knows |= 1u8;
                consumed.dealer_target = DEALER_TARGET_PLAYER;
                return DealerBranchList::One([(
                    1.0,
                    action,
                    consumed.normalize_for_rules(rules, beliefs),
                )]);
            }
            other => panic!("dealer_step: unhandled want {other:?}"),
        }
    }

    // 6. Fallback Handsaw CoinFlip.
    let d_has_saw = d_rack.contains(Item::Handsaw);
    let has_handsaw = d_has_saw || (using_adrenaline && p_rack.contains(Item::Handsaw));
    if has_handsaw
        && !state.sawed
        && known_shell != Some(Shell::Blank)
        && d.uses_handsaw_only_when_shooting_player
    {
        let dist = coin_flip_dist(&chamber, rules);
        let mut builder = BranchBuilder::new();
        for &(w, target) in dist.as_slice() {
            if target == DEALER_TARGET_PLAYER {
                let (saw_action, mut consumed) =
                    consume_dealer_item(state, Item::Handsaw, !d_has_saw, rebuilt_cigs);
                consumed.sawed = true;
                consumed.dealer_target = DEALER_TARGET_PLAYER;
                builder.push_merged(
                    w,
                    saw_action,
                    consumed.normalize_for_rules(rules, beliefs),
                );
            } else {
                let mut shoot_base = state;
                shoot_base.dealer_prev_cigs = rebuilt_cigs;
                let act = Action::shoot_self();
                let outcomes = apply(shoot_base.canonical(), act, rules, beliefs);
                for &(w2, s2) in outcomes.as_slice() {
                    builder.push_merged(w * w2, act, s2);
                }
            }
        }
        return builder.finish();
    }

    // 7. Shoot.
    let mut shoot_base = state;
    shoot_base.dealer_prev_cigs = rebuilt_cigs;
    let shoot_base = shoot_base.canonical();

    let dist = if cur_target != DEALER_TARGET_NONE {
        TargetDist {
            buf: [(1.0, cur_target), (0.0, DEALER_TARGET_NONE)],
            len: 1,
        }
    } else {
        coin_flip_dist(&chamber, rules)
    };

    if dist.len == 1 {
        let (w, target) = dist.buf[0];
        let act = if target == DEALER_TARGET_PLAYER {
            Action::shoot_opponent()
        } else {
            Action::shoot_self()
        };
        let outcomes = apply(shoot_base, act, rules, beliefs);
        let slice = outcomes.as_slice();
        if slice.len() == 1 {
            return DealerBranchList::One([(w * slice[0].0, act, slice[0].1)]);
        } else if slice.len() == 2 {
            return two_merged(
                (w * slice[0].0, act, slice[0].1),
                (w * slice[1].0, act, slice[1].1),
            );
        }
    }

    let mut builder = BranchBuilder::new();
    for &(w, target) in dist.as_slice() {
        let act = if target == DEALER_TARGET_PLAYER {
            Action::shoot_opponent()
        } else {
            Action::shoot_self()
        };
        let outcomes = apply(shoot_base, act, rules, beliefs);
        for &(w2, s2) in outcomes.as_slice() {
            builder.push_merged(w * w2, act, s2);
        }
    }
    builder.finish()
}

// ---------------------------------------------------------------------------
// Exact Bayesian Dealer step under `BeliefState`
// ---------------------------------------------------------------------------

struct ObsGroup {
    action: Action,
    next_pub: GameState,
    next_n: u8,
    group_weight: u128,
    particles: Vec<(u32, u128)>,
}

fn dealer_step_belief(
    state: GameState,
    rules: &Rules,
    beliefs: &mut BeliefInterner,
) -> DealerBranchList {
    let n = state.chamber.len;
    let n_mask: u8 = ((1u16 << (n as u32)) - 1) as u8;
    let d = &rules.dealer;

    let p_rack = state.items[Player::Player.idx()];
    let d_rack = state.items[Player::Dealer.idx()];
    let has_cigs = if d.medicine_checks_previous_scan_cigs {
        state.dealer_prev_cigs > 0
    } else {
        d_rack.contains(Item::Cigarettes)
    };
    let using_adrenaline = d_rack.contains(Item::Adrenaline);
    let rebuilt_cigs = d_rack.count(Item::Cigarettes)
        + if using_adrenaline {
            p_rack.count(Item::Cigarettes)
        } else {
            0
        };
    let dealer_hp = state.hp[Player::Dealer.idx()];
    let player_cuffed = state.is_cuffed(Player::Player);
    let d_has_saw = d_rack.contains(Item::Handsaw);
    let has_handsaw = d_has_saw || (using_adrenaline && p_rack.contains(Item::Handsaw));
    let dmg = if state.sawed {
        rules.items.handsaw_damage
    } else {
        rules.base_damage
    };
    let keep_saw_beer = !rules.items.beer_clears_sawed;
    let dec_at = rules.items.burner_phone_dealer_index_decrement_at;

    let (cf_num, cf_den) = rational_prob(d.unknown_shell_equal_coinflip);
    let (med_num, med_den) = rational_prob(rules.items.expired_medicine_heal_probability);
    let phone_den: u128 = if n >= 2 { (n - 1) as u128 } else { 1 };
    let denom = lcm_u128(lcm_u128(cf_den, med_den), phone_den);
    let cf_w_player = (denom / cf_den) * cf_num;
    let cf_w_self = denom - cf_w_player;
    let med_w_heal = (denom / med_den) * med_num;
    let med_w_harm = denom - med_w_heal;
    let phone_w = denom / phone_den;

    let make_shoot_pub = |target: u8, sh: u8| -> GameState {
        let mut base = state;
        base.dealer_prev_cigs = rebuilt_cigs;
        base.sawed = false;
        let next_n = n - 1;
        if target == DEALER_TARGET_SELF {
            if sh == 0 {
                if next_n > 0 {
                    base.sawed = state.sawed;
                }
                base.dealer_used_medicine = false;
                base.dealer_target = DEALER_TARGET_NONE;
                return base;
            }
            base.hp[Player::Dealer.idx()] = base.hp[Player::Dealer.idx()].saturating_sub(dmg);
            if base.hp[Player::Dealer.idx()] > 0 {
                end_turn_raw(&mut base);
            } else {
                base.dealer_used_medicine = false;
                base.dealer_target = DEALER_TARGET_NONE;
            }
            return base;
        }
        // DEALER_TARGET_PLAYER
        if sh == 0 {
            end_turn_raw(&mut base);
            return base;
        }
        base.hp[Player::Player.idx()] = base.hp[Player::Player.idx()].saturating_sub(dmg);
        if base.hp[Player::Player.idx()] > 0 {
            end_turn_raw(&mut base);
        } else {
            base.dealer_used_medicine = false;
            base.dealer_target = DEALER_TARGET_NONE;
        }
        base
    };

    let coin_flip_weights = |seq: u8| -> ([(u128, u8); 2], usize) {
        if rules.is_endless {
            let c_live = seq.count_ones() as u8;
            let c_blank = n - c_live;
            if c_live > c_blank && d.unknown_shell_more_live_shoots_player {
                return ([(denom, DEALER_TARGET_PLAYER), (0, 0)], 1);
            }
            if c_blank > c_live && d.unknown_shell_more_blank_shoots_self {
                return ([(denom, DEALER_TARGET_SELF), (0, 0)], 1);
            }
        }
        let mut buf = [(0u128, 0u8); 2];
        let mut len = 0;
        if cf_w_player > 0 {
            buf[len] = (cf_w_player, DEALER_TARGET_PLAYER);
            len += 1;
        }
        if cf_w_self > 0 {
            buf[len] = (cf_w_self, DEALER_TARGET_SELF);
            len += 1;
        }
        (buf, len)
    };

    let mut groups: BTreeMap<u32, ObsGroup> = BTreeMap::new();
    let mut total_particle_w: u128 = 0;

    {
        let particles = &beliefs.get(state.belief_id).particles;

        let mut emit = |action: Action,
                        sub_obs: u8,
                        next_pub: GameState,
                        next_n: u8,
                        next_pcode: u32,
                        weight: u128| {
            if weight == 0 {
                return;
            }
            let key = obs_key(action, sub_obs);
            let grp = groups.entry(key).or_insert_with(|| ObsGroup {
                action,
                next_pub,
                next_n,
                group_weight: 0,
                particles: Vec::new(),
            });
            grp.group_weight += weight;
            if next_n > 0 {
                grp.particles.push((next_pcode, weight));
            }
        };

        for &(pcode, w_raw) in particles {
            let w = w_raw as u128;
            total_particle_w += w;
            let seq = particle_seq(pcode) & n_mask;
            let mask = particle_mask(pcode) & n_mask;
            let mut ks = particle_knows_shell(pcode);
            let mut dt = particle_dealer_target(pcode);

            // 1. Knowledge resolution (`DealerIntelligence.gd:96-112, 282-303`)
            if n != 1 && rules.is_endless && !ks {
                let fos = if (mask & 1) != 0 {
                    true
                } else {
                    let c_live = seq.count_ones() as u8;
                    let c_blank = n - c_live;
                    if c_live == 0 || c_blank == 0 {
                        true
                    } else {
                        let k_live = (seq & mask).count_ones() as u8;
                        let k_blank = (mask.count_ones() as u8) - k_live;
                        (c_live - k_live == 0) || (c_blank - k_blank == 0)
                    }
                };
                if fos {
                    ks = true;
                    dt = if (seq & 1) != 0 {
                        DEALER_TARGET_PLAYER
                    } else {
                        DEALER_TARGET_SELF
                    };
                }
            }

            if n == 1 && d.knows_shell_when_one_remains {
                ks = true;
                dt = if (seq & 1) != 0 {
                    DEALER_TARGET_PLAYER
                } else {
                    DEALER_TARGET_SELF
                };
            }

            let known_shell = if ks {
                Some(if (seq & 1) != 0 {
                    Shell::Live
                } else {
                    Shell::Blank
                })
            } else {
                None
            };

            // 2. Main rack scan
            let elig = eligible_items_mask(
                rules,
                n,
                dealer_hp,
                state.max_hp,
                state.sawed,
                player_cuffed,
                state.dealer_used_medicine,
                has_cigs,
                known_shell,
            );
            let found = if elig == 0 {
                None
            } else if let Some(item) = d_rack.first_in_mask(elig) {
                Some((item, false))
            } else if using_adrenaline {
                p_rack.first_in_mask(elig).map(|item| (item, true))
            } else {
                None
            };

            if let Some((want_item, stealing)) = found {
                let (action, consumed) =
                    consume_dealer_item(state, want_item, stealing, rebuilt_cigs);
                match want_item {
                    Item::MagnifyingGlass => {
                        let ks2 = d.knows_shell_after_own_magnifying_glass;
                        let dt2 = if ks2 {
                            if (seq & 1) != 0 {
                                DEALER_TARGET_PLAYER
                            } else {
                                DEALER_TARGET_SELF
                            }
                        } else {
                            dt
                        };
                        emit(
                            action,
                            0,
                            consumed,
                            n,
                            pack_particle(seq, mask, ks2, dt2),
                            w * denom,
                        );
                    }
                    Item::Cigarettes => {
                        let mut np = consumed;
                        np.hp[Player::Dealer.idx()] =
                            ((dealer_hp as u16) + (rules.items.cigarettes_heal as u16))
                                .min(state.max_hp as u16) as u8;
                        emit(
                            action,
                            0,
                            np,
                            n,
                            pack_particle(seq, mask, ks, dt),
                            w * denom,
                        );
                    }
                    Item::ExpiredMedicine => {
                        if med_w_heal > 0 {
                            let mut np = consumed;
                            np.hp[Player::Dealer.idx()] =
                                ((dealer_hp as u16) + (rules.items.expired_medicine_heal as u16))
                                    .min(state.max_hp as u16) as u8;
                            np.dealer_used_medicine = true;
                            emit(
                                action,
                                0,
                                np,
                                n,
                                pack_particle(seq, mask, ks, dt),
                                w * med_w_heal,
                            );
                        }
                        if med_w_harm > 0 {
                            let mut np = consumed;
                            np.hp[Player::Dealer.idx()] =
                                dealer_hp.saturating_sub(rules.items.expired_medicine_harm);
                            np.dealer_used_medicine = true;
                            emit(
                                action,
                                1,
                                np,
                                n,
                                pack_particle(seq, mask, ks, dt),
                                w * med_w_harm,
                            );
                        }
                    }
                    Item::Beer => {
                        let sh = seq & 1;
                        let dt2 = if d.beer_keeps_known_blank_target && rules.is_endless {
                            dt
                        } else {
                            DEALER_TARGET_NONE
                        };
                        let mut np = consumed;
                        if !keep_saw_beer {
                            np.sawed = false;
                        }
                        emit(
                            action,
                            sh,
                            np,
                            n - 1,
                            pack_particle(seq >> 1, mask >> 1, false, dt2),
                            w * denom,
                        );
                    }
                    Item::Handcuffs => {
                        let mut np = consumed;
                        np.cuffed[Player::Player.idx()] = CUFF_ACTIVE;
                        emit(
                            action,
                            0,
                            np,
                            n,
                            pack_particle(seq, mask, ks, dt),
                            w * denom,
                        );
                    }
                    Item::Handsaw => {
                        let mut np = consumed;
                        np.sawed = true;
                        emit(
                            action,
                            0,
                            np,
                            n,
                            pack_particle(seq, mask, ks, dt),
                            w * denom,
                        );
                    }
                    Item::BurnerPhone => {
                        if n < 2 {
                            emit(
                                action,
                                0,
                                consumed,
                                n,
                                pack_particle(seq, mask, ks, dt),
                                w * denom,
                            );
                        } else {
                            for raw in 1..n {
                                let idx = if (raw as i32) == dec_at { raw - 1 } else { raw };
                                emit(
                                    action,
                                    0,
                                    consumed,
                                    n,
                                    pack_particle(seq, mask | (1u8 << idx), ks, dt),
                                    w * phone_w,
                                );
                            }
                        }
                    }
                    Item::Inverter => {
                        emit(
                            action,
                            0,
                            consumed,
                            n,
                            pack_particle(seq | 1, mask, true, DEALER_TARGET_PLAYER),
                            w * denom,
                        );
                    }
                    other => panic!("dealer_step_belief: unhandled want {other:?}"),
                }
                continue;
            }

            // 3. Fallback Handsaw CoinFlip (`DealerIntelligence.gd:206-216`)
            if has_handsaw
                && !state.sawed
                && known_shell != Some(Shell::Blank)
                && d.uses_handsaw_only_when_shooting_player
            {
                let (cf_buf, cf_len) = coin_flip_weights(seq);
                for &(tw, target) in &cf_buf[..cf_len] {
                    if target == DEALER_TARGET_PLAYER {
                        let (saw_action, mut consumed) =
                            consume_dealer_item(state, Item::Handsaw, !d_has_saw, rebuilt_cigs);
                        consumed.sawed = true;
                        emit(
                            saw_action,
                            0,
                            consumed,
                            n,
                            pack_particle(seq, mask, ks, DEALER_TARGET_PLAYER),
                            w * tw,
                        );
                    } else {
                        let sh = seq & 1;
                        let act = Action::shoot_self();
                        emit(
                            act,
                            sh,
                            make_shoot_pub(DEALER_TARGET_SELF, sh),
                            n - 1,
                            pack_particle(seq >> 1, mask >> 1, false, DEALER_TARGET_NONE),
                            w * tw,
                        );
                    }
                }
                continue;
            }

            // 4. Shoot (`DealerIntelligence.gd:275-280, 350-394`)
            let (td_buf, td_len) = if dt != DEALER_TARGET_NONE {
                ([(denom, dt), (0, 0)], 1)
            } else {
                coin_flip_weights(seq)
            };
            for &(tw, target) in &td_buf[..td_len] {
                let sh = seq & 1;
                let act = if target == DEALER_TARGET_PLAYER {
                    Action::shoot_opponent()
                } else {
                    Action::shoot_self()
                };
                emit(
                    act,
                    sh,
                    make_shoot_pub(target, sh),
                    n - 1,
                    pack_particle(seq >> 1, mask >> 1, false, DEALER_TARGET_NONE),
                    w * tw,
                );
            }
        }
    }

    let total_w = (total_particle_w * denom) as f64;
    let mut builder = BranchBuilder::new();
    for (_obs_key, grp) in groups {
        let prob = (grp.group_weight as f64) / total_w;
        let mut succ = grp.next_pub;
        if grp.next_n == 0 {
            succ.chamber = ChamberState::placeholder(0);
            succ.belief_id = 0;
            succ.dealer_knows = 0;
            succ.dealer_target = DEALER_TARGET_NONE;
        } else {
            let (ch, bid) = normalize_particles_u128(
                grp.next_n,
                &grp.particles,
                succ.turn,
                rules.is_endless,
                d.knows_shell_when_one_remains,
                rules.items.all_retain_turn,
                beliefs,
            );
            succ.chamber = ch;
            succ.belief_id = bid;
            succ.dealer_knows = 0;
            succ.dealer_target = DEALER_TARGET_NONE;
        }
        builder.push_merged(prob, grp.action, succ.canonical());
    }

    builder.finish()
}
