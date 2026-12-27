//! Doctor reports — snapshot assembly and the row's lifecycle.
//! Ported from `tests/test_share_service.py`.

mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::db::{DbRowHelpers, SqlVal};
use vitals_core::params;
use vitals_core::timeutils::now_local;
use vitals_platform::share_service::{
    self, available_domains, build_snapshot, collect, create_report, CreateReportRequest,
    SnapshotRequest,
};

const START: (i16, i8, i8) = (2026, 3, 1);
const END: (i16, i8, i8) = (2026, 3, 30);

fn start() -> Date {
    Date::new(START.0, START.1, START.2).unwrap()
}

fn end() -> Date {
    Date::new(END.0, END.1, END.2).unwrap()
}

async fn seed_weights(conn: &mut vitals_core::db::Conn) {
    for (date, kg) in [
        (start() - 1.day(), 90.0),
        (start(), 89.0),
        (Date::new(2026, 3, 15).unwrap(), 87.5),
        (end(), 86.0),
        (end() + 1.day(), 85.0),
    ] {
        common::seed_weight(conn, date, kg).await;
    }
}

async fn snapshot(conn: &mut vitals_core::db::Conn, domains: &[&str]) -> Value {
    build_snapshot(
        conn,
        &SnapshotRequest {
            domains: domains.iter().map(|d| (*d).to_string()).collect(),
            period_start: start(),
            period_end: end(),
            labs_flagged_only: false,
            enabled: Some(common::all_on()),
        },
    )
    .await
    .expect("snapshot")
}

async fn create(conn: &mut vitals_core::db::Conn) -> share_service::CreatedReport {
    create_report(
        conn,
        &CreateReportRequest {
            title: "Endocrinologist".to_string(),
            domains: vec!["weight".to_string()],
            period_start: start(),
            period_end: end(),
            expires_days: 30,
            note: None,
            labs_flagged_only: false,
            preset: None,
            enabled: Some(common::all_on()),
        },
    )
    .await
    .expect("create")
}

#[tokio::test]
async fn period_cuts_exactly_at_its_edges() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    let snap = snapshot(&mut env.conn, &["weight"]).await;
    let dates: Vec<String> = snap["blocks"]["weight"]["points"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p[0].as_str().unwrap().to_string())
        .collect();
    assert_eq!(dates, vec!["2026-03-01", "2026-03-15", "2026-03-30"]);
    assert_eq!(snap["blocks"]["weight"]["delta_kg"], -3.0);
    assert_eq!(snap["domains"], json!(["weight"]));
    assert_eq!(snap["period"]["days"], 30);
}

#[tokio::test]
async fn snapshot_is_frozen_against_later_edits() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    let created = create(&mut env.conn).await;
    let id = created.row.int("id").unwrap();
    let before = env
        .conn
        .query_one(
            "SELECT snapshot FROM shared_reports WHERE id = ?",
            params![id],
        )
        .await
        .unwrap()
        .unwrap()
        .str("snapshot")
        .unwrap();

    common::seed_weight(&mut env.conn, Date::new(2026, 3, 20).unwrap(), 70.0).await;

    let after = env
        .conn
        .query_one(
            "SELECT snapshot FROM shared_reports WHERE id = ?",
            params![id],
        )
        .await
        .unwrap()
        .unwrap()
        .str("snapshot")
        .unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn unticked_and_disabled_domains_are_absent() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    env.conn
        .execute(
            "INSERT INTO supplements (domain, source, name, key, dose, active) VALUES (?, ?, ?, ?, ?, ?)",
            params!["supplements", "manual", "Creatine", "creatine", "5 g", true],
        )
        .await
        .unwrap();

    let snap = snapshot(&mut env.conn, &["weight"]).await;
    assert!(snap["blocks"].get("supplements").is_none());
    assert!(!snap["domains"]
        .as_array()
        .unwrap()
        .contains(&json!("supplements")));

    let off = common::modules_with(&[("supplements", false)]);
    let snap = build_snapshot(
        &mut env.conn,
        &SnapshotRequest {
            domains: vec!["supplements".to_string(), "weight".to_string()],
            period_start: start(),
            period_end: end(),
            labs_flagged_only: false,
            enabled: Some(off.clone()),
        },
    )
    .await
    .unwrap();
    assert!(snap["blocks"].get("supplements").is_none());
    assert!(!available_domains(Some(&off)).contains(&"supplements".to_string()));
}

#[tokio::test]
async fn labs_carry_range_history_and_honour_flagged_only() {
    let mut env = common::setup().await;
    for (date, marker, value, low, high) in [
        (
            Date::new(2026, 1, 5).unwrap(),
            "Ферритин",
            31.0,
            30.0,
            400.0,
        ),
        (
            Date::new(2026, 3, 10).unwrap(),
            "Ферритин",
            18.0,
            30.0,
            400.0,
        ),
        (Date::new(2026, 3, 10).unwrap(), "Глюкоза", 5.0, 3.9, 6.1),
    ] {
        vitals_labs::labs_service::add_result(
            &mut env.conn,
            vitals_labs::labs_types::NewLabResult::new(date, marker, value)
                .unit("unit")
                .range(Some(low), Some(high)),
        )
        .await
        .unwrap();
    }

    let full = snapshot(&mut env.conn, &["labs"]).await;
    let markers: std::collections::HashMap<&str, &Value> = full["blocks"]["labs"]["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["marker"].as_str().unwrap(), m))
        .collect();
    assert_eq!(markers.len(), 2);
    assert_eq!(markers["Ферритин"]["ref_low"], 30.0);
    assert_eq!(
        markers["Ферритин"]["history"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["value"].as_f64().unwrap())
            .collect::<Vec<_>>(),
        vec![31.0]
    );

    let flagged = build_snapshot(
        &mut env.conn,
        &SnapshotRequest {
            domains: vec!["labs".to_string()],
            period_start: start(),
            period_end: end(),
            labs_flagged_only: true,
            enabled: Some(common::all_on()),
        },
    )
    .await
    .unwrap();
    let names: Vec<&str> = flagged["blocks"]["labs"]["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["marker"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Ферритин"]);
}

#[tokio::test]
async fn empty_domain_draws_no_section_and_contents_follows_blocks() {
    let mut env = common::setup().await;
    let snap = snapshot(&mut env.conn, &["weight", "labs"]).await;
    assert_eq!(snap["blocks"], json!({}));
    assert_eq!(snap["domains"], json!([]));

    seed_weights(&mut env.conn).await;
    let snap = snapshot(&mut env.conn, &["weight", "labs"]).await;
    assert!(snap["blocks"].get("labs").is_none());
    assert_eq!(snap["domains"], json!(["weight"]));
}

#[tokio::test]
async fn body_metrics_carry_the_catalogue_unit_not_the_sheets() {
    let mut env = common::setup().await;
    vitals_weight::body_scan_service::save_scan(
        &mut env.conn,
        Date::new(2026, 3, 10).unwrap(),
        Some("InBody"),
        None,
        None,
        &[
            json!({"label": "Skeletal Muscle Mass", "value": 41.7, "unit": "kg"}),
            json!({"label": "InBody Score", "value": 64.0, "unit": "/100"}),
        ],
        None,
        "body_scan",
        false,
    )
    .await
    .unwrap();
    let snap = snapshot(&mut env.conn, &["body_comp"]).await;
    let scans = snap["blocks"]["body_comp"]["scans"].as_array().unwrap();
    let units: std::collections::HashMap<&str, &str> = scans[0]["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["label"].as_str().unwrap(),
                m["unit"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert!(!units.values().any(|u| *u == "kg"));
    assert!(units.values().any(|u| *u == "кг"));
    assert!(units.values().any(|u| *u == "/100"));
}

#[tokio::test]
async fn symptoms_carry_the_patients_words_not_the_apps() {
    let mut env = common::setup().await;
    let rows = vitals_signals::signals_service::create_signals(
        &mut env.conn,
        &[
            json!({"kind": "symptom", "key": "headache", "note": "голова раскалывается", "value_num": 4}),
            json!({"kind": "symptom", "key": "low_heart_rate", "value_num": 40}),
            json!({"kind": "symptom", "key": "pulse", "note": "пульс низкий", "value_num": 40}),
        ],
        Some(Date::new(2026, 3, 12).unwrap()),
        "telegram",
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 3);
    // Put the dates in order the way the fixture does.
    env.conn
        .execute(
            "UPDATE signals SET date = ? WHERE id = ?",
            params![Date::new(2026, 3, 13).unwrap(), rows[1].id],
        )
        .await
        .unwrap();
    env.conn
        .execute(
            "UPDATE signals SET date = ? WHERE id = ?",
            params![Date::new(2026, 3, 14).unwrap(), rows[2].id],
        )
        .await
        .unwrap();

    let snap = snapshot(&mut env.conn, &["signals"]).await;
    let symptoms = snap["blocks"]["signals"]["symptoms"].as_array().unwrap();
    let whats: Vec<&str> = symptoms
        .iter()
        .map(|s| s["what"].as_str().unwrap())
        .collect();
    assert_eq!(whats, vec!["голова раскалывается", "пульс низкий"]);
    assert_eq!(symptoms[0]["severity"], 4);
    assert!(symptoms[1]["severity"].is_null());
    assert!(!serde_json::to_string(&snap)
        .unwrap()
        .contains("low_heart_rate"));
}

#[tokio::test]
async fn password_is_returned_once_and_stored_only_hashed() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    let created = create(&mut env.conn).await;
    let hash = created.row.str("password_hash").unwrap();
    assert!(vitals_security::passwords::verify_password(
        &created.password,
        Some(&hash)
    ));
    let snapshot = created.row.opt_json("snapshot").unwrap();
    assert!(!serde_json::to_string(&snapshot)
        .unwrap()
        .contains(&created.password));
    let token = created.row.str("token").unwrap();
    assert!(!created.password.contains(&token));
    assert!(created.password.chars().count() >= 8);
    assert!(token.len() >= 32);
}

#[tokio::test]
async fn tokens_are_unique_and_link_lifetime_is_independent() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    let first = create(&mut env.conn).await;
    let second = create(&mut env.conn).await;
    assert_ne!(first.row.str("token"), second.row.str("token"));

    let long = create_report(
        &mut env.conn,
        &CreateReportRequest {
            title: "Long period".to_string(),
            domains: vec!["weight".to_string()],
            period_start: end() - 179.days(),
            period_end: end(),
            expires_days: 7,
            note: None,
            labs_flagged_only: false,
            preset: None,
            enabled: Some(common::all_on()),
        },
    )
    .await
    .unwrap();
    let p_start = long.row.opt_date("period_start").unwrap();
    let p_end = long.row.opt_date("period_end").unwrap();
    assert_eq!((p_end - p_start).get_days(), 179);
    let expires = long.row.opt_datetime("expires_at").unwrap();
    let days = expires.duration_since(now_local()).as_hours() / 24;
    assert!((6..=7).contains(&days), "{days}");
}

#[tokio::test]
async fn resolve_public_hides_missing_revoked_and_expired_alike() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    let live = create(&mut env.conn).await;
    let revoked = create(&mut env.conn).await;
    let expired = create(&mut env.conn).await;
    env.conn
        .execute(
            "UPDATE shared_reports SET expires_at = ? WHERE id = ?",
            params![now_local() - 1.day(), expired.row.int("id")],
        )
        .await
        .unwrap();
    assert!(
        share_service::revoke(&mut env.conn, revoked.row.int("id").unwrap())
            .await
            .unwrap()
    );

    let live_token = live.row.str("token").unwrap();
    let revoked_token = revoked.row.str("token").unwrap();
    let expired_token = expired.row.str("token").unwrap();
    assert!(share_service::resolve_public(&mut env.conn, &live_token)
        .await
        .unwrap()
        .is_some());
    assert!(share_service::resolve_public(&mut env.conn, &revoked_token)
        .await
        .unwrap()
        .is_none());
    assert!(share_service::resolve_public(&mut env.conn, &expired_token)
        .await
        .unwrap()
        .is_none());
    assert!(
        share_service::resolve_public(&mut env.conn, "no-such-token")
            .await
            .unwrap()
            .is_none()
    );
    assert!(share_service::resolve_public(&mut env.conn, "")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn register_open_counts_and_timestamps() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    let created = create(&mut env.conn).await;
    let id = created.row.int("id").unwrap();
    assert_eq!(created.row.int("opened_count"), Some(0));
    assert!(created.row.opt_datetime("last_opened_at").is_none());
    share_service::register_open(&mut env.conn, id)
        .await
        .unwrap();
    share_service::register_open(&mut env.conn, id)
        .await
        .unwrap();
    let row = share_service::get_report(&mut env.conn, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.int("opened_count"), Some(2));
    assert!(row.opt_datetime("last_opened_at").is_some());
}

#[tokio::test]
async fn purge_expired_clears_snapshot_and_keeps_metadata() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    let live = create(&mut env.conn).await;
    let dead = create(&mut env.conn).await;
    env.conn
        .execute(
            "UPDATE shared_reports SET expires_at = ? WHERE id = ?",
            params![now_local() - 1.minute(), dead.row.int("id")],
        )
        .await
        .unwrap();

    let purged = share_service::purge_expired(&mut env.conn, None)
        .await
        .unwrap();
    assert_eq!(purged, 1);
    let dead_row = share_service::get_report(&mut env.conn, dead.row.int("id").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(dead_row.opt_json("snapshot").is_none());
    assert!(dead_row.str("title").is_some());
    let live_row = share_service::get_report(&mut env.conn, live.row.int("id").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(live_row.opt_json("snapshot").is_some());
}

#[tokio::test]
async fn delete_removes_the_row_and_collect_reports_states() {
    let mut env = common::setup().await;
    seed_weights(&mut env.conn).await;
    let live = create(&mut env.conn).await;
    let revoked = create(&mut env.conn).await;
    let expired = create(&mut env.conn).await;
    share_service::revoke(&mut env.conn, revoked.row.int("id").unwrap())
        .await
        .unwrap();
    env.conn
        .execute(
            "UPDATE shared_reports SET expires_at = ? WHERE id = ?",
            params![now_local() - 1.day(), expired.row.int("id")],
        )
        .await
        .unwrap();

    let dashboard = collect(&mut env.conn, Some(&common::all_on()))
        .await
        .unwrap();
    let reports = dashboard["reports"].as_array().unwrap();
    let states: std::collections::HashMap<i64, &str> = reports
        .iter()
        .map(|r| (r["id"].as_i64().unwrap(), r["state"].as_str().unwrap()))
        .collect();
    assert_eq!(states[&live.row.int("id").unwrap()], "live");
    assert_eq!(states[&revoked.row.int("id").unwrap()], "revoked");
    assert_eq!(states[&expired.row.int("id").unwrap()], "expired");
    assert_eq!(dashboard["today"], today_string());
    assert!(!dashboard["period_choices"].as_array().unwrap().is_empty());
    assert!(dashboard["presets"]["gp"]["labs_flagged_only"]
        .as_bool()
        .unwrap());

    assert!(
        share_service::delete_report(&mut env.conn, live.row.int("id").unwrap())
            .await
            .unwrap()
    );
    assert!(share_service::list_reports(&mut env.conn)
        .await
        .unwrap()
        .iter()
        .all(|r| r.int("id") != live.row.int("id")));
}

fn today_string() -> String {
    vitals_core::timeutils::today_local()
        .strftime("%Y-%m-%d")
        .to_string()
}

#[tokio::test]
async fn windows_and_periods() {
    let mut env = common::setup().await;
    let (start_w, end_w) = share_service::window_for(30);
    assert_eq!((end_w - start_w).get_days(), 29);
    assert_eq!(end_w, vitals_core::timeutils::today_local() - 1.day());

    let (clamped_start, clamped_end) =
        share_service::clamp_window(start(), vitals_core::timeutils::today_local());
    assert_eq!(clamped_end, vitals_core::timeutils::today_local() - 1.day());
    assert!(clamped_start <= clamped_end);

    let custom = share_service::resolve_period(
        &mut env.conn,
        "custom",
        Some("2026-04-01"),
        Some("2026-04-30"),
    )
    .await
    .unwrap();
    assert_eq!(
        custom,
        (
            Date::new(2026, 4, 1).unwrap(),
            Date::new(2026, 4, 30).unwrap()
        )
    );
    assert!(
        share_service::resolve_period(&mut env.conn, "custom", Some("2026-04-01"), None)
            .await
            .is_err()
    );
    assert!(share_service::resolve_period(
        &mut env.conn,
        "custom",
        Some("2026-04-30"),
        Some("2026-04-01")
    )
    .await
    .is_err());

    common::seed_weight(&mut env.conn, Date::new(2025, 1, 2).unwrap(), 90.0).await;
    let all = share_service::resolve_period(&mut env.conn, "all", None, None)
        .await
        .unwrap();
    assert_eq!(all.0, Date::new(2025, 1, 2).unwrap());
    let snap = share_service::build_snapshot(
        &mut env.conn,
        &SnapshotRequest {
            domains: vec!["weight".to_string(), "garmin".to_string()],
            period_start: all.0,
            period_end: all.1,
            labs_flagged_only: false,
            enabled: Some(common::all_on()),
        },
    )
    .await
    .unwrap();
    assert_eq!(snap["blocks"]["weight"]["first"]["kg"], 90.0);
    assert_eq!(
        share_service::earliest_data_date(&mut env.conn)
            .await
            .unwrap(),
        Some(Date::new(2025, 1, 2).unwrap())
    );
    let ninety = share_service::resolve_period(&mut env.conn, "90", None, None)
        .await
        .unwrap();
    assert_eq!((ninety.1 - ninety.0).get_days(), 89);
    let invalid = share_service::resolve_period(&mut env.conn, "wat", None, None)
        .await
        .unwrap();
    assert_eq!((invalid.1 - invalid.0).get_days(), 89);
}

#[tokio::test]
async fn preset_resolution_respects_disabled_modules() {
    let env = common::setup().await;
    let off = common::modules_with(&[("signals", false), ("genetics", false)]);
    let domains = share_service::resolve_domains(
        &[
            "signals".to_string(),
            "genetics".to_string(),
            "weight".to_string(),
            "unknown".to_string(),
        ],
        Some(&off),
    );
    assert_eq!(domains, vec!["weight"]);
    let available = available_domains(Some(&off));
    assert!(!available.contains(&"signals".to_string()));
    assert!(available.contains(&"weight".to_string()));

    // Core modules stay available when nothing is configured.
    let core = available_domains(None);
    assert!(core.contains(&"weight".to_string()));
    assert!(core.contains(&"labs".to_string()));
    assert!(!core.contains(&"glp1".to_string()));

    // Keep the SQLite bind type in scope for shared snippets.
    let _ = SqlVal::NullText;
    let _ = env.db.ping().await.is_ok();
}

#[tokio::test]
async fn medical_block_carries_only_the_listed_text_fields() {
    let mut env = common::setup().await;
    let day = Date::new(2026, 3, 10).unwrap();
    let mut input = vitals_labs::NewMedicalRecord::new(day, "consultation", "Осмотр невролога");
    input.specialty = Some("Неврология".to_string());
    input.doctor = Some("SECRET-DOCTOR".to_string());
    input.clinic = Some("Клиника".to_string());
    input.summary = Some("Резюме".to_string());
    input.findings = Some("Диагноз".to_string());
    input.recommendations = Some("Контроль через полгода".to_string());
    input.body = Some("SECRET-BODY".to_string());
    input.files = vec![vitals_labs::NewRecordFile::new(
        "records/secret.pdf",
        "application/pdf",
        10,
    )];
    vitals_labs::create_record(&mut env.conn, input)
        .await
        .unwrap();
    let mut outside = vitals_labs::NewMedicalRecord::new(
        Date::new(2020, 1, 1).unwrap(),
        "other",
        "OUTSIDE-WINDOW",
    );
    outside.summary = Some("old".to_string());
    vitals_labs::create_record(&mut env.conn, outside)
        .await
        .unwrap();

    let snap = snapshot(&mut env.conn, &["medical"]).await;
    let records = snap["blocks"]["medical"]["records"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    let keys: std::collections::BTreeSet<&str> = records[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "clinic",
            "date",
            "findings",
            "kind",
            "recommendations",
            "specialty",
            "summary",
            "title"
        ]
        .into_iter()
        .collect()
    );
    let text = snap.to_string();
    assert!(!text.contains("SECRET") && !text.contains("records/secret"));
    for (name, domains, _) in vitals_platform::share_service::PRESETS {
        assert!(domains.contains(&"medical"), "{name}");
    }
}
