use jiff::civil::Date;
use jiff::ToSpan;
use vitals_core::progression::{
    evaluate_progression, ProgressionConfig, SessionResult, ADVANCE, DELOAD, DOUBLE_PROGRESSION,
    HOLD, LINEAR,
};

fn start() -> Date {
    Date::constant(2026, 5, 1)
}

fn sessions(specs: Vec<(f64, Vec<i32>)>) -> Vec<SessionResult> {
    specs
        .into_iter()
        .enumerate()
        .map(|(i, (w, r))| SessionResult {
            on_date: start().checked_add((i as i64 * 3).days()).unwrap(),
            weight_kg: w,
            reps: r,
        })
        .collect()
}

fn cfg(
    scheme: &str,
    rep_min: i32,
    rep_max: i32,
    increment: f64,
    stop_after: i32,
) -> ProgressionConfig {
    ProgressionConfig {
        scheme: scheme.to_string(),
        rep_min,
        rep_max,
        increment_kg: increment,
        deload_factor: 0.9,
        stop_after_failures: stop_after,
    }
}

#[test]
fn no_history_returns_none() {
    assert!(evaluate_progression(&[], &ProgressionConfig::default()).is_none());
    let s = vec![SessionResult {
        on_date: start(),
        weight_kg: 80.0,
        reps: vec![],
    }];
    assert!(evaluate_progression(&s, &ProgressionConfig::default()).is_none());
}

#[test]
fn double_progression_advance_when_all_sets_hit_top() {
    let c = cfg(DOUBLE_PROGRESSION, 8, 12, 2.5, 2);
    let s = sessions(vec![(80.0, vec![12, 12, 12])]);
    let v = evaluate_progression(&s, &c).unwrap();
    assert_eq!(v.status, ADVANCE);
    assert_eq!(v.signal, "🟢");
    assert_eq!(v.suggested_weight_kg, Some(82.5));
    assert_eq!(v.current_weight_kg, Some(80.0));
}

#[test]
fn double_progression_holds_when_a_set_misses_top() {
    let c = cfg(DOUBLE_PROGRESSION, 8, 12, 2.5, 2);
    let s = sessions(vec![(80.0, vec![12, 11, 10])]);
    let v = evaluate_progression(&s, &c).unwrap();
    assert_eq!(v.status, HOLD);
    assert_eq!(v.signal, "🟡");
    assert_eq!(v.suggested_weight_kg, Some(80.0));
}

#[test]
fn deload_after_consecutive_failures() {
    let c = cfg(DOUBLE_PROGRESSION, 8, 12, 2.5, 2);
    let s = sessions(vec![
        (80.0, vec![10, 9, 8]),
        (80.0, vec![7, 7]),
        (80.0, vec![6, 5]),
    ]);
    let v = evaluate_progression(&s, &c).unwrap();
    assert_eq!(v.status, DELOAD);
    assert_eq!(v.signal, "🔴");
    assert_eq!(v.suggested_weight_kg, Some(72.5));
    assert_eq!(
        v.message,
        "2 сессии подряд ниже 8 повт. — снизить вес ~10% до 72.5 кг."
    );
}

#[test]
fn single_failure_does_not_deload() {
    let c = cfg(DOUBLE_PROGRESSION, 8, 12, 2.5, 2);
    let s = sessions(vec![(80.0, vec![12, 12, 12]), (80.0, vec![7, 7])]);
    let v = evaluate_progression(&s, &c).unwrap();
    assert_ne!(v.status, DELOAD);
}

#[test]
fn linear_advances_when_target_met() {
    let c = cfg(LINEAR, 5, 5, 2.5, 2);
    let s = sessions(vec![(100.0, vec![5, 5, 5])]);
    let v = evaluate_progression(&s, &c).unwrap();
    assert_eq!(v.status, ADVANCE);
    assert_eq!(v.suggested_weight_kg, Some(102.5));
    assert_eq!(v.message, "Цель 5 повт. взята — +2.5 кг до 102.5 кг.");
}

#[test]
fn linear_holds_when_below_target_but_not_deload_streak() {
    let c = cfg(LINEAR, 5, 5, 2.5, 3);
    let s = sessions(vec![(100.0, vec![5, 5]), (100.0, vec![4, 4])]);
    let v = evaluate_progression(&s, &c).unwrap();
    assert_eq!(v.status, HOLD);
    assert_eq!(v.message, "Держим 100 кг до 5 повт. во всех сетах.");
}

#[test]
fn recovery_after_failure_breaks_streak() {
    let c = cfg(DOUBLE_PROGRESSION, 8, 12, 2.5, 2);
    let s = sessions(vec![(80.0, vec![7, 7]), (80.0, vec![12, 12, 12])]);
    let v = evaluate_progression(&s, &c).unwrap();
    assert_eq!(v.status, ADVANCE);
    assert_eq!(
        v.message,
        "Верх диапазона (12 повт.) взят во всех сетах — +2.5 кг до 82.5 кг."
    );
}

#[test]
fn hold_message_exact() {
    let c = cfg(DOUBLE_PROGRESSION, 8, 12, 2.5, 2);
    let s = sessions(vec![(80.0, vec![12, 11, 10])]);
    let v = evaluate_progression(&s, &c).unwrap();
    assert_eq!(
        v.message,
        "Добираем повторы к 12 на 80 кг (сейчас минимум 10)."
    );
}
