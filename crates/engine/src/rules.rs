//! Runtime rules configuration for the expectimax solver.

use crate::state::{Item, NUM_ITEMS};

#[derive(Clone, Copy, Debug)]
pub struct DealerRules {
    pub knows_shell_after_own_magnifying_glass: bool,
    pub knows_shell_when_one_remains: bool,
    pub unknown_shell_more_live_shoots_player: bool,
    pub unknown_shell_more_blank_shoots_self: bool,
    pub unknown_shell_equal_coinflip: f64,
    pub always_uses_handcuffs: bool,
    pub handcuffs_requires_min_shells_remaining: u8,
    pub uses_cigarettes_below_max_hp: bool,
    pub medicine_requires_below_max_hp: bool,
    pub medicine_requires_hp_at_least: u8,
    pub medicine_requires_no_cigarettes_held: bool,
    pub medicine_once_per_turn: bool,
    pub medicine_checks_previous_scan_cigs: bool,
    pub uses_handsaw_only_when_shooting_player: bool,
    pub uses_beer_when_knows_blank_or_not_knows_live: bool,
    pub beer_requires_min_shells_remaining: u8,
    pub beer_keeps_known_blank_target: bool,
    pub uses_inverter_only_when_knows_blank: bool,
    pub uses_glass_when_chambered_shell_unknown: bool,
    pub glass_requires_min_shells_remaining: u8,
    pub burner_phone_min_shells_remaining: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct ItemRules {
    pub cigarettes_heal: u8,
    pub beer_clears_sawed: bool,
    pub handsaw_damage: u8,
    pub adrenaline_usable_with_nothing_to_steal: bool,
    pub expired_medicine_heal: u8,
    pub expired_medicine_harm: u8,
    pub expired_medicine_heal_probability: f64,
    pub burner_phone_player_index_decrement_from: i32,
    pub burner_phone_dealer_index_decrement_at: i32,
    pub retains_turn: [bool; NUM_ITEMS],
    pub all_retain_turn: bool,
}

impl ItemRules {
    #[inline(always)]
    pub const fn retains_turn(&self, item: Item) -> bool {
        self.retains_turn[item as usize]
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Rules {
    pub is_endless: bool,
    pub base_damage: u8,
    pub items: ItemRules,
    pub dealer: DealerRules,
}
