mod common;

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::conflict_engine::{self, DomainResolver};
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::errors::CoreResult;
use vitals_core::timeutils::today_local;
use vitals_therapy::hrt_service::{self, HrtDoseInput};
use vitals_therapy::{hrt_catalog, hrt_cycle_service, hrt_reminders};

fn d(y: i16, m: i8, day: i8) -> Date {
    jiff::civil::date(y, m, day)
}

async fn add_lab_result_row(conn: &mut Conn, date: Date, marker: &str, value: f64) {
    conn.insert(
        "INSERT INTO lab_results (date, domain, source, marker, value, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            SqlVal::Date(date),
            SqlVal::from("labs"),
            SqlVal::from("manual"),
            SqlVal::from(marker),
            SqlVal::Float(value),
            SqlVal::DateTime(common::now()),
            SqlVal::DateTime(common::now()),
        ],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn seed_hormone_panel_idempotent_and_preserves_edits() {
    let (_db, mut conn) = common::setup().await;
    assert_eq!(hrt_reminders::HORMONE_PANEL.len(), 12);
    assert!(hrt_reminders::HORMONE_PANEL.contains(&("ПСА", 180)));

    // Existing marker with a user category but no retest interval keeps its
    // category while the interval is backfilled.
    conn.insert(
        "INSERT INTO lab_markers (domain, name, category, tier, retest_interval_days, \
         created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            SqlVal::from("labs"),
            SqlVal::from("АЛТ"),
            SqlVal::from("custom"),
            SqlVal::Int(2),
            SqlVal::NullInt,
            SqlVal::DateTime(common::now()),
            SqlVal::DateTime(common::now()),
        ],
    )
    .await
    .unwrap();

    let r1 = hrt_reminders::seed_hormone_panel(&mut conn).await.unwrap();
    assert_eq!(r1.created, 11);
    assert_eq!(r1.updated, 1);
    let r2 = hrt_reminders::seed_hormone_panel(&mut conn).await.unwrap();
    assert_eq!(r2.created, 0);
    assert_eq!(r2.updated, 0);

    let row = conn
        .query_one(
            "SELECT * FROM lab_markers WHERE name = ?",
            vitals_core::params!["АЛТ"],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.str("category").as_deref(), Some("custom"));
    assert_eq!(row.opt_int("retest_interval_days"), Some(90));
}

#[tokio::test]
async fn labs_due_raised_cleared_and_absent_without_cycle() {
    let (_db, mut conn) = common::setup().await;
    hrt_reminders::seed_hormone_panel(&mut conn).await.unwrap();
    hrt_reminders::refresh_labs_due(&mut conn, None)
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    assert!(!alerts
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(hrt_reminders::LABS_DUE_KEY)));

    hrt_cycle_service::add_cycle(
        &mut conn,
        "course",
        today_local() - 3.days(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    hrt_reminders::refresh_labs_due(&mut conn, None)
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    let due = alerts
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some(hrt_reminders::LABS_DUE_KEY))
        .unwrap();
    assert_eq!(due.str("severity").as_deref(), Some("warn"));

    add_lab_result_row(&mut conn, today_local(), "Тестостерон общий", 25.0).await;
    hrt_reminders::refresh_labs_due(&mut conn, None)
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    assert!(!alerts
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(hrt_reminders::LABS_DUE_KEY)));
}

#[tokio::test]
async fn injection_due_raised_and_cleared_after_logging() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let cycle = hrt_cycle_service::add_cycle(
        &mut conn,
        "course",
        today_local() - 10.days(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "testosterone_enanthate",
        &json!([{"dose": 125, "interval_days": 3.5}]),
        None,
        0,
        None,
    )
    .await
    .unwrap();
    hrt_reminders::refresh_injection_due(&mut conn, None)
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    let due: Vec<_> = alerts
        .iter()
        .filter(|a| a.str("alert_key").as_deref() == Some(hrt_reminders::INJECTION_DUE_KEY))
        .collect();
    assert_eq!(due.len(), 1);
    assert_eq!(
        due[0].opt_str("entity_ref").as_deref(),
        Some("testosterone_enanthate")
    );

    let mut input = HrtDoseInput::new("testosterone_enanthate", today_local());
    input.dose = Some(125.0);
    input.unit = Some("mg".to_string());
    hrt_service::log_dose(&mut conn, &input).await.unwrap();
    hrt_reminders::refresh_injection_due(&mut conn, None)
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    assert!(!alerts
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(hrt_reminders::INJECTION_DUE_KEY)));
}

#[tokio::test]
async fn injection_due_not_raised_before_item_offset_and_clears_stale() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let cycle = hrt_cycle_service::add_cycle(
        &mut conn,
        "course",
        today_local() - 3.days(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "stanozolol_oral",
        &json!([{"dose": 30, "interval_days": 1, "duration_days": 28}]),
        None,
        28,
        None,
    )
    .await
    .unwrap();
    hrt_reminders::refresh_injection_due(&mut conn, None)
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    assert!(!alerts.iter().any(|a| {
        a.str("alert_key").as_deref() == Some(hrt_reminders::INJECTION_DUE_KEY)
            && a.opt_str("entity_ref").as_deref() == Some("stanozolol_oral")
    }));

    // A note item actually due, then the cycle closed -> stale nag clears.
    let cycle2 = hrt_cycle_service::add_cycle(
        &mut conn,
        "course",
        today_local() - 10.days(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle2.id,
        "testosterone_enanthate",
        &json!([{"dose": 125, "interval_days": 3.5}]),
        None,
        0,
        None,
    )
    .await
    .unwrap();
    hrt_reminders::refresh_injection_due(&mut conn, None)
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    assert!(alerts
        .iter()
        .any(|a| { a.str("alert_key").as_deref() == Some(hrt_reminders::INJECTION_DUE_KEY) }));
    hrt_cycle_service::close_cycle(&mut conn, cycle2.id, today_local() - 1.day())
        .await
        .unwrap();
    hrt_reminders::refresh_injection_due(&mut conn, None)
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    assert!(!alerts
        .iter()
        .any(|a| { a.str("alert_key").as_deref() == Some(hrt_reminders::INJECTION_DUE_KEY) }));
}

#[tokio::test]
async fn injection_due_human_date_ru_and_en() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", d(2026, 9, 20), None, None, None)
        .await
        .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "testosterone_enanthate",
        &json!([{"dose": 125, "interval_days": 10}]),
        None,
        0,
        None,
    )
    .await
    .unwrap();

    let prev = vitals_core::i18n::current_lang();
    vitals_core::i18n::set_current_lang("ru");
    hrt_reminders::refresh_injection_due(&mut conn, Some(d(2026, 10, 1)))
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    let due = alerts
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some(hrt_reminders::INJECTION_DUE_KEY))
        .unwrap();
    let msg = due.str("message").unwrap();
    assert!(msg.contains("30 сентября"), "message was {msg}");
    vitals_core::i18n::set_current_lang(&prev);
}

#[tokio::test]
async fn injection_due_human_date_en() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", d(2026, 9, 20), None, None, None)
        .await
        .unwrap();
    hrt_cycle_service::add_cycle_item(
        &mut conn,
        cycle.id,
        "testosterone_cypionate",
        &json!([{"dose": 125, "interval_days": 10}]),
        None,
        0,
        None,
    )
    .await
    .unwrap();
    let prev = vitals_core::i18n::current_lang();
    vitals_core::i18n::set_current_lang("en");
    hrt_reminders::refresh_injection_due(&mut conn, Some(d(2026, 10, 1)))
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    let due = alerts
        .iter()
        .find(|a| {
            a.str("alert_key").as_deref() == Some(hrt_reminders::INJECTION_DUE_KEY)
                && a.opt_str("entity_ref").as_deref() == Some("testosterone_cypionate")
        })
        .unwrap();
    let msg = due.str("message").unwrap();
    assert!(msg.contains("September 30"), "message was {msg}");
    vitals_core::i18n::set_current_lang(&prev);
}

#[tokio::test]
async fn reminders_job_db_reads_language_and_commits() {
    let (db, mut conn) = common::setup().await;
    conn.execute(
        "DELETE FROM app_settings WHERE key = ?",
        vitals_core::params!["ui_language"],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, ?, ?)",
        vec![
            SqlVal::from("ui_language"),
            SqlVal::Json(json!("ru")),
            SqlVal::DateTime(common::now()),
            SqlVal::DateTime(common::now()),
        ],
    )
    .await
    .unwrap();
    hrt_reminders::seed_hormone_panel(&mut conn).await.unwrap();
    hrt_cycle_service::add_cycle(
        &mut conn,
        "course",
        today_local() - 3.days(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    conn.commit().await.unwrap();
    drop(conn);

    hrt_reminders::reminders_job_db(&db).await.unwrap();
    let mut conn = db.acquire().await.unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    let due = alerts
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some(hrt_reminders::LABS_DUE_KEY))
        .unwrap();
    let msg = due.str("message").unwrap();
    assert!(msg.contains("гормональную панель"), "message was {msg}");
    vitals_core::i18n::set_current_lang("en");
}

// ── Conflict rules (hrt ↔ labs) ───────────────────────────────────────────────

struct LabsResolver;

#[async_trait::async_trait]
impl DomainResolver for LabsResolver {
    async fn resolve(&self, conn: &mut Conn) -> CoreResult<Vec<Value>> {
        vitals_labs::resolve_latest(conn).await
    }
}

async fn register_resolvers(conn: &mut Conn) {
    vitals_therapy::register_domain_resolvers();
    conflict_engine::register_domain_resolver("labs", Arc::new(LabsResolver));
    vitals_core::conflict_catalog::sync_catalog(conn)
        .await
        .unwrap();
}

fn new_lab(
    date: Date,
    marker: &str,
    value: f64,
    low: f64,
    high: f64,
) -> vitals_labs::labs_types::NewLabResult {
    let mut res = vitals_labs::labs_types::NewLabResult::new(date, marker, value);
    res.ref_low = Some(low);
    res.ref_high = Some(high);
    res
}

#[tokio::test]
async fn oral_17aa_high_alt_fires_soft_warn() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    register_resolvers(&mut conn).await;
    vitals_labs::add_result(&mut conn, new_lab(today_local(), "АЛТ", 120.0, 0.0, 40.0))
        .await
        .unwrap();
    let violations = conflict_engine::evaluate(
        &mut conn,
        "hrt",
        Some(json!({"compound_key": "oxandrolone", "compound_class": "oral_aas"})),
        false,
    )
    .await
    .unwrap();
    assert!(violations
        .iter()
        .any(|v| v.category.as_deref() == Some("lab_safety") && v.severity == "warn"));
}

#[tokio::test]
async fn testosterone_high_hematocrit_fires_and_normal_labs_do_not() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    register_resolvers(&mut conn).await;
    vitals_labs::add_result(
        &mut conn,
        new_lab(today_local(), "Гематокрит", 55.0, 39.0, 50.0),
    )
    .await
    .unwrap();
    let violations = conflict_engine::evaluate(
        &mut conn,
        "hrt",
        Some(json!({"compound_key": "testosterone_enanthate", "compound_class": "testosterone"})),
        false,
    )
    .await
    .unwrap();
    assert!(violations
        .iter()
        .any(|v| v.category.as_deref() == Some("lab_safety")));

    let (_db2, mut conn2) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn2).await.unwrap();
    register_resolvers(&mut conn2).await;
    vitals_labs::add_result(&mut conn2, new_lab(today_local(), "АЛТ", 25.0, 0.0, 40.0))
        .await
        .unwrap();
    let violations = conflict_engine::evaluate(
        &mut conn2,
        "hrt",
        Some(json!({"compound_key": "oxandrolone", "compound_class": "oral_aas"})),
        false,
    )
    .await
    .unwrap();
    assert!(!violations
        .iter()
        .any(|v| v.category.as_deref() == Some("lab_safety")));
}

#[tokio::test]
async fn refresh_all_runs_both_reminders() {
    let (_db, mut conn) = common::setup().await;
    hrt_reminders::seed_hormone_panel(&mut conn).await.unwrap();
    let start = d(2026, 9, 20);
    hrt_cycle_service::add_cycle(&mut conn, "course", start, None, None, None)
        .await
        .unwrap();
    hrt_reminders::refresh_all(&mut conn, Some(d(2026, 10, 1)))
        .await
        .unwrap();
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("hrt"))
        .await
        .unwrap();
    assert!(alerts
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(hrt_reminders::LABS_DUE_KEY)));
}
