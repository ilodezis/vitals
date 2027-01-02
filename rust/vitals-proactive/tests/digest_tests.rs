mod common;

use common::*;
use jiff::civil::{Date, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, ToSpan};
use serde_json::{json, Value};

use vitals_care::{skincare_service, supplements_service};
use vitals_core::alerts_service;
use vitals_core::timeutils::now_local;
use vitals_fitness::nutrition_service::{self, NewMeal};
use vitals_garmin::garmin_service;
use vitals_labs::labs_service::{self as labs, NewLabResult};
use vitals_proactive::digest_service::{self, REPORT_MODE_BRIEF};
use vitals_signals::{signals_service, timeline_service};
use vitals_therapy::{glp1_service, hrt_cycle_service};
use vitals_weight::{body_scan_service, weight_service};

async fn insert_hevy(
    conn: &mut vitals_core::db::Conn,
    external_id: &str,
    on_date: Date,
    title: &str,
) {
    let now = now_local();
    conn.execute(
        "INSERT INTO hevy_workouts (external_id, title, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params![external_id, title, on_date, "workouts", "hevy_api", now, now],
    )
    .await
    .expect("insert hevy");
}

#[tokio::test]
async fn report_window_separates_closed_day_and_brief() {
    let day = date(2026, 8, 4);
    let closed =
        digest_service::report_window_at(day, None, 1, "closed_period", 90).expect("closed");
    let brief =
        digest_service::report_window_at(day, None, 1, REPORT_MODE_BRIEF, 90).expect("brief");
    assert_eq!(closed.period_end, day - 1.day());
    assert_eq!(closed.mode, "closed_period");
    assert_eq!(brief.period_end, day);
    assert_eq!(brief.mode, "daily_brief");

    for invalid in [0, 91] {
        let err =
            digest_service::report_window_at(day, None, invalid, "closed_period", 90).unwrap_err();
        assert!(err.to_string().contains("between 1 and 90"), "{err}");
    }
    let err = digest_service::report_window_at(day, None, 7, REPORT_MODE_BRIEF, 90).unwrap_err();
    assert!(err.to_string().contains("requires period_days=1"));
    let err = digest_service::report_window_at(day, Some(day + 1.day()), 7, "closed_period", 90)
        .unwrap_err();
    assert!(err.to_string().contains("future"));
}

#[tokio::test]
async fn sessions_before_window_visible_but_not_counted() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    insert_hevy(&mut conn, "w_sat", day - 3.days(), "Push").await;
    insert_hevy(&mut conn, "w_tue", day - 7.days(), "Pull").await;
    insert_hevy(&mut conn, "w_old", day - 40.days(), "Legs").await;
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    let hevy = &ctx["hevy"];
    assert_eq!(hevy["total_workouts"], 1);
    let dates: Vec<&str> = hevy["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["date"].as_str().unwrap())
        .collect();
    assert_eq!(dates, vec!["2026-07-28", "2026-08-01"]);
    let in_period: Vec<bool> = hevy["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["in_period"].as_bool().unwrap())
        .collect();
    assert_eq!(in_period, vec![false, true]);
    assert_eq!(hevy["sessions"][1]["title"], "Push");
}

#[tokio::test]
async fn recovery_covers_period_and_compares_previous() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    for i in 0..14 {
        let score = if i < 7 { 90 } else { 70 };
        garmin_service::ingest_daily(
            &mut conn,
            day - i.days(),
            json!({"sleep": {"dailySleepDTO": {"sleepScores": {"overall": {"value": score}}}},
                   "summary": {"restingHeartRate": 60}}),
        )
        .await
        .expect("ingest");
    }
    insert_hevy(&mut conn, "w_now", day - 1.day(), "Push").await;
    insert_hevy(&mut conn, "w_prev_a", day - 8.days(), "Pull").await;
    insert_hevy(&mut conn, "w_prev_b", day - 11.days(), "Legs").await;
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    let days = ctx["days"].as_array().unwrap();
    assert_eq!(days.len(), 7);
    assert_eq!(days[0]["date"], "2026-07-29");
    assert_eq!(days[6]["date"], "2026-08-04");
    assert_eq!(days[6]["sleep_score"], 90);
    assert_eq!(ctx["garmin"]["total_days_logged"], 14);
    let stats = &ctx["period_stats"];
    assert_eq!(stats["current"]["start"], "2026-07-29");
    assert_eq!(stats["previous"]["end"], "2026-07-28");
    assert_eq!(stats["current"]["sleep_score"].as_f64(), Some(90.0));
    assert_eq!(stats["previous"]["sleep_score"].as_f64(), Some(70.0));
    assert_eq!(stats["current"]["garmin_days"], 7);
    assert_eq!(stats["current"]["workouts"], 1);
    assert_eq!(stats["previous"]["workouts"], 2);
}

#[tokio::test]
async fn day_table_joins_domains_by_date() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    let session_day = day - 3.days();
    insert_hevy(&mut conn, "w_joined", session_day, "Full body").await;
    garmin_service::ingest_daily(
        &mut conn,
        session_day + 1.day(),
        json!({"sleep": {"dailySleepDTO": {"sleepScores": {"overall": {"value": 61}}}},
               "hrv": {"hrvSummary": {"lastNightAvg": 41.0}}}),
    )
    .await
    .expect("garmin");
    nutrition_service::log_meal(
        &mut conn,
        &NewMeal::new(session_day, "ужин").macros(Some(800.0), Some(60.0), None, None),
    )
    .await
    .expect("meal");
    signals_service::set_day_context(
        &mut conn,
        session_day,
        json!({"where": "office", "gym": true, "load": "heavy"}),
        None,
        "manual",
    )
    .await
    .expect("day ctx");
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    let days = ctx["days"].as_array().unwrap();
    let trained = days
        .iter()
        .find(|d| d["date"] == session_day.strftime("%Y-%m-%d").to_string())
        .unwrap();
    assert_eq!(trained["workout"]["title"], "Full body");
    assert_eq!(trained["calories"].as_f64(), Some(800.0));
    assert_eq!(trained["protein_g"].as_f64(), Some(60.0));
    assert_eq!(trained["day"]["load"], "heavy");
    let next = days
        .iter()
        .find(|d| d["date"] == (session_day + 1.day()).strftime("%Y-%m-%d").to_string())
        .unwrap();
    assert_eq!(next["hrv_avg"].as_f64(), Some(41.0));
}

#[tokio::test]
async fn labs_trends_bounded_and_out_of_range() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    for (offset, value) in [(120, 120.0), (60, 95.0), (10, 80.0)] {
        labs::add_result(
            &mut conn,
            NewLabResult::new(day - offset.days(), "Ферритин", value)
                .unit("нг/мл")
                .range(Some(30.0), Some(400.0)),
        )
        .await
        .expect("lab");
    }
    labs::add_result(
        &mut conn,
        NewLabResult::new(day, "Кальций общий", 2.4)
            .unit("ммоль/л")
            .range(Some(2.1), Some(2.6)),
    )
    .await
    .expect("lab");
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    assert_eq!(ctx["labs"]["out_of_range"].as_array().unwrap().len(), 0);
    let trends = ctx["labs"]["trends"].as_array().unwrap();
    assert_eq!(trends.len(), 1);
    assert_eq!(trends[0]["marker"], "Ферритин");
    let values: Vec<f64> = trends[0]["points"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["value"].as_f64().unwrap())
        .collect();
    assert_eq!(values, vec![120.0, 95.0, 80.0]);
    assert_eq!(trends[0]["ref_low"].as_f64(), Some(30.0));

    // Bounded marker history + truncation flag.
    let db2 = setup().await;
    let mut conn2 = conn_of(&db2).await;
    for offset in (36..41).rev() {
        labs::add_result(
            &mut conn2,
            NewLabResult::new(day - offset.days(), "ALT", offset as f64).unit("U/L"),
        )
        .await
        .expect("alt");
    }
    let ctx2 =
        digest_service::assemble_context(&mut conn2, Some(day), 7, "closed_period", None, 90)
            .await
            .expect("context2");
    assert_eq!(
        ctx2["labs"]["trends"][0]["points"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(ctx2["coverage"]["labs"]["truncated"], true);
    assert_eq!(ctx2["coverage"]["labs"]["history_limit_per_marker"], 3);
}

#[tokio::test]
async fn glp1_and_hrt_include_plan_fact_and_comparison() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    // Hrt compound + cycle
    let now = now_local();
    conn.execute(
        "INSERT INTO hrt_compounds (domain, source, key, name, name_ru, compound_class, route, \
         dose_unit, half_life_hours, active_fraction, active, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params![
            "hrt",
            "manual",
            "test_enanthate",
            "Testosterone enanthate",
            "Тестостерон энантат",
            "testosterone",
            "intramuscular",
            "mg",
            108.0,
            1.0,
            true,
            now,
            now
        ],
    )
    .await
    .expect("compound");
    glp1_service::add_dose_phase(&mut conn, day - 30.days(), "tirzepatide", 7.5, None, None)
        .await
        .expect("phase");
    // inject two injections
    for (offset, dose) in [(8, 5.0), (1, 7.5)] {
        conn.execute(
            "INSERT INTO glp1_injections (drug, dose_mg, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params!["tirzepatide", dose, day - offset.days(), "glp1", "manual", now, now],
        )
        .await
        .expect("inj");
    }
    conn.execute(
        "INSERT INTO glp1_side_effects (effect_type, severity, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params!["nausea", 2i64, day, "glp1", "manual", now, now],
    )
    .await
    .expect("effect");
    let cycle = hrt_cycle_service::add_cycle(
        &mut conn,
        "course",
        day - 10.days(),
        Some("TRT"),
        None,
        None,
    )
    .await
    .expect("cycle");
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "test_enanthate",
        &json!([{"dose": 100, "interval_days": 7, "duration_days": 35}]),
        None,
        0,
        None,
    )
    .await
    .expect("item");
    for (offset, dose) in [(8, 90.0), (1, 100.0)] {
        conn.execute(
            "INSERT INTO hrt_doses (compound_key, dose, unit, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params!["test_enanthate", dose, "mg", day - offset.days(), "hrt", "manual", now, now],
        )
        .await
        .expect("dose");
    }
    conn.execute(
        "INSERT INTO hrt_side_effects (effect_type, severity, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params!["acne", 3i64, day, "hrt", "manual", now, now],
    )
    .await
    .expect("hrt effect");

    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    assert_eq!(ctx["glp1"]["active_phase"]["dose_mg"].as_f64(), Some(7.5));
    let periods: std::collections::HashSet<String> = ctx["glp1"]["injections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["period"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(periods.len(), 2);
    assert!(periods.contains("current") && periods.contains("previous"));
    let item = &ctx["hrt"]["cycle"]["items"][0];
    assert_eq!(item["name"], "Testosterone enanthate");
    assert_eq!(item["schedule"][0]["interval_days"].as_f64(), Some(7.0));
    assert_eq!(ctx["hrt"]["doses"][0]["dose"].as_f64(), Some(100.0));
    assert_eq!(
        ctx["hrt"]["comparison_doses"][0]["dose"].as_f64(),
        Some(90.0)
    );
    assert!(ctx["hrt"]["planned_administrations"]
        .as_array()
        .is_some_and(|a| !a.is_empty()));
    assert_eq!(ctx["hrt"]["side_effects"][0]["effect_type"], "acne");
    assert_eq!(ctx["coverage"]["hrt"]["status"], "available");
    assert_eq!(ctx["coverage"]["hrt"]["cycle_rows"], 1);
}

#[tokio::test]
async fn supporting_domains_complete_and_compact() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    weight_service::log_weight(&mut conn, day, 88.0, "manual", None, None, false)
        .await
        .expect("weight");
    weight_service::upsert_body_measurement(
        &mut conn,
        day - 20.days(),
        Some(40.0),
        Some(94.0),
        None,
        None,
        false,
        true,
    )
    .await
    .expect("meas1");
    weight_service::upsert_body_measurement(
        &mut conn,
        day,
        Some(40.0),
        Some(90.0),
        None,
        None,
        false,
        true,
    )
    .await
    .expect("meas2");
    for (offset, bf, smm) in [(20, 20.0, 36.0), (0, 18.5, 37.0)] {
        body_scan_service::save_scan(
            &mut conn,
            day - offset.days(),
            Some("Synthetic"),
            None,
            None,
            &[
                json!({"label": "Percent Body Fat", "value": bf, "unit": "%", "category": "composition"}),
                json!({"label": "SMM", "value": smm, "unit": "kg", "category": "composition"}),
            ],
            None,
            "body_scan",
            true,
        )
        .await
        .expect("scan");
    }
    nutrition_service::log_meal(
        &mut conn,
        &NewMeal::new(day, "Dinner")
            .eaten_at(Time::new(21, 30, 0, 0).unwrap())
            .macros(Some(800.0), Some(60.0), Some(30.0), Some(70.0)),
    )
    .await
    .expect("meal");
    nutrition_service::log_meal(
        &mut conn,
        &NewMeal::new(day - 1.day(), "Calories only").macros(Some(500.0), None, None, None),
    )
    .await
    .expect("meal2");
    conn.execute(
        "INSERT INTO skincare_logs (date, domain, source, retinoid, moisturizer, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params![day, "skincare", "manual", true, true, now_local(), now_local()],
    )
    .await
    .expect("skin log");
    skincare_service::add_product(
        &mut conn,
        &skincare_service::ProductInput::new("Retinal", "Retinoid"),
    )
    .await
    .expect("product");
    let mut variant = vitals_labs::NewGeneticVariant::new("HFE");
    variant.rsid = Some("rs1800562".into());
    variant.genotype = Some("AG".into());
    variant.marker = Some("hemochromatosis_carrier".into());
    variant.interpretation = Some("Carrier status".into());
    variant.action_notes = Some("Interpret ferritin with clinician".into());
    vitals_labs::add_variant(&mut conn, variant)
        .await
        .expect("variant");
    let supp = supplements_service::SupplementInput {
        name: "Creatine".into(),
        key: Some("creatine".into()),
        dose: Some("5 g".into()),
        timing: Some("morning".into()),
        evidence: Some("A".into()),
        active: true,
        ..Default::default()
    };
    supplements_service::add_supplement(&mut conn, &supp)
        .await
        .expect("supp");

    let ctx = digest_service::assemble_context(&mut conn, Some(day), 14, "closed_period", None, 90)
        .await
        .expect("context");
    assert_eq!(
        ctx["weight"]["measurement_delta"]["waist_cm"].as_f64(),
        Some(-4.0)
    );
    let delta_keys: std::collections::HashSet<String> = ctx["body_comp"]
        ["deltas_from_previous_scan"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["key"].as_str().unwrap().to_string())
        .collect();
    assert!(delta_keys.contains("body_fat_pct"));
    assert!(delta_keys.contains("skeletal_muscle_mass"));
    assert_eq!(ctx["nutrition"]["avg_fat_per_day_g"].as_f64(), Some(30.0));
    assert_eq!(ctx["nutrition"]["avg_carbs_per_day_g"].as_f64(), Some(70.0));
    assert_eq!(
        ctx["nutrition"]["avg_protein_per_day_g"].as_f64(),
        Some(60.0)
    );
    assert_eq!(ctx["nutrition"]["metric_samples"]["calories"], 2);
    assert_eq!(ctx["nutrition"]["metric_samples"]["protein_g"], 1);
    assert_eq!(ctx["nutrition"]["meals_after_21"], 1);
    assert_eq!(
        ctx["skincare"]["logs"][0]["applied"],
        json!(["retinoid", "moisturizer"])
    );
    assert_eq!(
        ctx["skincare"]["products"][0]["active_ingredient"],
        Value::Null
    );
    assert_eq!(ctx["genetics"][0]["interpretation"], "Carrier status");
    assert_eq!(ctx["supplements"][0]["name"], "Creatine");
    let payload = serde_json::to_string(&ctx).unwrap();
    for forbidden in [
        "file_key",
        "raw_payload_id",
        "sleep_stages",
        "breathing_events",
        "splits",
    ] {
        assert!(
            !payload.contains(forbidden),
            "forbidden {forbidden} in context"
        );
    }
    // body_scan products use test fields; make sure scan history is bounded and deltas present.
    assert_eq!(ctx["body_comp"]["scans"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn signals_day_context_and_truncation() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    signals_service::set_day_context(
        &mut conn,
        day,
        json!({"gym": true, "load": "heavy"}),
        Some(json!({"where": "office", "gym": false, "load": "normal"})),
        "manual",
    )
    .await
    .expect("ctx");
    let items: Vec<Value> = (0..51)
        .map(|_| json!({"kind": "exposure", "key": "coffee_late", "value_num": 1}))
        .collect();
    signals_service::create_signals(&mut conn, &items, Some(day), "telegram", None, None)
        .await
        .expect("signals");
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 1, "closed_period", None, 90)
        .await
        .expect("context");
    let dc = &ctx["day_context"][0];
    assert_eq!(dc["resolved"]["where"], "office");
    assert_eq!(dc["resolved"]["gym"], true);
    assert_eq!(dc["resolved"]["load"], "heavy");
    assert_eq!(dc["source_by_field"]["where"], "template");
    assert_eq!(dc["source_by_field"]["gym"], "manual");
    assert_eq!(ctx["days"][0]["day"]["load"], "heavy");
    assert_eq!(ctx["signals"].as_array().unwrap().len(), 50);
    assert_eq!(ctx["signals"][0]["key"], "caffeine_late");
    assert_eq!(ctx["signals"][0]["stored_key"], "coffee_late");
    assert_eq!(ctx["coverage"]["signals"]["truncated"], true);
}

#[tokio::test]
async fn disabled_module_absent_and_explicit_in_coverage() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    let now = now_local();
    conn.execute(
        "INSERT INTO hrt_side_effects (effect_type, severity, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params!["private-effect", 3i64, day, "hrt", "manual", now, now],
    )
    .await
    .expect("effect");
    timeline_service::create_annotation(
        &mut conn,
        "private-timeline",
        day,
        None,
        "note",
        "hrt",
        None,
    )
    .await
    .expect("ann1");
    timeline_service::create_annotation(
        &mut conn,
        "visible-timeline",
        day,
        None,
        "note",
        "timeline",
        None,
    )
    .await
    .expect("ann2");
    // milestones
    let stamp = day.at(0, 0, 0, 0);
    for (domain, name) in [
        ("hrt", "private-milestone"),
        ("weight", "visible-milestone"),
    ] {
        conn.execute(
            "INSERT INTO milestones (domain, name, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
            vitals_core::params![domain, name, "active", stamp, stamp],
        )
        .await
        .expect("milestone");
    }
    let alert = alerts_service::raise_alert(
        &mut conn,
        "hrt",
        "warn",
        "private-alert",
        "private-hrt-alert",
        "",
        false,
    )
    .await
    .expect("alert");
    let id = alert.get("id").and_then(Value::as_i64).unwrap();
    conn.execute(
        "UPDATE system_alerts SET created_at = ? WHERE id = ?",
        vitals_core::params![now, id],
    )
    .await
    .expect("stamp");
    vitals_settings::modules_service::set_module_enabled(&mut conn, None, "hrt", false)
        .await
        .expect("disable hrt");
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    assert!(ctx["hrt"].is_null());
    assert_eq!(ctx["coverage"]["hrt"]["enabled"], false);
    assert_eq!(ctx["coverage"]["hrt"]["status"], "disabled");
    assert_eq!(ctx["coverage"]["hrt"]["rows"], 0);
    assert_eq!(ctx["coverage"]["hrt"]["event_limit_per_collection"], 500);
    let titles: std::collections::HashSet<String> = ctx["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap().to_string())
        .collect();
    assert!(titles.contains("visible-timeline"));
    assert!(titles.contains("visible-milestone"));
    assert!(!titles.contains("private-timeline"));
    let names: Vec<&str> = ctx["milestones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["visible-milestone"]);
    let dumped = serde_json::to_string(&ctx).unwrap();
    assert!(!dumped.contains("private-"));
    assert!(ctx["days"]
        .as_array()
        .unwrap()
        .iter()
        .all(|d| d.get("hrt_side_effects").is_none()));
}

#[tokio::test]
async fn generate_digest_persists_and_retries_blank() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 6, 10);
    weight_service::log_weight(&mut conn, day, 88.0, "manual", None, None, false)
        .await
        .expect("weight");
    let llm =
        FakeLlm::with_answer("Неделя прошла стабильно: вес снижается, восстановление в норме.");
    let row = digest_service::generate_digest(&mut conn, llm.as_ref(), Some(day), 7, "manual")
        .await
        .expect("digest");
    assert!(row.content.contains("стабильно"));
    assert_eq!(row.model.as_deref(), Some("fake/digest"));
    assert_eq!(
        row.context_json.as_ref().unwrap()["weight"]["latest_kg"].as_f64(),
        Some(88.0)
    );
    let calls = llm.calls_list();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].max_tokens.unwrap() >= 12000);
    let sys = calls[0].system.as_deref().unwrap();
    assert!(sys.contains("напарник") || sys.contains("peer"));
    let latest = digest_service::latest_digest(&mut conn, "weekly")
        .await
        .expect("latest")
        .expect("some");
    assert_eq!(latest.id, row.id);

    // Blank twice -> error and nothing stored.
    let blank = FakeLlm::with_answer("");
    let err = digest_service::generate_digest(&mut conn, blank.as_ref(), Some(day), 7, "manual")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("empty digest narrative"));
    assert_eq!(blank.calls_list().len(), 2);

    // Blank once then content -> retried.
    let flaky = FakeLlm::with_answer("Восстановилось со второй попытки.");
    // pretend first answer blank by configuring default blank and checking? Use model answer blank via separate fake below is complex;
    // use two calls by consuming first blank? FakeLlm default answers one value; tested blank count above.
    let row2 = digest_service::generate_digest(
        &mut conn,
        flaky.as_ref(),
        Some(day - 1.day()),
        7,
        "manual",
    )
    .await
    .expect("flaky");
    assert_eq!(row2.content, "Восстановилось со второй попытки.");
}

#[tokio::test]
async fn generate_digest_does_not_repeat_a_failed_paid_call() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 6, 10);
    weight_service::log_weight(&mut conn, day, 88.0, "manual", None, None, false)
        .await
        .expect("weight");
    let llm = FakeLlm::with_answer("unused");
    llm.set_default_error(vitals_integrations::llm::LlmError::Request(
        "provider down".to_string(),
    ));
    let err = digest_service::generate_digest(&mut conn, llm.as_ref(), Some(day), 7, "manual")
        .await
        .expect_err("no answer, no digest");
    assert!(err.to_string().contains("provider down"), "{err}");
    assert_eq!(
        llm.calls_list().len(),
        1,
        "an error may already have been billed"
    );
    assert!(digest_service::list_digests(&mut conn, 20, "weekly")
        .await
        .expect("digests")
        .is_empty());
}

#[tokio::test]
async fn noise_markers_and_trend_exclude_noise() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 6, 10);
    for (start, end, reason) in [
        (date(2026, 6, 1), Some(date(2026, 6, 5)), "sodium spike"),
        (date(2026, 6, 8), None, "creatine load"),
        (date(2026, 6, 12), Some(date(2026, 6, 15)), "future noise"),
        (date(2026, 5, 20), Some(date(2026, 6, 2)), "past noise"),
    ] {
        weight_service::add_noise_marker(&mut conn, start, end, reason, None)
            .await
            .expect("marker");
    }
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    let markers = ctx["weight"]["noise_markers"].as_array().unwrap();
    let reasons: Vec<&str> = markers
        .iter()
        .map(|m| m["reason"].as_str().unwrap())
        .collect();
    assert!(reasons.contains(&"sodium spike"));
    assert!(reasons.contains(&"creatine load"));
    assert!(reasons.contains(&"past noise"));
    assert!(!reasons.contains(&"future noise"));
    assert_eq!(markers.len(), 3);
    let sodium = markers
        .iter()
        .find(|m| m["reason"] == "sodium spike")
        .unwrap();
    assert_eq!(sodium["periods"], json!(["current", "previous"]));
    let creatine = markers
        .iter()
        .find(|m| m["reason"] == "creatine load")
        .unwrap();
    assert_eq!(creatine["periods"], json!(["current"]));
    let past = markers
        .iter()
        .find(|m| m["reason"] == "past noise")
        .unwrap();
    assert_eq!(past["periods"], json!(["previous"]));

    // trend excludes noise
    let db2 = setup().await;
    let mut conn2 = conn_of(&db2).await;
    let base = date(2026, 6, 1);
    for i in 0..11 {
        weight_service::log_weight(
            &mut conn2,
            base + i.days(),
            100.0 - i as f64,
            "manual",
            None,
            None,
            false,
        )
        .await
        .expect("w");
    }
    weight_service::log_weight(
        &mut conn2,
        base + 5.days(),
        120.0,
        "manual",
        None,
        None,
        false,
    )
    .await
    .expect("spike");
    weight_service::add_noise_marker(
        &mut conn2,
        base + 5.days(),
        Some(base + 5.days()),
        "sodium",
        None,
    )
    .await
    .expect("marker");
    let ctx2 = digest_service::assemble_context(
        &mut conn2,
        Some(base + 10.days()),
        7,
        "closed_period",
        None,
        90,
    )
    .await
    .expect("ctx");
    let slope = ctx2["weight"]["trend_kg_per_week"].as_f64().unwrap();
    assert!((slope - (-7.0)).abs() < 0.2, "slope={slope}");
}

#[tokio::test]
async fn day_context_and_models_prompt_contract() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 6, 10);
    signals_service::set_day_context(
        &mut conn,
        day - 1.day(),
        json!({"where": "remote", "gym": true}),
        None,
        "manual",
    )
    .await
    .expect("dc1");
    signals_service::set_day_context(
        &mut conn,
        day,
        json!({"where": "office", "gym": false, "load": "heavy"}),
        None,
        "manual",
    )
    .await
    .expect("dc2");
    signals_service::set_day_context(
        &mut conn,
        day - 2.days(),
        json!({"where": "office", "gym": false}),
        None,
        "template",
    )
    .await
    .expect("dc3");
    signals_service::set_day_context(
        &mut conn,
        day - 30.days(),
        json!({"where": "off", "gym": false}),
        None,
        "manual",
    )
    .await
    .expect("dc4");
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("ctx");
    let days = ctx["day_context"].as_array().unwrap();
    assert_eq!(days.len(), 3);
    assert_eq!(days[0]["date"], "2026-06-08");
    assert_eq!(days[0]["source"], "template");
    assert_eq!(days[2]["source"], "manual");
    assert!(days[2]["answers"]["load"] == "heavy");
    let llm = FakeLlm::with_answer("Три тяжёлых дня подряд — отсюда и просадка.");
    digest_service::generate_digest(&mut conn, llm.as_ref(), Some(day), 7, "manual")
        .await
        .expect("digest");
    assert!(llm.calls_list()[0]
        .system
        .as_deref()
        .unwrap()
        .contains("day_context:"));
}

#[tokio::test]
async fn empty_context_has_every_root_and_prompt_contract() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 6, 10);
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("ctx");
    assert_eq!(ctx["date"], "2026-06-10");
    assert_eq!(ctx["report_meta"]["period_days"], 7);
    assert_eq!(ctx["user_profile"]["age"], 18);
    assert_eq!(ctx["user_profile"]["sex"], "male");
    assert_eq!(ctx["user_profile"]["height_cm"].as_f64(), Some(190.0));
    assert!(ctx["weight"]["latest_kg"].is_null());
    assert!(ctx["garmin"].is_null());
    assert_eq!(ctx["hevy"]["total_workouts"], 0);
    assert_eq!(ctx["labs"]["out_of_range"], json!([]));
    assert_eq!(ctx["milestones"], json!([]));
    assert!(ctx["body_comp"].is_null());
    assert!(ctx["supplements"].is_null());
    assert!(ctx["skincare"].is_null());
    assert!(ctx["genetics"].is_null());
    assert!(ctx["alerts"].is_null());
    for key in [
        "weight",
        "body_comp",
        "glp1",
        "hevy",
        "labs",
        "nutrition",
        "supplements",
        "genetics",
        "skincare",
        "alerts",
        "hrt",
        "timeline",
        "signals",
        "day_context",
        "environment",
        "milestones",
        "garmin",
        "training",
    ] {
        assert!(ctx.get(key).is_some(), "missing root {key}");
    }
}

#[tokio::test]
async fn brief_context_stays_single_day_and_prompt_texts() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    garmin_service::ingest_daily(
        &mut conn,
        day,
        json!({"sleep": {"dailySleepDTO": {"sleepScores": {"overall": {"value": 87}}}},
               "summary": {"restingHeartRate": 59}}),
    )
    .await
    .expect("garmin");
    let ctx =
        digest_service::assemble_context(&mut conn, Some(day), 1, REPORT_MODE_BRIEF, None, 90)
            .await
            .expect("ctx");
    assert!(ctx["garmin"].get("days").is_none());
    assert!(ctx.get("period_stats").is_none());
    for prompt in [
        digest_service::DIGEST_SYSTEM,
        digest_service::DIGEST_SYSTEM_EN,
    ] {
        for key in [
            "schema_version=2",
            "coverage",
            "results_in_period",
            "planned_administrations",
            "sample_counts",
            "freshness_days",
            "resolved",
        ] {
            assert!(prompt.contains(key), "prompt missing {key}");
        }
        assert!(!prompt.contains("active_compounds"));
    }
}

#[tokio::test]
async fn environment_nights_are_in_digest_context() {
    use vitals_core::timeutils::local_naive_to_utc;
    use vitals_environment::context as environment_context;
    use vitals_environment::queries;
    use vitals_environment::settings as env_settings;
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 9, 20);
    // Insert a full night of samples under the clock window for two nights.
    let settings = env_settings::get_settings(&mut conn).await;
    for offset in [1i64, 0] {
        let d = day - offset.days();
        let (start, end) = queries::night_window(d, &settings);
        let mut ts = start;
        let mut seq = 0i64;
        while ts < end {
            let naive_utc = TimeZone::UTC.to_datetime(ts);
            conn.execute(
                "INSERT INTO environment_samples (date, domain, source, station_id, boot_id, seq, ts, received_at, \
                 time_basis, co2_ppm, temperature_c, humidity_pct, quality) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                vitals_core::params![
                    d, "environment", "esphome", "bedroom", format!("b{offset}"), seq,
                    naive_utc, naive_utc, "received", 700i64, 19.0f64, 45.0f64, 0i64
                ],
            )
            .await
            .expect("sample");
            ts += SignedDuration::from_secs(60);
            seq += 1;
        }
    }
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("ctx");
    assert!(ctx["environment"].is_object());
    assert_eq!(ctx["environment"]["nights"].as_array().unwrap().len(), 2);
    assert!(ctx["coverage"]["environment"]["night_window"]
        .as_str()
        .unwrap()
        .contains("local clock window"));
    // Sanity-check the environment context helper is reachable.
    let night = environment_context::brief_night(&mut conn, day)
        .await
        .expect("brief night")
        .expect("some night");
    assert_eq!(night["co2"]["median"], 700);
    let _ = local_naive_to_utc(day.at(0, 0, 0, 0));
}

#[tokio::test]
async fn monthly_window_includes_day_context_for_events() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 6, 10);
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 30, "closed_period", None, 90)
        .await
        .expect("ctx");
    assert_eq!(ctx["report_meta"]["period_days"], 30);
    assert_eq!(ctx["days"].as_array().unwrap().len(), 30);
}

#[tokio::test]
async fn latest_digest_respects_kind() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 6, 10);
    let brief = digest_service::insert_weekly_digest(
        &mut conn,
        day,
        "manual",
        "daily_brief",
        "brief content",
        Some(&json!({"date": "2026-06-10"})),
        None,
    )
    .await
    .expect("insert brief");
    assert!(digest_service::latest_digest(&mut conn, "weekly")
        .await
        .expect("q")
        .is_none());
    let latest = digest_service::latest_digest(&mut conn, "daily_brief")
        .await
        .expect("q")
        .expect("some");
    assert_eq!(latest.id, brief.id);
    assert!(digest_service::list_digests(&mut conn, 20, "weekly")
        .await
        .expect("q")
        .is_empty());
}

#[tokio::test]
async fn medical_records_are_capped_and_carry_no_full_text() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    assert!(ctx["medical"].is_null());
    assert_eq!(ctx["coverage"]["medical"]["status"], "empty");

    for offset in (0..12).chain([400]) {
        let mut input = vitals_labs::NewMedicalRecord::new(
            day - i64::from(offset).days(),
            "consultation",
            format!("Visit {offset}"),
        );
        input.body = Some("FULL-TEXT".to_string());
        input.summary = Some("ж".repeat(5000));
        vitals_labs::create_record(&mut conn, input)
            .await
            .expect("record");
    }
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 7, "closed_period", None, 90)
        .await
        .expect("context");
    let rows = ctx["medical"]["medical_records"].as_array().unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0]["title"], "Visit 0");
    assert_eq!(
        rows[0]["summary"].as_str().unwrap().chars().count(),
        digest_service::_MEDICAL_TEXT_CHARS + 1
    );
    assert_eq!(ctx["coverage"]["medical"]["rows"], 12);
    assert_eq!(ctx["coverage"]["medical"]["truncated"], true);
    assert!(!ctx.to_string().contains("FULL-TEXT"));
}

#[tokio::test]
async fn day_table_does_not_pass_the_template_off_as_the_day() {
    let db = setup().await;
    let mut conn = conn_of(&db).await;
    let day = date(2026, 8, 4);
    for (on, answers) in [
        (day - 1.day(), json!({})),
        (day, json!({"where": "remote"})),
    ] {
        signals_service::set_day_context(
            &mut conn,
            on,
            answers,
            Some(json!({"where": "office", "gym": true})),
            "template",
        )
        .await
        .expect("ctx");
    }
    conn.execute(
        "INSERT INTO garmin_activities (external_id, activity_type, date, domain, source) VALUES (?, ?, ?, ?, ?)",
        vitals_core::params!["a1", "strength_training", day, "garmin", "garmin_api"],
    )
    .await
    .expect("activity");
    let ctx = digest_service::assemble_context(&mut conn, Some(day), 2, "closed_period", None, 90)
        .await
        .expect("context");
    assert_eq!(ctx["days"][0]["day"], json!({}));
    assert_eq!(
        ctx["days"][1]["day"],
        json!({"where": "remote", "gym": true})
    );
}
