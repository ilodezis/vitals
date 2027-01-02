//! The landing screen's assembly, as values and as phrases.
//! Ported from `tests/test_today_service.py`.

mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::db::{Conn, SqlVal};
use vitals_core::enums::Severity;
use vitals_core::params;
use vitals_core::timeutils::today_local;
use vitals_platform::milestones_service::{self, MilestoneInput};
use vitals_platform::today_service::{self, build, collect};
use vitals_settings::modules_service::EnabledModules;
use vitals_settings::weight_phase::{self, WeightPhase};
use vitals_signals::plan_steps_service::{self, StepInput};

fn only(key: &str) -> EnabledModules {
    let mut map = common::all_off();
    map.insert(key.to_string(), true);
    map
}

async fn insert_garmin(
    conn: &mut Conn,
    date: Date,
    sleep_score: Option<i64>,
    sleep_seconds: Option<i64>,
    hrv: Option<f64>,
    bb_high: Option<i64>,
    bb_change: Option<i64>,
) {
    conn.execute(
        "INSERT INTO garmin_daily \
         (date, domain, source, sleep_score, sleep_seconds, hrv_avg, body_battery_high, body_battery_change) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            date.into(),
            "garmin".into(),
            "garmin_api".into(),
            sleep_score.map(SqlVal::from).unwrap_or(SqlVal::NullInt),
            sleep_seconds.map(SqlVal::from).unwrap_or(SqlVal::NullInt),
            hrv.map(SqlVal::from).unwrap_or(SqlVal::NullFloat),
            bb_high.map(SqlVal::from).unwrap_or(SqlVal::NullInt),
            bb_change.map(SqlVal::from).unwrap_or(SqlVal::NullInt),
        ],
    )
    .await
    .expect("garmin row");
}

async fn log_meal(conn: &mut Conn, date: Date, name: &str, calories: f64) {
    conn.execute(
        "INSERT INTO meal_logs (date, domain, source, name, calories) VALUES (?, ?, ?, ?, ?)",
        params![date, "nutrition", "manual", name, calories],
    )
    .await
    .expect("meal");
}

#[tokio::test]
async fn build_survives_an_empty_database() {
    let mut env = common::setup().await;
    // The fresh-schema seed carries skincare routines; the Python fixture's
    // "empty" database means no user rows at all.
    env.conn
        .execute("DELETE FROM skincare_products", vec![])
        .await
        .unwrap();
    let ctx = build(&mut env.conn, Some(&common::all_on())).await.unwrap();
    assert_eq!(ctx["date"], util_today());
    assert_eq!(ctx["narrative"], "");
    assert_eq!(ctx["narrative_source"], "computed");
    assert_eq!(ctx["feed"], json!([]));
    assert_eq!(ctx["changes"], json!([]));
    assert!(ctx["goal"].is_null());
    let keys: Vec<&str> = ctx["figures"]
        .as_array()
        .unwrap()
        .iter()
        .take(7)
        .map(|f| f["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        vec![
            "weight",
            "sleep_score",
            "hrv_avg",
            "resting_hr",
            "body_battery_high",
            "avg_stress",
            "steps"
        ]
    );
    assert!(ctx["figures"]
        .as_array()
        .unwrap()
        .iter()
        .take(7)
        .all(|f| f["value"] == "—"));
}

fn util_today() -> String {
    today_local().strftime("%Y-%m-%d").to_string()
}

const BRIEF_PROSE: &str =
    "HRV и пульс покоя держатся на твоём базовом уровне — крути день как обычно.";

async fn store_brief(conn: &mut Conn, prose: &str, model: Option<&str>) {
    let ctx = json!({
        "garmin": {"sleep_score": 75, "hrv_avg": 42, "resting_hr": 63, "body_battery_high": 86},
        "weight": {"latest_kg": 106.8, "trend_kg_per_week": -1.06},
        "day": {"answers": {"where": "дома", "gym": "нет"}, "source": "template"},
    });
    let mut blocks = vitals_notify::compose::header_blocks(&ctx);
    if let Some(day) = vitals_proactive::day_plan::day_block(ctx.get("day")) {
        blocks.push(day);
    }
    if !prose.is_empty() {
        blocks.push(vitals_notify::compose::Block::new(
            vitals_notify::compose::KIND_NARRATIVE,
            prose,
            90,
        ));
    }
    let content = vitals_notify::compose::render(&blocks);
    vitals_proactive::digest_service::insert_weekly_digest(
        conn,
        today_local(),
        "manual",
        "daily_brief",
        &content,
        Some(&ctx),
        model,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn hero_takes_only_the_prose_out_of_todays_brief() {
    let mut env = common::setup().await;
    store_brief(&mut env.conn, BRIEF_PROSE, Some("test-model")).await;
    let ctx = build(&mut env.conn, Some(&common::all_off()))
        .await
        .unwrap();
    assert_eq!(ctx["narrative"], BRIEF_PROSE);
    assert_eq!(ctx["narrative_source"], "digest");
    assert!(!ctx["narrative"].as_str().unwrap().contains("Body Battery"));
    let dots: Vec<&str> = ctx["feed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["dot"].as_str().unwrap())
        .collect();
    assert_eq!(dots, vec!["amber"]);
}

#[tokio::test]
async fn a_header_only_brief_falls_back_to_the_computed_sentence() {
    let mut env = common::setup().await;
    store_brief(&mut env.conn, "", None).await;
    let ctx = build(&mut env.conn, Some(&common::all_off()))
        .await
        .unwrap();
    assert_eq!(ctx["narrative_source"], "computed");
    assert_eq!(ctx["feed"], json!([]));
}

#[tokio::test]
async fn yesterdays_brief_does_not_stand_in_for_today() {
    let mut env = common::setup().await;
    vitals_proactive::digest_service::insert_weekly_digest(
        &mut env.conn,
        today_local() - 1.day(),
        "manual",
        "daily_brief",
        "Вчерашний текст.",
        None,
        None,
    )
    .await
    .unwrap();
    let ctx = build(&mut env.conn, Some(&common::all_off()))
        .await
        .unwrap();
    assert_eq!(ctx["narrative_source"], "computed");
    assert_ne!(ctx["narrative"], "Вчерашний текст.");
}

#[tokio::test]
async fn weight_drives_the_figure_and_the_fallback_sentence() {
    let mut env = common::setup().await;
    for (offset, kg) in [(14, 95.0), (7, 93.5), (0, 92.0)] {
        common::seed_weight(&mut env.conn, today_local() - offset.days(), kg).await;
    }
    let ctx = build(&mut env.conn, Some(&common::all_off()))
        .await
        .unwrap();
    assert_eq!(ctx["figures"][0]["key"], "weight");
    assert_eq!(ctx["figures"][0]["value"], "92");
    assert_eq!(ctx["narrative"], "");
    let keys: Vec<&str> = ctx["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, vec!["weight"]);
    assert_eq!(ctx["changes"][0]["href"], "/weight");
}

#[tokio::test]
async fn a_disabled_module_contributes_nothing() {
    let mut env = common::setup().await;
    log_meal(&mut env.conn, today_local(), "Курица с рисом", 520.0).await;
    let off = build(&mut env.conn, Some(&common::all_off()))
        .await
        .unwrap();
    assert!(!off["figures"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["key"] == "calories"));
    assert_eq!(off["feed"], json!([]));
    let on = build(&mut env.conn, Some(&only("nutrition")))
        .await
        .unwrap();
    assert!(on["figures"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["key"] == "calories"));
    assert_eq!(on["feed"][0]["text"], "Курица с рисом");
}

#[tokio::test]
async fn calories_change_compares_logged_days() {
    let mut env = common::setup().await;
    for (offset, cal) in [(10, 1800.0), (9, 2000.0), (2, 1500.0)] {
        log_meal(&mut env.conn, today_local() - offset.days(), "Обед", cal).await;
    }
    let ctx = build(&mut env.conn, Some(&only("nutrition")))
        .await
        .unwrap();
    let row = ctx["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["key"] == "calories")
        .expect("calories change");
    assert_eq!(row["href"], "/nutrition");
    assert!(row["sentence"].as_str().unwrap().starts_with("1900 → 1500"));
    assert_eq!(row["delta"], "−400");
}

#[tokio::test]
async fn goal_reads_as_distance_covered() {
    let mut env = common::setup().await;
    for (offset, kg) in [(30, 100.0), (0, 94.0)] {
        common::seed_weight(&mut env.conn, today_local() - offset.days(), kg).await;
    }
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Дойти до 85")
            .domain("weight")
            .target(85.0, "кг"),
    )
    .await
    .unwrap();
    let goal = build(&mut env.conn, Some(&common::all_off()))
        .await
        .unwrap()["goal"]
        .clone();
    assert_eq!(goal["done"], "6");
    assert_eq!(goal["total"], "15");
    assert_eq!(goal["pct"], 40);
}

#[tokio::test]
async fn goal_skips_a_goal_already_reached() {
    let mut env = common::setup().await;
    for (offset, kg) in [(30, 110.0), (0, 104.0)] {
        common::seed_weight(&mut env.conn, today_local() - offset.days(), kg).await;
    }
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Дойти до 105")
            .target(105.0, "кг")
            .deadline(Some(today_local() - 1.day())),
    )
    .await
    .unwrap();
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Дойти до 90").target(90.0, "кг"),
    )
    .await
    .unwrap();
    let goal = build(&mut env.conn, Some(&common::all_off()))
        .await
        .unwrap()["goal"]
        .clone();
    assert_eq!(goal["name"], "Дойти до 90");
}

#[tokio::test]
async fn recovery_advice_arrives_as_an_observation() {
    let mut env = common::setup().await;
    insert_garmin(
        &mut env.conn,
        today_local(),
        Some(41),
        None,
        Some(28.0),
        Some(44),
        None,
    )
    .await;
    let ctx = build(&mut env.conn, Some(&common::all_off()))
        .await
        .unwrap();
    let notes: Vec<&Value> = ctx["attention"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["severity"] == "note")
        .collect();
    assert!(!notes.is_empty(), "{}", ctx["attention"]);
}

#[tokio::test]
async fn feed_stays_a_glance_on_a_busy_day() {
    let mut env = common::setup().await;
    for i in 0..20 {
        log_meal(&mut env.conn, today_local(), &format!("Приём {i}"), 100.0).await;
    }
    let ctx = build(&mut env.conn, Some(&only("nutrition")))
        .await
        .unwrap();
    assert_eq!(
        ctx["feed"].as_array().unwrap().len(),
        today_service::FEED_LIMIT
    );
}

#[tokio::test]
async fn collect_hands_over_numbers_not_phrases() {
    let mut env = common::setup().await;
    for (offset, kg) in [(14, 95.0), (7, 93.5), (0, 92.0)] {
        common::seed_weight(&mut env.conn, today_local() - offset.days(), kg).await;
    }
    insert_garmin(
        &mut env.conn,
        today_local(),
        Some(82),
        Some(27240),
        Some(46.0),
        Some(94),
        Some(58),
    )
    .await;
    let data = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap();
    let figures: std::collections::HashMap<&str, &Value> = data["figures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["key"].as_str().unwrap(), f))
        .collect();
    assert_eq!(figures["weight"]["value"], 92.0);
    assert!(figures["weight"]["trend"].is_f64());
    assert_eq!(figures["sleep_score"]["value"], 82.0);
    assert_eq!(figures["sleep_score"]["sleep_seconds"], 27240);
    assert_eq!(figures["body_battery_high"]["gained"], 58);
    assert_eq!(
        data["latest_weight"],
        json!({"kg": 92.0, "date": util_today()})
    );
    assert_eq!(data["date"], util_today());
    assert_eq!(
        data["sync"],
        json!([{"source": "Garmin", "date": util_today()}])
    );
}

#[tokio::test]
async fn collect_gives_recovery_its_personal_range() {
    let mut env = common::setup().await;
    for n in 1..15 {
        insert_garmin(
            &mut env.conn,
            today_local() - n.days(),
            None,
            None,
            Some(if n % 2 == 0 { 56.0 } else { 48.0 }),
            None,
            None,
        )
        .await;
    }
    insert_garmin(
        &mut env.conn,
        today_local(),
        None,
        None,
        Some(46.0),
        None,
        None,
    )
    .await;
    let data = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap();
    let hrv = data["figures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == "hrv_avg")
        .unwrap();
    assert_eq!(hrv["baseline"], 52.0);
    assert_eq!(hrv["corridor"], json!({"lo": 48.0, "hi": 56.0}));
    assert_eq!(hrv["baseline_sd"], 4.0);
    let change = data["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["key"] == "hrv_avg")
        .expect("hrv change");
    assert!(change["lo"].is_null() && change["hi"].is_null());
    assert!((change["before"].as_f64().unwrap() - 51.43).abs() < 0.01);
    assert!((change["after"].as_f64().unwrap() - 51.14).abs() < 0.01);
    assert_eq!(change["domain_key"], "garmin");
    assert_eq!(change["tone"], "");
}

#[tokio::test]
async fn a_weekly_change_past_the_noise_floor_gets_a_verdict() {
    let mut env = common::setup().await;
    for n in 1..15 {
        insert_garmin(
            &mut env.conn,
            today_local() - n.days(),
            Some(if n % 2 == 1 { 83 } else { 87 }),
            None,
            Some(if n <= 6 { 58.0 } else { 48.0 }),
            None,
            None,
        )
        .await;
    }
    insert_garmin(
        &mut env.conn,
        today_local(),
        Some(85),
        None,
        Some(58.0),
        None,
        None,
    )
    .await;
    let data = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap();
    let changes: std::collections::HashMap<&str, &Value> = data["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["key"].as_str().unwrap(), c))
        .collect();
    assert_eq!(changes["hrv_avg"]["tone"], "good");
    assert!(changes["hrv_avg"]["lo"].is_null());
    let sleep_delta = changes["sleep_score"]["after"].as_f64().unwrap()
        - changes["sleep_score"]["before"].as_f64().unwrap();
    assert!(sleep_delta.abs() < 1.0);
    assert_eq!(changes["sleep_score"]["tone"], "");
}

#[test]
fn weight_change_tone_has_a_floor() {
    assert_eq!(
        today_service::raw_change("weight", "weight", 92.0, 91.9, None)["tone"],
        ""
    );
    assert_eq!(
        today_service::raw_change("weight", "weight", 92.0, 91.5, None)["tone"],
        "good"
    );
    assert_eq!(
        today_service::raw_change("weight", "weight", 92.0, 92.5, None)["tone"],
        "bad"
    );
}

#[test]
fn a_recovery_change_without_a_spread_has_no_verdict() {
    assert_eq!(
        today_service::raw_change("sleep_score", "garmin", 80.0, 90.0, None)["tone"],
        ""
    );
    assert_eq!(
        today_service::raw_change("sleep_score", "garmin", 80.0, 90.0, Some(4.0))["tone"],
        "good"
    );
    assert_eq!(
        today_service::raw_change("sleep_score", "garmin", 90.0, 80.0, Some(4.0))["tone"],
        "bad"
    );
}

#[test]
fn the_norm_sub_follows_the_same_sd_rule_as_the_brief() {
    assert_eq!(
        today_service::baseline_sub(Some(63.2), Some(60.0), Some(4.0)),
        ""
    );
    assert_eq!(
        today_service::baseline_sub(Some(64.8), Some(60.0), Some(4.0)),
        "above your norm 60"
    );
    assert_eq!(
        today_service::baseline_sub(Some(55.2), Some(60.0), Some(4.0)),
        "below your norm 60"
    );
    assert_eq!(
        today_service::baseline_sub(Some(50.0), Some(52.0), Some(1.5)),
        "below your norm 52"
    );
    assert_eq!(
        today_service::baseline_sub(Some(40.0), Some(60.0), None),
        ""
    );
    assert_eq!(
        today_service::baseline_sub(Some(40.0), Some(60.0), Some(0.0)),
        ""
    );
}

#[tokio::test]
async fn a_range_needs_enough_history_to_mean_anything() {
    let mut env = common::setup().await;
    for n in 1..3 {
        insert_garmin(
            &mut env.conn,
            today_local() - n.days(),
            None,
            None,
            Some(50.0),
            None,
            None,
        )
        .await;
    }
    insert_garmin(
        &mut env.conn,
        today_local(),
        None,
        None,
        Some(46.0),
        None,
        None,
    )
    .await;
    let data = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap();
    let hrv = data["figures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == "hrv_avg")
        .unwrap();
    assert!(hrv["baseline"].is_null());
    assert!(hrv["corridor"].is_null());
}

#[tokio::test]
async fn the_weight_row_has_no_corridor() {
    let mut env = common::setup().await;
    for offset in 0..15 {
        let kg = 92.0 + (96.0 - 92.0) * offset as f64 / 14.0;
        common::seed_weight(
            &mut env.conn,
            today_local() - offset.days(),
            (kg * 100.0).round() / 100.0,
        )
        .await;
    }
    let data = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap();
    let change = data["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["key"] == "weight")
        .unwrap();
    assert!(change["lo"].is_null() && change["hi"].is_null());
    assert_eq!(change["domain_key"], "weight");
    assert_eq!(change["tone"], "good");
}

#[tokio::test]
async fn calories_carry_the_daily_goal_as_their_corridor() {
    let mut env = common::setup().await;
    env.conn
        .execute(
            "INSERT INTO meal_logs (date, domain, source, name, calories, protein_g) VALUES (?, ?, ?, ?, ?, ?)",
            params![today_local(), "nutrition", "manual", "Обед", 520.0, 30.0],
        )
        .await
        .unwrap();
    let data = collect(&mut env.conn, Some(&only("nutrition")), false, None)
        .await
        .unwrap();
    let calories = data["figures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == "calories")
        .unwrap();
    assert_eq!(calories["value"], 520.0);
    assert!(
        calories["corridor"]["lo"].as_f64().unwrap() < calories["corridor"]["hi"].as_f64().unwrap()
    );
    assert_eq!(calories["tone"], "");
}

#[tokio::test]
async fn an_unfinished_day_below_the_floor_and_over_the_ceiling() {
    let mut env = common::setup().await;
    let data = collect(&mut env.conn, Some(&only("nutrition")), false, None)
        .await
        .unwrap();
    let calories = data["figures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == "calories")
        .unwrap();
    assert_eq!(calories["value"], 0.0);
    assert_eq!(calories["tone"], "");

    log_meal(&mut env.conn, today_local(), "Всё и сразу", 3000.0).await;
    let data = collect(&mut env.conn, Some(&only("nutrition")), false, None)
        .await
        .unwrap();
    let calories = data["figures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == "calories")
        .unwrap();
    assert_eq!(calories["tone"], "warn");
}

#[tokio::test]
async fn meals_arrive_as_calories_not_as_text() {
    let mut env = common::setup().await;
    log_meal(&mut env.conn, today_local(), "Курица с рисом", 520.0).await;
    let data = collect(&mut env.conn, Some(&only("nutrition")), false, None)
        .await
        .unwrap();
    let feed = data["feed"].as_array().unwrap();
    assert_eq!(feed.len(), 1);
    let time = feed[0]["time"].clone();
    assert_eq!(
        feed[0],
        json!({"time": time, "kind": "meal", "dot": "good", "text": "Курица с рисом", "detail": "", "value": 520.0})
    );
}

#[tokio::test]
async fn todays_weigh_in_joins_the_feed_only_when_asked() {
    let mut env = common::setup().await;
    common::seed_weight(&mut env.conn, today_local(), 86.1).await;
    let plain = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap();
    let asked = collect(&mut env.conn, Some(&common::all_off()), true, None)
        .await
        .unwrap();
    assert_eq!(plain["feed"], json!([]));
    let feed = asked["feed"].as_array().unwrap();
    assert_eq!(feed.len(), 1);
    assert_eq!(
        (
            feed[0]["kind"].as_str(),
            feed[0]["dot"].as_str(),
            feed[0]["value"].as_f64()
        ),
        (Some("weight"), Some("good"), Some(86.1))
    );
    assert_eq!(feed[0]["time"], "");
}

#[tokio::test]
async fn the_goal_forecasts_where_the_trend_lands() {
    let mut env = common::setup().await;
    for offset in 0..15 {
        let kg = 93.0 + (100.0 - 93.0) * offset as f64 / 14.0;
        common::seed_weight(
            &mut env.conn,
            today_local() - offset.days(),
            (kg * 100.0).round() / 100.0,
        )
        .await;
    }
    let deadline = today_local() + 60.days();
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Дойти до 85")
            .target(85.0, "кг")
            .deadline(Some(deadline)),
    )
    .await
    .unwrap();
    let goal = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap()["goal"]
        .clone();
    assert_eq!(goal["start_kg"], 100.0);
    assert_eq!(goal["current_kg"], 93.0);
    assert_eq!(goal["target_kg"], 85.0);
    assert_eq!(goal["deadline"], deadline.strftime("%Y-%m-%d").to_string());
    let fc = &goal["forecast"];
    let fc_date = Date::strptime("%Y-%m-%d", fc["date"].as_str().unwrap()).unwrap();
    assert!(today_local() < fc_date && fc_date < deadline);
    assert_eq!(
        fc["days_ahead"].as_i64().unwrap(),
        i64::from((deadline - fc_date).get_days())
    );
    assert!(fc["days_ahead"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn a_trend_that_moves_away_forecasts_nothing() {
    let mut env = common::setup().await;
    for offset in 0..15 {
        let kg = 94.0 + (90.0 - 94.0) * offset as f64 / 14.0;
        common::seed_weight(
            &mut env.conn,
            today_local() - offset.days(),
            (kg * 100.0).round() / 100.0,
        )
        .await;
    }
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Дойти до 85").target(85.0, "кг"),
    )
    .await
    .unwrap();
    let goal = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap()["goal"]
        .clone();
    assert!(goal["forecast"].is_null());
}

#[tokio::test]
async fn a_goal_without_a_deadline_still_forecasts_a_date() {
    let mut env = common::setup().await;
    for offset in 0..15 {
        let kg = 93.0 + (100.0 - 93.0) * offset as f64 / 14.0;
        common::seed_weight(
            &mut env.conn,
            today_local() - offset.days(),
            (kg * 100.0).round() / 100.0,
        )
        .await;
    }
    milestones_service::create_milestone(
        &mut env.conn,
        &MilestoneInput::new("Дойти до 85").target(85.0, "кг"),
    )
    .await
    .unwrap();
    let goal = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap()["goal"]
        .clone();
    assert!(goal["deadline"].is_null());
    let fc_date = Date::strptime("%Y-%m-%d", goal["forecast"]["date"].as_str().unwrap()).unwrap();
    assert!(fc_date > today_local());
    assert!(goal["forecast"]["days_ahead"].is_null());
}

#[tokio::test]
async fn attention_names_the_domain_it_is_about() {
    let mut env = common::setup().await;
    vitals_core::alerts_service::raise_alert(
        &mut env.conn,
        "labs",
        Severity::Warn.as_str(),
        "Витамин D ниже референса",
        "labs.out_of_range",
        "lab:1",
        false,
    )
    .await
    .unwrap();
    let data = collect(&mut env.conn, Some(&only("labs")), false, None)
        .await
        .unwrap();
    assert!(data["attention"].as_array().unwrap().iter().any(|a| {
        a["severity"] == "warn"
            && a["message"] == "Витамин D ниже референса"
            && a["domain"] == "labs"
            && a["alert_key"] == "labs.out_of_range"
            && a["id"].is_i64()
    }));
}

#[tokio::test]
async fn attention_sorts_by_severity_and_preserves_freshness() {
    let mut env = common::setup().await;
    vitals_core::alerts_service::resolve_all(&mut env.conn, None)
        .await
        .unwrap();
    for (domain, severity, message, key) in [
        ("labs", "warn", "warn_old", "k_warn_1"),
        ("weight", "info", "info_old", "k_info_1"),
        ("supplements", "block", "block_old", "k_block_1"),
        ("labs", "warn", "warn_new", "k_warn_2"),
        ("supplements", "block", "block_new", "k_block_2"),
        ("weight", "info", "info_new", "k_info_2"),
    ] {
        vitals_core::alerts_service::raise_alert(
            &mut env.conn,
            domain,
            severity,
            message,
            key,
            "",
            false,
        )
        .await
        .unwrap();
    }
    let data = collect(&mut env.conn, Some(&common::all_off()), false, None)
        .await
        .unwrap();
    let messages: Vec<String> = data["attention"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["message"].as_str().unwrap().to_string())
        .filter(|m| m.starts_with("block_") || m.starts_with("warn_") || m.starts_with("info_"))
        .collect();
    assert_eq!(
        messages,
        vec![
            "block_new",
            "block_old",
            "warn_new",
            "warn_old",
            "info_new",
            "info_old"
        ]
    );
}

#[test]
fn whole_calories_are_grouped_with_a_narrow_no_break_space() {
    assert_eq!(today_service::whole(&json!(1316.5)), "1\u{202f}317");
    assert_eq!(today_service::whole(&json!(1316.4)), "1\u{202f}316");
    assert_eq!(today_service::whole(&json!(950)), "950");
    assert_eq!(today_service::whole(&json!(0)), "0");
    assert_eq!(today_service::whole(&json!("n/a")), "n/a");
}

#[test]
fn fallback_narrative_dates_a_stale_weight() {
    let old = (today_local() - 7.days()).strftime("%Y-%m-%d").to_string();
    let text = today_service::fallback_narrative(
        &json!({"weight": {"latest_kg": 97.4, "latest_date": old}}),
        None,
    );
    assert!(text.contains('7'));
    let undated = today_service::fallback_narrative(&json!({"weight": {"latest_kg": 97.4}}), None);
    assert_ne!(text, undated);
}

async fn hold(conn: &mut Conn, min_kg: f64, max_kg: f64) {
    let phase = WeightPhase::new("maintain", Some(min_kg), Some(max_kg)).unwrap();
    weight_phase::set(conn, &phase).await.expect("phase");
}

#[tokio::test]
async fn holding_the_weight_puts_recovery_first_and_the_goal_aside() {
    let env = common::setup().await;
    let mut conn = env.conn;
    let today = today_local();
    for (days, kg) in [(20i64, 85.0), (6, 70.4), (0, 70.6)] {
        common::seed_weight(&mut conn, today - days.days(), kg).await;
    }
    let goal = MilestoneInput::new("65").target(65.0, "kg");
    milestones_service::create_milestone(&mut conn, &goal)
        .await
        .expect("goal");
    let keys = |data: &Value| -> Vec<String> {
        data["figures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["key"].as_str().unwrap().to_string())
            .collect()
    };

    let on_the_way = collect(&mut conn, None, false, None).await.expect("today");
    assert!(on_the_way["goal"].is_object());
    assert!(on_the_way["phase"].is_null());
    assert_eq!(keys(&on_the_way)[0], "weight");

    hold(&mut conn, 70.0, 71.0).await;
    let held = collect(&mut conn, None, false, None).await.expect("today");
    assert!(held["goal"].is_null());
    assert_eq!(held["phase"]["status"], "in");
    assert_eq!(held["phase"]["average_kg"], 70.5);
    assert_eq!(
        keys(&held),
        [
            "sleep_score",
            "hrv_avg",
            "resting_hr",
            "body_battery_high",
            "avg_stress",
            "steps",
            "weight"
        ]
    );
    assert_eq!(
        held["figures"][6]["corridor"],
        json!({"lo": 70.0, "hi": 71.0})
    );
    assert!(held["attention"].as_array().unwrap().is_empty());

    hold(&mut conn, 68.0, 70.0).await;
    let above = collect(&mut conn, None, false, None).await.expect("today");
    assert_eq!(above["phase"]["status"], "above");
    assert_eq!(above["attention"][0]["domain"], "weight");
}

#[tokio::test]
async fn todays_steps_read_against_the_finished_week() {
    let env = common::setup().await;
    let mut conn = env.conn;
    let today = today_local();
    for (days, steps) in [(0i64, 900i64), (1, 2000), (7, 4000), (8, 90000)] {
        insert_garmin(&mut conn, today - days.days(), None, None, None, None, None).await;
        conn.execute(
            "UPDATE garmin_daily SET steps = ? WHERE date = ?",
            params![steps, today - days.days()],
        )
        .await
        .expect("steps");
    }
    hold(&mut conn, 70.0, 71.0).await;
    let data = collect(&mut conn, None, false, None).await.expect("today");
    let figure = data["figures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == "steps")
        .unwrap();
    assert_eq!(figure["value"], 900);
    assert_eq!(figure["baseline"], 3000.0);
}

#[tokio::test]
async fn todays_plan_steps_arrive_with_their_state() {
    let env = common::setup().await;
    let mut conn = env.conn;
    let today = today_local();
    plan_steps_service::create_step(&mut conn, &StepInput::new("Check-up", today), "manual")
        .await
        .expect("step");
    let data = collect(&mut conn, None, false, None).await.expect("today");
    assert_eq!(data["steps"][0]["title"], "Check-up");
    assert_eq!(data["steps"][0]["due"], true);
    assert_eq!(data["steps"][0]["days_left"], 0);
}

#[tokio::test]
async fn today_brief_and_recovery_share_sixty_day_corridors() {
    let env = common::setup().await;
    let mut conn = env.conn;
    let today = vitals_core::conflict_registrations::owner_today(&mut conn)
        .await
        .unwrap();
    conn.execute(
        "INSERT INTO garmin_daily (date, domain, source, sleep_score, hrv_avg, body_battery_high) VALUES (?, ?, ?, ?, ?, ?)",
        params![today, "garmin", "garmin_api", 78, 52.0, 72],
    )
    .await
    .unwrap();
    for i in 1..=30i64 {
        let d = today - i.days();
        let recent = i <= 14;
        conn.execute(
            "INSERT INTO garmin_daily (date, domain, source, sleep_score, hrv_avg, body_battery_high) VALUES (?, ?, ?, ?, ?, ?)",
            params![
                d,
                "garmin",
                "garmin_api",
                if recent { 65 } else { 85 },
                if recent { 45.0 } else { 65.0 },
                if recent { 55 } else { 85 },
            ],
        )
        .await
        .unwrap();
    }

    let norms = vitals_garmin::garmin_service::personal_norms(
        &mut conn,
        today,
        vitals_garmin::garmin_service::NORM_WINDOW_DAYS,
        vitals_garmin::garmin_service::NORM_MIN_DAYS,
    )
    .await
    .unwrap();
    let brief_ctx = vitals_proactive::brief::headline_context(&mut conn, Some(today), None)
        .await
        .unwrap();
    let today_data = collect(&mut conn, None, false, None).await.unwrap();
    let figures = today_data["figures"].as_array().unwrap();

    for (norm_key, field) in [
        ("hrv", "hrv_avg"),
        ("sleep", "sleep_score"),
        ("bb", "body_battery_high"),
    ] {
        let norm = &norms[norm_key];
        let expected = json!({"lo": norm.lo, "hi": norm.hi});
        assert_eq!(brief_ctx["garmin"]["corridor"][field], expected, "{field}");
        assert_eq!(
            brief_ctx["garmin"]["baseline"][field].as_f64(),
            Some(norm.mean),
            "{field}"
        );
        let fig = figures.iter().find(|f| f["key"] == field).unwrap();
        assert_eq!(fig["corridor"], expected, "{field}");
        assert_eq!(fig["baseline"].as_f64(), Some(norm.mean), "{field}");
    }
}

#[tokio::test]
async fn today_emits_six_metric_series_unified_todo_and_filters_disabled_modules() {
    let env = common::setup().await;
    let mut conn = env.conn;
    let today = vitals_core::conflict_registrations::owner_today(&mut conn)
        .await
        .unwrap();
    let cal_today = today_local();
    // Seed 20 days of Garmin data for all 6 metrics.
    for i in 0..=20i64 {
        let d = today - i.days();
        let out_today = i == 0;
        let out_yesterday = i == 1;
        conn.execute(
            "INSERT INTO garmin_daily (date, domain, source, sleep_score, hrv_avg, resting_hr, body_battery_high, avg_stress, steps) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                d,
                "garmin",
                "garmin_api",
                if out_today { 50 } else { 80 },
                if out_yesterday { 30.0 } else { 55.0 },
                52,
                75,
                28,
                if i % 2 == 0 { 8000 } else { 8200 },
            ],
        )
        .await
        .unwrap();
    }
    // Seed a plan step, a skincare product scheduled every day in both slots, and a due GLP-1 injection.
    plan_steps_service::create_step(&mut conn, &StepInput::new("Book lab", today), "manual")
        .await
        .unwrap();
    let now = vitals_core::timeutils::now_local();
    let pid = conn
        .insert(
            "INSERT INTO skincare_products (name, type, default_time, schedule_days, active, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                "TestCream".into(),
                "cream".into(),
                "both".into(),
                SqlVal::Json(json!([0, 1, 2, 3, 4, 5, 6])),
                true.into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .unwrap();
    assert!(pid > 0);
    conn.execute(
        "INSERT INTO glp1_dose_phases (domain, source, start_date, drug, dose_mg) VALUES (?, ?, ?, ?, ?)",
        params!["glp1", "manual", cal_today - 14.days(), "semaglutide", 0.5],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO glp1_injections (domain, source, date, drug, dose_mg, site) VALUES (?, ?, ?, ?, ?, ?)",
        params!["glp1", "manual", cal_today - 7.days(), "semaglutide", 0.5, "abdomen_left"],
    )
    .await
    .unwrap();
    // Seed two alerts: one enabled (labs) and one disabled when skincare is off.
    conn.execute(
        "INSERT INTO system_alerts (domain, severity, message, alert_key, entity_ref, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        params!["labs", "warn", "Marker high", "labs.out_of_range", "M1:1", now],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO system_alerts (domain, severity, message, alert_key, entity_ref, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        params!["skincare", "info", "Skincare alert", "skincare.test", "SC:1", now],
    )
    .await
    .unwrap();

    // All enabled: 6 metric series, todo has step + skincare + glp1 (skipping abdomen_left).
    let full = collect(&mut conn, Some(&common::all_on()), false, None)
        .await
        .unwrap();
    let figures = full["figures"].as_array().unwrap();
    for key in [
        "sleep_score",
        "hrv_avg",
        "resting_hr",
        "body_battery_high",
        "avg_stress",
        "steps",
    ] {
        let fig = figures.iter().find(|f| f["key"] == key).unwrap();
        let series = fig["series"].as_array().unwrap();
        assert_eq!(series.len(), 14, "{key}");
        assert!(
            series[0]["date"].as_str().unwrap() < series[13]["date"].as_str().unwrap(),
            "{key} series must be oldest -> newest"
        );
    }
    let todo = full["todo"].as_array().unwrap();
    assert!(todo
        .iter()
        .any(|t| t["kind"] == "step" && t["title"] == "Book lab"));
    assert!(todo
        .iter()
        .any(|t| t["kind"] == "skincare" && t["title"] == "TestCream"));
    let glp1_item = todo.iter().find(|t| t["kind"] == "glp1").expect("glp1 due");
    assert_ne!(glp1_item["suggested_site"], "abdomen_left");
    assert!(glp1_item["suggested_site_label"].is_string());

    // Headline puts out-of-corridor sleep before returned-into-corridor HRV.
    let narrative = full["narrative"].as_str().unwrap();
    let sleep_pos = narrative
        .find("Сон")
        .or_else(|| narrative.find("Sleep"))
        .unwrap();
    let hrv_pos = narrative.find("HRV").unwrap();
    assert!(sleep_pos < hrv_pos, "narrative order wrong: {narrative}");

    // Attention carries id + alert_key.
    assert!(full["attention"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["alert_key"] == "labs.out_of_range" && a["id"].is_i64()));

    // Disabled skincare and glp1 leave ZERO todo items or alerts from those domains.
    let mut restricted = common::all_on();
    restricted.insert("skincare".to_string(), false);
    restricted.insert("glp1".to_string(), false);
    let partial = collect(&mut conn, Some(&restricted), false, None)
        .await
        .unwrap();
    let p_todo = partial["todo"].as_array().unwrap();
    assert!(!p_todo.iter().any(|t| t["kind"] == "skincare"));
    assert!(!p_todo.iter().any(|t| t["kind"] == "glp1"));
    assert!(!partial["attention"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["domain"] == "skincare"));
}

#[test]
fn computed_headline_respects_polarity_and_integer_bounds() {
    use std::collections::BTreeMap;
    use vitals_garmin::models::{GarminDaily, Norm};

    let today = today_local();
    let mut norms = BTreeMap::new();
    norms.insert(
        "rhr".to_string(),
        Norm {
            mean: 53.5,
            sd: 1.1,
            lo: 52.4,
            hi: 54.6,
            better: -1,
            days: 30,
        },
    );
    norms.insert(
        "stress".to_string(),
        Norm {
            mean: 30.2,
            sd: 4.1,
            lo: 26.1,
            hi: 34.3,
            better: -1,
            days: 30,
        },
    );
    norms.insert(
        "steps".to_string(),
        Norm {
            mean: 9500.0,
            sd: 2049.4,
            lo: 7450.6,
            hi: 11549.4,
            better: 1,
            days: 30,
        },
    );
    norms.insert(
        "sleep".to_string(),
        Norm {
            mean: 80.0,
            sd: 4.0,
            lo: 76.0,
            hi: 84.0,
            better: 1,
            days: 30,
        },
    );

    // Better-than-norm values (lower RHR, lower stress, higher sleep, higher steps) stay quiet.
    let mut good_day = GarminDaily::new(today);
    good_day.resting_hr = Some(51);
    good_day.avg_stress = Some(22);
    good_day.sleep_score = Some(90);
    good_day.steps = Some(13000);
    assert_eq!(
        today_service::computed_headline(&[good_day], &norms, today),
        ""
    );

    // Worse-than-norm values flag with integer bounds (no fractional .6-.4).
    let mut bad_day = GarminDaily::new(today);
    bad_day.resting_hr = Some(58);
    bad_day.avg_stress = Some(40);
    bad_day.steps = Some(6500);
    let headline = today_service::computed_headline(&[bad_day], &norms, today);
    assert!(
        headline.contains("58") && headline.contains("52–55"),
        "{headline}"
    );
    assert!(
        headline.contains("40") && headline.contains("26–34"),
        "{headline}"
    );
    assert!(
        headline.contains("6500") && headline.contains("7451–11549"),
        "{headline}"
    );
    assert!(
        !headline.contains("52.4") && !headline.contains("7450.6"),
        "{headline}"
    );
}

async fn seed_dose(conn: &mut Conn, start: Date, end: Option<Date>, dose: f64) {
    conn.execute(
        "INSERT INTO glp1_dose_phases (domain, source, start_date, end_date, drug, dose_mg) VALUES (?, ?, ?, ?, ?, ?)",
        params!["glp1", "manual", start, end, "tirzepatide", dose],
    )
    .await
    .unwrap();
}

async fn glp1_card(conn: &mut Conn) -> Value {
    collect(conn, Some(&only("glp1")), false, None)
        .await
        .unwrap()["todo"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == "glp1")
        .expect("glp1 card")
        .clone()
}

#[tokio::test]
async fn next_injection_card_follows_the_plan() {
    let mut env = common::setup().await;
    let conn = &mut env.conn;
    let today = today_local();
    seed_dose(conn, today - 27.days(), None, 12.5).await;
    for (weeks, site) in ["abdomen_left", "abdomen_right"]
        .into_iter()
        .cycle()
        .take(6)
        .enumerate()
    {
        conn.execute(
            "INSERT INTO glp1_injections (domain, source, date, drug, dose_mg, site) VALUES (?, ?, ?, ?, ?, ?)",
            params!["glp1", "manual", today - (6 + 7 * weeks as i64).days(), "tirzepatide", 12.5, site],
        )
        .await
        .unwrap();
    }
    // Due tomorrow, at the current dose, between the sites actually in use.
    let card = glp1_card(conn).await;
    assert_eq!(card["dose_mg"], 12.5);
    assert_eq!(card["suggested_site"], "abdomen_right");

    // A step that names another dose: the card stops printing the old one.
    let tomorrow = today + 1.day();
    let mut step = StepInput::new("Перейти на 10 мг", tomorrow);
    step.domain = "glp1".to_string();
    plan_steps_service::create_step(conn, &step, "manual")
        .await
        .unwrap();
    let card = glp1_card(conn).await;
    assert!(card["dose_mg"].is_null(), "{card}");
    assert!(!card["title"].as_str().unwrap().contains("12"), "{card}");

    // A phase that starts with that injection settles it.
    conn.execute("UPDATE glp1_dose_phases SET end_date = ?", params![today])
        .await
        .unwrap();
    seed_dose(conn, tomorrow, None, 10.0).await;
    assert_eq!(glp1_card(conn).await["dose_mg"], 10.0);
}
