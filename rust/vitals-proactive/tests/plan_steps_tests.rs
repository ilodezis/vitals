mod common;

use common::*;
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::db::Db;
use vitals_proactive::{inbound, plan_steps};
use vitals_signals::plan_steps_service::{self as svc, PlanStep, StepInput};

fn day() -> Date {
    date(2026, 3, 10)
}

async fn step(db: &Db, title: &str, domain: &str, remind_at: Option<&str>) -> PlanStep {
    let mut input = StepInput::new(title, day());
    input.domain = domain.to_string();
    input.remind_at = remind_at.map(str::to_string);
    let mut conn = conn_of(db).await;
    svc::create_step(&mut conn, &input, "manual").await.unwrap()
}

async fn tick(db: &Db, notifier: &FakeNotifier, on: Date, hour: i8, minute: i8) -> usize {
    let mut conn = conn_of(db).await;
    plan_steps::send_due(&mut conn, Some(notifier), on.at(hour, minute, 0, 0))
        .await
        .unwrap()
}

fn tap(data: &str, update_id: i64) -> Value {
    json!({
        "update_id": update_id,
        "callback_query": {
            "id": format!("cb{update_id}"),
            "data": data,
            "message": {"message_id": 1}
        }
    })
}

#[test]
fn reminders_thin_out() {
    let days: Vec<i64> = (-2..=22)
        .filter(|d| plan_steps::reminds_after(*d))
        .collect();
    assert_eq!(days, [0, 1, 3, 7, 14, 21]);
}

#[tokio::test]
async fn a_step_is_announced_once_at_its_time() {
    let db = setup().await;
    let evening = step(&db, "Позвонить в клинику", "labs", Some("20:00")).await;
    let _default_time = step(&db, "Купить кроссовки", "timeline", None).await;
    let notifier = FakeNotifier::new();

    assert_eq!(tick(&db, &notifier, day() - 1.day(), 21, 0).await, 0);
    assert_eq!(tick(&db, &notifier, day(), 10, 45).await, 0);
    // No time of its own: with the morning brief.
    assert_eq!(tick(&db, &notifier, day(), 11, 0).await, 1);
    assert_eq!(tick(&db, &notifier, day(), 19, 45).await, 0);
    assert_eq!(tick(&db, &notifier, day(), 20, 0).await, 1);
    assert_eq!(tick(&db, &notifier, day(), 20, 15).await, 0);

    let sent = notifier.sent_list();
    assert!(sent[0].text.contains("Купить кроссовки"));
    assert!(sent[1].text.contains("Позвонить в клинику"));
    let payloads: Vec<String> = sent[1]
        .buttons
        .as_ref()
        .unwrap()
        .iter()
        .map(|(_, data)| data.clone())
        .collect();
    let id = evening.id;
    assert_eq!(
        payloads,
        [
            format!("st:{id}:done"),
            format!("st:{id}:1"),
            format!("st:{id}:7")
        ]
    );
}

#[tokio::test]
async fn protocol_words_never_reach_telegram() {
    let db = setup().await;
    let notifier = FakeNotifier::new();
    for domain in ["glp1", "hrt", "supplements"] {
        let secret = step(&db, "Секретный шаг", domain, None).await;
        assert_eq!(tick(&db, &notifier, day(), 11, 0).await, 1, "{domain}");
        let mut conn = conn_of(&db).await;
        let data = format!("st:{}:done", secret.id);
        let (_, text) = plan_steps::apply_tap(&mut conn, &data, day())
            .await
            .unwrap()
            .unwrap();
        assert!(!text.contains("Секретный"), "{text}");
    }
    for sent in notifier.sent_list() {
        assert!(!sent.text.contains("Секретный"), "{}", sent.text);
        assert!(sent.buttons.is_some());
    }
}

#[tokio::test]
async fn a_waiting_step_keeps_quiet() {
    let db = setup().await;
    let first = step(&db, "Пройти осмотр", "labs", None).await;
    let mut input = StepInput::new("Забрать справку", day());
    input.after_step_id = Some(first.id);
    {
        let mut conn = conn_of(&db).await;
        svc::create_step(&mut conn, &input, "manual").await.unwrap();
    }
    let notifier = FakeNotifier::new();
    assert_eq!(tick(&db, &notifier, day(), 12, 0).await, 1);
    assert!(notifier.sent_list()[0].text.contains("Пройти осмотр"));
}

#[tokio::test]
async fn taps_close_and_move_the_step_and_redraw_the_message() {
    let db = setup().await;
    let a = step(&db, "Пройти осмотр", "labs", None).await;
    let b = step(&db, "Купить кроссовки", "timeline", None).await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    for (update_id, data) in [
        (1, format!("st:{}:done", a.id)),
        (2, format!("st:{}:done", a.id)),
        (3, format!("st:{}:7", b.id)),
        (4, "st:999:done".to_string()),
        (5, "st:oops".to_string()),
        (6, format!("st:{}:3000", b.id)),
    ] {
        inbound::handle_update(
            &mut conn,
            &tap(&data, update_id),
            Some(notifier.as_ref()),
            None,
        )
        .await
        .unwrap();
    }
    let acks: Vec<String> = notifier.acks_list().into_iter().map(|(_, t)| t).collect();
    assert_eq!(acks[0], "Готово");
    assert_eq!(acks[1], "Этот шаг уже закрыт");
    assert!(acks[2].starts_with("Перенёс на "));
    assert_eq!(acks[3], "Этого шага больше нет");
    assert_eq!(&acks[4..], ["", ""]);
    assert_eq!(notifier.edits_list().len(), 4);

    let a = svc::get_step(&mut conn, a.id).await.unwrap().unwrap();
    assert_eq!(a.status, "done");
    let b = svc::get_step(&mut conn, b.id).await.unwrap().unwrap();
    assert!(b.is_open());
    assert!(b.date >= day() + 7.days());
}
