use std::collections::BTreeMap;

use bsc_rs::actions::{Action, ActionKind};
use bsc_rs::state::Item;
use serde_json::json;

use crate::live_bridge::{apply_event, GameTracker};
use crate::picker::{build_fast_state, knowledge_cases, SolveError, SolveRequest};

use super::picker;

pub(super) fn position(shells: &[u8], live_count: i32, blank_count: i32) -> SolveRequest {
    SolveRequest {
        player_hp: 2,
        enemy_hp: 2,
        player_items: [0; 9],
        enemy_items: [0; 9],
        shells: shells.to_vec(),
        live_count,
        blank_count,
        max_hp: 4,
        saw_active: false,
        cuff_state: 0,
        front_inverted: false,
        player_order: None,
        enemy_order: None,
        dealer_phones: Vec::new(),
        dealer_prev_cigs: None,
        items_carry: false,
        load_key: None,
        gen: None,
    }
}

fn pick(req: &SolveRequest) -> Action {
    picker().solve_sync(req).unwrap().action.unwrap()
}

#[test]
fn known_live_shoots_dealer() {
    assert_eq!(pick(&position(&[1, 0], 1, 1)), Action::shoot_opponent());
}

#[test]
fn known_blank_shoots_self() {
    assert_eq!(pick(&position(&[2, 0], 1, 1)), Action::shoot_self());
}

#[test]
fn inverted_unknown_front() {
    let mut req = position(&[0], 1, 0);
    req.front_inverted = true;
    assert_eq!(build_fast_state(&req, 0).unwrap().chamber.p_live(), 0.);
    req.shells.push(0);
    req.live_count = 2;
    assert_eq!(pick(&req), Action::shoot_self());
}

#[test]
fn item_mapping() {
    let mut req = position(&[0, 0], 1, 1);
    req.player_items = [1, 0, 0, 0, 0, 0, 0, 0, 2];
    let rack = build_fast_state(&req, 0).unwrap().items[0];
    assert_eq!(rack.count(Item::MagnifyingGlass), 1);
    assert_eq!(rack.count(Item::Inverter), 2);
}

#[test]
fn cuffed_dealer_maps_to_engine() {
    let mut req = position(&[0, 0], 1, 1);
    req.cuff_state = 1;
    assert_eq!(build_fast_state(&req, 0).unwrap().cuffed[1], 1);
}

fn tied_win(shells: &[u8], live: i32, blank: i32) -> SolveRequest {
    let mut req = position(shells, live, blank);
    req.player_hp = 3;
    req.enemy_hp = 1;
    req.max_hp = 3;
    req.player_items = [0, 1, 0, 0, 0, 0, 0, 0, 1];
    req.enemy_items[8] = 1;
    req
}

#[test]
fn two_and_three_blanks_prefer_inverter() {
    for n in [2, 3] {
        let req = tied_win(&[0; 3][..n], 0, n as i32);
        assert_eq!(pick(&req), Action::use_item(Item::Inverter));
    }
}

#[test]
fn known_live_lethal_shoots_now() {
    assert_eq!(pick(&tied_win(&[1, 0], 1, 1)), Action::shoot_opponent());
}

#[test]
fn full_hp_cigarettes_are_never_used_on_these_ties() {
    for (shells, live, blank) in [([1, 0], 1, 1), ([2, 0], 1, 1), ([2, 2], 0, 2)] {
        let mut req = position(&shells, live, blank);
        req.player_hp = 3;
        req.enemy_hp = 1;
        req.max_hp = 3;
        req.player_items[6] = 2;
        assert_ne!(pick(&req), Action::use_item(Item::Cigarettes));
    }
}

#[test]
fn carrying_items_prefers_saving_them_on_ties() {
    let mut req = position(&[0, 0], 0, 2);
    req.player_hp = 3;
    req.enemy_hp = 1;
    req.max_hp = 3;
    req.player_items[8] = 1;
    let picker = picker();
    assert_eq!(
        picker.solve_sync(&req).unwrap().action,
        Some(Action::use_item(Item::Inverter))
    );
    req.items_carry = true;
    assert_ne!(
        picker.solve_sync(&req).unwrap().action.unwrap().kind,
        ActionKind::Use
    );
}

#[test]
fn round_wins_count_and_reset() {
    let mut tracker = GameTracker::new();
    for _ in 0..2 {
        apply_event(&mut tracker, &json!({"ev":"end","who":"dealer"})).unwrap();
    }
    assert_eq!(tracker.rounds_won, 2);
    apply_event(&mut tracker, &json!({"ev":"end","who":"player"})).unwrap();
    assert_eq!(tracker.rounds_won, 0);
}

#[test]
fn known_blank_with_cuffed_dealer_shoots_self() {
    let mut req = position(&[2, 0], 1, 1);
    req.player_hp = 4;
    req.enemy_hp = 4;
    req.player_items = [0, 0, 0, 0, 0, 1, 0, 0, 0];
    req.enemy_items = [1, 0, 1, 0, 1, 0, 1, 0, 0];
    req.cuff_state = 1;
    assert_eq!(pick(&req), Action::shoot_self());
}

#[test]
fn certain_loss_does_not_shoot_self() {
    let mut req = position(&[0, 0], 2, 0);
    req.player_hp = 1;
    req.max_hp = 2;
    req.player_items[2] = 1;
    req.enemy_items[1] = 1;
    assert_ne!(pick(&req), Action::shoot_self());
}

#[test]
fn full_hp_denial_prefers_cigarettes_over_medicine() {
    let mut req = position(&[0, 0, 2, 0], 2, 2);
    req.enemy_hp = 1;
    req.max_hp = 2;
    req.player_items = [0, 1, 0, 0, 0, 0, 1, 0, 0];
    req.enemy_items = [0, 1, 0, 1, 1, 0, 0, 1, 1];
    req.cuff_state = 2;
    assert_eq!(pick(&req), Action::use_item(Item::Cigarettes));
}

#[test]
fn dealer_phone_knowledge_cases_merge() {
    let cases = knowledge_cases(&[
        BTreeMap::from([(Some(1), 0.5), (Some(2), 0.5)]),
        BTreeMap::from([(None, 0.5), (Some(1), 0.5)]),
    ]);
    assert_eq!(cases.iter().map(|(_, p)| p).sum::<f64>(), 1.);
    assert_eq!(cases.into_iter().collect::<BTreeMap<_, _>>()[&vec![1]], 0.5);
}

#[test]
fn solves_with_dealer_phone_belief() {
    let mut req = position(&[0, 0, 0], 2, 1);
    req.max_hp = 3;
    req.dealer_phones = vec![BTreeMap::from([(Some(1), 0.5), (Some(2), 0.5)])];
    let out = picker().solve_sync(&req).unwrap();
    assert!(out.tasks[0].contains("win"));
    assert!(out.value.unwrap().is_finite());
}

#[test]
fn older_solve_generation_is_rejected() {
    let picker = picker();
    let mut req = position(&[1, 0], 1, 1);
    req.gen = Some(10);
    assert!(picker.solve(&req).is_ok());
    req.gen = Some(9);
    assert_eq!(picker.solve(&req).unwrap_err(), SolveError::Cancelled);
    req.gen = Some(11);
    assert!(picker.solve(&req).is_ok());
}

#[test]
fn unusable_adrenaline_is_not_burned_on_tie() {
    let mut req = position(&[0, 1, 0, 0, 0, 0, 0], 4, 3);
    req.max_hp = 2;
    req.player_items[4] = 1;
    req.player_items[7] = 1;
    req.enemy_items[4] = 2;
    assert_ne!(pick(&req), Action::use_adrenaline(None));
}

#[test]
fn previous_scan_cigarettes_change_the_move() {
    let mut req = position(&[0, 0, 0], 1, 2);
    req.enemy_hp = 3;
    req.max_hp = 3;
    req.player_items[6] = 1;
    req.enemy_items[1] = 1;
    req.enemy_items[4] = 1;
    req.enemy_order = Some(vec!["expired medicine".into(), "adrenaline".into()]);
    let picker = picker();
    req.dealer_prev_cigs = Some(0);
    assert_eq!(
        picker.solve_sync(&req).unwrap().action,
        Some(Action::shoot_opponent())
    );
    req.dealer_prev_cigs = Some(1);
    assert_eq!(
        picker.solve_sync(&req).unwrap().action,
        Some(Action::use_item(Item::Cigarettes))
    );
}
