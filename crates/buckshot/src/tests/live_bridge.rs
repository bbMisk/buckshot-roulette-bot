use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::{json, Value};

use crate::controller::clean_name;
use crate::live_bridge::{apply_event_at, parse_items, GameTracker, Turn, LIVE};

use super::controller;

fn event(t: &mut GameTracker, m: Value) {
    apply_event_at(t, &m, 100.).unwrap();
}

fn load(kind: &str, live: i32, blank: i32) -> Value {
    json!({"ev":"load","kind":kind,"live":live,"blank":blank,"hp":[4,4],
           "max_hp":4,"items":{"player":{},"dealer":{}}})
}

fn item(actor: &str, name: &str, stolen: bool) -> Value {
    json!({"ev":"item","actor":actor,"item":name,"stolen":stolen})
}

fn shot(actor: &str, target: &str, shell: &str, damage: i32) -> Value {
    json!({"ev":"shot","actor":actor,"target":target,"shell":shell,"damage":damage})
}

fn turn(who: &str, cuffed_skip: bool) -> Value {
    json!({"ev":"turn","who":who,"cuffed_skip":cuffed_skip})
}

fn eject(actor: &str, shell: &str) -> Value {
    json!({"ev":"eject","actor":actor,"cause":"beer","shell":shell})
}

#[test]
fn matches_reference_recorded_syncs() {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../buckshotcalc/tests/fixtures");
    if !fixtures.is_dir() {
        eprintln!("Skipping optional buckshotcalc bridge fixtures");
        return;
    }
    let mut syncs = 0;
    for name in ["bridge_bot_run", "bridge_bot_run2", "bridge_bot_run3"] {
        let file = fixtures.join(format!("{name}.jsonl"));
        let mut t = GameTracker::new();
        for line in BufReader::new(fs::File::open(file).unwrap()).lines() {
            let m: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if m["ev"] == "sync" && t.loaded {
                syncs += 1;
                let where_ = format!("{name} seq {}", m["seq"]);
                assert_eq!(m["left"], t.shell_sequence.len(), "{where_}");
                assert_eq!(m["hp"], json!([t.player_hp, t.enemy_hp]), "{where_}");
                assert_eq!(m["sawed"], t.saw_active, "{where_}");
                assert_eq!(
                    parse_items(m["items"].get("player")),
                    t.player_items,
                    "{where_}"
                );
                assert_eq!(
                    parse_items(m["items"].get("dealer")),
                    t.enemy_items,
                    "{where_}"
                );
                assert_eq!(
                    (t.live_shells + t.blank_shells) as usize,
                    t.shell_sequence.len(),
                    "{where_}"
                );
            }
            event(&mut t, m);
        }
    }
    assert!(syncs > 0);
}

#[test]
fn skipped_player_turn_waits_for_real_player_turn() {
    let mut t = GameTracker::new();
    event(&mut t, turn("player", true));
    assert_ne!(t.turn, Some(Turn::Player));
    event(&mut t, turn("player", false));
    assert_eq!(t.turn, Some(Turn::Player));
}

#[test]
fn dealer_cuff_check_waits_for_authoritative_turn() {
    let mut t = GameTracker::new();
    t.turn = Some(Turn::Dealer);
    event(&mut t, turn("dealer", true));
    assert_eq!(t.turn, None);
    event(&mut t, turn("dealer", false));
    assert_eq!(t.turn, Some(Turn::Dealer));
    event(&mut t, turn("dealer", true));
    event(&mut t, turn("player", false));
    assert_eq!(t.turn, Some(Turn::Player));
}

#[test]
fn hello_clears_stale_chamber() {
    let mut t = GameTracker::new();
    t.shell_sequence = vec![1, 0];
    t.live_shells = 1;
    t.blank_shells = 1;
    t.fired = 2;
    t.dealer_phones = vec![(0, 4)];
    event(&mut t, json!({"ev":"hello","mode":"endless"}));
    assert!(t.shell_sequence.is_empty());
    assert_eq!(
        (t.live_shells, t.blank_shells, t.loaded, t.fired),
        (0, 0, false, 0)
    );
    assert!(t.dealer_phones.is_empty());
    event(&mut t, load("new_round", 2, 1));
    assert!(t.loaded);
}

#[test]
fn shots_wait_for_game_turn() {
    for (actor, target, shell) in [
        ("player", "opponent", "live"),
        ("player", "self", "blank"),
        ("dealer", "opponent", "live"),
    ] {
        let mut t = GameTracker::new();
        event(&mut t, load("new_round", 2, 1));
        event(&mut t, turn(actor, false));
        event(&mut t, shot(actor, target, shell, 1));
        assert_eq!(t.turn, None);
        event(&mut t, turn("player", false));
        assert_eq!(t.turn, Some(Turn::Player));
    }
}

#[test]
fn ordered_items_follow_use_and_theft() {
    let mut t = GameTracker::new();
    let mut m = load("new_round", 1, 1);
    m["items"] = json!({
        "player":{"beer":1,"inverter":1},"dealer":{"handsaw":2},
        "order":{"player":["inverter","beer"],"dealer":["handsaw","handsaw"]}
    });
    event(&mut t, m);
    assert_eq!(t.player_order.as_deref().unwrap(), ["inverter", "beer"]);
    assert_eq!(t.enemy_order.as_deref().unwrap(), ["handsaw", "handsaw"]);
    event(&mut t, item("dealer", "handsaw", false));
    event(&mut t, item("dealer", "inverter", true));
    assert_eq!(t.player_order.as_deref().unwrap(), ["beer"]);
    assert_eq!(t.enemy_order.as_deref().unwrap(), ["handsaw"]);
}

#[test]
fn old_mod_can_omit_item_order() {
    let mut t = GameTracker::new();
    let mut m = load("new_round", 1, 1);
    m["items"]["player"]["beer"] = json!(1);
    event(&mut t, m);
    assert_eq!(t.player_order, None);
}

#[test]
fn adrenaline_holds_through_stolen_phone_result() {
    let mut t = GameTracker::new();
    t.enemy_items[2] = 1;
    event(&mut t, item("player", "adrenaline", false));
    assert!(t.stealing_since.is_some());
    event(&mut t, item("player", "burner phone", true));
    assert_eq!(t.awaiting_ev, Some("phone"));
    event(&mut t, json!({"ev":"phone","slot":1,"shell":"live"}));
    assert_eq!(t.stealing_since, None);
}

#[test]
fn beer_holds_until_eject_even_when_stolen() {
    for stolen in [false, true] {
        let mut t = GameTracker::new();
        event(&mut t, load("new_round", 1, 1));
        if stolen {
            t.enemy_items[7] = 1;
            event(&mut t, item("player", "adrenaline", false));
        } else {
            t.player_items[7] = 1;
        }
        event(&mut t, item("player", "beer", stolen));
        assert!(t.stealing_since.is_some());
        assert_eq!(t.awaiting_ev, Some("eject"));
        event(&mut t, eject("player", "blank"));
        assert_eq!(t.stealing_since, None);
    }
}

#[test]
fn noop_glass_and_phone_followups_reschedule_solving() {
    for (name, blank, observation) in [
        ("magnifying glass", 1, json!({"ev":"glass","shell":"live"})),
        (
            "burner phone",
            0,
            json!({"ev":"phone","slot":null,"shell":null}),
        ),
    ] {
        let (mut ctl, _) = controller();
        let mut m = load("new_round", 1, blank);
        m["items"]["player"][name] = json!(1);
        ctl.on_live_event(m, 100.);
        if blank != 0 {
            ctl.tracker.shell_sequence[0] = LIVE;
        }
        ctl.on_live_event(item("player", name, false), 101.);
        assert!(ctl.tracker.stealing_since.is_some());
        let ver = ctl.state_ver;
        let shell_sequence = ctl.tracker.shell_sequence.clone();
        ctl.ai_due = None;
        ctl.on_live_event(observation, 102.);
        assert_eq!(ctl.tracker.stealing_since, None);
        assert_eq!(ctl.tracker.shell_sequence, shell_sequence);
        assert_eq!(ctl.state_ver, ver + 1);
        assert_eq!(ctl.ai_due, Some(102.35));
    }
}

#[test]
fn dealer_phone_belief_shifts_as_shells_leave() {
    let mut t = GameTracker::new();
    event(&mut t, load("new_round", 2, 2));
    event(&mut t, item("dealer", "burner phone", false));
    let third = 1. / 3.;
    assert_eq!(t.dealer_phones, [(0, 4)]);
    assert_eq!(
        t.dealer_phone_belief(),
        [BTreeMap::from([
            (Some(1), third),
            (Some(2), third),
            (Some(3), third),
        ])]
    );
    for _ in 0..2 {
        event(&mut t, shot("dealer", "self", "blank", 1));
    }
    assert_eq!(
        t.dealer_phone_belief(),
        [BTreeMap::from([
            (None, third),
            (Some(0), third),
            (Some(1), third),
        ])]
    );
}

#[test]
fn dealer_phone_is_ignored_on_last_shell() {
    let mut t = GameTracker::new();
    event(&mut t, load("new_round", 1, 0));
    event(&mut t, item("dealer", "burner phone", false));
    assert!(t.dealer_phones.is_empty());
    assert!(t.dealer_phone_belief().is_empty());
}

#[test]
fn stall_watchdog_logs_long_pause() {
    let (mut ctl, _) = controller();
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    fs::create_dir_all(&target).unwrap();
    let path = target.join(format!("test-stall-{}.jsonl", std::process::id()));
    ctl.log_path = Some(path.clone());
    ctl.check_stall(100.);
    ctl.check_stall(100.04);
    assert!(!path.exists());
    ctl.check_stall(103.54);
    let text = fs::read_to_string(&path).unwrap();
    fs::remove_file(path).unwrap();
    assert_eq!(text.lines().count(), 1);
    let rec: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(rec["kind"], "stall");
    assert_eq!(rec["secs"], 3.5);
}

#[test]
fn saw_carries_after_final_beer_but_not_after_shot() {
    for fired in [false, true] {
        let mut t = GameTracker::new();
        event(
            &mut t,
            load("new_round", i32::from(fired), i32::from(!fired)),
        );
        event(&mut t, item("player", "handsaw", false));
        assert!(t.saw_active);
        if fired {
            event(&mut t, shot("player", "opponent", "live", 2));
        } else {
            event(&mut t, item("player", "beer", false));
            event(&mut t, eject("player", "blank"));
        }
        event(&mut t, load("reload", 2, 3));
        assert_eq!(t.saw_active, !fired);
    }
}

#[test]
fn sync_does_not_override_turn() {
    let mut t = GameTracker::new();
    event(&mut t, load("new_round", 1, 1));
    t.turn = Some(Turn::Player);
    event(
        &mut t,
        json!({"ev":"sync","turn":"dealer","hp":[4,4],"left":2}),
    );
    assert_eq!(t.turn, Some(Turn::Player));
}

#[test]
fn sequence_gap_marks_desync() {
    let mut t = GameTracker::new();
    event(&mut t, json!({"ev":"hello","mode":"endless","seq":1}));
    event(&mut t, load("new_round", 1, 1));
    event(&mut t, json!({"ev":"turn","who":"player","seq":2}));
    event(&mut t, json!({"ev":"turn","who":"player","seq":5}));
    assert!(t.desync);
}

#[test]
fn player_eject_after_dealer_named_resync_gives_player_turn() {
    let mut t = GameTracker::new();
    event(&mut t, json!({"ev":"hello","mode":"endless","seq":1}));
    let mut m = load("resync", 2, 3);
    m["first_turn"] = json!("dealer");
    m["seq"] = json!(2);
    event(&mut t, m);
    let mut m = eject("player", "live");
    m["seq"] = json!(3);
    event(&mut t, m);
    assert_eq!(t.turn, Some(Turn::Player));
}

#[test]
fn probe_snapshots_reconcile_cuffs_and_previous_cigarettes() {
    let mut t = GameTracker::new();
    let mut m = load("resync", 2, 1);
    m["dealer_cuff"] = json!(1);
    m["prev_cigs"] = json!(1);
    event(&mut t, m);
    assert_eq!((t.cuff_state, t.dealer_prev_cigs), (1, Some(1)));
    event(
        &mut t,
        json!({"ev":"sync","left":3,"dealer_cuff":2,"prev_cigs":0}),
    );
    assert_eq!((t.cuff_state, t.dealer_prev_cigs), (2, Some(0)));
    event(&mut t, load("reload", 2, 1));
    assert_eq!((t.cuff_state, t.dealer_prev_cigs), (0, None));
}

#[test]
fn cashout_score_resets_on_next_run() {
    let (mut ctl, _) = controller();
    ctl.tracker.rounds_won = 18;
    ctl.on_auto_event(
        json!({"ev":"cashed_out","score":1_162_752,"target":1_000_000}),
        100.,
    );
    assert_eq!(
        (ctl.score, ctl.tracker.rounds_won, ctl.cashed),
        (1_162_752, 0, true)
    );
    ctl.track_run(&json!({"ev":"load","kind":"new_round"}), 101.);
    assert_eq!((ctl.score, ctl.cashed), (0, false));
}

#[test]
fn clean_and_send_typeable_bot_name() {
    assert_eq!(clean_name("bbmisk"), "BBMISK");
    assert_eq!(clean_name("Dealer Two 2!"), "DEALER");
    assert_eq!(clean_name("123"), "");
    let (mut ctl, link) = controller();
    ctl.set_name("neo", 100.);
    ctl.set_name("42", 101.);
    assert_eq!(ctl.bot_name, "NEO");
    assert_eq!(
        *link.0.lock().unwrap(),
        [json!({"cmd":"name","name":"NEO"})]
    );
}
