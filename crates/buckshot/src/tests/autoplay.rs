use bsc_rs::actions::Action;
use bsc_rs::state::Item;
use serde_json::json;

use crate::controller::fmt_score;
use crate::picker::action_commands;

use super::calc_engine::position;
use super::picker;

#[test]
fn action_command_mapping() {
    assert_eq!(
        action_commands(Action::shoot_opponent()),
        [json!({"cmd":"shoot","target":"dealer"})]
    );
    assert_eq!(
        action_commands(Action::shoot_self()),
        [json!({"cmd":"shoot","target":"self"})]
    );
    assert_eq!(
        action_commands(Action::use_item(Item::Inverter)),
        [json!({"cmd":"use","item":"inverter"})]
    );
    assert_eq!(
        action_commands(Action::use_adrenaline(Some(Item::Handsaw))),
        [
            json!({"cmd":"use","item":"adrenaline"}),
            json!({"cmd":"steal","item":"handsaw"})
        ]
    );
}

#[test]
fn solve_reports_action() {
    let mut req = position(&[1, 0], 1, 1);
    req.enemy_hp = 1;
    let action = picker().solve_sync(&req).unwrap().action.unwrap();
    assert_eq!(
        action_commands(action),
        [json!({"cmd":"shoot","target":"dealer"})]
    );
}

#[test]
fn stop_ladder_formats_scores() {
    assert_eq!(
        [0, 500_000, 1_000_000, 2_500_000, 1_000_000_000].map(fmt_score),
        ["NEVER", "500K", "1M", "2.5M", "1B"]
    );
}
