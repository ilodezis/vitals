//! Data portability — full round-trip, secret exclusion and LLM export.
//! Ported from `tests/test_data_portability.py`.

mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::params;
use vitals_core::timeutils::now_local;
use vitals_platform::data_portability_service::{
    self, export_full, export_llm, import_full, is_secret_setting_key, row_within,
    PortabilityError, BACKUP_VERSION, KIND_LLM,
};

fn d(y: i16, m: i8, day: i8) -> Date {
    Date::new(y, m, day).unwrap()
}

async fn seed(conn: &mut Conn) -> i64 {
    let rp = vitals_core::raw_payload_service::upsert_raw_payload(
        conn,
        "garmin",
        "garmin_api",
        "g1",
        json!({"steps": 8000}),
    )
    .await
    .unwrap();
    let raw_id = rp.int("id").unwrap();

    conn.execute(
        "INSERT INTO weight_logs (date, domain, source, weight_kg, superseded, raw_payload_id, note) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![d(2026, 4, 29), "weight", "garmin_api", 119.1, true, raw_id, SqlVal::NullText],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO weight_logs (date, domain, source, weight_kg, superseded, note) VALUES (?, ?, ?, ?, ?, ?)",
        params![d(2026, 4, 29), "weight", "manual", 118.5, false, "утро"],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO body_measurements (date, domain, source, waist_cm, neck_cm) VALUES (?, ?, ?, ?, ?)",
        params![d(2026, 4, 29), "weight", "manual", 100.0, 42.0],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO glp1_injections (date, domain, source, drug, dose_mg, site) VALUES (?, ?, ?, ?, ?, ?)",
        params![d(2026, 4, 28), "glp1", "manual", "tirzepatide", 5.0, "abdomen_left"],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO garmin_daily \
         (date, domain, source, raw_payload_id, steps, sleep_seconds, sleep_score, resting_hr, sleep_stages, breathing_events) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            d(2026, 4, 29).into(),
            "garmin".into(),
            "garmin_api".into(),
            SqlVal::Int(raw_id),
            SqlVal::Int(8000),
            SqlVal::Int(27000),
            SqlVal::Int(80),
            SqlVal::Int(55),
            SqlVal::Json(json!([
                {"start": "2026-04-28T23:00:00", "end": "2026-04-28T23:30:00", "stage": "light"},
                {"start": "2026-04-28T23:30:00", "end": "2026-04-29T01:00:00", "stage": "deep"}
            ])),
            SqlVal::Json(json!([
                {"start": "2026-04-28T23:00:00", "end": "2026-04-29T01:00:00", "value": 0}
            ])),
        ],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO garmin_activities \
         (date, domain, source, external_id, activity_type, name, elevation_gain_m, training_effect_aerobic, hr_zone_seconds, splits) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            d(2026, 4, 29).into(),
            "garmin".into(),
            "garmin_api".into(),
            "act1".into(),
            "running".into(),
            "Run".into(),
            SqlVal::Float(42.0),
            SqlVal::Float(3.4),
            SqlVal::Json(json!([{"zone": 1, "secs": 120.0, "low_hr": 101}])),
            SqlVal::Json(json!([{"index": 1, "distance_m": 1000.0, "avg_hr": 150}])),
        ],
    )
    .await
    .unwrap();
    for (series, ts, value) in [
        ("stress", "2026-04-29 08:00:00", 43.0),
        ("body_battery", "2026-04-29 08:00:00", 72.0),
        ("sleep_hr", "2026-04-28 23:10:00", 58.0),
    ] {
        let ts = vitals_core::timeutils::parse_datetime(ts).unwrap();
        conn.execute(
            "INSERT INTO garmin_intraday (date, domain, source, raw_payload_id, series_type, ts, value) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![d(2026, 4, 29), "garmin", "garmin_api", raw_id, series, ts, value],
        )
        .await
        .unwrap();
    }
    conn.execute(
        "INSERT INTO lab_results (date, domain, source, marker, value, unit, ref_low, ref_high, flag) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![d(2026, 4, 1), "labs", "lab_parser", "glucose", 5.1, "mmol/L", 3.9, 5.5, "normal"],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO supplements (domain, source, name, key, dose, evidence, active) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params!["supplements", "manual", "Omega-3", "omega3", "2g", "A", true],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES (?, ?)",
        vec!["ui_pref".into(), SqlVal::Json(json!({"theme": "dim"}))],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES (?, ?)",
        vec![
            "garmin_oauth_token".into(),
            SqlVal::Json(json!("super-secret-xyz")),
        ],
    )
    .await
    .unwrap();

    let workout_id = conn
        .insert(
            "INSERT INTO hevy_workouts (date, domain, source, external_id, title, program, duration_seconds) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![d(2026, 4, 27), "workouts", "hevy_api", "w1", "Push", "A", 3600],
        )
        .await
        .unwrap();
    let exercise_id = conn
        .insert(
            "INSERT INTO hevy_exercises (workout_id, exercise_index, title, exercise_template_id) VALUES (?, ?, ?, ?) RETURNING id",
            params![workout_id, 0, "Bench Press", "bp"],
        )
        .await
        .unwrap();
    for (idx, weight, reps, rpe) in [(0, 80.0, 8, Some(8.0)), (1, 80.0, 7, None)] {
        conn.execute(
            "INSERT INTO hevy_sets (exercise_id, set_index, set_type, weight_kg, reps, rpe) VALUES (?, ?, ?, ?, ?, ?)",
            vec![
                SqlVal::Int(exercise_id),
                SqlVal::Int(idx),
                "normal".into(),
                SqlVal::Float(weight),
                SqlVal::Int(reps),
                SqlVal::float_opt(rpe),
            ],
        )
        .await
        .unwrap();
    }

    // HRT protocol rows (catalog-free direct inserts).
    let cycle_id = conn
        .insert(
            "INSERT INTO hrt_cycles (domain, source, name, kind, start_date) VALUES (?, ?, ?, ?, ?) RETURNING id",
            params!["hrt", "manual", "Cut", "course", d(2026, 4, 1)],
        )
        .await
        .unwrap();
    conn.execute(
        "INSERT INTO hrt_cycle_items (cycle_id, compound_key, unit, start_offset_days, schedule) VALUES (?, ?, ?, ?, ?)",
        vec![
            SqlVal::Int(cycle_id),
            "stanozolol_oral".into(),
            "mg".into(),
            SqlVal::Int(28),
            SqlVal::Json(json!([{"dose": 30, "interval_days": 1, "duration_days": 28}])),
        ],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO hrt_doses (date, domain, source, compound_key, dose, unit, brand, lab) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![d(2026, 4, 20), "hrt", "manual", "testosterone_enanthate", 250.0, "mg", "TestBrand", "UGL"],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO hrt_side_effects (date, domain, source, effect_type, severity) VALUES (?, ?, ?, ?, ?)",
        params![d(2026, 4, 21), "hrt", "manual", "acne", 2],
    )
    .await
    .unwrap();
    let template_id = conn
        .insert(
            "INSERT INTO hrt_cycle_templates (domain, source, name, kind) VALUES (?, ?, ?, ?) RETURNING id",
            params!["hrt", "manual", "Cut tpl", "course"],
        )
        .await
        .unwrap();
    conn.execute(
        "INSERT INTO hrt_cycle_template_items (template_id, compound_key, unit, start_offset_days, schedule) VALUES (?, ?, ?, ?, ?)",
        vec![
            SqlVal::Int(template_id),
            "stanozolol_oral".into(),
            "mg".into(),
            SqlVal::Int(28),
            SqlVal::Json(json!([{"dose": 30, "interval_days": 1, "duration_days": 28}])),
        ],
    )
    .await
    .unwrap();

    // A published report is an outward-facing artifact, never a backup row.
    conn.execute(
        "INSERT INTO shared_reports (token, password_hash, title, domains, period_start, period_end, snapshot, expires_at, opened_count) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            "tok-abc".into(),
            "$2b$04$hash".into(),
            "Endocrinologist".into(),
            SqlVal::Json(json!(["labs"])),
            d(2026, 3, 1).into(),
            d(2026, 3, 30).into(),
            SqlVal::Json(json!({"blocks": {"labs": {"markers": [{"marker": "Ферритин"}]}}})),
            SqlVal::DateTime(now_local() + 30.days()),
            SqlVal::Int(0),
        ],
    )
    .await
    .unwrap();
    raw_id
}

fn normalize(snapshot: &Value) -> Value {
    let Some(obj) = snapshot.as_object() else {
        return json!({});
    };
    let mut out = serde_json::Map::new();
    for (key, rows) in obj {
        if key == "metadata" {
            continue;
        }
        let mut items: Vec<String> = rows
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|r| serde_json::to_string(r).unwrap())
                    .collect()
            })
            .unwrap_or_default();
        items.sort();
        out.insert(key.clone(), json!(items));
    }
    Value::Object(out)
}

#[tokio::test]
async fn full_roundtrip_replace_is_stable() {
    let mut env = common::setup().await;
    seed(&mut env.conn).await;
    let snap1 = export_full(&mut env.conn).await.unwrap();
    assert_eq!(snap1["metadata"]["version"], BACKUP_VERSION);
    assert_eq!(snap1["metadata"]["kind"], "full_backup");
    assert_eq!(snap1["metadata"]["timezone"], "UTC");

    let stats = import_full(&mut env.conn, &snap1).await.unwrap();
    assert_eq!(stats.counts.get("weight_logs"), Some(&2));
    assert_eq!(stats.counts.get("hevy_exercises"), Some(&1));
    assert_eq!(stats.counts.get("hevy_sets"), Some(&2));
    assert_eq!(stats.counts.get("garmin_intraday"), Some(&3));
    let series: std::collections::HashSet<&str> = snap1["garmin_intraday"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["series_type"].as_str().unwrap())
        .collect();
    assert_eq!(
        series,
        ["stress", "body_battery", "sleep_hr"].into_iter().collect()
    );
    let daily = &snap1["garmin_daily"][0];
    assert_eq!(daily["sleep_stages"][0]["stage"], "light");
    assert_eq!(daily["breathing_events"][0]["value"], 0);

    let snap2 = export_full(&mut env.conn).await.unwrap();
    assert_eq!(normalize(&snap1), normalize(&snap2));
}

#[tokio::test]
async fn backup_reads_large_tables_in_chunks_without_losing_rows() {
    let mut env = common::setup().await;
    // Several chunks of rows, the last one partial, with a gap in the ids.
    env.conn
        .execute_simple(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 1201) \
             INSERT INTO garmin_intraday(id,series_type,ts,value,date,domain,source) \
             SELECT i * 3,'stress','2026-04-01 00:00:00',i,'2026-04-01','garmin','garmin' FROM n",
        )
        .await
        .unwrap();
    env.conn.commit().await.unwrap();

    let snap = export_full(&mut env.conn).await.unwrap();

    let ids: Vec<i64> = snap["garmin_intraday"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, (1..=1201).map(|i| i * 3).collect::<Vec<_>>());
    assert!(
        !env.conn.is_in_transaction(),
        "the backup must close the snapshot it opened"
    );
}

#[tokio::test]
async fn import_is_idempotent_and_preserves_fk_links() {
    let mut env = common::setup().await;
    seed(&mut env.conn).await;
    let snap = export_full(&mut env.conn).await.unwrap();
    import_full(&mut env.conn, &snap).await.unwrap();
    import_full(&mut env.conn, &snap).await.unwrap();
    let after = export_full(&mut env.conn).await.unwrap();
    assert_eq!(normalize(&snap), normalize(&after));

    let sets = env
        .conn
        .query_all("SELECT * FROM hevy_sets", vec![])
        .await
        .unwrap();
    let exercises = env
        .conn
        .query_all("SELECT * FROM hevy_exercises", vec![])
        .await
        .unwrap();
    let workouts = env
        .conn
        .query_all("SELECT * FROM hevy_workouts", vec![])
        .await
        .unwrap();
    let exercise_ids: Vec<i64> = exercises.iter().filter_map(|r| r.int("id")).collect();
    let workout_ids: Vec<i64> = workouts.iter().filter_map(|r| r.int("id")).collect();
    assert!(!sets.is_empty());
    assert!(sets
        .iter()
        .all(|s| exercise_ids.contains(&s.int("exercise_id").unwrap())));
    assert!(exercises
        .iter()
        .all(|e| workout_ids.contains(&e.int("workout_id").unwrap())));

    let raw_ids: Vec<i64> = env
        .conn
        .query_all("SELECT * FROM raw_payloads", vec![])
        .await
        .unwrap()
        .iter()
        .filter_map(|r| r.int("id"))
        .collect();
    let linked = env
        .conn
        .query_all(
            "SELECT * FROM weight_logs WHERE raw_payload_id IS NOT NULL",
            vec![],
        )
        .await
        .unwrap();
    assert!(!linked.is_empty());
    assert!(linked
        .iter()
        .all(|w| raw_ids.contains(&w.int("raw_payload_id").unwrap())));
}

#[tokio::test]
async fn import_validation_is_clean_and_never_silent() {
    let mut env = common::setup().await;
    let non_object = json!(["not", "a", "dict"]);
    assert!(matches!(
        import_full(&mut env.conn, &non_object).await,
        Err(PortabilityError(_))
    ));

    let no_meta = json!({"weight_logs": []});
    let err = import_full(&mut env.conn, &no_meta).await.unwrap_err();
    assert!(err.0.contains("metadata"), "{}", err.0);

    let unknown = json!({"metadata": {"version": "1.0"}, "not_a_real_table": [{"x": 1}]});
    let err = import_full(&mut env.conn, &unknown).await.unwrap_err();
    assert!(
        err.0.contains("Unknown") || err.0.contains("Неизвестн"),
        "{}",
        err.0
    );

    let not_list = json!({"metadata": {"version": "1.0"}, "weight_logs": {"oops": true}});
    let err = import_full(&mut env.conn, &not_list).await.unwrap_err();
    assert!(
        err.0.contains("list") || err.0.contains("списком"),
        "{}",
        err.0
    );
}

#[tokio::test]
async fn secrets_are_never_exported_nor_deleted() {
    let mut env = common::setup().await;
    seed(&mut env.conn).await;
    let snap = export_full(&mut env.conn).await.unwrap();
    let keys: Vec<&str> = snap["app_settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap())
        .collect();
    assert!(keys.contains(&"ui_pref"));
    assert!(!keys.contains(&"garmin_oauth_token"));
    assert!(is_secret_setting_key("twofa_secret"));
    assert!(is_secret_setting_key("GARMIN_API_KEY"));
    assert!(!is_secret_setting_key("ui_language"));

    import_full(&mut env.conn, &snap).await.unwrap();
    let secret = env
        .conn
        .query_one(
            "SELECT * FROM app_settings WHERE key = ?",
            params!["garmin_oauth_token"],
        )
        .await
        .unwrap();
    assert!(secret.is_some());

    // A forged file cannot plant one.
    let mut forged = snap.clone();
    forged["app_settings"]
        .as_array_mut()
        .unwrap()
        .push(json!({"key": "planted_token", "value": "x"}));
    import_full(&mut env.conn, &forged).await.unwrap();
    let planted = env
        .conn
        .query_one(
            "SELECT * FROM app_settings WHERE key = ?",
            params!["planted_token"],
        )
        .await
        .unwrap();
    assert!(planted.is_none());
}

#[tokio::test]
async fn shared_reports_are_neither_exported_nor_resurrected() {
    let mut env = common::setup().await;
    seed(&mut env.conn).await;
    let snap = export_full(&mut env.conn).await.unwrap();
    assert!(snap.get("shared_reports").is_none());
    assert!(!serde_json::to_string(&snap)
        .unwrap()
        .contains("$2b$04$hash"));

    import_full(&mut env.conn, &snap).await.unwrap();
    let rows = env
        .conn
        .query_all("SELECT * FROM shared_reports", vec![])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].str("token").as_deref(), Some("tok-abc"));

    let mut forged = snap.clone();
    forged["shared_reports"] = json!([{
        "id": 999, "token": "planted", "password_hash": "x", "title": "planted",
        "domains": [], "period_start": "2026-01-01", "period_end": "2026-01-02",
        "labs_flagged_only": false, "snapshot": null,
        "expires_at": "2030-01-01T00:00:00", "opened_count": 0
    }]);
    import_full(&mut env.conn, &forged).await.unwrap();
    let tokens: Vec<String> = env
        .conn
        .query_all("SELECT * FROM shared_reports", vec![])
        .await
        .unwrap()
        .iter()
        .filter_map(|r| r.str("token"))
        .collect();
    assert_eq!(tokens, vec!["tok-abc"]);
}

#[tokio::test]
async fn llm_export_is_clean_and_carries_the_tree() {
    let mut env = common::setup().await;
    seed(&mut env.conn).await;
    let out = export_llm(&mut env.conn, None, None, None).await.unwrap();
    assert!(out.get("raw_payloads").is_none());
    assert!(out.get("system_alerts").is_none());
    assert!(out["profile"]["exported_at"].as_str().is_some());
    assert!(out["profile"].get("period").is_none());
    assert_eq!(out["weight_history"].as_array().unwrap().len(), 1);
    assert_eq!(out["weight_history"][0]["weight_kg"], 118.5);
    assert!(out["weight_history"][0].get("id").is_none());
    assert_eq!(out["biomarkers"][0]["marker"], "glucose");
    assert_eq!(out["workouts"][0]["exercises"][0]["title"], "Bench Press");
    assert_eq!(
        out["workouts"][0]["exercises"][0]["sets"][0]["weight_kg"],
        80.0
    );
    assert_eq!(out["body_scans"], json!([]));

    let daily = &out["garmin_daily"][0];
    assert_eq!(daily["date"], "2026-04-29");
    assert_eq!(daily["sleep_seconds"], 27000);
    assert_eq!(daily["sleep_stages"][0]["stage"], "light");
    assert_eq!(daily["breathing_events"][0]["value"], 0);
    assert!(daily.get("id").is_none());
    assert!(daily.get("raw_payload_id").is_none());
    assert!(daily.get("domain").is_none());

    let act = &out["garmin_activities"][0];
    assert_eq!(act["activity_type"], "running");
    assert_eq!(act["elevation_gain_m"], 42.0);
    assert_eq!(act["hr_zone_seconds"][0]["secs"], 120.0);
    assert!(act.get("external_id").is_none());

    assert_eq!(out["hrt_doses"][0]["compound"], "testosterone_enanthate");
    assert_eq!(out["hrt_doses"][0]["brand"], "TestBrand");
    assert_eq!(out["hrt_side_effects"][0]["effect_type"], "acne");
    assert_eq!(out["hrt_cycles"][0]["kind"], "course");
    assert_eq!(out["hrt_cycles"][0]["items"][0]["start_offset_days"], 28);
    assert_eq!(out["hrt_cycle_templates"][0]["name"], "Cut tpl");
}

#[tokio::test]
async fn llm_export_windows_and_catalogs() {
    let mut env = common::setup().await;
    for (date, kg) in [
        (d(2026, 3, 31), 101.0),
        (d(2026, 4, 1), 100.0),
        (d(2026, 4, 15), 99.0),
        (d(2026, 4, 30), 98.0),
        (d(2026, 5, 1), 97.0),
    ] {
        common::seed_weight(&mut env.conn, date, kg).await;
    }
    vitals_therapy::glp1_service::add_dose_phase(
        &mut env.conn,
        d(2026, 1, 1),
        "semaglutide",
        0.25,
        Some(d(2026, 3, 15)),
        None,
    )
    .await
    .unwrap();
    vitals_therapy::glp1_service::add_dose_phase(
        &mut env.conn,
        d(2026, 3, 20),
        "semaglutide",
        0.5,
        Some(d(2026, 4, 10)),
        None,
    )
    .await
    .unwrap();
    vitals_therapy::glp1_service::add_dose_phase(
        &mut env.conn,
        d(2026, 4, 11),
        "semaglutide",
        1.0,
        Some(d(2026, 5, 4)),
        None,
    )
    .await
    .unwrap();
    vitals_therapy::glp1_service::add_dose_phase(
        &mut env.conn,
        d(2026, 5, 5),
        "semaglutide",
        1.7,
        None,
        None,
    )
    .await
    .unwrap();
    for (date, end, title) in [
        (
            d(2026, 3, 28),
            Some(d(2026, 4, 2)),
            "Trip overlapping start",
        ),
        (d(2026, 4, 29), Some(d(2026, 5, 3)), "Trip overlapping end"),
        (d(2026, 5, 2), Some(d(2026, 5, 6)), "Trip after"),
    ] {
        env.conn
            .execute(
                "INSERT INTO annotations (date, end_date, domain, source, kind, title) VALUES (?, ?, ?, ?, ?, ?)",
                params![date, end, "timeline", "manual", "travel", title],
            )
            .await
            .unwrap();
    }
    env.conn
        .execute(
            "INSERT INTO supplements (domain, source, name, key, active) VALUES (?, ?, ?, ?, ?)",
            params!["supplements", "manual", "Magnesium", "magnesium", true],
        )
        .await
        .unwrap();

    let april = export_llm(
        &mut env.conn,
        None,
        Some(d(2026, 4, 1)),
        Some(d(2026, 4, 30)),
    )
    .await
    .unwrap();
    assert_eq!(
        april["profile"]["period"],
        json!({"since": "2026-04-01", "until": "2026-04-30"})
    );
    let dates: Vec<&str> = april["weight_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["date"].as_str().unwrap())
        .collect();
    assert_eq!(dates, vec!["2026-04-01", "2026-04-15", "2026-04-30"]);
    let doses: Vec<f64> = april["glp1_dose_phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["dose_mg"].as_f64().unwrap())
        .collect();
    assert_eq!(doses, vec![0.5, 1.0]);
    let trips: Vec<&str> = april["timeline_annotations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        trips,
        vec!["Trip overlapping start", "Trip overlapping end"]
    );

    let until_only = export_llm(&mut env.conn, None, None, Some(d(2026, 4, 15)))
        .await
        .unwrap();
    assert_eq!(
        until_only["profile"]["period"],
        json!({"until": "2026-04-15"})
    );
    let dates: Vec<&str> = until_only["weight_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["date"].as_str().unwrap())
        .collect();
    assert_eq!(dates, vec!["2026-03-31", "2026-04-01", "2026-04-15"]);

    // An open phase that started before the window survives the cut.
    let since = export_llm(&mut env.conn, None, Some(d(2026, 1, 1)), None)
        .await
        .unwrap();
    let doses: Vec<f64> = since["glp1_dose_phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["dose_mg"].as_f64().unwrap())
        .collect();
    assert_eq!(doses, vec![0.25, 0.5, 1.0, 1.7]);

    assert!(export_llm(
        &mut env.conn,
        None,
        Some(d(2026, 5, 10)),
        Some(d(2026, 5, 1))
    )
    .await
    .is_err());
}

#[tokio::test]
async fn llm_export_domain_filter_signal_aliases_and_environment() {
    let mut env = common::setup().await;
    common::seed_weight(&mut env.conn, d(2026, 4, 25), 100.0).await;
    for (key, misparse) in [
        ("head_ache", false),
        ("headache", false),
        ("sleepiness", true),
    ] {
        env.conn
            .execute(
                "INSERT INTO signals (date, domain, source, kind, key, batch_id, misparse) VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![d(2026, 4, 25), "signals", "telegram", "symptom", key, "b1", misparse],
            )
            .await
            .unwrap();
    }
    env.conn
        .execute(
            "INSERT INTO environment_hourly (station_id, hour_start, sample_count, coverage_pct, co2_mean, co2_max, temp_mean, rh_mean, date, domain, source) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                "bedroom",
                vitals_core::timeutils::parse_datetime("2026-04-24 23:00:00").unwrap(),
                360,
                100.0,
                900.0,
                1100,
                21.5,
                40.4,
                d(2026, 4, 25),
                "environment",
                "esphome"
            ],
        )
        .await
        .unwrap();

    let out = export_llm(&mut env.conn, None, None, None).await.unwrap();
    let keys: Vec<&str> = out["signals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, vec!["headache", "headache"]);

    let only_weight = export_llm(
        &mut env.conn,
        Some(&["weight_history".to_string(), "signals".to_string()]),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(only_weight.get("profile").is_some());
    assert!(only_weight.get("weight_history").is_some());
    assert!(only_weight.get("signals").is_some());
    assert!(only_weight.get("biomarkers").is_none());

    let air = export_llm(
        &mut env.conn,
        Some(&["environment_hours".to_string()]),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(air["environment_hours"].as_array().unwrap().len(), 1);
    assert_eq!(air["environment_hours"][0]["date"], "2026-04-25");

    let err = export_llm(&mut env.conn, Some(&["nope".to_string()]), None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown domains"), "{err}");
}

#[test]
fn row_within_matches_the_python_window_rules() {
    let point = json!({"date": "2026-04-10"});
    assert!(row_within(&point, Some("2026-04-01"), Some("2026-04-30")));
    assert!(!row_within(&point, Some("2026-04-11"), None));
    assert!(!row_within(&point, None, Some("2026-04-09")));
    assert!(row_within(
        &json!({"name": "catalog"}),
        Some("2026-04-01"),
        None
    ));

    let span = json!({"date": "2026-03-28", "end_date": "2026-04-02"});
    assert!(row_within(&span, Some("2026-04-01"), None));
    let after = json!({"date": "2026-05-02", "end_date": "2026-05-06"});
    assert!(!row_within(&after, None, Some("2026-04-30")));
    let open = json!({"start_date": "2020-01-01"});
    assert!(row_within(&open, Some("2026-01-01"), None));
    let future = json!({"start_date": "2026-05-05"});
    assert!(!row_within(&future, None, Some("2026-04-30")));
}

#[test]
fn import_stats_summary_labels_known_tables() {
    let mut counts = std::collections::BTreeMap::new();
    counts.insert("signals".to_string(), 3);
    counts.insert("day_context".to_string(), 2);
    counts.insert("body_scans".to_string(), 1);
    counts.insert("milestones".to_string(), 4);
    counts.insert("noise_markers".to_string(), 5);
    let stats = data_portability_service::ImportStats {
        counts,
        skipped_tables: Vec::new(),
    };
    vitals_core::i18n::set_current_lang("en");
    let summary = stats.summary();
    for table in [
        "signals",
        "day_context",
        "body_scans",
        "milestones",
        "noise_markers",
    ] {
        let label = vitals_core::i18n::t(&format!("import.label.{table}"), &[]);
        assert!(summary.contains(&label), "{summary} missing {label}");
    }
    assert!(!summary.contains("and 15 more"));
    assert_eq!(stats.total(), 15);
    assert_eq!(KIND_LLM, "llm_export");
}

#[tokio::test]
async fn environment_hours_are_part_of_the_full_backup() {
    let mut env = common::setup().await;
    env.conn
        .execute(
            "INSERT INTO environment_hourly (station_id, hour_start, sample_count, coverage_pct, co2_mean, date, domain, source) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                "bedroom",
                vitals_core::timeutils::parse_datetime("2026-04-24 23:00:00").unwrap(),
                360,
                100.0,
                900.0,
                d(2026, 4, 25),
                "environment",
                "esphome"
            ],
        )
        .await
        .unwrap();
    let snap = export_full(&mut env.conn).await.unwrap();
    assert_eq!(snap["environment_hourly"].as_array().unwrap().len(), 1);
    assert!(snap.get("environment_samples").is_none());
    let stats = import_full(&mut env.conn, &snap).await.unwrap();
    assert_eq!(stats.counts.get("environment_hourly"), Some(&1));
}

#[tokio::test]
async fn import_rejects_unparseable_scalars_and_rolls_back_partial_rows() {
    let mut env = common::setup().await;
    seed(&mut env.conn).await;
    env.conn.commit().await.unwrap();
    let snap = export_full(&mut env.conn).await.unwrap();

    let mut bad_number = snap.clone();
    bad_number["meal_logs"] = json!([{
        "id": 1,
        "name": "Oats",
        "eaten_at": "08:30:00",
        "calories": "12,5",
        "protein_g": 10.0,
        "date": "2026-04-29",
        "domain": "nutrition",
        "source": "manual",
        "created_at": "2026-04-29T10:00:00",
        "updated_at": "2026-04-29T10:00:00"
    }]);

    let mut bad_date = snap.clone();
    bad_date["weight_logs"][0]["date"] = json!("not-a-date");

    let mut bad_datetime = snap.clone();
    bad_datetime["raw_payloads"][0]["fetched_at"] = json!("yesterday-ish");

    let mut bad_bool = snap.clone();
    bad_bool["supplements"][0]["active"] = json!("maybe");

    let mut bad_int = snap.clone();
    bad_int["raw_payloads"][0]["id"] = json!("not-an-int");

    for (bad, needle) in [
        (bad_number, "meal_logs.calories"),
        (bad_date, "weight_logs.date"),
        (bad_datetime, "raw_payloads.fetched_at"),
        (bad_bool, "supplements.active"),
        (bad_int, "raw_payloads.id"),
    ] {
        env.conn.begin().await.unwrap();
        let err = import_full(&mut env.conn, &bad)
            .await
            .expect_err("unparseable non-null scalar must fail import");
        assert!(
            err.0.contains(needle),
            "expected error naming {needle}, got {}",
            err.0
        );
        env.conn.rollback().await.unwrap();

        let after = export_full(&mut env.conn).await.unwrap();
        assert_eq!(
            normalize(&snap),
            normalize(&after),
            "rollback after {needle} must leave the original database intact"
        );
        let meals = env
            .conn
            .query_all("SELECT * FROM meal_logs", vec![])
            .await
            .unwrap();
        assert!(meals.is_empty(), "no partial meal rows after {needle}");
    }
}

#[tokio::test]
async fn plan_steps_survive_a_backup_and_restore() {
    use vitals_signals::plan_steps_service::{self, StepInput};
    let mut env = common::setup().await;
    let mut input = StepInput::new("Check-up", jiff::civil::date(2026, 3, 10));
    input.remind_at = Some("20:00".to_string());
    let step = plan_steps_service::create_step(&mut env.conn, &input, "manual")
        .await
        .unwrap();
    plan_steps_service::set_status(&mut env.conn, step.id, "done")
        .await
        .unwrap();
    let before = plan_steps_service::list_steps(&mut env.conn, None)
        .await
        .unwrap();

    let snap = export_full(&mut env.conn).await.unwrap();
    assert_eq!(snap["plan_steps"].as_array().unwrap().len(), 1);
    plan_steps_service::delete_step(&mut env.conn, step.id)
        .await
        .unwrap();
    import_full(&mut env.conn, &snap).await.unwrap();
    let after = plan_steps_service::list_steps(&mut env.conn, None)
        .await
        .unwrap();
    assert_eq!(after, before);
}

#[tokio::test]
async fn medical_records_survive_a_backup_and_read_as_text_in_the_llm_export() {
    use vitals_labs::{NewMedicalRecord, NewRecordFile};
    let mut env = common::setup().await;
    let mut input = NewMedicalRecord::new(
        jiff::civil::date(2026, 3, 10),
        "imaging",
        "МРТ коленного сустава",
    );
    input.body = Some("Полный текст".to_string());
    input.follow_up_date = Some(jiff::civil::date(2026, 9, 10));
    let mut file = NewRecordFile::new("records/abc.pdf", "application/pdf", 1024);
    file.original_name = Some("scan.pdf".to_string());
    file.page_count = 3;
    input.files = vec![file];
    let before = vitals_labs::create_record(&mut env.conn, input)
        .await
        .unwrap();

    let snap = export_full(&mut env.conn).await.unwrap();
    assert_eq!(snap["medical_records"].as_array().unwrap().len(), 1);
    assert_eq!(snap["medical_record_files"].as_array().unwrap().len(), 1);
    vitals_labs::delete_record(&mut env.conn, before.id)
        .await
        .unwrap();
    import_full(&mut env.conn, &snap).await.unwrap();
    let after = vitals_labs::get_record(&mut env.conn, before.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after, before);

    let llm = export_llm(&mut env.conn, None, None, None).await.unwrap();
    let row = &llm["medical_records"][0];
    assert_eq!(row["title"], "МРТ коленного сустава");
    assert_eq!(row["body"], "Полный текст");
    assert_eq!(row["follow_up_date"], "2026-09-10");
    let text = llm.to_string();
    assert!(!text.contains("records/abc.pdf") && !text.contains("scan.pdf"));
}
