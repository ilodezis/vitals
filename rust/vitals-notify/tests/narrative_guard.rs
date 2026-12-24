//! `narrative_guard` — the brief's LLM paragraph checked against its own numbers.
//! Ported from `tests/test_narrative_guard.py`.

use serde_json::{json, Value};
use vitals_notify::narrative_guard::{contradictions, is_clean};

fn real_garmin() -> Value {
    json!({
        "hrv_avg": 34,
        "body_battery_high": 85,
        "body_battery_low": 25,
        "sleep_score": 93,
        "resting_hr": 65,
        "baseline": {
            "hrv_avg": 31.1,
            "body_battery_high": 63.6,
            "sleep_score": 81.3,
            "resting_hr": 69.6,
        }
    })
}

const REAL_TEXT: &str = "Сегодня день после тренировки, но организм не успел восстановиться: HRV ниже нормы, а Body Battery упала до 25. Сегодня стоит сделать акцент на восстановление: легкая активность или полный отдых, и следить за питанием.";

#[test]
fn real_case_flags_hrv_and_body_battery_only() {
    let garmin = real_garmin();
    let items = contradictions(REAL_TEXT, &garmin);
    assert_eq!(items.len(), 2, "{items:?}");
    assert!(items.iter().any(|item| item.starts_with("HRV")));
    assert!(items
        .iter()
        .any(|item| item.starts_with("body_battery_high")));
    let joined = items.join(" ");
    assert!(!joined.contains("sleep"));
    assert!(!joined.contains("resting"));
    assert!(!is_clean(REAL_TEXT, &garmin));
}

#[test]
fn truthful_text_with_same_numbers_is_clean() {
    let garmin = real_garmin();
    let text = "HRV выше нормы, сон отличный, пульс покоя ниже обычного";
    assert!(contradictions(text, &garmin).is_empty());
    assert!(is_clean(text, &garmin));
}

#[test]
fn down_claim_is_fine_when_value_is_below_baseline() {
    let garmin = json!({"hrv_avg": 30, "baseline": {"hrv_avg": 31.1}});
    assert!(contradictions("HRV просел на этой неделе", &garmin).is_empty());
    assert!(contradictions("ВСР снизилась", &garmin).is_empty());
}

#[test]
fn down_claim_with_value_at_or_above_baseline_is_flagged() {
    let garmin = json!({"hrv_avg": 31.1, "baseline": {"hrv_avg": 31.1}});
    let items = contradictions("HRV просел", &garmin);
    assert_eq!(items.len(), 1);
    assert!(items[0].starts_with("HRV"));
}

#[test]
fn spo2_comparative_claim_without_baseline_is_flagged() {
    let garmin = json!({"spo2_lowest": 92, "baseline": {}});
    let items = contradictions("SpO2 ниже нормы за ночь", &garmin);
    assert_eq!(items.len(), 1);
    assert!(items[0].contains("spo2_lowest"));
    assert!(items[0].contains("no baseline"));
}

#[test]
fn missing_baseline_block_entirely_flags_comparative_claim() {
    let garmin = json!({"sleep_score": 70});
    assert_eq!(contradictions("Сон хуже обычного", &garmin).len(), 1);
}

#[test]
fn text_without_any_metric_is_clean() {
    let garmin = real_garmin();
    assert!(contradictions("Сегодня хороший день, отдыхай и пей воду.", &garmin).is_empty());
    assert!(contradictions("", &garmin).is_empty());
}

#[test]
fn mixed_clauses_judge_each_clause_on_its_own() {
    let garmin = json!({
        "hrv_avg": 30,
        "sleep_score": 93,
        "baseline": {"hrv_avg": 31.1, "sleep_score": 81.3}
    });
    assert!(contradictions("сон хороший, но HRV просел", &garmin).is_empty());
}

#[test]
fn up_claim_with_value_below_baseline_is_flagged() {
    let garmin = json!({"resting_hr": 65, "baseline": {"resting_hr": 69.6}});
    let items = contradictions("Пульс покоя вырос", &garmin);
    assert_eq!(items.len(), 1);
    assert!(items[0].starts_with("resting HR"));
}

#[test]
fn yo_and_ye_are_treated_the_same() {
    let garmin = json!({"resting_hr": 65, "baseline": {"resting_hr": 69.6}});
    assert!(contradictions("Пульс покоя снижён", &garmin).is_empty());
    let garmin_high = json!({"resting_hr": 75, "baseline": {"resting_hr": 69.6}});
    assert_eq!(contradictions("Пульс покоя снижен", &garmin_high).len(), 1);
}

#[test]
fn negated_comparison_is_not_a_claim() {
    let garmin = json!({"hrv_avg": 34, "baseline": {"hrv_avg": 31.1}});
    assert!(contradictions("HRV не ниже нормы", &garmin).is_empty());
}

#[test]
fn body_battery_quoting_low_value_is_flagged_without_direction_word() {
    let garmin = real_garmin();
    let items = contradictions("Body Battery 25 с утра", &garmin);
    assert_eq!(items.len(), 1);
    assert!(items[0].contains("body_battery_low"));
}

#[test]
fn body_battery_quoting_high_value_is_not_flagged() {
    let garmin = real_garmin();
    assert!(contradictions("Body Battery 85 с утра", &garmin).is_empty());
}

#[test]
fn conjunction_splits_two_metrics_into_separate_clauses() {
    let garmin = real_garmin();
    assert!(contradictions("HRV и пульс покоя ниже нормы", &garmin).is_empty());
}

#[test]
fn missing_value_is_not_flagged_when_baseline_exists() {
    let garmin = json!({"baseline": {"hrv_avg": 31.1}});
    assert!(contradictions("HRV выше нормы", &garmin).is_empty());
}

#[test]
fn mixed_directions_in_one_clause_are_ambiguous_and_skipped() {
    let garmin = json!({"hrv_avg": 34, "baseline": {"hrv_avg": 31.1}});
    assert!(contradictions("HRV ниже-выше", &garmin).is_empty());
}

#[test]
fn body_battery_range_mentioning_both_low_and_high_is_clean() {
    let garmin = real_garmin();
    assert!(contradictions("Body Battery выросла с 25 до 85", &garmin).is_empty());
}

#[test]
fn non_resting_pulse_and_non_metric_adjectives_are_not_flagged() {
    let garmin = real_garmin();
    assert!(contradictions("Пульс на тренировке был высоким", &garmin).is_empty());
    assert!(contradictions("Сон высокого качества", &garmin).is_empty());
}
