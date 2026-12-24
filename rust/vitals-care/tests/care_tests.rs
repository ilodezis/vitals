//! Ported service tests for `vitals-care` (supplements + skincare).
//!
//! The Python fixtures pin `today_local` with monkeypatch; the Rust service
//! takes the clock from `vitals_core::timeutils`, so the date-sensitive period
//! tests drive `record_switch` with explicit dates (the same decision logic the
//! mutating entry points call) and the integration paths assert against the
//! real routine/calendar day.

use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_care::skincare_service as sk;
use vitals_care::supplements_service as sup;
use vitals_core::db::{Conn, Db, DbRowHelpers, SqlVal};
use vitals_core::errors::CoreError;
use vitals_core::params;
use vitals_core::timeutils::{now_local, today_local};

const WED: (i16, i8, i8) = (2026, 10, 21);
const SUNDAY: (i16, i8, i8) = (2026, 10, 25);
const DAY: (i16, i8, i8) = (2026, 6, 1);

fn d((y, m, day): (i16, i8, i8)) -> Date {
    jiff::civil::date(y, m, day)
}

async fn setup() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("memory db");
    vitals_core::migrate::migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("conn");
    // Python service tests build the schema with create_all, which does not run
    // the 0005 skincare seed. The Rust fresh schema seeds it, so clear it for
    // comparable per-test counts.
    conn.execute("DELETE FROM skincare_products", vec![])
        .await
        .expect("clear seeded products");
    vitals_core::conflict_registrations::register_all_resolvers();
    (db, conn)
}

#[allow(clippy::too_many_arguments)]
async fn seed_rule(
    conn: &mut Conn,
    rule_type: &str,
    domain_a: &str,
    condition_a: Value,
    domain_b: &str,
    condition_b: Value,
    severity: &str,
    message: &str,
) -> i64 {
    let now = now_local();
    conn.insert(
        "INSERT INTO conflict_rules \
         (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            rule_type.into(),
            domain_a.into(),
            SqlVal::Json(condition_a),
            domain_b.into(),
            SqlVal::Json(condition_b),
            severity.into(),
            message.into(),
            true.into(),
            now.into(),
            now.into(),
        ],
    )
    .await
    .expect("seed rule")
}

async fn seed_variant(conn: &mut Conn, marker: &str) {
    let now = now_local();
    conn.execute(
        "INSERT INTO genetic_variants \
         (domain, source, gene, rsid, genotype, marker, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            "genetics",
            "manual",
            "HFE",
            "rs1800562",
            "GG",
            marker,
            now,
            now
        ],
    )
    .await
    .expect("seed variant");
}

async fn add_product(
    conn: &mut Conn,
    name: &str,
    default_time: &str,
    days: &[i64],
    flag: Option<&str>,
    active: bool,
) -> sk::SkincareProduct {
    let mut input = sk::ProductInput::new(name, "test");
    input.default_time = default_time.to_string();
    input.schedule_days = days.to_vec();
    input.active_flag = flag.map(str::to_string);
    input.active = active;
    sk::add_product(conn, &input).await.expect("add product")
}

fn names(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .map(|i| {
            i.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

// ── Supplements: pure helpers ────────────────────────────────────────────────

#[test]
fn slugify_is_exact_and_transliterates_cyrillic() {
    assert_eq!(
        sup::slugify("Iron (ferrous bisglycinate)"),
        "iron_ferrous_bisglycinate"
    );
    assert_eq!(sup::slugify("  Vitamin D3 "), "vitamin_d3");
    assert_eq!(sup::slugify("Креатин"), "kreatin");
    assert_eq!(sup::slugify("!!! ???"), "supplement");
    assert_eq!(sup::transliterate("железо"), "zhelezo");
    // Character-by-character, exactly like the Python map: uppercase Cyrillic
    // has no mapping and passes through (slugify lowercases first).
    assert_eq!(sup::transliterate("Железо"), "Жelezo");
}

#[test]
fn parse_slot_keywords_and_precedence() {
    assert_eq!(sup::parse_slot(Some("утро")), Some("AM"));
    assert_eq!(sup::parse_slot(Some("Morning")), Some("AM"));
    assert_eq!(sup::parse_slot(Some("вечер")), Some("PM"));
    assert_eq!(sup::parse_slot(Some("ночь")), Some("PM"));
    assert_eq!(sup::parse_slot(Some("Night")), Some("PM"));
    assert_eq!(sup::parse_slot(Some("с едой")), Some("MEAL"));
    assert_eq!(sup::parse_slot(Some("день")), Some("DAY"));
    assert_eq!(sup::parse_slot(Some("днём")), Some("DAY"));
    // MEAL is checked before PM/AM/DAY.
    assert_eq!(sup::parse_slot(Some("утро, с едой")), Some("MEAL"));
    assert_eq!(sup::parse_slot(Some("вечер, утро")), Some("PM"));
    assert_eq!(sup::parse_slot(Some("перед тренировкой")), None);
    assert_eq!(sup::parse_slot(None), None);
    assert_eq!(sup::parse_slot(Some("")), None);
}

#[test]
fn timing_bucket_ru_and_en() {
    assert_eq!(sup::timing_bucket(Some("утро")), Some("утро"));
    assert_eq!(sup::timing_bucket(Some("Morning")), Some("утро"));
    assert_eq!(sup::timing_bucket(Some("день")), Some("день"));
    assert_eq!(sup::timing_bucket(Some("Afternoon")), Some("день"));
    assert_eq!(sup::timing_bucket(Some("вечер")), Some("вечер"));
    assert_eq!(sup::timing_bucket(Some("Evening")), Some("вечер"));
    assert_eq!(sup::timing_bucket(Some("ночь")), Some("ночь"));
    assert_eq!(sup::timing_bucket(Some("Night")), Some("ночь"));
    assert_eq!(sup::timing_bucket(None), None);
    assert_eq!(sup::timing_bucket(Some("")), None);
    assert_eq!(sup::timing_bucket(Some("before workout")), None);
}

#[test]
fn periods_helpers_compact_history() {
    let p1 = sup::SupplementPeriod {
        id: 1,
        supplement_id: 1,
        end_date: Some(d(DAY) + 3.days()),
        date: d(DAY),
        domain: "supplements".into(),
        source: "inferred".into(),
        created_at: None,
        updated_at: None,
    };
    let open = sup::SupplementPeriod {
        id: 2,
        supplement_id: 1,
        end_date: None,
        date: d(DAY) + 10.days(),
        domain: "supplements".into(),
        source: "manual".into(),
        created_at: None,
        updated_at: None,
    };
    assert_eq!(
        sup::current_since(&[p1.clone(), open.clone()]),
        Some(d(DAY) + 10.days())
    );
    assert_eq!(sup::last_stopped(&[p1.clone(), open.clone()]), None);
    assert_eq!(sup::current_since(std::slice::from_ref(&p1)), None);
    assert_eq!(
        sup::last_stopped(std::slice::from_ref(&p1)),
        Some(d(DAY) + 3.days())
    );
    assert_eq!(
        sup::periods_view(&[p1.clone(), open]),
        vec![
            json!({"start": "2026-06-01", "end": "2026-06-04", "inferred": true}),
            json!({"start": "2026-06-11"}),
        ]
    );
}

// ── Supplements: CRUD, resolver, conflicts ───────────────────────────────────

#[tokio::test]
async fn add_list_toggle_and_archive_or_delete() {
    let (_db, mut conn) = setup().await;
    let mut input = sup::SupplementInput::new("Креатин");
    input.dose = Some("5 г".into());
    input.evidence = Some("A".into());
    let s = sup::add_supplement(&mut conn, &input).await.expect("add");
    assert_eq!(s.key, "creatine");
    assert!(s.active);

    let stopped = sup::set_active(&mut conn, s.id, false, false, "manual")
        .await
        .expect("toggle")
        .expect("row");
    assert!(!stopped.active);
    let active = sup::list_supplements(&mut conn, true).await.expect("list");
    assert!(active.is_empty());

    // Taken once → archived, not erased.
    assert!(sup::delete_supplement(&mut conn, s.id)
        .await
        .expect("delete"));
    let all = sup::list_supplements(&mut conn, false)
        .await
        .expect("list all");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, s.id);
    assert!(!all[0].active);
}

#[tokio::test]
async fn deleting_a_never_taken_supplement_removes_it() {
    let (_db, mut conn) = setup().await;
    let mut input = sup::SupplementInput::new("Опечатка");
    input.active = false;
    let s = sup::add_supplement(&mut conn, &input).await.expect("add");
    assert_eq!(
        sup::remove_supplement(&mut conn, s.id)
            .await
            .expect("remove"),
        Some("deleted".to_string())
    );
    assert!(sup::list_supplements(&mut conn, false)
        .await
        .expect("list")
        .is_empty());
}

#[tokio::test]
async fn resolver_shape_is_exact() {
    let (_db, mut conn) = setup().await;
    let mut input = sup::SupplementInput::new("Iron");
    input.key = Some("iron".into());
    sup::add_supplement(&mut conn, &input).await.expect("add");
    let items = sup::resolve_active(&mut conn).await.expect("resolve");
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item["key"], "iron");
    assert_eq!(item["active"], true);
    assert_eq!(item["name"], "Iron");
    assert!(item["timing_slot"].is_null());
    assert_eq!(item["ref"], "supplement:iron");
    assert!(item["id"].as_i64().is_some());
}

#[tokio::test]
async fn iron_is_blocked_for_a_hemochromatosis_carrier_then_override_stamps_alert() {
    let (_db, mut conn) = setup().await;
    seed_rule(
        &mut conn,
        "hard_block",
        "genetics",
        json!({"marker": "hemochromatosis_carrier"}),
        "supplements",
        json!({"key": "iron", "active": true}),
        "block",
        "Носительство гемохроматоза — препараты железа противопоказаны.",
    )
    .await;
    seed_variant(&mut conn, "hemochromatosis_carrier").await;

    let mut input = sup::SupplementInput::new("Iron");
    input.key = Some("iron".into());
    let err = sup::add_supplement(&mut conn, &input)
        .await
        .expect_err("blocked");
    match err {
        CoreError::ConflictBlocked { violations, .. } => {
            assert_eq!(violations.len(), 1);
            assert!(violations[0].is_blocking());
            assert_eq!(violations[0].severity, "block");
        }
        other => panic!("expected ConflictBlocked, got {other:?}"),
    }

    let mut override_input = input.clone();
    override_input.override_conflict = true;
    let saved = sup::add_supplement(&mut conn, &override_input)
        .await
        .expect("override");
    assert!(saved.id > 0);
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("supplements"))
        .await
        .expect("alerts");
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].opt_datetime("override_at").is_some());
}

#[tokio::test]
async fn cyrillic_name_without_key_resolves_to_iron_and_blocks() {
    let (_db, mut conn) = setup().await;
    seed_rule(
        &mut conn,
        "hard_block",
        "genetics",
        json!({"marker": "hemochromatosis_carrier"}),
        "supplements",
        json!({"key": "iron", "active": true}),
        "block",
        "Носительство гемохроматоза — препараты железа противопоказаны.",
    )
    .await;
    seed_variant(&mut conn, "hemochromatosis_carrier").await;
    let input = sup::SupplementInput::new("Железо");
    assert!(sup::add_supplement(&mut conn, &input).await.is_err());
}

#[tokio::test]
async fn inactive_iron_is_not_blocked() {
    let (_db, mut conn) = setup().await;
    seed_rule(
        &mut conn,
        "hard_block",
        "genetics",
        json!({"marker": "hemochromatosis_carrier"}),
        "supplements",
        json!({"key": "iron", "active": true}),
        "block",
        "Носительство гемохроматоза — препараты железа противопоказаны.",
    )
    .await;
    seed_variant(&mut conn, "hemochromatosis_carrier").await;
    let mut input = sup::SupplementInput::new("Iron");
    input.key = Some("iron".into());
    input.active = false;
    let row = sup::add_supplement(&mut conn, &input)
        .await
        .expect("inactive add");
    assert!(!row.active);
}

#[tokio::test]
async fn evidence_tier_is_validated() {
    let (_db, mut conn) = setup().await;
    let mut input = sup::SupplementInput::new("Zinc");
    input.evidence = Some("D".into());
    assert!(matches!(
        sup::add_supplement(&mut conn, &input).await,
        Err(CoreError::Validation(_))
    ));
}

#[tokio::test]
async fn find_by_key_is_ambiguous_or_unique() {
    let (_db, mut conn) = setup().await;
    for (name, timing, key) in [
        ("Теанин утро", Some("утро"), "l_theanine"),
        ("Теанин вечер", Some("вечер"), "l_theanine"),
        ("Бор", None, "boron"),
    ] {
        let mut input = sup::SupplementInput::new(name);
        input.key = Some(key.into());
        input.timing = timing.map(str::to_string);
        input.active = key == "l_theanine";
        sup::add_supplement(&mut conn, &input).await.expect("add");
    }
    let err = sup::find_by_key(&mut conn, "l_theanine")
        .await
        .expect_err("ambiguous");
    assert!(err
        .to_string()
        .contains("Ambiguous supplement key 'l_theanine'"));
    let boron = sup::find_by_key(&mut conn, "boron")
        .await
        .expect("find")
        .expect("row");
    assert_eq!(boron.key, "boron");
}

// ── Supplements: period history ──────────────────────────────────────────────

#[tokio::test]
async fn adding_an_active_supplement_opens_a_period_today() {
    let (_db, mut conn) = setup().await;
    let row = sup::add_supplement(&mut conn, &sup::SupplementInput::new("Zinc"))
        .await
        .expect("add");
    let periods = sup::periods_by_supplement(&mut conn, Some(&[row.id]))
        .await
        .expect("periods");
    let list = periods.get(&row.id).expect("period");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].date, today_local());
    assert_eq!(list[0].end_date, None);
    assert_eq!(list[0].source, "manual");
    assert_eq!(list[0].domain, "supplements");
}

#[tokio::test]
async fn adding_a_paused_supplement_records_nothing() {
    let (_db, mut conn) = setup().await;
    let mut input = sup::SupplementInput::new("Zinc");
    input.active = false;
    let row = sup::add_supplement(&mut conn, &input).await.expect("add");
    let periods = sup::periods_by_supplement(&mut conn, Some(&[row.id]))
        .await
        .expect("periods");
    assert!(periods.get(&row.id).map(Vec::is_empty).unwrap_or(true));
}

#[tokio::test]
async fn stop_and_restart_on_later_days_are_two_periods() {
    let (_db, mut conn) = setup().await;
    let mut input = sup::SupplementInput::new("Zinc");
    input.active = false;
    let row = sup::add_supplement(&mut conn, &input).await.expect("add");
    sup::record_switch(&mut conn, &row, true, "manual", Some(d(DAY)))
        .await
        .expect("start");
    sup::record_switch(&mut conn, &row, false, "manual", Some(d(DAY) + 10.days()))
        .await
        .expect("stop");
    sup::record_switch(&mut conn, &row, true, "manual", Some(d(DAY) + 20.days()))
        .await
        .expect("restart");
    let periods = sup::periods_by_supplement(&mut conn, Some(&[row.id]))
        .await
        .expect("periods");
    let list = periods.get(&row.id).expect("list");
    assert_eq!(list.len(), 2);
    assert_eq!(
        (list[0].date, list[0].end_date),
        (d(DAY), Some(d(DAY) + 10.days()))
    );
    assert_eq!((list[1].date, list[1].end_date), (d(DAY) + 20.days(), None));
}

#[tokio::test]
async fn a_same_day_off_and_on_is_not_a_break() {
    let (_db, mut conn) = setup().await;
    let row = sup::add_supplement(&mut conn, &sup::SupplementInput::new("Zinc"))
        .await
        .expect("add");
    let day = today_local() + 5.days();
    sup::record_switch(&mut conn, &row, false, "manual", Some(day))
        .await
        .expect("off");
    sup::record_switch(&mut conn, &row, true, "manual", Some(day))
        .await
        .expect("on");
    let periods = sup::periods_by_supplement(&mut conn, Some(&[row.id]))
        .await
        .expect("periods");
    let list = periods.get(&row.id).expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].date, today_local());
    assert_eq!(list[0].end_date, None);
}

#[tokio::test]
async fn repeating_the_same_state_changes_nothing() {
    let (_db, mut conn) = setup().await;
    let row = sup::add_supplement(&mut conn, &sup::SupplementInput::new("Zinc"))
        .await
        .expect("add");
    sup::record_switch(
        &mut conn,
        &row,
        true,
        "manual",
        Some(today_local() + 3.days()),
    )
    .await
    .expect("same state");
    let periods = sup::periods_by_supplement(&mut conn, Some(&[row.id]))
        .await
        .expect("periods");
    let list = periods.get(&row.id).expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].end_date, None);
}

#[tokio::test]
async fn an_edit_that_switches_it_off_closes_the_period() {
    let (_db, mut conn) = setup().await;
    let row = sup::add_supplement(&mut conn, &sup::SupplementInput::new("Zinc"))
        .await
        .expect("add");
    let mut input = sup::SupplementInput::new("Zinc");
    input.active = false;
    let updated = sup::update_supplement(&mut conn, row.id, &input)
        .await
        .expect("update")
        .expect("row");
    assert!(!updated.active);
    let periods = sup::periods_by_supplement(&mut conn, Some(&[row.id]))
        .await
        .expect("periods");
    let list = periods.get(&row.id).expect("list");
    assert_eq!(list[0].end_date, Some(today_local()));
}

#[tokio::test]
async fn item_view_reports_since_and_stopped_on() {
    let (_db, mut conn) = setup().await;
    let row = sup::add_supplement(&mut conn, &sup::SupplementInput::new("Zinc"))
        .await
        .expect("add");
    let view = sup::item_view(&mut conn, &row).await.expect("view");
    assert_eq!(view["since"], today_local().to_string());
    assert!(view["stopped_on"].is_null());

    let toggled = sup::set_active(&mut conn, row.id, false, false, "manual")
        .await
        .expect("toggle")
        .expect("row");
    let view = sup::item_view(&mut conn, &toggled).await.expect("view");
    assert!(view["since"].is_null());
    assert_eq!(view["stopped_on"], today_local().to_string());
}

#[tokio::test]
async fn switch_events_flag_inferred_starts_and_sort() {
    let (_db, mut conn) = setup().await;
    let mut input = sup::SupplementInput::new("Omega-3");
    input.key = Some("omega_3".into());
    input.active = false;
    let row = sup::add_supplement(&mut conn, &input).await.expect("add");
    let now = now_local();
    conn.execute(
        "INSERT INTO supplement_periods (supplement_id, end_date, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![row.id, d(DAY) + 9.days(), d(DAY), "supplements", "inferred", now, now],
    )
    .await
    .expect("insert period");
    let events = sup::switch_events(&mut conn, Some(d(DAY)), Some(d(DAY) + 9.days()))
        .await
        .expect("events");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].kind, "started");
    assert!(events[0].inferred);
    assert_eq!(events[1].kind, "stopped");
    assert!(!events[1].inferred);
}

#[tokio::test]
async fn timing_separation_rules_use_the_resolver_timing_slot() {
    let (_db, mut conn) = setup().await;
    seed_rule(
        &mut conn,
        "timing_separation",
        "supplements",
        json!({"key": "iron", "active": true}),
        "supplements",
        json!({"key": "zinc", "active": true}),
        "warn",
        "Железо и цинк лучше разнести по времени.",
    )
    .await;
    let mut iron = sup::SupplementInput::new("Iron");
    iron.key = Some("iron".into());
    iron.timing = Some("утро".into());
    sup::add_supplement(&mut conn, &iron).await.expect("iron");

    // Different slots: already separated, no violation and no alert.
    let mut evening_zinc = sup::SupplementInput::new("Zinc evening");
    evening_zinc.key = Some("zinc".into());
    evening_zinc.timing = Some("вечер".into());
    sup::add_supplement(&mut conn, &evening_zinc)
        .await
        .expect("evening zinc");
    assert!(
        vitals_core::alerts_service::list_active(&mut conn, Some("supplements"))
            .await
            .expect("alerts")
            .is_empty()
    );

    // Same slot: timing rule fires (non-blocking) and leaves a warn alert.
    let mut morning_zinc = sup::SupplementInput::new("Zinc morning");
    morning_zinc.key = Some("zinc".into());
    morning_zinc.timing = Some("утро".into());
    sup::add_supplement(&mut conn, &morning_zinc)
        .await
        .expect("morning zinc");
    let alerts = vitals_core::alerts_service::list_active(&mut conn, Some("supplements"))
        .await
        .expect("alerts");
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].str("severity").as_deref(), Some("warn"));
}

#[tokio::test]
async fn collect_groups_active_and_archived() {
    let (_db, mut conn) = setup().await;
    for (name, timing, active) in [
        ("Креатин", Some("Утро"), true),
        ("Магний", Some("вечер"), true),
        ("Старое", Some("день"), false),
    ] {
        let mut input = sup::SupplementInput::new(name);
        input.timing = timing.map(str::to_string);
        input.active = active;
        sup::add_supplement(&mut conn, &input).await.expect("add");
    }
    let view = sup::collect(&mut conn).await.expect("collect");
    assert_eq!(view["active_count"], 2);
    assert_eq!(view["total_count"], 3);
    assert_eq!(view["archived"].as_array().map(Vec::len), Some(1));
    let groups = view["groups"].as_array().expect("groups");
    let morning = groups
        .iter()
        .find(|g| g["key"] == "morning")
        .expect("morning");
    assert_eq!(
        names(morning["items"].as_array().expect("items")),
        vec!["Креатин"]
    );
    let evening = groups
        .iter()
        .find(|g| g["key"] == "evening")
        .expect("evening");
    assert_eq!(
        names(evening["items"].as_array().expect("items")),
        vec!["Магний"]
    );
    assert!(view["alerts"].as_array().expect("alerts").is_empty());
}

#[tokio::test]
async fn collect_surfaces_active_domain_alerts() {
    let (_db, mut conn) = setup().await;
    vitals_core::alerts_service::raise_alert(
        &mut conn,
        "supplements",
        "warn",
        "test alert",
        "test.key",
        "",
        false,
    )
    .await
    .expect("raise");
    let view = sup::collect(&mut conn).await.expect("collect");
    let alerts = view["alerts"].as_array().expect("alerts");
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0]["alert_key"], "test.key");
    assert_eq!(alerts[0]["message"], "test alert");
}

// ── Skincare: checklist log and conflicts ────────────────────────────────────

#[tokio::test]
async fn checklist_upsert_is_one_per_day_and_keeps_an_unsent_note() {
    let (_db, mut conn) = setup().await;
    let day = d(DAY);
    let input = sk::SkincareLogInput {
        retinoid: true,
        note: Some("x".into()),
        ..Default::default()
    };
    sk::upsert_log(&mut conn, day, &input).await.expect("first");
    let second = sk::SkincareLogInput {
        retinoid: false,
        moisturizer: true,
        note: None,
        ..Default::default()
    };
    sk::upsert_log(&mut conn, day, &second)
        .await
        .expect("second");
    let logs = sk::list_logs(&mut conn).await.expect("logs");
    assert_eq!(logs.len(), 1);
    assert!(!logs[0].retinoid && logs[0].moisturizer);
    // note=None keeps the stored note; note="" replaces it.
    assert_eq!(logs[0].note.as_deref(), Some("x"));
}

#[tokio::test]
async fn retinoid_plus_peel_is_blocked_then_override_saves() {
    let (_db, mut conn) = setup().await;
    seed_rule(
        &mut conn,
        "hard_block",
        "skincare",
        json!({"retinoid": true}),
        "skincare",
        json!({"peel": true}),
        "block",
        "Ретиноид и пилинг в один вечер — высокий риск раздражения.",
    )
    .await;
    let day = d((2026, 6, 2));
    let input = sk::SkincareLogInput {
        retinoid: true,
        peel: true,
        ..Default::default()
    };
    assert!(matches!(
        sk::upsert_log(&mut conn, day, &input).await,
        Err(CoreError::ConflictBlocked { .. })
    ));
    let mut override_input = input.clone();
    override_input.override_conflict = true;
    let row = sk::upsert_log(&mut conn, day, &override_input)
        .await
        .expect("override");
    assert!(row.retinoid && row.peel);
}

#[tokio::test]
async fn isotretinoin_blocks_a_peel_cross_domain() {
    let (_db, mut conn) = setup().await;
    seed_rule(
        &mut conn,
        "hard_block",
        "supplements",
        json!({"key": "isotretinoin", "active": true}),
        "skincare",
        json!({"peel": true}),
        "block",
        "Системный изотретиноин активен — химический пилинг противопоказан.",
    )
    .await;
    let mut input = sup::SupplementInput::new("Изотретиноин");
    input.key = Some("isotretinoin".into());
    sup::add_supplement(&mut conn, &input)
        .await
        .expect("add supplement");

    let peel = sk::SkincareLogInput {
        peel: true,
        ..Default::default()
    };
    let today = sk::today(&mut conn).await.expect("today");
    assert!(matches!(
        sk::upsert_log(&mut conn, today, &peel).await,
        Err(CoreError::ConflictBlocked { .. })
    ));
}

#[tokio::test]
async fn observation_crud() {
    let (_db, mut conn) = setup().await;
    let o = sk::add_observation(&mut conn, d(DAY), Some(3), Some(2), Some("лоб"), None)
        .await
        .expect("add");
    let rows = sk::list_observations(&mut conn).await.expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].inflammation, Some(3));
    assert!(sk::delete_observation(&mut conn, o.id)
        .await
        .expect("delete"));
    assert!(sk::list_observations(&mut conn)
        .await
        .expect("list")
        .is_empty());
}

#[tokio::test]
async fn resolve_today_uses_the_routine_day() {
    let (_db, mut conn) = setup().await;
    let routine_day = sk::today(&mut conn).await.expect("today");
    let input = sk::SkincareLogInput {
        peel: true,
        ..Default::default()
    };
    sk::upsert_log(&mut conn, routine_day, &input)
        .await
        .expect("log");
    let items = sk::resolve_today(&mut conn).await.expect("resolve");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["peel"], true);
}

// ── Skincare: routine plan ───────────────────────────────────────────────────

#[tokio::test]
async fn plan_is_the_schedule_for_that_weekday_and_slot() {
    let (_db, mut conn) = setup().await;
    add_product(&mut conn, "SPF", "morning", &[3], None, true).await;
    add_product(&mut conn, "Крем", "both", &[3, 4], None, true).await;
    add_product(&mut conn, "Ретиноид", "evening", &[4], None, true).await;
    add_product(&mut conn, "Старое", "evening", &[3], None, false).await;

    let plan = sk::plan_for(&mut conn, d(WED)).await.expect("plan");
    assert_eq!(
        names(plan["morning"].as_array().expect("morning")),
        vec!["SPF", "Крем"]
    );
    assert_eq!(
        names(plan["evening"].as_array().expect("evening")),
        vec!["Крем"]
    );
    assert!(plan["morning"]
        .as_array()
        .expect("morning")
        .iter()
        .all(|i| i["done"] == false));
}

#[tokio::test]
async fn sunday_is_zero_in_the_catalog() {
    let (_db, mut conn) = setup().await;
    add_product(&mut conn, "Воскресное", "evening", &[0], None, true).await;
    let plan = sk::plan_for(&mut conn, d(SUNDAY)).await.expect("plan");
    assert_eq!(
        names(plan["evening"].as_array().expect("evening")),
        vec!["Воскресное"]
    );
}

#[tokio::test]
async fn schedule_weekday_matches_js_get_day() {
    assert_eq!(sk::schedule_weekday(d(WED)), 3);
    assert_eq!(sk::schedule_weekday(d(SUNDAY)), 0);
}

// ── Skincare: ticks feed the conflict checklist ──────────────────────────────

#[tokio::test]
async fn a_tick_sets_the_flag_and_an_untick_clears_it_and_the_empty_log() {
    let (_db, mut conn) = setup().await;
    let p = add_product(
        &mut conn,
        "Дифферин",
        "evening",
        &[3],
        Some("retinoid"),
        true,
    )
    .await;
    sk::set_check(&mut conn, d(WED), p.id, "evening", true, false, "manual")
        .await
        .expect("tick");
    let log = sk::get_log(&mut conn, d(WED))
        .await
        .expect("log")
        .expect("row");
    assert!(log.retinoid);
    let plan = sk::plan_for(&mut conn, d(WED)).await.expect("plan");
    assert_eq!(plan["evening"][0]["done"], true);

    sk::set_check(&mut conn, d(WED), p.id, "evening", false, false, "manual")
        .await
        .expect("untick");
    assert!(sk::get_log(&mut conn, d(WED)).await.expect("log").is_none());
}

#[tokio::test]
async fn ticking_twice_is_one_tick() {
    let (_db, mut conn) = setup().await;
    let p = add_product(
        &mut conn,
        "Крем",
        "evening",
        &[3],
        Some("moisturizer"),
        true,
    )
    .await;
    for _ in 0..2 {
        sk::set_check(&mut conn, d(WED), p.id, "evening", true, false, "manual")
            .await
            .expect("tick");
    }
    let rows = sk::checks_between(&mut conn, d(WED), d(WED))
        .await
        .expect("checks");
    assert_eq!(rows.len(), 1);
}

#[tokio::test]
async fn an_untick_keeps_a_flag_another_tick_still_sets() {
    let (_db, mut conn) = setup().await;
    let p = add_product(&mut conn, "Крем", "both", &[3], Some("moisturizer"), true).await;
    for slot in ["morning", "evening"] {
        sk::set_check(&mut conn, d(WED), p.id, slot, true, false, "manual")
            .await
            .expect("tick");
    }
    sk::set_check(&mut conn, d(WED), p.id, "morning", false, false, "manual")
        .await
        .expect("untick");
    let log = sk::get_log(&mut conn, d(WED))
        .await
        .expect("log")
        .expect("row");
    assert!(log.moisturizer);
}

#[tokio::test]
async fn an_untick_does_not_touch_a_hand_set_flag() {
    let (_db, mut conn) = setup().await;
    let log = sk::SkincareLogInput {
        peel: true,
        note: Some("салон".into()),
        ..Default::default()
    };
    sk::upsert_log(&mut conn, d(WED), &log)
        .await
        .expect("hand log");
    let p = add_product(
        &mut conn,
        "Крем",
        "evening",
        &[3],
        Some("moisturizer"),
        true,
    )
    .await;
    sk::set_check(&mut conn, d(WED), p.id, "evening", true, false, "manual")
        .await
        .expect("tick");
    sk::set_check(&mut conn, d(WED), p.id, "evening", false, false, "manual")
        .await
        .expect("untick");
    let log = sk::get_log(&mut conn, d(WED))
        .await
        .expect("log")
        .expect("row");
    assert!(log.peel);
    assert!(!log.moisturizer);
    assert_eq!(log.note.as_deref(), Some("салон"));
}

#[tokio::test]
async fn a_conflicting_tick_is_blocked_unless_overridden() {
    let (_db, mut conn) = setup().await;
    seed_rule(
        &mut conn,
        "hard_block",
        "skincare",
        json!({"retinoid": true}),
        "skincare",
        json!({"peel": true}),
        "block",
        "Ретиноид и пилинг в один вечер.",
    )
    .await;
    let ret = add_product(
        &mut conn,
        "Дифферин",
        "evening",
        &[3],
        Some("retinoid"),
        true,
    )
    .await;
    let peel = add_product(&mut conn, "Пилинг", "evening", &[3], Some("peel"), true).await;
    sk::set_check(&mut conn, d(WED), ret.id, "evening", true, false, "manual")
        .await
        .expect("retinoid");
    assert!(matches!(
        sk::set_check(&mut conn, d(WED), peel.id, "evening", true, false, "manual").await,
        Err(CoreError::ConflictBlocked { .. })
    ));
    let violations = sk::set_check(&mut conn, d(WED), peel.id, "evening", true, true, "manual")
        .await
        .expect("override");
    assert_eq!(violations.len(), 1);
    assert!(violations[0].is_blocking());
    let log = sk::get_log(&mut conn, d(WED))
        .await
        .expect("log")
        .expect("row");
    assert!(log.retinoid && log.peel);
}

#[tokio::test]
async fn a_product_without_a_flag_is_tracked_and_never_conflicts() {
    let (_db, mut conn) = setup().await;
    let p = add_product(&mut conn, "Пенка", "evening", &[3], None, true).await;
    sk::set_check(&mut conn, d(WED), p.id, "evening", true, false, "manual")
        .await
        .expect("tick");
    assert!(sk::get_log(&mut conn, d(WED)).await.expect("log").is_none());
    let plan = sk::plan_for(&mut conn, d(WED)).await.expect("plan");
    assert_eq!(plan["evening"][0]["done"], true);
}

#[tokio::test]
async fn complete_slot_ticks_only_what_is_open() {
    let (_db, mut conn) = setup().await;
    let a = add_product(&mut conn, "A", "evening", &[3], None, true).await;
    add_product(&mut conn, "B", "evening", &[3], None, true).await;
    add_product(&mut conn, "Утреннее", "morning", &[3], None, true).await;
    sk::set_check(&mut conn, d(WED), a.id, "evening", true, false, "manual")
        .await
        .expect("tick");
    sk::complete_slot(&mut conn, d(WED), "evening", false, "manual")
        .await
        .expect("complete");
    let plan = sk::plan_for(&mut conn, d(WED)).await.expect("plan");
    assert!(plan["evening"]
        .as_array()
        .expect("e")
        .iter()
        .all(|i| i["done"] == true));
    assert!(plan["morning"]
        .as_array()
        .expect("m")
        .iter()
        .all(|i| i["done"] == false));
}

#[tokio::test]
async fn a_deleted_product_keeps_its_history() {
    let (_db, mut conn) = setup().await;
    let p = add_product(&mut conn, "Снятый с продажи", "evening", &[3], None, true).await;
    sk::set_check(&mut conn, d(WED), p.id, "evening", true, false, "manual")
        .await
        .expect("tick");
    assert!(sk::delete_product(&mut conn, p.id).await.expect("delete"));
    let plan = sk::plan_for(&mut conn, d(WED)).await.expect("plan");
    let item = &plan["evening"][0];
    assert_eq!(item["name"], "Снятый с продажи");
    assert_eq!(item["done"], true);
    assert_eq!(item["planned"], false);
}

#[tokio::test]
async fn unknown_slot_and_product_are_refused() {
    let (_db, mut conn) = setup().await;
    assert!(matches!(
        sk::set_check(&mut conn, d(WED), 1, "noon", true, false, "manual").await,
        Err(CoreError::Validation(_))
    ));
    assert!(matches!(
        sk::set_check(&mut conn, d(WED), 999, "evening", true, false, "manual").await,
        Err(CoreError::NotFound(_))
    ));
}

// ── Skincare: history, notes, products, photos, collect ─────────────────────

#[tokio::test]
async fn history_starts_at_the_first_tick_and_omits_days_with_nothing_planned() {
    let (_db, mut conn) = setup().await;
    let p = add_product(
        &mut conn,
        "Крем",
        "evening",
        &[0, 1, 2, 3, 4, 5, 6],
        None,
        true,
    )
    .await;
    sk::set_check(&mut conn, d(WED), p.id, "evening", true, false, "manual")
        .await
        .expect("tick");
    let days = sk::history(&mut conn, Some(d(WED) + 3.days()), sk::HISTORY_DAYS)
        .await
        .expect("history");
    let dates: Vec<String> = days
        .iter()
        .map(|v| v["date"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(
        dates,
        vec![
            (d(WED) + 2.days()).to_string(),
            (d(WED) + 1.day()).to_string(),
            d(WED).to_string(),
        ]
    );
    assert_eq!(days[0]["evening"][0]["done"], false);
    assert_eq!(days[2]["evening"][0]["done"], true);
}

#[tokio::test]
async fn no_ticks_no_history() {
    let (_db, mut conn) = setup().await;
    add_product(
        &mut conn,
        "Крем",
        "evening",
        &[0, 1, 2, 3, 4, 5, 6],
        None,
        true,
    )
    .await;
    assert!(
        sk::history(&mut conn, Some(d(WED) + 1.day()), sk::HISTORY_DAYS)
            .await
            .expect("history")
            .is_empty()
    );
}

#[tokio::test]
async fn plans_between_is_newest_first_with_notes() {
    let (_db, mut conn) = setup().await;
    add_product(
        &mut conn,
        "Крем",
        "evening",
        &[0, 1, 2, 3, 4, 5, 6],
        None,
        true,
    )
    .await;
    sk::set_note(&mut conn, d(WED), "evening", Some("без кислот"), "manual")
        .await
        .expect("note");
    let days = sk::plans_between(&mut conn, d(WED), d(WED) + 1.day())
        .await
        .expect("plans");
    assert_eq!(days.len(), 2);
    assert_eq!(days[0]["date"], (d(WED) + 1.day()).to_string());
    assert_eq!(days[1]["notes"]["evening"], "без кислот");
}

#[tokio::test]
async fn one_note_per_slot_and_day_replaced_and_removed() {
    let (_db, mut conn) = setup().await;
    sk::set_note(
        &mut conn,
        d(WED),
        "evening",
        Some("  только на лоб "),
        "manual",
    )
    .await
    .expect("first");
    sk::set_note(
        &mut conn,
        d(WED),
        "evening",
        Some("пропусти ретиноид"),
        "manual",
    )
    .await
    .expect("second");
    let plan = sk::plan_for(&mut conn, d(WED)).await.expect("plan");
    assert_eq!(plan["notes"]["evening"], "пропусти ретиноид");
    assert!(
        sk::set_note(&mut conn, d(WED), "evening", Some(""), "manual")
            .await
            .expect("remove")
            .is_none()
    );
    let plan = sk::plan_for(&mut conn, d(WED)).await.expect("plan");
    assert!(plan["notes"].as_object().expect("notes").is_empty());
}

#[tokio::test]
async fn a_note_refuses_an_unknown_slot_and_a_wall_of_text() {
    let (_db, mut conn) = setup().await;
    assert!(matches!(
        sk::set_note(&mut conn, d(WED), "noon", Some("x"), "manual").await,
        Err(CoreError::Validation(_))
    ));
    let long = "x".repeat(sk::NOTE_MAX_CHARS + 1);
    assert!(matches!(
        sk::set_note(&mut conn, d(WED), "evening", Some(&long), "manual").await,
        Err(CoreError::Validation(_))
    ));
}

#[tokio::test]
async fn product_crud_cleans_the_flag_and_orders_by_use() {
    let (_db, mut conn) = setup().await;
    let mut a = sk::ProductInput::new("A", "test");
    a.step = Some(3);
    let a = sk::add_product(&mut conn, &a).await.expect("A");
    let mut b = sk::ProductInput::new("B", "test");
    b.step = Some(1);
    let b = sk::add_product(&mut conn, &b).await.expect("B");
    let mut z = sk::ProductInput::new("Z", "test");
    z.active_flag = Some("glitter".into());
    let z = sk::add_product(&mut conn, &z).await.expect("Z");
    assert!(z.active_flag.is_none());
    // `r#type` serializes as the plain Python column name.
    assert_eq!(serde_json::to_value(&z).expect("json")["type"], "test");
    let mut off = sk::ProductInput::new("Off", "test");
    off.active = false;
    sk::add_product(&mut conn, &off).await.expect("off");

    let listed = sk::list_products(&mut conn, false).await.expect("list");
    let order: Vec<&str> = listed.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(order, vec!["B", "A", "Z", "Off"]);

    let mut update = sk::ProductInput::new("А", "test");
    update.step = None;
    update.schedule_days = vec![1, 2, 4];
    update.active_flag = Some("retinoid".into());
    let updated = sk::update_product(&mut conn, a.id, &update)
        .await
        .expect("update")
        .expect("row");
    assert_eq!(updated.name, "А");
    assert_eq!(updated.schedule_days, vec![1, 2, 4]);
    assert_eq!(updated.active_flag.as_deref(), Some("retinoid"));

    assert!(sk::delete_product(&mut conn, b.id).await.expect("delete"));
    assert!(sk::get_product(&mut conn, b.id)
        .await
        .expect("get")
        .is_none());
}

#[tokio::test]
async fn photos_crud_and_urls_in_collect() {
    let (_db, mut conn) = setup().await;
    let ph = sk::add_photo(&mut conn, d(WED), "uploads/a.png", Some("утро"))
        .await
        .expect("add");
    let list = sk::list_photos(&mut conn).await.expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].file_key, "uploads/a.png");
    let view = sk::collect(&mut conn).await.expect("collect");
    let photos = view["photos"].as_array().expect("photos");
    assert_eq!(photos.len(), 1);
    assert_eq!(photos[0]["url"], "/static/uploads/a.png");
    assert!(photos[0]["thumb_url"]
        .as_str()
        .unwrap_or("")
        .contains("/derived/"));
    assert!(photos[0]["screen_url"]
        .as_str()
        .unwrap_or("")
        .contains("/derived/"));
    assert_eq!(photos[0]["note"], "утро");

    let key = sk::delete_photo(&mut conn, ph.id).await.expect("delete");
    assert_eq!(key.as_deref(), Some("uploads/a.png"));
    assert!(sk::delete_photo(&mut conn, ph.id)
        .await
        .expect("delete again")
        .is_none());
}

#[tokio::test]
async fn collect_carries_the_api_payload_keys_and_rules() {
    let (_db, mut conn) = setup().await;
    seed_rule(
        &mut conn,
        "hard_block",
        "skincare",
        json!({"retinoid": true}),
        "skincare",
        json!({"peel": true}),
        "block",
        "Ретиноид и пилинг в один вечер.",
    )
    .await;
    let routine_day = sk::today(&mut conn).await.expect("today");
    let dow = sk::schedule_weekday(routine_day);
    let p = add_product(
        &mut conn,
        "Дифферин",
        "evening",
        &[dow],
        Some("retinoid"),
        true,
    )
    .await;
    let log = sk::SkincareLogInput {
        retinoid: true,
        ..Default::default()
    };
    sk::upsert_log(&mut conn, routine_day, &log)
        .await
        .expect("log");
    sk::set_check(
        &mut conn,
        routine_day,
        p.id,
        "evening",
        true,
        false,
        "manual",
    )
    .await
    .expect("tick");

    let view = sk::collect(&mut conn).await.expect("collect");
    for key in [
        "products",
        "active_count",
        "total_count",
        "today_log",
        "logs",
        "observations",
        "rules",
        "alerts",
        "today",
        "plan",
        "history",
        "photos",
        "flags",
    ] {
        assert!(view.get(key).is_some(), "missing key {key}");
    }
    assert_eq!(view["active_count"], 1);
    assert_eq!(view["total_count"], 1);
    assert_eq!(view["today"], routine_day.to_string());
    assert_eq!(view["today_log"]["retinoid"], true);
    assert_eq!(view["plan"]["evening"][0]["product_id"], p.id);
    assert_eq!(view["plan"]["evening"][0]["done"], true);
    assert_eq!(view["plan"]["evening"][0]["flag"], "retinoid");
    let rules = view["rules"].as_array().expect("rules");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["sev"], "block");
    assert_eq!(rules[0]["hard"], true);
    assert_eq!(rules[0]["kind"], "other");
    assert_eq!(view["flags"].as_array().map(Vec::len), Some(7));
}

#[test]
fn migration_flag_keywords_match_the_seeded_catalog() {
    let cases: [(&[Option<&str>], Option<&str>); 6] = [
        (
            &[
                Some("Ретиноид"),
                Some("Дифферин (Ретиноид)"),
                Some("Адапален 0.1%"),
            ],
            Some("retinoid"),
        ),
        (&[Some("Азелаин"), Some("Азелик"), None], Some("azelaic")),
        (
            &[Some("Кислотный пилинг"), None, Some("AHA/BHA кислоты")],
            Some("peel"),
        ),
        (
            &[Some("Ниацинамид + SPF"), Some("Сыворотка + SPF"), None],
            Some("niacinamide_spf"),
        ),
        (
            &[
                Some("Увлажнение"),
                Some("Увлажняющий крем"),
                Some("Базовый крем"),
            ],
            Some("moisturizer"),
        ),
        (&[Some("Очищение"), Some("Пенка"), None], None),
    ];
    for (texts, expected) in cases {
        assert_eq!(sk::guess_flag(texts), expected);
    }
}
