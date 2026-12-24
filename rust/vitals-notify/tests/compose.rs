//! Deterministic message composition: header, environment, yesterday, weight,
//! protocol stripping, night-pending/empty-day guards and formatting helpers.
//! Ported from pure cases in `tests/test_daily_brief.py`, `tests/test_brief_environment.py`
//! and the compose section of `vitals/services/proactive/compose.py`.

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::timeutils::today_local;
use vitals_notify::compose::{
    drop_unscored_night, duration_text, environment_block, format_decimal, header_blocks,
    is_empty_day, night_pending, norm_side, num_text, render, strip_protocol, weight_age_suffix,
    yesterday_block, Block, KIND_ENVIRONMENT, KIND_GARMIN, KIND_WEIGHT, LINE_NIGHT_PENDING,
};

fn day(y: i16, m: i8, d: i8) -> Date {
    Date::new(y, m, d).expect("valid date")
}

fn thresholds() -> Value {
    json!({"co2_warn": 1000, "co2_bad": 1400, "temp_sleep_min": 17, "temp_sleep_max": 20})
}

fn env(median: f64, above_warn: f64, temp_mean: f64, baseline: Option<f64>) -> Value {
    json!({
        "co2": {"median": median, "minutes_above_warn": above_warn},
        "temperature": {"mean": temp_mean},
        "thresholds": thresholds(),
        "baseline": baseline.map(|usual| json!({"co2_median": usual}))
    })
}

fn norm_header(hrv_avg: f64) -> String {
    let ctx = json!({
        "garmin": {
            "hrv_avg": hrv_avg,
            "baseline": {"hrv_avg": 60.0},
            "baseline_sd": {"hrv_avg": 4.0}
        }
    });
    render(&header_blocks(&ctx))
}

#[test]
fn header_numbers_match_the_database() {
    let ctx = json!({
        "garmin": {
            "sleep_score": 80,
            "hrv_avg": 61,
            "resting_hr": 52,
            "body_battery_high": 84
        }
    });
    let blocks = header_blocks(&ctx);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].kind, KIND_GARMIN);
    assert_eq!(
        blocks[0].text,
        "Сон 80 · HRV 61 · Пульс покоя 52 · Body Battery 84"
    );
}

#[test]
fn header_carries_his_own_norm_only_when_today_is_off_it() {
    let ctx = json!({
        "garmin": {
            "sleep_score": 80,
            "hrv_avg": 61,
            "resting_hr": 52,
            "body_battery_high": 84,
            "baseline": {
                "sleep_score": 85,
                "hrv_avg": 61,
                "resting_hr": 52,
                "body_battery_high": 84
            },
            "baseline_sd": {
                "sleep_score": 2.0,
                "resting_hr": 1.0,
                "body_battery_high": 10.0
            }
        }
    });
    let text = render(&header_blocks(&ctx));
    assert!(text.contains("Сон 80 (ниже нормы 85)"));
    assert!(text.contains("Пульс покоя 52"));
    assert!(!text.contains("Пульс покоя 52 ("));
    assert!(!text.contains("HRV 61 ("));
}

#[test]
fn no_norm_label_without_a_spread_even_when_far_off() {
    let mut ctx = json!({"garmin": {"sleep_score": 60, "baseline": {"sleep_score": 85}}});
    assert!(!render(&header_blocks(&ctx)).contains("норма"));
    ctx["garmin"]["baseline_sd"] = json!({"sleep_score": 0.0});
    assert!(!render(&header_blocks(&ctx)).contains("норма"));
}

#[test]
fn norm_label_is_decided_by_standard_deviations_not_percent() {
    assert!(!norm_header(63.2).contains("норма"));
    assert!(norm_header(64.8).contains("HRV 64.8 (выше нормы 60)"));
    assert!(norm_header(55.2).contains("HRV 55.2 (ниже нормы 60)"));
}

#[test]
fn a_tight_metric_is_labelled_on_a_small_percentage() {
    let header = |resting_hr: f64| {
        let ctx = json!({
            "garmin": {
                "resting_hr": resting_hr,
                "baseline": {"resting_hr": 52.0},
                "baseline_sd": {"resting_hr": 1.5}
            }
        });
        render(&header_blocks(&ctx))
    };
    assert!(header(50.0).contains("Пульс покоя 50 (ниже нормы 52)"));
    assert!(header(54.0).contains("Пульс покоя 54 (выше нормы 52)"));
    assert!(!header(53.0).contains("норма"));
}

#[test]
fn the_header_says_how_long_and_when_he_slept() {
    let ctx = json!({
        "garmin": {
            "sleep_score": 84,
            "sleep_seconds": 7 * 3600 + 42 * 60,
            "sleep_start": "2026-07-26T00:58:00",
            "sleep_end": "2026-07-26T08:40:00",
            "resting_hr": 52
        }
    });
    let text = render(&header_blocks(&ctx));
    assert!(
        text.starts_with("Сон 84, 7 ч 42 мин (00:58–08:40) · Пульс покоя 52"),
        "{text}"
    );
}

#[test]
fn sleep_without_a_score_still_gets_its_hours() {
    let blocks = header_blocks(&json!({"garmin": {"sleep_seconds": 6 * 3600, "resting_hr": 55}}));
    assert_eq!(blocks[0].text, "Сон 6 ч · Пульс покоя 55");
}

#[test]
fn night_pending_header_shows_the_pending_line() {
    let ctx = json!({
        "garmin": {
            "date": "2026-07-26",
            "night_pending": true,
            "sleep_score": null,
            "hrv_avg": null,
            "resting_hr": null,
            "body_battery_high": null
        }
    });
    let blocks = header_blocks(&ctx);
    assert_eq!(blocks[0].kind, KIND_GARMIN);
    assert_eq!(blocks[0].text, LINE_NIGHT_PENDING);
}

#[test]
fn a_stuffy_night_reads_against_his_own_nights() {
    let block = environment_block(Some(&env(1180.0, 190.0, 19.0, Some(850.0)))).expect("block");
    assert_eq!(block.kind, KIND_ENVIRONMENT);
    assert_eq!(
        block.text,
        "Спальня ночью: CO₂ выше 1000 — 3 ч 10 мин, медиана 1180 (обычно 850) · 19 °C"
    );
}

#[test]
fn a_median_well_above_his_norm_is_a_line_even_under_the_warn_line() {
    let block = environment_block(Some(&env(900.0, 0.0, 19.0, Some(650.0)))).expect("block");
    assert_eq!(
        block.text,
        "Спальня ночью: CO₂ медиана 900 (обычно 650) · 19 °C"
    );
}

#[test]
fn a_warm_room_is_named_against_his_sleeping_range() {
    let block = environment_block(Some(&env(700.0, 0.0, 23.5, None))).expect("block");
    assert_eq!(
        block.text,
        "Спальня ночью: CO₂ медиана 700 · 23,5 °C — выше твоих 17–20"
    );
}

#[test]
fn a_cold_room_is_named_below_his_sleeping_range() {
    let block = environment_block(Some(&env(700.0, 0.0, 15.0, None))).expect("block");
    assert_eq!(
        block.text,
        "Спальня ночью: CO₂ медиана 700 · 15 °C — ниже твоих 17–20"
    );
}

#[test]
fn an_ordinary_night_still_prints_its_plain_numbers() {
    let mut night = env(720.0, 0.0, 19.4, Some(700.0));
    night["humidity"] = json!({"mean": 46.6});
    let block = environment_block(Some(&night)).expect("block");
    assert_eq!(
        block.text,
        "Спальня ночью: CO₂ медиана 720 · 19,4 °C · влажность 47%"
    );
}

#[test]
fn no_night_prints_nothing() {
    assert!(environment_block(None).is_none());
    assert!(environment_block(Some(&json!({}))).is_none());
    assert!(environment_block(Some(&Value::Null)).is_none());
}

#[test]
fn the_line_sits_between_recovery_and_weight() {
    let ctx = json!({
        "garmin": {"sleep_score": 80},
        "environment": env(700.0, 0.0, 23.5, None),
        "weight": {"latest_kg": 88.0}
    });
    let kinds: Vec<String> = header_blocks(&ctx)
        .into_iter()
        .map(|block| block.kind)
        .collect();
    assert_eq!(kinds, vec![KIND_GARMIN, KIND_ENVIRONMENT, KIND_WEIGHT]);
}

#[test]
fn the_header_reports_yesterday_as_the_watch_finally_had_it() {
    let block = yesterday_block(Some(&json!({
        "steps": 5024,
        "active_calories": 1036,
        "intensity_minutes": 12,
        "evening_steps": 3466
    })))
    .expect("block");
    assert_eq!(
        block.text,
        "Вчера: 5024 шагов · 1036 ккал актив · 12 мин интенсивности (вечером было 3466)"
    );

    let ctx = json!({
        "yesterday": {
            "steps": 5024,
            "active_calories": 1036,
            "intensity_minutes": 12,
            "evening_steps": 3466
        },
        "weight": {"latest_kg": 88.0}
    });
    let text = render(&header_blocks(&ctx));
    assert!(text.find("Вчера:").expect("yesterday") < text.find("Вес 88").expect("weight"));
}

#[test]
fn a_recap_that_was_right_is_not_called_short() {
    let block =
        yesterday_block(Some(&json!({"steps": 5100, "evening_steps": 5000}))).expect("block");
    assert_eq!(block.text, "Вчера: 5100 шагов");
}

#[test]
fn yesterday_block_edge_cases() {
    assert!(yesterday_block(None).is_none());
    assert!(yesterday_block(Some(&json!({}))).is_none());
    assert!(yesterday_block(Some(&json!({"steps": null, "active_calories": null}))).is_none());
    let block = yesterday_block(Some(
        &json!({"steps": 0, "active_calories": 10, "intensity_minutes": 0}),
    ))
    .expect("block");
    assert_eq!(block.text, "Вчера: 0 шагов · 10 ккал актив");
}

#[test]
fn a_weight_that_is_not_todays_says_how_old_it_is() {
    let d = day(2026, 11, 29);
    assert_eq!(weight_age_suffix(Some("2026-11-29"), Some(d)), "");
    assert_eq!(weight_age_suffix(Some("2026-11-28"), Some(d)), " (вчера)");
    assert_eq!(
        weight_age_suffix(Some("2026-11-22"), Some(d)),
        " (7 дн назад)"
    );
    assert_eq!(weight_age_suffix(None, Some(d)), "");
    assert_eq!(weight_age_suffix(Some("not-a-date"), Some(d)), "");
}

#[test]
fn the_brief_header_dates_a_stale_weight() {
    let old = (today_local() - 7.days()).strftime("%Y-%m-%d").to_string();
    let text = render(&header_blocks(&json!({
        "weight": {"latest_kg": 97.4, "latest_date": old}
    })));
    assert!(text.contains("97.4"));
    assert!(text.contains("дн назад"));
}

#[test]
fn weight_trend_and_noise_marker() {
    let clean = render(&header_blocks(&json!({
        "weight": {"trend_kg_per_week": 0.42}
    })));
    assert_eq!(clean, "тренд +0.42 кг/нед");

    let noisy = render(&header_blocks(&json!({
        "weight": {
            "latest_kg": 88.0,
            "trend_kg_per_week": -0.3,
            "noise_markers": [{"reason": " загрузка креатином "}]
        }
    })));
    assert_eq!(
        noisy,
        "Вес 88 кг · тренд -0.30 кг/нед\n⚠️ тренд зашумлён: загрузка креатином"
    );

    let bare = render(&header_blocks(&json!({
        "weight": {"trend_kg_per_week": 0.1, "noise_markers": [{"direction": "up"}]}
    })));
    assert_eq!(bare, "тренд +0.10 кг/нед\n⚠️ тренд зашумлён");
}

#[test]
fn protocol_is_removed_from_secondary_context_surfaces() {
    let stripped = strip_protocol(&json!({
        "glp1": {"drug": "private"},
        "hrt": {"cycle": "private"},
        "coverage": {"glp1": {}, "hrt": {}, "weight": {}},
        "alerts": [
            {"domain": "hrt", "message": "private"},
            {"domain": "labs", "message": "visible"}
        ],
        "timeline": [
            {"domain": "glp1", "title": "private"},
            {"domain": "timeline", "title": "visible"}
        ],
        "milestones": [
            {"domain": "hrt", "name": "private"},
            {"domain": "weight", "name": "visible"}
        ]
    }));

    assert_eq!(stripped["coverage"], json!({"weight": {}}));
    assert_eq!(
        stripped["alerts"],
        json!([{"domain": "labs", "message": "visible"}])
    );
    assert_eq!(
        stripped["timeline"],
        json!([{"domain": "timeline", "title": "visible"}])
    );
    assert_eq!(
        stripped["milestones"],
        json!([{"domain": "weight", "name": "visible"}])
    );
    assert!(stripped.get("glp1").is_none());
    assert!(stripped.get("hrt").is_none());
    assert!(stripped.get("supplements").is_none());
}

#[test]
fn protocol_only_secondary_lists_become_null_but_milestones_stay_a_list() {
    let stripped = strip_protocol(&json!({
        "alerts": [{"domain": "hrt", "message": "private"}],
        "timeline": [{"domain": "glp1"}],
        "milestones": [{"domain": "supplements"}]
    }));
    assert_eq!(stripped["alerts"], Value::Null);
    assert_eq!(stripped["timeline"], Value::Null);
    assert_eq!(stripped["milestones"], json!([]));
}

#[test]
fn is_empty_day_rules() {
    let d = day(2026, 7, 26);
    assert!(!is_empty_day(
        &json!({"garmin": {"date": "2026-07-26", "sleep_score": 80}}),
        d,
        false
    ));
    assert!(is_empty_day(
        &json!({"garmin": {"date": "2026-07-20", "sleep_score": 80}}),
        d,
        false
    ));
    assert!(is_empty_day(
        &json!({"garmin": {"date": "2026-07-26", "steps": 200}}),
        d,
        false
    ));
    assert!(!is_empty_day(
        &json!({"weight": {"latest_kg": 88.0, "latest_date": "2026-07-26"}}),
        d,
        false
    ));
    assert!(is_empty_day(
        &json!({"weight": {"latest_kg": 88.0, "latest_date": "2026-04-27"}}),
        d,
        false
    ));
    assert!(!is_empty_day(
        &json!({"hevy": {"total_workouts": 1}}),
        d,
        false
    ));
    assert!(is_empty_day(
        &json!({"hevy": {"total_workouts": 0}}),
        d,
        false
    ));
    assert!(!is_empty_day(&json!({}), d, true));
    assert!(!is_empty_day(
        &json!({"signals": [{"key": "fatigue", "value_num": 4}]}),
        d,
        false
    ));
    assert!(is_empty_day(&json!({"signals": []}), d, false));
    assert!(is_empty_day(&json!({}), d, false));
}

#[test]
fn night_pending_and_drop_unscored_night() {
    let d = day(2026, 7, 26);
    let mid_night = json!({
        "garmin": {
            "date": "2026-07-26",
            "resting_hr": 68,
            "body_battery_high": 24,
            "advice": "rest",
            "sleep_score": null,
            "sleep_seconds": null,
            "sleep_end": null
        }
    });
    assert!(night_pending(&mid_night, d));
    let dropped = drop_unscored_night(&mid_night);
    assert_eq!(dropped["garmin"]["night_pending"], json!(true));
    assert_eq!(dropped["garmin"]["date"], json!("2026-07-26"));
    assert_eq!(dropped["garmin"]["resting_hr"], Value::Null);
    assert_eq!(dropped["garmin"]["body_battery_high"], Value::Null);
    assert_eq!(dropped["garmin"]["advice"], Value::Null);
    assert_eq!(dropped["garmin"]["hrv_avg"], Value::Null);
    let text = render(&header_blocks(&dropped));
    assert_eq!(text, LINE_NIGHT_PENDING);
    assert!(!text.contains("Body Battery"));
    assert!(!text.contains("Пульс покоя"));

    let scored = json!({"garmin": {"date": "2026-07-26", "sleep_score": 80}});
    assert!(!night_pending(&scored, d));
    let stale = json!({"garmin": {"date": "2026-07-25", "resting_hr": 52}});
    assert!(!night_pending(&stale, d));
    let scored_by_seconds = json!({"garmin": {"date": "2026-07-26", "sleep_seconds": 0}});
    assert!(!night_pending(&scored_by_seconds, d));
}

#[test]
fn render_orders_priorities_and_drops_empty_blocks() {
    let blocks = vec![
        Block::new("b", " b ", 50),
        Block::new("a", "\n a \n", 10),
        Block::new("x", "   ", 20),
        Block::new("e", "", 30),
        Block::new("c", "c", 50),
    ];
    assert_eq!(render(&blocks), "a\n\nb\n\nc");
    assert_eq!(render(&[]), "");
}

#[test]
fn norm_side_corridor_and_spread_rules() {
    assert_eq!(norm_side(Some(64.8), Some(60.0), Some(4.0)), Some("above"));
    assert_eq!(norm_side(Some(63.2), Some(60.0), Some(4.0)), None);
    assert_eq!(norm_side(Some(55.2), Some(60.0), Some(4.0)), Some("below"));
    // Exactly one SD is inside the corridor.
    assert_eq!(norm_side(Some(64.0), Some(60.0), Some(4.0)), None);
    assert_eq!(norm_side(Some(56.0), Some(60.0), Some(4.0)), None);
    assert_eq!(norm_side(Some(70.0), Some(60.0), Some(0.0)), None);
    assert_eq!(norm_side(Some(70.0), None, Some(2.0)), None);
    assert_eq!(norm_side(None, Some(60.0), Some(2.0)), None);
    assert_eq!(norm_side(Some(70.0), Some(60.0), None), None);
}

#[test]
fn formatting_helpers() {
    assert_eq!(duration_text(190.0), "3 ч 10 мин");
    assert_eq!(duration_text(40.0), "40 мин");
    assert_eq!(duration_text(180.0), "3 ч");
    assert_eq!(duration_text(0.0), "0 мин");
    assert_eq!(format_decimal(23.5), "23,5");
    assert_eq!(format_decimal(21.0), "21");
    assert_eq!(format_decimal(19.4), "19,4");
    assert_eq!(num_text(&json!(86.0)), "86");
    assert_eq!(num_text(&json!(86.1)), "86.1");
    assert_eq!(num_text(&json!("86.0")), "86");
    assert_eq!(num_text(&json!("abc")), "abc");
    assert_eq!(num_text(&Value::Null), "");
}

#[test]
fn header_blocks_on_uses_explicit_date_and_rejects_future_dates() {
    let ctx = json!({
        "weight": {"latest_kg": 88.0, "latest_date": "2026-11-28"}
    });
    let text = render(&vitals_notify::compose::header_blocks_on(
        &ctx,
        Some(day(2026, 11, 29)),
    ));
    assert!(text.contains("(вчера)"), "{text}");

    let future = json!({
        "garmin": {"date": "2026-07-28", "sleep_score": 80}
    });
    assert!(is_empty_day(&future, day(2026, 7, 26), false));
}

#[test]
fn sleep_clock_and_weight_age_handle_year_boundary_and_offsets() {
    assert_eq!(
        weight_age_suffix(Some("2025-12-31"), Some(day(2026, 1, 1))),
        " (вчера)"
    );
    assert_eq!(
        weight_age_suffix(Some("2026-01-02"), Some(day(2026, 1, 1))),
        ""
    );
    let ctx = json!({
        "garmin": {
            "sleep_score": 80,
            "sleep_seconds": 7 * 3600,
            "sleep_start": "2026-01-01 23:45:00+02:00",
            "sleep_end": "2026-01-02"
        }
    });
    let text = render(&header_blocks(&ctx));
    assert!(text.contains("(23:45–00:00)"), "{text}");
}
