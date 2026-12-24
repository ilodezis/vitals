mod common;

use common::*;
use jiff::civil::{Date, DateTime, Time};
use jiff::ToSpan;
use serde_json::{json, Value};

use vitals_care::skincare_service::{self, ProductInput};
use vitals_core::db::{DbRowHelpers, SqlVal};
use vitals_core::timeutils::day_of;
use vitals_proactive::inbound;
use vitals_proactive::skincare;
use vitals_settings::{modules_service, prefs};

fn wed() -> Date {
    date(2026, 10, 21)
}

fn wed_evening() -> DateTime {
    wed().at(22, 30, 0, 0)
}

async fn skincare_on(db: &vitals_core::db::Db) {
    let mut conn = conn_of(db).await;
    modules_service::set_module_enabled(&mut conn, None, "skincare", true)
        .await
        .expect("module");
}

async fn product(db: &vitals_core::db::Db, name: &str) -> skincare_service::SkincareProduct {
    product_with(db, name, "evening", None).await
}

async fn product_with(
    db: &vitals_core::db::Db,
    name: &str,
    default_time: &str,
    flag: Option<&str>,
) -> skincare_service::SkincareProduct {
    let mut input = ProductInput::new(name, "test");
    input.default_time = default_time.to_string();
    input.schedule_days = vec![3];
    input.active_flag = flag.map(str::to_string);
    let mut conn = conn_of(db).await;
    skincare_service::add_product(&mut conn, &input)
        .await
        .expect("product")
}

fn tap(data: &str, update_id: i64, message_id: i64) -> Value {
    json!({
        "update_id": update_id,
        "callback_query": {
            "id": format!("cb{update_id}"),
            "data": data,
            "message": {"message_id": message_id}
        }
    })
}

fn labels(msg: &Sent) -> Vec<String> {
    msg.buttons
        .as_ref()
        .map(|b| b.iter().map(|(label, _)| label.clone()).collect())
        .unwrap_or_default()
}

fn payloads(msg: &Sent) -> Vec<String> {
    msg.buttons
        .as_ref()
        .map(|b| b.iter().map(|(_, data)| data.clone()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn evening_checklist_lists_the_plan_with_a_button_each() {
    let db = setup().await;
    skincare_on(&db).await;
    let a = product(&db, "Крем").await;
    let b = product(&db, "Сыворотка").await;
    let _spf = product_with(&db, "SPF", "morning", None).await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    let row = skincare::send_slot(
        &mut conn,
        Some(notifier.as_ref()),
        "evening",
        Some(wed_evening()),
    )
    .await
    .expect("send")
    .expect("row");
    assert_eq!(row.category, "skincare");
    let sent = notifier.sent_list();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "🌙 Вечерний уход · ср 21.10");
    assert_eq!(
        labels(&sent[0]),
        vec!["⬜ Крем", "⬜ Сыворотка", "Всё сделал"]
    );
    assert_eq!(
        payloads(&sent[0]),
        vec![
            format!("sk:2026-10-21:evening:{}", a.id),
            format!("sk:2026-10-21:evening:{}", b.id),
            "sk:2026-10-21:evening:all".to_string(),
        ]
    );
}

#[tokio::test]
async fn it_spends_no_budget_and_ignores_quiet_hours() {
    let db = setup().await;
    skincare_on(&db).await;
    {
        let mut conn = conn_of(&db).await;
        prefs::set_prefs(
            &mut conn,
            json!({"daily_budget": 1, "quiet_start": "02:00", "quiet_end": "10:00"}),
        )
        .await
        .expect("prefs");
    }
    let _p = product(&db, "Крем").await;
    let night_day = date(2026, 10, 22);
    let night = night_day.at(3, 0, 0, 0);
    {
        let mut conn = conn_of(&db).await;
        conn.execute(
            "INSERT INTO notifications (sent_at, category, channel, payload) VALUES (?, ?, ?, ?)",
            vec![
                SqlVal::DateTime(night),
                SqlVal::from("nudge"),
                SqlVal::from("telegram"),
                SqlVal::Json(json!({})),
            ],
        )
        .await
        .expect("nudge row");
    }
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    let row = skincare::send_slot(&mut conn, Some(notifier.as_ref()), "evening", Some(night))
        .await
        .expect("send");
    assert!(row.is_some());
    let sent_today = vitals_notify::delivery::sent_today(&mut conn, Some(night_day), None)
        .await
        .expect("sent_today");
    assert_eq!(sent_today, 1);
}

#[tokio::test]
async fn once_per_slot_per_day() {
    let db = setup().await;
    skincare_on(&db).await;
    let _p = product(&db, "Крем").await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    assert!(skincare::send_slot(
        &mut conn,
        Some(notifier.as_ref()),
        "evening",
        Some(wed_evening())
    )
    .await
    .expect("send")
    .is_some());
    assert!(skincare::send_slot(
        &mut conn,
        Some(notifier.as_ref()),
        "evening",
        Some(wed_evening() + 5.minutes())
    )
    .await
    .expect("send")
    .is_none());
    assert_eq!(notifier.sent_list().len(), 1);
}

#[tokio::test]
async fn silent_when_nothing_planned_or_all_done() {
    let db = setup().await;
    skincare_on(&db).await;
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        assert!(skincare::send_slot(
            &mut conn,
            Some(notifier.as_ref()),
            "evening",
            Some(wed_evening())
        )
        .await
        .expect("send")
        .is_none());
    }
    let p = product(&db, "Крем").await;
    {
        let mut conn = conn_of(&db).await;
        skincare_service::set_check(&mut conn, wed(), p.id, "evening", true, true, "manual")
            .await
            .expect("check");
    }
    {
        let mut conn = conn_of(&db).await;
        assert!(skincare::send_slot(
            &mut conn,
            Some(notifier.as_ref()),
            "evening",
            Some(wed_evening())
        )
        .await
        .expect("send")
        .is_none());
    }
    assert!(notifier.sent_list().is_empty());
}

#[tokio::test]
async fn silent_with_module_or_toggle_off() {
    let db = setup().await;
    {
        let mut conn = conn_of(&db).await;
        modules_service::set_module_enabled(&mut conn, None, "skincare", false)
            .await
            .expect("module");
    }
    let _p = product(&db, "Крем").await;
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        assert!(skincare::send_slot(
            &mut conn,
            Some(notifier.as_ref()),
            "evening",
            Some(wed_evening())
        )
        .await
        .expect("send")
        .is_none());
    }

    let db2 = setup().await;
    skincare_on(&db2).await;
    let _p = product(&db2, "Крем").await;
    {
        let mut conn = conn_of(&db2).await;
        prefs::set_prefs(&mut conn, json!({"nudges": {"skincare": false}}))
            .await
            .expect("prefs");
    }
    let notifier2 = FakeNotifier::new();
    {
        let mut conn = conn_of(&db2).await;
        assert!(skincare::send_slot(
            &mut conn,
            Some(notifier2.as_ref()),
            "evening",
            Some(wed_evening())
        )
        .await
        .expect("send")
        .is_none());
    }
    assert!(notifier2.sent_list().is_empty());
}

#[tokio::test]
async fn a_tap_ticks_and_redraws_and_a_second_tap_unticks() {
    let db = setup().await;
    skincare_on(&db).await;
    let a = product_with(&db, "Крем", "evening", Some("retinoid")).await;
    let _b = product(&db, "Сыворотка").await;
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("");
    let data = format!("sk:2026-10-21:evening:{}", a.id);
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap(&data, 1, 901),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    assert_eq!(notifier.acks_list().last().unwrap().1, "Отмечено");
    let edit = notifier.edits_list().last().unwrap().clone();
    assert_eq!(edit.message_id, "901");
    assert_eq!(
        edit.buttons
            .as_ref()
            .map(|b| b.iter().map(|(l, _)| l.clone()).collect::<Vec<_>>())
            .unwrap_or_default(),
        vec!["✅ Крем", "⬜ Сыворотка"]
    );
    let log = skincare_service::get_log(&mut conn, wed())
        .await
        .expect("log")
        .expect("some");
    assert!(log.retinoid);

    inbound::handle_update_with(
        &mut conn,
        &tap(&data, 2, 901),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap2");
    assert_eq!(notifier.acks_list().last().unwrap().1, "Снял отметку");
    let edit = notifier.edits_list().last().unwrap().clone();
    let labels: Vec<String> = edit
        .buttons
        .as_ref()
        .map(|b| b.iter().map(|(l, _)| l.clone()).collect())
        .unwrap_or_default();
    assert!(labels.contains(&"⬜ Крем".to_string()), "{labels:?}");
}

#[tokio::test]
async fn all_done_ticks_the_rest_and_says_so() {
    let db = setup().await;
    skincare_on(&db).await;
    let _a = product(&db, "A").await;
    let _b = product(&db, "B").await;
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap("sk:2026-10-21:evening:all", 1, 901),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    let edit = notifier.edits_list().last().unwrap().clone();
    assert_eq!(
        edit.text,
        format!("🌙 Вечерний уход · ср 21.10 {}", skincare::DONE_SUFFIX)
    );
    assert!(edit.buttons.is_none());
    let plan = skincare_service::plan_for(&mut conn, wed())
        .await
        .expect("plan");
    assert!(plan["evening"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["done"].as_bool() == Some(true)));
}

#[tokio::test]
async fn a_conflicting_tap_is_recorded_and_the_toast_names_the_rule() {
    let db = setup().await;
    skincare_on(&db).await;
    {
        let mut conn = conn_of(&db).await;
        let now = wed_evening();
        conn.execute(
            "INSERT INTO conflict_rules \
             (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, \
              created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                SqlVal::from("hard_block"),
                SqlVal::from("skincare"),
                SqlVal::Json(json!({"retinoid": true})),
                SqlVal::from("skincare"),
                SqlVal::Json(json!({"peel": true})),
                SqlVal::from("block"),
                SqlVal::from("Ретиноид и пилинг в один вечер."),
                SqlVal::from(true),
                SqlVal::DateTime(now),
                SqlVal::DateTime(now),
            ],
        )
        .await
        .expect("rule");
    }
    let ret = product_with(&db, "Крем", "evening", Some("retinoid")).await;
    let peel = product_with(&db, "Пилинг", "evening", Some("peel")).await;
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap(&format!("sk:2026-10-21:evening:{}", ret.id), 1, 901),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap1");
    inbound::handle_update_with(
        &mut conn,
        &tap(&format!("sk:2026-10-21:evening:{}", peel.id), 2, 901),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap2");
    assert!(notifier
        .acks_list()
        .last()
        .unwrap()
        .1
        .contains("Ретиноид и пилинг"));
    let log = skincare_service::get_log(&mut conn, wed())
        .await
        .expect("log")
        .expect("some");
    assert!(log.retinoid && log.peel);
}

#[tokio::test]
async fn a_tap_on_a_deleted_product_or_garbage_does_nothing() {
    let db = setup().await;
    skincare_on(&db).await;
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap("sk:2026-10-21:evening:999", 1, 901),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap1");
    inbound::handle_update_with(
        &mut conn,
        &tap("sk:garbage", 2, 901),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap2");
    assert!(notifier.edits_list().is_empty());
    let acks = notifier.acks_list();
    assert_eq!(acks.len(), 2);
    assert!(acks.iter().all(|(_, text)| text.is_empty()));
}

#[tokio::test]
async fn a_tick_in_the_app_redraws_the_sent_message() {
    let db = setup().await;
    skincare_on(&db).await;
    let p = product(&db, "Крем").await;
    let _q = product(&db, "Сыворотка").await;
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        skincare::send_slot(
            &mut conn,
            Some(notifier.as_ref()),
            "evening",
            Some(wed_evening()),
        )
        .await
        .expect("send");
        skincare_service::set_check(&mut conn, wed(), p.id, "evening", true, true, "manual")
            .await
            .expect("check");
        skincare::sync_sent(&mut conn, Some(notifier.as_ref()), wed(), "evening").await;
        let row = conn
            .query_one("SELECT external_id FROM notifications LIMIT 1", vec![])
            .await
            .expect("q")
            .expect("row");
        let external_id = row.opt_str("external_id").expect("external id");
        let edits = notifier.edits_list();
        assert_eq!(edits.last().unwrap().message_id, external_id);
        let labels: Vec<String> = edits
            .last()
            .unwrap()
            .buttons
            .as_ref()
            .map(|b| b.iter().map(|(l, _)| l.clone()).collect())
            .unwrap_or_default();
        assert!(labels.contains(&"✅ Крем".to_string()), "{labels:?}");
    }
}

#[tokio::test]
async fn sync_without_a_sent_message_is_a_no_op() {
    let db = setup().await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    skincare::sync_sent(&mut conn, Some(notifier.as_ref()), wed(), "evening").await;
    assert!(notifier.edits_list().is_empty());
}

#[test]
fn parse_rejects_what_it_cannot_apply() {
    assert!(skincare::parse("sk:2026-10-21:noon:1").is_none());
    assert!(skincare::parse("sk:2026-10-21:evening:x").is_none());
    assert!(skincare::parse("sk:not-a-date:evening:1").is_none());
    let parsed = skincare::parse("sk:2026-10-21:evening:all").expect("parse");
    assert!(parsed.2.is_none());
}

#[tokio::test]
async fn after_midnight_the_evening_reminder_is_about_the_evening_before() {
    let db = setup().await;
    skincare_on(&db).await;
    let p = product_with(&db, "Крем", "evening", Some("retinoid")).await;
    let notifier = FakeNotifier::new();
    let one_am = date(2026, 10, 22).at(1, 0, 0, 0);
    let mut conn = conn_of(&db).await;
    skincare::send_slot(&mut conn, Some(notifier.as_ref()), "evening", Some(one_am))
        .await
        .expect("send");
    let msg = &notifier.sent_list()[0];
    assert!(
        msg.text.starts_with("🌙 Вечерний уход · ср 21.10"),
        "{}",
        msg.text
    );
    assert_eq!(payloads(msg)[0], format!("sk:2026-10-21:evening:{}", p.id));
}

#[tokio::test]
async fn the_day_end_is_the_owners_setting() {
    let db = setup().await;
    skincare_on(&db).await;
    {
        let mut conn = conn_of(&db).await;
        prefs::set_prefs(&mut conn, json!({"day_end": "00:00"}))
            .await
            .expect("prefs");
    }
    let _p = product(&db, "Крем").await;
    let notifier = FakeNotifier::new();
    let one_am = date(2026, 10, 22).at(1, 0, 0, 0);
    let mut conn = conn_of(&db).await;
    assert!(
        skincare::send_slot(&mut conn, Some(notifier.as_ref()), "evening", Some(one_am))
            .await
            .expect("send")
            .is_none()
    );
}

#[tokio::test]
async fn the_message_says_how_to_apply_what_is_still_open() {
    let db = setup().await;
    skincare_on(&db).await;
    let a = {
        let mut input = ProductInput::new("Крем", "test");
        input.default_time = "evening".into();
        input.schedule_days = vec![3];
        input.usage_instructions = Some("тонким слоем".into());
        input.usage_evening = Some("утром слой".into());
        input.step = Some(3);
        let mut conn = conn_of(&db).await;
        skincare_service::add_product(&mut conn, &input)
            .await
            .expect("product")
    };
    let ret = {
        let mut input = ProductInput::new("Ретиноид", "test");
        input.default_time = "evening".into();
        input.schedule_days = vec![3];
        input.usage_instructions = Some("на сухую кожу".into());
        input.step = Some(2);
        let mut conn = conn_of(&db).await;
        skincare_service::add_product(&mut conn, &input)
            .await
            .expect("product")
    };
    let _clean = {
        let mut input = ProductInput::new("Очищение", "test");
        input.default_time = "evening".into();
        input.schedule_days = vec![3];
        input.step = Some(1);
        let mut conn = conn_of(&db).await;
        skincare_service::add_product(&mut conn, &input)
            .await
            .expect("product")
    };
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("");
    let mut conn = conn_of(&db).await;
    skincare::send_slot(
        &mut conn,
        Some(notifier.as_ref()),
        "evening",
        Some(wed_evening()),
    )
    .await
    .expect("send");
    let sent = notifier.sent_list();
    let msg = &sent[0];
    assert_eq!(labels(msg)[..3], ["⬜ Очищение", "⬜ Ретиноид", "⬜ Крем"]);
    assert_eq!(
        msg.text.split('\n').collect::<Vec<_>>(),
        vec![
            "🌙 Вечерний уход · ср 21.10",
            "",
            "Ретиноид — на сухую кожу",
            "Крем — утром слой",
        ]
    );
    inbound::handle_update_with(
        &mut conn,
        &tap(&format!("sk:2026-10-21:evening:{}", ret.id), 1, 901),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    assert!(!notifier
        .edits_list()
        .last()
        .unwrap()
        .text
        .contains("Ретиноид —"));
    let _ = (a.id, ret.id);
}

#[tokio::test]
async fn the_days_note_heads_the_message_and_a_late_note_redraws_it() {
    let db = setup().await;
    skincare_on(&db).await;
    let _a = product(&db, "Крем").await;
    let _b = product(&db, "Сыворотка").await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    skincare::send_slot(
        &mut conn,
        Some(notifier.as_ref()),
        "evening",
        Some(wed_evening()),
    )
    .await
    .expect("send");
    assert!(!notifier.sent_list()[0].text.contains(skincare::NOTE_MARK));
    skincare_service::set_note(
        &mut conn,
        wed(),
        "evening",
        Some("после ванны - ретиноид только на сухую"),
        "manual",
    )
    .await
    .expect("note");
    skincare::sync_sent(&mut conn, Some(notifier.as_ref()), wed(), "evening").await;
    let edit = notifier.edits_list().last().unwrap().clone();
    let lines: Vec<&str> = edit.text.split('\n').collect();
    assert_eq!(
        &lines[..2],
        &[
            "🌙 Вечерний уход · ср 21.10",
            "💬 после ванны - ретиноид только на сухую"
        ]
    );
}

#[tokio::test]
async fn routine_day_and_notes_follow_the_setting() {
    let five = Time::new(5, 0, 0, 0).unwrap();
    assert_eq!(
        day_of(date(2026, 10, 22).at(1, 0, 0, 0), five),
        date(2026, 10, 21)
    );
    assert_eq!(
        day_of(date(2026, 10, 22).at(4, 59, 0, 0), five),
        date(2026, 10, 21)
    );
    assert_eq!(
        day_of(date(2026, 10, 22).at(5, 0, 0, 0), five),
        date(2026, 10, 22)
    );
    assert_eq!(
        day_of(date(2026, 10, 22).to_datetime(Time::MIN), Time::MIN),
        date(2026, 10, 22)
    );
    assert_eq!(prefs::sanitize(json!({}))["day_end"], "05:00");
    assert_eq!(
        prefs::sanitize(json!({"day_end": "garbage"}))["day_end"],
        "05:00"
    );
    assert_eq!(
        prefs::sanitize(json!({"day_end": "03:30"}))["day_end"],
        "03:30"
    );
    assert_eq!(
        prefs::sanitize(json!({"day_end": "09:00"}))["day_end"],
        "06:00"
    );

    let db = setup().await;
    let one_am = date(2026, 10, 22).at(1, 0, 0, 0);
    {
        let mut conn = conn_of(&db).await;
        assert_eq!(
            prefs::routine_today(&mut conn, Some(one_am))
                .await
                .expect("routine"),
            date(2026, 10, 21)
        );
        prefs::set_prefs(&mut conn, json!({"day_end": "00:00"}))
            .await
            .expect("prefs");
        assert_eq!(
            prefs::routine_today(&mut conn, Some(one_am))
                .await
                .expect("routine"),
            date(2026, 10, 22)
        );
    }
    {
        let mut conn = conn_of(&db).await;
        let day = wed();
        skincare_service::set_note(
            &mut conn,
            day,
            "evening",
            Some("  осторожно на нос  "),
            "manual",
        )
        .await
        .expect("note");
        skincare_service::set_note(&mut conn, day, "evening", Some("просто вечером"), "manual")
            .await
            .expect("note");
        let plan = skincare_service::plan_for(&mut conn, day)
            .await
            .expect("plan");
        assert_eq!(plan["notes"], json!({"evening": "просто вечером"}));
        assert!(
            skincare_service::set_note(&mut conn, day, "evening", Some(""), "manual")
                .await
                .expect("note")
                .is_none()
        );
        let plan = skincare_service::plan_for(&mut conn, day)
            .await
            .expect("plan");
        assert_eq!(plan["notes"], json!({}));
        assert!(
            skincare_service::set_note(&mut conn, day, "noon", Some("x"), "manual")
                .await
                .is_err()
        );
        let wall = "x".repeat(skincare_service::NOTE_MAX_CHARS + 1);
        assert!(
            skincare_service::set_note(&mut conn, day, "evening", Some(&wall), "manual")
                .await
                .is_err()
        );
    }
    let _ = one_am.hour();
}
