use crate::eta::{eta_seconds, win_chance, P_MODEL};

#[test]
fn reached_and_never() {
    assert_eq!(
        eta_seconds(1_200_000, 0, 1_000_000, 0.9, 150., 60., 40000.),
        Some(0.)
    );
    assert_eq!(eta_seconds(0, 0, 0, 0.9, 150., 60., 40000.), None);
}

#[test]
fn certain_wins_are_just_kill_time() {
    assert_eq!(
        eta_seconds(0, 0, 1_000_000, 1., 100., 60., 40000.),
        Some(1800.)
    );
    assert_eq!(
        eta_seconds(640_000, 2, 1_000_000, 1., 100., 60., 40000.),
        Some(100.)
    );
}

#[test]
fn one_kill_left_matches_hand_formula() {
    let (p, tk, tr) = (0.9_f64, 100., 60.);
    let q0 = p.powi(18);
    let scratch = (tk * (1. - q0) / (1. - p) + tr * (1. - q0)) / q0;
    let want = tk + (1. - p) * (tr + scratch);
    let actual = eta_seconds(640_000, 2, 1_000_000, p, tk, tr, 40000.).unwrap();
    assert!((actual - want).abs() < 1e-9);
}

#[test]
fn progress_reduces_eta() {
    let eta = |score, kills| eta_seconds(score, kills, 1_000_000, 0.9, 150., 60., 40000.).unwrap();
    assert!(eta(0, 0) > eta(80_000, 0));
    assert!(eta(80_000, 0) > eta(320_000, 1));
}

#[test]
fn win_chance_blends_toward_record() {
    assert!((win_chance(0, 0) - P_MODEL).abs() < 1e-12);
    assert!(win_chance(76, 12) < P_MODEL);
}
