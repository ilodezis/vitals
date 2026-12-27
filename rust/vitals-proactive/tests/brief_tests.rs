mod common;

use std::sync::Arc;

use common::*;
use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde_json::{json, Value};

use vitals_core::alerts_service;
use vitals_core::db::DbRowHelpers;
use vitals_core::i18n;
use vitals_core::timeutils::now_local;
use vitals_fitness::nutrition_service::{self, NewMeal};
use vitals_garmin::garmin_service;
use vitals_notify::compose;
use vitals_notify::delivery;
use vitals_proactive::brief::{self, BriefJobDeps, BriefSyncMode};
use vitals_proactive::day_plan;
use vitals_proactive::digest_service;
use vitals_proactive::llm::Llm;
use vitals_settings::prefs;
use vitals_signals::signals_service;
use vitals_weight::weight_service;

fn day() -> Date {
    date(2026, 7, 26)
}

fn garmin_raw() -> Value {
    json!({
        "summary": {"restingHeartRate": 52, "bodyBatteryHighestValue": 84},
        "sleep": {"dailySleepDTO": {"sleepScores": {"overall": {"value": 80}}}},
        "hrv": {"hrvSummary": {"lastNightAvg": 61}}
    })
}

async fn seed_day(db: &vitals_core::db::Db, on_date: Date, weight_kg: Option<f64>) {
    {
        let mut conn = conn_of(db).await;
        garmin_service::ingest_daily(&mut conn, on_date, garmin_raw())
            .await
            .expect("garmin");
        if let Some(weight) = weight_kg {
            weight_service::log_weight(&mut conn, on_date, weight, "manual", None, None, false)
                .await
                .expect("weight");
        }
    }
}

fn job_deps(
    notifier: Arc<FakeNotifier>,
    llm: Arc<FakeLlm>,
    today: Date,
    now: DateTime,
    sync_mode: BriefSyncMode,
) -> BriefJobDeps {
    let llm_dyn: Arc<dyn Llm> = llm;
    BriefJobDeps {
        notifier: Some(notifier),
        llm: llm_dyn,
        today,
        now,
        sync_mode,
    }
}

#[tokio::test]
async fn header_numbers_match_database() {
    i18n::set_current_lang("ru");
    let db = setup().await;
    seed_day(&db, day(), Some(88.0)).await;
    let llm = FakeLlm::with_answer("Восстановление в норме, можно грузиться.");
    {
        let mut conn = conn_of(&db).await;
        let row = brief::generate_brief(&mut conn, llm.as_ref(), Some(day()), "manual")
            .await
            .expect("brief")
            .expect("some");
        assert!(row.content.contains("Сон 80"), "{}", row.content);
        assert!(row.content.contains("HRV 61"));
        assert!(row.content.contains("Пульс покоя 52"));
        assert!(row.content.contains("Body Battery 84"));
        assert!(row.content.contains("Вес 88 кг"));
        assert!(row.content.contains("Восстановление в норме"));
        assert_eq!(row.kind, "daily_brief");
        assert_eq!(row.model.as_deref(), Some("fake/brief"));
    }
}

#[tokio::test]
async fn baseline_norm_and_sd() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        for i in 1..=14 {
            let raw = json!({
                "summary": {
                    "restingHeartRate": if i % 2 == 1 { 51 } else { 53 },
                    "bodyBatteryHighestValue": 84
                },
                "sleep": {"dailySleepDTO": {"sleepScores": {"overall": {"value": if i % 2 == 1 { 83 } else { 87 }}}}},
                "hrv": {"hrvSummary": {"lastNightAvg": 61}}
            });
            garmin_service::ingest_daily(&mut conn, d - i.days(), raw)
                .await
                .expect("garmin");
        }
    }
    seed_day(&db, d, Some(88.0)).await;
    let mut conn = conn_of(&db).await;
    let ctx = brief::build_context(&mut conn, Some(d)).await.expect("ctx");
    assert_eq!(
        ctx["garmin"]["baseline"]["sleep_score"].as_f64(),
        Some(85.0)
    );
    assert_eq!(ctx["garmin"]["baseline"]["resting_hr"].as_f64(), Some(52.0));
    assert_eq!(
        ctx["garmin"]["baseline_sd"]["sleep_score"].as_f64(),
        Some(2.0)
    );
    assert_eq!(
        ctx["garmin"]["baseline_sd"]["resting_hr"].as_f64(),
        Some(1.0)
    );
    assert!(ctx["garmin"]["baseline_sd"].get("hrv_avg").is_none());
    let text = compose::render(&compose::header_blocks(&ctx));
    assert!(text.contains("Сон 80 (ниже нормы 85)"), "{text}");
    assert!(text.contains("Пульс покоя 52"));
    assert!(!text.contains("Пульс покоя 52 ("), "{text}");
}

#[tokio::test]
async fn headline_context_uses_sixty_day_personal_norms() {
    let db = setup().await;
    let d = day();
    let mut rows: Vec<vitals_garmin::models::GarminDaily> = Vec::new();
    let mut today_row = vitals_garmin::models::GarminDaily::new(d);
    today_row.hrv_avg = Some(90.0);
    today_row.sleep_score = Some(80);
    today_row.body_battery_high = Some(75);
    rows.push(today_row);

    // 14 recent days with lower values and 16 older days (days 15..=30) with higher values.
    // A 14-day window would diverge sharply from the shared 60-day personal_norms.
    for i in 1..=30i64 {
        let mut row = vitals_garmin::models::GarminDaily::new(d - i.days());
        let recent = i <= 14;
        row.hrv_avg = Some(if recent { 45.0 } else { 65.0 });
        row.sleep_score = Some(if recent { 65 } else { 85 });
        row.body_battery_high = Some(if recent { 55 } else { 85 });
        rows.push(row);
    }

    let expected = garmin_service::norms_from(
        &rows,
        d,
        garmin_service::NORM_WINDOW_DAYS,
        garmin_service::NORM_MIN_DAYS,
    );
    let mut conn = conn_of(&db).await;
    conn.execute(
        "INSERT INTO garmin_daily (date, domain, source, sleep_score, hrv_avg, body_battery_high) VALUES (?, ?, ?, ?, ?, ?)",
        vitals_core::params![d, "garmin", "garmin_api", 80, 90.0, 75],
    )
    .await
    .unwrap();
    let ctx = brief::headline_context(&mut conn, Some(d), Some(&rows))
        .await
        .unwrap();
    let garmin = &ctx["garmin"];
    assert_eq!(
        garmin["baseline"]["hrv_avg"].as_f64(),
        Some(expected["hrv"].mean)
    );
    assert_eq!(
        garmin["baseline_sd"]["hrv_avg"].as_f64(),
        Some(expected["hrv"].sd)
    );
    assert_eq!(
        garmin["corridor"]["hrv_avg"],
        json!({"lo": expected["hrv"].lo, "hi": expected["hrv"].hi})
    );
    assert_eq!(
        garmin["corridor"]["sleep_score"],
        json!({"lo": expected["sleep"].lo, "hi": expected["sleep"].hi})
    );
    assert_eq!(
        garmin["corridor"]["body_battery_high"],
        json!({"lo": expected["bb"].lo, "hi": expected["bb"].hi})
    );

    // Fewer than NORM_MIN_DAYS (14) yields no norm.
    let ctx_short = brief::headline_context(&mut conn, Some(d), Some(&rows[..10]))
        .await
        .unwrap();
    assert!(ctx_short["garmin"]["baseline"].is_null());
    assert!(ctx_short["garmin"]["corridor"].is_null());
}

#[tokio::test]
async fn sleep_span_is_printed() {
    let db = setup().await;
    let d = day();
    let bed = d.at(0, 58, 0, 0);
    let wake = d.at(8, 40, 0, 0);
    let epoch = date(1970, 1, 1).at(0, 0, 0, 0);
    let to_ms = |dt: DateTime| dt.duration_since(epoch).as_millis() as f64;
    {
        let mut conn = conn_of(&db).await;
        garmin_service::ingest_daily(
            &mut conn,
            d,
            json!({
                "summary": {"restingHeartRate": 52},
                "sleep": {"dailySleepDTO": {
                    "sleepScores": {"overall": {"value": 84}},
                    "sleepTimeSeconds": 7 * 3600 + 42 * 60,
                    "sleepStartTimestampLocal": to_ms(bed),
                    "sleepEndTimestampLocal": to_ms(wake)
                }}
            }),
        )
        .await
        .expect("garmin");
    }
    let mut conn = conn_of(&db).await;
    let ctx = brief::build_context(&mut conn, Some(d)).await.expect("ctx");
    let text = compose::render(&compose::header_blocks(&ctx));
    assert!(
        text.starts_with("Сон 84, 7 ч 42 мин (00:58–08:40) · Пульс покоя 52"),
        "{text}"
    );
}

#[tokio::test]
async fn yesterday_activity_sets_final_steps_against_recap() {
    let db = setup().await;
    let d = day();
    let yesterday = d - 1.day();
    {
        let mut conn = conn_of(&db).await;
        garmin_service::ingest_daily(
            &mut conn,
            yesterday,
            json!({"summary": {"totalSteps": 5024, "activeKilocalories": 1036, "moderateIntensityMinutes": 12}}),
        )
        .await
        .expect("yesterday");
        conn.execute(
            "INSERT INTO notifications (sent_at, category, dedupe_key, channel, payload) \
             VALUES (?, ?, ?, ?, ?)",
            vitals_core::params![
                yesterday.at(23, 45, 0, 0),
                delivery::CATEGORY_EVENING,
                day_plan::dedupe_key(yesterday),
                "telegram",
                vitals_core::SqlVal::Json(
                    json!({"text": "Итог дня: 3466 шагов", "meta": {"steps": 3466}})
                )
            ],
        )
        .await
        .expect("recap");
    }
    seed_day(&db, d, Some(88.0)).await;
    let mut conn = conn_of(&db).await;
    let ctx = brief::build_context(&mut conn, Some(d)).await.expect("ctx");
    assert_eq!(ctx["yesterday"]["evening_steps"], 3466);
    let text = compose::render(&compose::header_blocks(&ctx));
    assert!(
        text.contains(
            "Вчера: 5024 шагов · 1036 ккал актив · 12 мин интенсивности (вечером было 3466)"
        ),
        "{text}"
    );
    assert!(text.find("Вчера:").unwrap() < text.find("Вес 88").unwrap());
}

#[tokio::test]
async fn signals_and_yesterday_nutrition_context() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        signals_service::create_signals(
            &mut conn,
            &[json!({"kind": "exposure", "key": "caffeine_late", "at_time": "22:00"})],
            Some(d - 1.day()),
            "telegram",
            None,
            None,
        )
        .await
        .expect("sig1");
        signals_service::create_signals(
            &mut conn,
            &[json!({"kind": "state", "key": "sleepiness", "value_num": 5})],
            Some(d),
            "telegram",
            None,
            None,
        )
        .await
        .expect("sig2");
        signals_service::create_signals(
            &mut conn,
            &[json!({"kind": "symptom", "key": "headache", "value_num": 3})],
            Some(d - 2.days()),
            "telegram",
            None,
            None,
        )
        .await
        .expect("sig3");
        for (name, cal, prot) in [("Breakfast", 800.0, 80.0), ("Dinner", 850.0, 80.0)] {
            nutrition_service::log_meal(
                &mut conn,
                &NewMeal::new(d - 1.day(), name).macros(Some(cal), Some(prot), None, None),
            )
            .await
            .expect("meal");
        }
        nutrition_service::log_meal(
            &mut conn,
            &NewMeal::new(d, "Oats").macros(Some(250.0), Some(20.0), None, None),
        )
        .await
        .expect("today meal");
    }
    seed_day(&db, d, None).await;
    let mut conn = conn_of(&db).await;
    let ctx = brief::build_context(&mut conn, Some(d)).await.expect("ctx");
    let keys: Vec<&str> = ctx["signals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, vec!["caffeine_late", "sleepiness"]);
    assert_eq!(ctx["signals"][0]["at_time"], "22:00");
    assert_eq!(
        ctx["nutrition"]["date"],
        (d - 1.day()).strftime("%Y-%m-%d").to_string()
    );
    assert_eq!(ctx["nutrition"]["calendar_day_closed"], true);
    assert_eq!(ctx["nutrition"]["entries_logged"], 2);
    assert_eq!(
        ctx["nutrition"]["totals"]["calories"].as_f64(),
        Some(1650.0)
    );
    assert_eq!(
        ctx["nutrition"]["totals"]["protein_g"].as_f64(),
        Some(160.0)
    );
    assert!(ctx["nutrition"]["totals"]["fat_g"].is_null());
    assert_eq!(
        ctx["nutrition"]["goals"]["protein_target_g"].as_f64(),
        Some(150.0)
    );
    let prompt = brief::build_prompt(&ctx);
    assert!(!prompt.contains("\"avg_calories_per_day\": 420"));
    assert!(prompt.contains("\"calories\": 1650.0"));
    assert!(prompt.contains("не переноси значения между датами"));
    assert!(brief::BRIEF_SYSTEM.contains("Текущего утра в JSON нет"));
}

#[tokio::test]
async fn brief_is_the_header_alone_when_all_models_fail() {
    let db = setup().await;
    seed_day(&db, day(), Some(88.0)).await;
    for (label, configure) in [
        ("provider errors", 0),
        ("truncated responses", 1),
        ("empty responses", 2),
    ] {
        let boom = FakeLlm::with_answer("unused");
        for model in ["fake/brief", "fake/digest"] {
            match configure {
                0 => boom.fail_model(model),
                1 => boom.set_error_for(
                    model,
                    vitals_integrations::llm::LlmError::EmptyResponse(
                        "LLM completion truncated by max_tokens".to_string(),
                    ),
                ),
                _ => boom.blank_model(model),
            }
        }
        let mut conn = conn_of(&db).await;
        let row = brief::generate_brief(&mut conn, boom.as_ref(), Some(day()), "manual")
            .await
            .expect(label)
            .expect("the numbers alone still make a brief");
        assert!(!row.content.is_empty(), "{label}");
        assert_eq!(row.model, None, "{label}: no model wrote anything");
        assert!(!row.content.contains("unused"), "{label}");
    }
}

#[tokio::test]
async fn brief_narrative_falls_back_from_dead_brief_model_to_digest() {
    let db = setup().await;
    seed_day(&db, day(), Some(88.0)).await;
    // brief model fails, digest succeeds
    let flaky = FakeLlm::with_answer("unused");
    flaky.fail_model("fake/brief");
    flaky.set_answer_for("fake/digest", "Восстановление в норме, можно грузиться.");
    {
        let mut conn = conn_of(&db).await;
        let row = brief::generate_brief(&mut conn, flaky.as_ref(), Some(day()), "manual")
            .await
            .expect("brief")
            .expect("some");
        assert!(row.content.contains("Восстановление в норме"));
        assert_eq!(row.model.as_deref(), Some("fake/digest"));
        let models: Vec<Option<String>> = flaky.calls_list().into_iter().map(|c| c.model).collect();
        assert_eq!(models[0].as_deref(), Some("fake/brief"));
        assert_eq!(models[1].as_deref(), Some("fake/digest"));
    }
    // blank brief answer falls back too
    let blank = FakeLlm::with_answer("Ровный день.");
    blank.blank_model("fake/brief");
    let (text, model) = brief::narrative(
        blank.as_ref(),
        &json!({"date": day().strftime("%Y-%m-%d").to_string()}),
    )
    .await;
    assert_eq!(text, "Ровный день.");
    assert_eq!(model.as_deref(), Some("fake/digest"));
}

#[tokio::test]
async fn brief_job_sends_the_numbers_when_every_model_is_down() {
    let db = setup().await;
    let d = day();
    seed_day(&db, d, Some(88.0)).await;
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::with_answer("unused");
    llm.set_error_for(
        "fake/brief",
        vitals_integrations::llm::LlmError::EmptyResponse(
            "LLM completion truncated by max_tokens".to_string(),
        ),
    );
    llm.set_error_for(
        "fake/digest",
        vitals_integrations::llm::LlmError::Request("provider down".to_string()),
    );
    let now = d.at(11, 0, 0, 0);
    brief::brief_job_with(
        &db,
        None,
        job_deps(notifier.clone(), llm.clone(), d, now, BriefSyncMode::Skip),
    )
    .await
    .expect("a provider outage must not cost the morning brief");
    assert_eq!(notifier.sent_list().len(), 1);
    let mut conn = conn_of(&db).await;
    assert_eq!(
        digest_service::list_digests(&mut conn, 20, "daily_brief")
            .await
            .expect("digests")
            .len(),
        1
    );
}

#[tokio::test]
async fn model_prompt_allowlist_and_protocol_stripped() {
    let ctx = json!({
        "date": day().strftime("%Y-%m-%d").to_string(),
        "garmin": {"hrv_avg": 34.0, "baseline": {"hrv_avg": 31.1}},
        "day": {"answers": {}},
        "genetics": [{"rsid": "rs1801133", "genotype": "CT"}],
        "labs": {"out_of_range": [{"marker": "ferritin_marker"}]},
        "body_comp": {"scans": []},
        "skincare": {"logs": []},
        "coverage": {"genetics": {"enabled": true}}
    });
    let prompt = brief::build_prompt(&ctx);
    assert!(prompt.contains("\"hrv_avg\": 34.0"));
    for absent in [
        "rs1801133",
        "ferritin_marker",
        "body_comp",
        "skincare",
        "coverage",
    ] {
        assert!(!prompt.contains(absent), "prompt leaked {absent}");
    }
    let stripped = compose::strip_protocol(&json!({
        "glp1": {"drug": "private"},
        "hrt": {"cycle": "private"},
        "coverage": {"glp1": {}, "hrt": {}, "weight": {}},
        "alerts": [{"domain": "hrt", "message": "private"}, {"domain": "labs", "message": "visible"}],
        "timeline": [{"domain": "glp1", "title": "private"}, {"domain": "timeline", "title": "visible"}],
        "milestones": [{"domain": "hrt", "name": "private"}, {"domain": "weight", "name": "visible"}]
    }));
    assert_eq!(stripped["coverage"].as_object().unwrap().len(), 1);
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
}

#[tokio::test]
async fn protocol_never_reaches_brief() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        vitals_therapy::glp1_service::add_dose_phase(
            &mut conn,
            d - 30.days(),
            "semaglutide",
            1.0,
            None,
            None,
        )
        .await
        .expect("phase");
        let supp = vitals_care::supplements_service::SupplementInput {
            name: "Ашваганда".into(),
            key: Some("ashwagandha".into()),
            active: true,
            ..Default::default()
        };
        vitals_care::supplements_service::add_supplement(&mut conn, &supp)
            .await
            .expect("supp");
    }
    seed_day(&db, d, Some(88.0)).await;
    let llm = FakeLlm::with_answer("Норм.");
    {
        let mut conn = conn_of(&db).await;
        let row = brief::generate_brief(&mut conn, llm.as_ref(), Some(d), "manual")
            .await
            .expect("brief")
            .expect("some");
        let stored = row.context_json.as_ref().unwrap();
        for key in compose::PROTOCOL_KEYS {
            assert!(stored.get(*key).is_none(), "leaked {key}");
        }
        let prompt = &llm.calls_list()[0].prompt;
        assert!(!prompt.contains("semaglutide"));
        assert!(!prompt.contains("Ашваганда"));
        let full =
            digest_service::assemble_context(&mut conn, Some(d), 7, "closed_period", None, 90)
                .await
                .expect("ctx");
        assert_eq!(full["glp1"]["drug"], "semaglutide");
        assert_eq!(full["supplements"][0]["name"], "Ашваганда");
    }
}

#[tokio::test]
async fn brief_is_stored_as_own_kind_and_stub_protocol() {
    let db = setup().await;
    seed_day(&db, day(), Some(88.0)).await;
    let llm = FakeLlm::with_answer("Норм.");
    let mut conn = conn_of(&db).await;
    let row = brief::generate_brief(&mut conn, llm.as_ref(), Some(day()), "manual")
        .await
        .expect("brief")
        .expect("some");
    assert_eq!(row.kind, "daily_brief");
    assert!(digest_service::latest_digest(&mut conn, "weekly")
        .await
        .expect("q")
        .is_none());
    assert_eq!(
        digest_service::latest_digest(&mut conn, "daily_brief")
            .await
            .expect("q")
            .unwrap()
            .id,
        row.id
    );
    assert!(digest_service::list_digests(&mut conn, 20, "weekly")
        .await
        .expect("q")
        .is_empty());
}

#[tokio::test]
async fn night_pending_guard_and_drop() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        garmin_service::ingest_daily(
            &mut conn,
            d,
            json!({"summary": {"restingHeartRate": 68, "bodyBatteryHighestValue": 24}}),
        )
        .await
        .expect("garmin");
        weight_service::log_weight(&mut conn, d, 88.0, "manual", None, None, false)
            .await
            .expect("weight");
    }
    let llm = FakeLlm::with_answer("Норм.");
    let mut conn = conn_of(&db).await;
    let row = brief::generate_brief(&mut conn, llm.as_ref(), Some(d), "manual")
        .await
        .expect("brief")
        .expect("some");
    assert!(!row.content.contains("Пульс покоя"));
    assert!(!row.content.contains("Body Battery"));
    assert!(row.content.contains(compose::LINE_NIGHT_PENDING));
    assert!(row.content.contains("Вес 88 кг"));
    assert_eq!(
        row.context_json.as_ref().unwrap()["garmin"]["night_pending"],
        true
    );
    assert!(row.context_json.as_ref().unwrap()["garmin"]["resting_hr"].is_null());
    assert!(row.context_json.as_ref().unwrap()["garmin"]["advice"].is_null());
}

#[tokio::test]
async fn empty_day_rules() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        garmin_service::ingest_daily(&mut conn, d, garmin_raw())
            .await
            .expect("garmin");
    }
    let llm = FakeLlm::with_answer("Норм.");
    {
        let mut conn = conn_of(&db).await;
        assert!(
            brief::generate_brief(&mut conn, llm.as_ref(), Some(d + 5.days()), "manual")
                .await
                .expect("q")
                .is_none()
        );
    }
    let db2 = setup().await;
    let mut conn = conn_of(&db2).await;
    garmin_service::ingest_daily(&mut conn, d, json!({"summary": {"totalSteps": 200}}))
        .await
        .expect("garmin");
    assert!(
        brief::generate_brief(&mut conn, llm.as_ref(), Some(d), "manual")
            .await
            .expect("q")
            .is_none()
    );
    // no garmin but weight + signals -> not empty
    let db3 = setup().await;
    {
        let mut conn = conn_of(&db3).await;
        weight_service::log_weight(&mut conn, d, 88.0, "manual", None, None, false)
            .await
            .expect("w");
        signals_service::create_signals(
            &mut conn,
            &[json!({"kind": "state", "key": "fatigue", "value_num": 4})],
            Some(d),
            "telegram",
            None,
            None,
        )
        .await
        .expect("sig");
    }
    let mut conn = conn_of(&db3).await;
    let row = brief::generate_brief(&mut conn, llm.as_ref(), Some(d), "manual")
        .await
        .expect("q")
        .expect("some");
    assert!(row.content.contains("Вес 88 кг"));
    // old weight -> empty
    let db4 = setup().await;
    let mut conn = conn_of(&db4).await;
    weight_service::log_weight(&mut conn, d - 90.days(), 88.0, "manual", None, None, false)
        .await
        .expect("w");
    assert!(
        brief::generate_brief(&mut conn, llm.as_ref(), Some(d), "manual")
            .await
            .expect("q")
            .is_none()
    );
    // yesterday dinner -> empty
    let db5 = setup().await;
    let mut conn = conn_of(&db5).await;
    nutrition_service::log_meal(
        &mut conn,
        &NewMeal::new(d - 1.day(), "Dinner").macros(Some(850.0), None, None, None),
    )
    .await
    .expect("meal");
    assert!(
        brief::generate_brief(&mut conn, llm.as_ref(), Some(d), "manual")
            .await
            .expect("q")
            .is_none()
    );
    // today's meal -> brief, prompt carries no running total
    let db6 = setup().await;
    {
        let mut conn = conn_of(&db6).await;
        nutrition_service::log_meal(
            &mut conn,
            &NewMeal::new(d, "Oats").macros(Some(250.0), None, None, None),
        )
        .await
        .expect("meal");
    }
    let llm6 = FakeLlm::with_answer("Норм.");
    let mut conn = conn_of(&db6).await;
    let row = brief::generate_brief(&mut conn, llm6.as_ref(), Some(d), "manual")
        .await
        .expect("q")
        .expect("some");
    assert!(row.content.contains("Норм."));
    let prompt = &llm6.calls_list()[0].prompt;
    assert!(prompt.contains("\"nutrition\": null"));
    assert!(!prompt.contains("250"));
    // stale weight header dated
    let old = (d - 7.days()).strftime("%Y-%m-%d").to_string();
    let text = compose::render(&compose::header_blocks(&json!({
        "weight": {"latest_kg": 97.4, "latest_date": old}
    })));
    assert!(text.contains("дн назад"), "{text}");
}

#[tokio::test]
async fn job_waits_for_night_and_respects_patience_window() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        garmin_service::ingest_daily(
            &mut conn,
            d,
            json!({"summary": {"restingHeartRate": 68, "bodyBatteryHighestValue": 24}}),
        )
        .await
        .expect("garmin");
        weight_service::log_weight(&mut conn, d, 88.0, "manual", None, None, false)
            .await
            .expect("w");
    }
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::with_answer("Норм.");
    let d_deps = job_deps(
        notifier.clone(),
        llm.clone(),
        d,
        d.at(11, 0, 0, 0),
        BriefSyncMode::Skip,
    );
    brief::brief_job_with(&db, None, d_deps)
        .await
        .expect("job1");
    assert!(notifier.sent_list().is_empty());
    assert!(llm.calls_list().is_empty());
    {
        let mut conn = conn_of(&db).await;
        assert!(digest_service::list_digests(&mut conn, 20, "daily_brief")
            .await
            .expect("q")
            .is_empty());
        assert!(alerts_service::list_active(&mut conn, None)
            .await
            .expect("alerts")
            .is_empty());
        garmin_service::ingest_daily(&mut conn, d, garmin_raw())
            .await
            .expect("garmin2");
    }
    let d_deps = job_deps(
        notifier.clone(),
        llm.clone(),
        d,
        d.at(12, 0, 0, 0),
        BriefSyncMode::Skip,
    );
    brief::brief_job_with(&db, None, d_deps)
        .await
        .expect("job2");
    let sent = notifier.sent_list();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text.contains("Сон 80"));

    // Out of patience -> sends with pending night and no Body Battery.
    let db2 = setup().await;
    {
        let mut conn = conn_of(&db2).await;
        garmin_service::ingest_daily(
            &mut conn,
            d,
            json!({"summary": {"restingHeartRate": 68, "bodyBatteryHighestValue": 24}}),
        )
        .await
        .expect("garmin");
        weight_service::log_weight(&mut conn, d, 88.0, "manual", None, None, false)
            .await
            .expect("w");
    }
    let notifier2 = FakeNotifier::new();
    let late = d.at(brief::last_attempt_hour(11) as i8, 0, 0, 0);
    let d_deps = job_deps(notifier2.clone(), llm.clone(), d, late, BriefSyncMode::Skip);
    brief::brief_job_with(&db2, None, d_deps)
        .await
        .expect("job3");
    let sent2 = notifier2.sent_list();
    assert_eq!(sent2.len(), 1);
    assert!(sent2[0].text.contains(compose::LINE_NIGHT_PENDING));
    assert!(!sent2[0].text.contains("Body Battery"));
}

#[tokio::test]
async fn job_empty_day_alert_and_dedupe_and_buttons_hint() {
    let db = setup().await;
    let d = day();
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::with_answer("Норм.");
    let now = d.at(11, 0, 0, 0);
    brief::brief_job_with(
        &db,
        None,
        job_deps(notifier.clone(), llm.clone(), d, now, BriefSyncMode::Skip),
    )
    .await
    .expect("job empty");
    assert!(notifier.sent_list().is_empty());
    {
        let mut conn = conn_of(&db).await;
        let alerts = alerts_service::list_active(&mut conn, None)
            .await
            .expect("alerts");
        assert_eq!(alerts.len(), 1);
        assert_eq!(
            alerts[0].opt_str("alert_key"),
            Some(brief::EMPTY_DAY_ALERT_KEY.to_string())
        );
        assert_eq!(alerts[0].opt_str("severity"), Some("info".to_string()));
    }

    // Dedupe / alert clear on a seeded day
    let db2 = setup().await;
    {
        let mut conn = conn_of(&db2).await;
        alerts_service::raise_alert(
            &mut conn,
            "system",
            "info",
            "stale",
            brief::EMPTY_DAY_ALERT_KEY,
            "",
            false,
        )
        .await
        .expect("alert");
    }
    seed_day(&db2, d, Some(88.0)).await;
    let notifier2 = FakeNotifier::new();
    let llm2 = FakeLlm::with_answer("Норм.");
    for _ in 0..2 {
        brief::brief_job_with(
            &db2,
            None,
            job_deps(notifier2.clone(), llm2.clone(), d, now, BriefSyncMode::Skip),
        )
        .await
        .expect("job");
    }
    let sent = notifier2.sent_list();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text.ends_with(day_plan::HINT_FIX));
    assert!(sent[0].buttons.is_some());
    {
        let mut conn = conn_of(&db2).await;
        let alerts = alerts_service::list_active(&mut conn, None)
            .await
            .expect("alerts");
        assert!(!alerts
            .iter()
            .any(|a| a.opt_str("alert_key").as_deref() == Some(brief::EMPTY_DAY_ALERT_KEY)));
        let journal = conn
            .query_all("SELECT * FROM notifications ORDER BY id", vec![])
            .await
            .expect("journal");
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].opt_str("dedupe_key"), Some(brief::dedupe_key(d)));
        assert_eq!(
            journal[0].opt_str("category"),
            Some(delivery::CATEGORY_BRIEF.to_string())
        );
        let briefs = digest_service::list_digests(&mut conn, 20, "daily_brief")
            .await
            .expect("q");
        assert!(!briefs[0].content.contains(day_plan::HINT_FIX));
    }

    // All questions answered -> no hint/buttons
    let db3 = setup().await;
    seed_day(&db3, d, Some(88.0)).await;
    {
        let mut conn = conn_of(&db3).await;
        for q in day_plan::questions() {
            let first = q.labels[0].0.clone();
            day_plan::record_answer(&mut conn, d, q.key, first)
                .await
                .expect("answer");
        }
    }
    let notifier3 = FakeNotifier::new();
    let llm3 = FakeLlm::with_answer("Норм.");
    brief::brief_job_with(
        &db3,
        None,
        job_deps(notifier3.clone(), llm3.clone(), d, now, BriefSyncMode::Skip),
    )
    .await
    .expect("job");
    let sent3 = notifier3.sent_list();
    assert!(sent3[0].buttons.is_none());
    assert!(!sent3[0].text.contains(day_plan::HINT_FIX));
}

#[tokio::test]
async fn failed_reparse_rolls_back_the_whole_batch_before_building_the_brief() {
    let db = setup().await;
    let now = now_local();
    seed_day(&db, now.date(), None).await;
    {
        let mut conn = db.acquire().await.unwrap();
        signals_service::store_raw_text(&mut conn, "two facts", Some("tg:9"), "telegram", false)
            .await
            .unwrap();
        conn.execute_simple(
            "CREATE TRIGGER reject_second BEFORE INSERT ON signals WHEN NEW.key = 'second'
             BEGIN SELECT RAISE(ABORT, 'bad second fact'); END",
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    let bot = FakeNotifier::new();
    let llm = FakeLlm::new("Synthetic reply");
    llm.set_json_result(json!({"signals": [
        {"kind": "state", "key": "first", "value_num": 1},
        {"kind": "state", "key": "second", "value_num": 2}
    ]}));
    brief::brief_job_with(
        &db,
        None,
        job_deps(
            bot.clone(),
            llm.clone(),
            now.date(),
            now,
            BriefSyncMode::Skip,
        ),
    )
    .await
    .unwrap();
    assert!(llm.calls_list().iter().any(|call| call.extract));
    assert_eq!(bot.sent_list().len(), 1);
    let mut conn = db.acquire().await.unwrap();
    let row = conn
        .query_one(
            "SELECT processed_at, (SELECT count(*) FROM signals WHERE raw_id = r.id) AS facts
             FROM raw_payloads r WHERE external_id = 'tg:9'",
            vec![],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.int("facts"), Some(0));
    assert!(row.opt_datetime("processed_at").is_none());
}

#[tokio::test]
async fn dropped_brief_alerts_and_resends_without_model() {
    let db = setup().await;
    let d = day();
    seed_day(&db, d, Some(88.0)).await;
    let notifier = FakeNotifier::failing(1);
    let llm = FakeLlm::with_answer("Норм.");
    let now = d.at(11, 0, 0, 0);
    brief::brief_job_with(
        &db,
        None,
        job_deps(notifier.clone(), llm.clone(), d, now, BriefSyncMode::Skip),
    )
    .await
    .expect("job1");
    assert!(notifier.sent_list().is_empty());
    {
        let mut conn = conn_of(&db).await;
        let alerts = alerts_service::list_active(&mut conn, None)
            .await
            .expect("alerts");
        let alert = alerts
            .iter()
            .find(|a| a.opt_str("alert_key").as_deref() == Some(delivery::DELIVERY_ALERT_KEY))
            .expect("delivery alert");
        assert_eq!(alert.opt_str("entity_ref"), Some("telegram".to_string()));
    }
    brief::brief_job_with(
        &db,
        None,
        job_deps(notifier.clone(), llm.clone(), d, now, BriefSyncMode::Skip),
    )
    .await
    .expect("job2");
    assert_eq!(notifier.sent_list().len(), 1);
    assert_eq!(llm.calls_list().len(), 1);
    let mut conn = conn_of(&db).await;
    let briefs = digest_service::list_digests(&mut conn, 20, "daily_brief")
        .await
        .expect("q");
    assert_eq!(briefs.len(), 1);
    assert!(notifier.sent_list()[0].text.starts_with(&briefs[0].content));
    let alerts = alerts_service::list_active(&mut conn, None)
        .await
        .expect("alerts");
    assert!(!alerts
        .iter()
        .any(|a| a.opt_str("alert_key").as_deref() == Some(delivery::DELIVERY_ALERT_KEY)));
}

#[tokio::test]
async fn sync_failure_does_not_block_brief() {
    let db = setup().await;
    let d = day();
    seed_day(&db, d, Some(88.0)).await;
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::with_answer("Норм.");
    let now = d.at(11, 0, 0, 0);
    brief::brief_job_with(
        &db,
        None,
        job_deps(notifier.clone(), llm.clone(), d, now, BriefSyncMode::Fail),
    )
    .await
    .expect("job");
    assert_eq!(notifier.sent_list().len(), 1);
}

#[tokio::test]
async fn brief_model_falls_back_to_digest_model_when_unset() {
    let mut core = vitals_core::config::CoreConfig::defaults();
    core.llm_model_digest = "x/digest".into();
    core.llm_model_brief = String::new();
    let client = vitals_integrations::llm::LlmClient::new(
        vitals_integrations::llm::LlmConfig::from_core(&core),
    );
    assert_eq!(
        vitals_integrations::llm::LlmClient::brief_model(&client),
        "x/digest"
    );
}

#[tokio::test]
async fn weight_age_suffix_and_prefs_hhmm() {
    let d = date(2026, 11, 29);
    assert_eq!(compose::weight_age_suffix(Some("2026-11-29"), Some(d)), "");
    assert_eq!(
        compose::weight_age_suffix(Some("2026-11-28"), Some(d)),
        " (вчера)"
    );
    assert_eq!(
        compose::weight_age_suffix(Some("2026-11-22"), Some(d)),
        " (7 дн назад)"
    );
    assert_eq!(compose::weight_age_suffix(None, Some(d)), "");
    assert_eq!(prefs::hhmm("11:30"), Some((11, 30)));
    let now = now_local();
    assert!(now.hour() <= 23);
}
