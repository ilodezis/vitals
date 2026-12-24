use jiff::civil::{Date, Time};
use serde_json::{json, Value};
use vitals_core::db::Db;
use vitals_settings::prefs::{
    as_time, bot_enabled, get_prefs, hhmm, in_quiet_hours, routine_today, sanitize, set_prefs,
    BUDGET_RANGE, CATEGORY_SKINCARE, DAY_END_MAX, DEFAULT_PREFS, NUDGE_CATEGORIES,
    PULSE_SECONDS_RANGE, SYNC_HOURS_RANGE, WEIGHT_EXPORT_MINUTES_RANGE, WEIGHT_MAX_AGE_DAYS_RANGE,
};

async fn test_conn() -> (Db, vitals_core::db::Conn) {
    let db = Db::connect_memory().await.unwrap();
    vitals_core::migrate::migrate(&db).await.unwrap();
    let conn = db.acquire().await.unwrap();
    (db, conn)
}

#[tokio::test]
async fn get_prefs_defaults_on_empty_db() {
    let (_db, mut conn) = test_conn().await;
    let stored = get_prefs(&mut conn).await.unwrap();
    assert_eq!(stored, *DEFAULT_PREFS);
    assert_eq!(stored["brief_time"], "11:00");
    assert_eq!(stored["evening_time"], "23:45");
    assert_eq!(stored["skincare_morning_time"], "10:30");
    assert_eq!(stored["skincare_evening_time"], "22:30");
    assert_eq!(stored["day_end"], "05:00");
    assert_eq!(stored["quiet_start"], "02:00");
    assert_eq!(stored["quiet_end"], "10:00");
    assert_eq!(stored["daily_budget"], 4);
    assert_eq!(stored["garmin_sync_hours"], 6);
    assert_eq!(stored["garmin_weight_export_minutes"], 15);
    assert_eq!(stored["garmin_weight_max_age_days"], 30);
    assert_eq!(stored["pulse_seconds"], 900);
    assert_eq!(stored["pulse_start_hour"], 8);
    assert_eq!(stored["pulse_end_hour"], 24);
    assert_eq!(stored["weekly_digest_enabled"], false);
    assert_eq!(stored["bot_enabled"], true);
    for c in NUDGE_CATEGORIES {
        assert_eq!(stored["nudges"][c], Value::Bool(true), "{c}");
    }
}

#[test]
fn sanitize_clamps_whatever_arrives() {
    let clean = sanitize(json!({
        "brief_time": "nonsense",
        "daily_budget": 9000,
        "garmin_sync_hours": 0,
        "garmin_weight_export_minutes": 1,
        "garmin_weight_max_age_days": 9000,
        "pulse_seconds": 5,
        "pulse_start_hour": 20,
        "pulse_end_hour": 20,
        "nudges": {"activity": false},
    }));
    assert_eq!(clean["brief_time"], DEFAULT_PREFS["brief_time"]);
    assert_eq!(clean["daily_budget"], BUDGET_RANGE.1);
    assert_eq!(clean["garmin_sync_hours"], SYNC_HOURS_RANGE.0);
    assert_eq!(
        clean["garmin_weight_export_minutes"],
        WEIGHT_EXPORT_MINUTES_RANGE.0
    );
    assert_eq!(
        clean["garmin_weight_max_age_days"],
        WEIGHT_MAX_AGE_DAYS_RANGE.1
    );
    assert_eq!(clean["pulse_seconds"], PULSE_SECONDS_RANGE.0);
    assert!(
        clean["pulse_end_hour"].as_i64().unwrap() > clean["pulse_start_hour"].as_i64().unwrap()
    );
    assert_eq!(
        clean["nudges"],
        json!({
            "activity": false,
            "nutrition": true,
            "data": true,
            "environment": true,
            "skincare": true,
        })
    );
    // 0 means off and must survive the clamp that pulls 5 up to 60.
    assert_eq!(sanitize(json!({"pulse_seconds": 0}))["pulse_seconds"], 0);
}

#[test]
fn sanitize_day_end_defaults_and_stays_within_the_night() {
    assert_eq!(sanitize(json!({}))["day_end"], "05:00");
    assert_eq!(sanitize(json!({"day_end": "garbage"}))["day_end"], "05:00");
    assert_eq!(sanitize(json!({"day_end": "03:30"}))["day_end"], "03:30");
    assert_eq!(
        sanitize(json!({"day_end": "09:00"}))["day_end"],
        DAY_END_MAX
    );
    assert_eq!(sanitize(Value::Null), *DEFAULT_PREFS);
}

#[test]
fn sanitize_nudge_category_override_and_other_shapes() {
    let clean = sanitize(json!({
        "nudges": {CATEGORY_SKINCARE: false, "bogus": true},
        "weekly_digest_enabled": 1,
        "bot_enabled": null,
        "quiet_start": "23:00:00",
        "pulse_start_hour": 23,
        "pulse_end_hour": 1,
    }));
    assert_eq!(clean["nudges"][CATEGORY_SKINCARE], false);
    assert_eq!(
        clean["nudges"].as_object().unwrap().len(),
        NUDGE_CATEGORIES.len()
    );
    assert_eq!(clean["weekly_digest_enabled"], true);
    assert_eq!(clean["bot_enabled"], false);
    assert_eq!(clean["quiet_start"], "23:00");
    assert_eq!(clean["pulse_start_hour"], 23);
    assert_eq!(clean["pulse_end_hour"], 24);
}

#[tokio::test]
async fn set_prefs_roundtrip_and_full_sanitized_row() {
    let (_db, mut conn) = test_conn().await;
    let stored = set_prefs(
        &mut conn,
        json!({
            "daily_budget": 5,
            "quiet_start": "01:00",
            "nudges": {"environment": false},
        }),
    )
    .await
    .unwrap();
    assert_eq!(stored["daily_budget"], 5);
    assert_eq!(stored["quiet_start"], "01:00");
    assert_eq!(stored["nudges"]["environment"], false);
    assert_eq!(stored["nudges"]["activity"], true);
    assert_eq!(get_prefs(&mut conn).await.unwrap(), stored);

    // A later partial save is sanitized from the raw input (unspecified keys
    // fall back to defaults), exactly like Python's set_prefs.
    let second = set_prefs(&mut conn, json!({"bot_enabled": false}))
        .await
        .unwrap();
    assert_eq!(second["bot_enabled"], false);
    assert_eq!(second["daily_budget"], DEFAULT_PREFS["daily_budget"]);
    assert_eq!(get_prefs(&mut conn).await.unwrap()["bot_enabled"], false);
}

#[test]
fn as_time_and_hhmm() {
    assert_eq!(hhmm("23:45"), Some((23, 45)));
    assert_eq!(hhmm("09:05"), Some((9, 5)));
    assert_eq!(hhmm("nonsense"), None);
    assert_eq!(as_time("02:00"), Some(Time::constant(2, 0, 0, 0)));
    assert!(as_time("25:00").is_none());
}

#[test]
fn quiet_window_can_wrap_past_midnight() {
    let t = |h, m| Time::new(h, m, 0, 0).unwrap();
    assert!(in_quiet_hours(t(23, 30), t(23, 0), t(7, 0)));
    assert!(in_quiet_hours(t(2, 0), t(23, 0), t(7, 0)));
    assert!(!in_quiet_hours(t(12, 0), t(23, 0), t(7, 0)));
    assert!(in_quiet_hours(t(2, 0), t(2, 0), t(10, 0)));
    assert!(!in_quiet_hours(t(10, 0), t(2, 0), t(10, 0)));
    assert!(!in_quiet_hours(t(5, 0), t(5, 0), t(5, 0)));
}

#[tokio::test]
async fn routine_today_reads_the_stored_day_end() {
    let (_db, mut conn) = test_conn().await;
    let one_am = Date::constant(2026, 10, 22).at(1, 0, 0, 0);
    assert_eq!(
        routine_today(&mut conn, Some(one_am)).await.unwrap(),
        Date::constant(2026, 10, 21)
    );
    set_prefs(&mut conn, json!({"day_end": "00:00"}))
        .await
        .unwrap();
    assert_eq!(
        routine_today(&mut conn, Some(one_am)).await.unwrap(),
        Date::constant(2026, 10, 22)
    );
}

#[tokio::test]
async fn bot_enabled_reads_the_emergency_switch() {
    let (_db, mut conn) = test_conn().await;
    assert!(bot_enabled(&mut conn).await.unwrap());
    set_prefs(&mut conn, json!({"bot_enabled": false}))
        .await
        .unwrap();
    assert!(!bot_enabled(&mut conn).await.unwrap());
}
