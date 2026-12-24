//! Delivery gate: budget, quiet hours, dedupe, bot switch, failure alerting and
//! journal queries. Ported from `tests/test_proactive_channel.py`,
//! `tests/test_nudges.py` (delivery/budget parts) and `tests/test_signals_module.py`.

use async_trait::async_trait;
use jiff::civil::{Date, DateTime, Time};
use jiff::SignedDuration;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use vitals_core::db::{Conn, Db, DbRowHelpers, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::params;
use vitals_notify::channels::{Buttons, Notifier, NotifyResult};
use vitals_notify::delivery::{
    already_sent, find_by_key, find_sent, in_quiet_hours, list_recent, recent_sent, send,
    sent_today, SendRequest, CATEGORY_BRIEF, CATEGORY_ECHO, CATEGORY_ENVIRONMENT, CATEGORY_EVENING,
    CATEGORY_NUDGE, CATEGORY_REPLY, CATEGORY_SKINCARE, CATEGORY_TEST, DAILY_BUDGET,
    DELIVERY_ALERT_KEY, EVENING_BLOCK_MESSAGES,
};
use vitals_settings::prefs;

#[derive(Debug, Clone)]
struct Sent {
    text: String,
    buttons: Option<Buttons>,
    reply_to: Option<String>,
}

struct FakeNotifier {
    fail: AtomicBool,
    sent: Mutex<Vec<Sent>>,
    next_id: Mutex<i64>,
}

impl FakeNotifier {
    fn new() -> Self {
        Self {
            fail: AtomicBool::new(false),
            sent: Mutex::new(Vec::new()),
            next_id: Mutex::new(700),
        }
    }

    fn failing() -> Self {
        let fake = Self::new();
        fake.fail.store(true, Ordering::SeqCst);
        fake
    }

    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }

    fn sent_len(&self) -> usize {
        self.sent.lock().expect("sent lock").len()
    }

    fn sent_texts(&self) -> Vec<String> {
        self.sent
            .lock()
            .expect("sent lock")
            .iter()
            .map(|item| item.text.clone())
            .collect()
    }
}

#[async_trait]
impl Notifier for FakeNotifier {
    fn channel(&self) -> &str {
        "telegram"
    }

    async fn send(
        &self,
        text: &str,
        buttons: Option<&Buttons>,
        reply_to: Option<&str>,
    ) -> NotifyResult<String> {
        if self.fail.load(Ordering::SeqCst) {
            return Err("telegram is having a bad minute".to_string());
        }
        let mut next = self.next_id.lock().expect("id lock");
        *next += 1;
        let id = next.to_string();
        self.sent.lock().expect("sent lock").push(Sent {
            text: text.to_string(),
            buttons: buttons.cloned(),
            reply_to: reply_to.map(str::to_string),
        });
        Ok(id)
    }

    async fn answer_callback(&self, _callback_id: &str, _text: &str) -> NotifyResult<()> {
        Ok(())
    }

    async fn edit(
        &self,
        _message_id: &str,
        _text: &str,
        _buttons: Option<&Buttons>,
    ) -> NotifyResult<()> {
        Ok(())
    }
}

fn dt(hour: i8, minute: i8) -> DateTime {
    Date::new(2026, 7, 26).expect("date").at(hour, minute, 0, 0)
}

fn noon() -> DateTime {
    dt(12, 0)
}

fn night() -> DateTime {
    dt(3, 0)
}

// Inside the default quiet window (02:00-10:00) and a normal hour for the brief.
fn morning() -> DateTime {
    dt(9, 0)
}

async fn new_conn() -> Conn {
    let db = Db::connect_memory().await.expect("connect memory");
    migrate(&db).await.expect("migrate");
    db.acquire().await.expect("acquire")
}

async fn send_at(
    conn: &mut Conn,
    notifier: &dyn Notifier,
    text: &str,
    category: &str,
    now: DateTime,
) -> Option<vitals_notify::delivery::Notification> {
    send(
        conn,
        Some(notifier),
        SendRequest::new(text, category).now(now),
    )
    .await
    .expect("send")
}

async fn spend_the_budget(conn: &mut Conn, notifier: &dyn Notifier, at: DateTime) {
    for i in 0..EVENING_BLOCK_MESSAGES {
        assert!(
            send_at(conn, notifier, &format!("вечер {i}"), CATEGORY_EVENING, at)
                .await
                .is_some()
        );
    }
    for i in 0..(DAILY_BUDGET - EVENING_BLOCK_MESSAGES) {
        assert!(
            send_at(conn, notifier, &format!("нудж {i}"), CATEGORY_NUDGE, at)
                .await
                .is_some()
        );
    }
}

async fn active_alerts(conn: &mut Conn, alert_key: &str) -> Vec<vitals_core::db::DbRow> {
    conn.query_all(
        "SELECT * FROM system_alerts WHERE alert_key = ? AND resolved_at IS NULL",
        params![alert_key],
    )
    .await
    .expect("query alerts")
}

async fn notification_count(conn: &mut Conn) -> i64 {
    conn.query_one("SELECT COUNT(*) AS n FROM notifications", vec![])
        .await
        .expect("count")
        .and_then(|row| row.int("n"))
        .unwrap_or(-1)
}

#[tokio::test]
async fn budget_cuts_the_fifth_self_initiated_message() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    spend_the_budget(&mut conn, &fake, noon()).await;

    assert!(send_at(&mut conn, &fake, "пятый", CATEGORY_NUDGE, noon())
        .await
        .is_none());
    assert_eq!(fake.sent_len(), DAILY_BUDGET as usize);
}

#[tokio::test]
async fn the_budget_never_gags_a_reply_or_echo() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    spend_the_budget(&mut conn, &fake, noon()).await;

    assert!(send_at(&mut conn, &fake, "ответ", CATEGORY_REPLY, noon())
        .await
        .is_some());
    assert!(send_at(&mut conn, &fake, "эхо", CATEGORY_ECHO, noon())
        .await
        .is_some());
    // …and the exempt ones didn't quietly eat tomorrow's budget either.
    assert_eq!(
        sent_today(&mut conn, Some(noon().date()), None)
            .await
            .expect("sent today"),
        DAILY_BUDGET
    );
}

#[tokio::test]
async fn exempt_categories_go_out_and_stay_off_budget() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    spend_the_budget(&mut conn, &fake, noon()).await;

    for (text, category) in [
        ("тест", CATEGORY_TEST),
        ("уход", CATEGORY_SKINCARE),
        ("душно", CATEGORY_ENVIRONMENT),
    ] {
        assert!(send_at(&mut conn, &fake, text, category, noon())
            .await
            .is_some());
    }
    assert_eq!(
        sent_today(&mut conn, Some(noon().date()), None)
            .await
            .expect("sent today"),
        DAILY_BUDGET
    );
}

#[tokio::test]
async fn budget_is_per_calendar_day() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    spend_the_budget(&mut conn, &fake, noon()).await;

    let tomorrow_noon = noon() + SignedDuration::from_hours(24);
    assert!(send_at(
        &mut conn,
        &fake,
        "завтрашний",
        CATEGORY_NUDGE,
        tomorrow_noon
    )
    .await
    .is_some());
}

#[tokio::test]
async fn nudges_leave_room_for_the_evening_block() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    assert!(send_at(&mut conn, &fake, "бриф", CATEGORY_BRIEF, noon())
        .await
        .is_some());
    assert!(send_at(&mut conn, &fake, "белок", CATEGORY_NUDGE, noon())
        .await
        .is_some());
    assert!(send_at(&mut conn, &fake, "шаги", CATEGORY_NUDGE, noon())
        .await
        .is_none());

    for text in ["итог дня", "завтра"] {
        assert!(send_at(&mut conn, &fake, text, CATEGORY_EVENING, noon())
            .await
            .is_some());
    }
    assert_eq!(fake.sent_len(), DAILY_BUDGET as usize);
}

#[tokio::test]
async fn a_started_evening_block_is_never_cut_in_half() {
    let mut conn = new_conn().await;
    prefs::set_prefs(&mut conn, json!({"daily_budget": 2}))
        .await
        .expect("set prefs");
    let fake = FakeNotifier::new();
    let late = dt(23, 45);
    for (text, category) in [
        ("бриф", CATEGORY_BRIEF),
        ("итог дня", CATEGORY_EVENING),
        ("завтра", CATEGORY_EVENING),
    ] {
        assert!(send_at(&mut conn, &fake, text, category, late)
            .await
            .is_some());
    }
    // …but nothing new starts once the budget is spent.
    assert!(send_at(&mut conn, &fake, "нудж", CATEGORY_NUDGE, late)
        .await
        .is_none());
}

#[tokio::test]
async fn quiet_hours_hold_initiative_but_not_answers() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    assert!(
        send_at(&mut conn, &fake, "нудж в три ночи", CATEGORY_NUDGE, night())
            .await
            .is_none()
    );
    assert!(
        send_at(&mut conn, &fake, "эхо в три ночи", CATEGORY_ECHO, night())
            .await
            .is_some()
    );
    assert_eq!(fake.sent_len(), 1);
}

#[tokio::test]
async fn quiet_hours_hold_nudges_but_not_the_times_he_set_himself() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();

    assert!(send_at(
        &mut conn,
        &fake,
        "утренний разбор",
        CATEGORY_BRIEF,
        morning()
    )
    .await
    .is_some());
    assert!(
        send_at(&mut conn, &fake, "итог дня", CATEGORY_EVENING, morning())
            .await
            .is_some()
    );
    assert!(send_at(&mut conn, &fake, "надж", CATEGORY_NUDGE, morning())
        .await
        .is_none());
    assert_eq!(fake.sent_len(), 2);
}

#[tokio::test]
async fn quiet_hours_hold_environment_alerts() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    assert!(send_at(
        &mut conn,
        &fake,
        "душно в спальне",
        CATEGORY_ENVIRONMENT,
        night()
    )
    .await
    .is_none());
    assert!(send_at(
        &mut conn,
        &fake,
        "душно в спальне",
        CATEGORY_ENVIRONMENT,
        noon()
    )
    .await
    .is_some());
    assert_eq!(fake.sent_len(), 1);
}

#[tokio::test]
async fn the_budget_never_gags_an_environment_alert() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    spend_the_budget(&mut conn, &fake, noon()).await;

    assert!(send_at(&mut conn, &fake, "пятый", CATEGORY_NUDGE, noon())
        .await
        .is_none());
    assert!(send_at(
        &mut conn,
        &fake,
        "душно в спальне",
        CATEGORY_ENVIRONMENT,
        noon()
    )
    .await
    .is_some());
    assert_eq!(fake.sent_len(), DAILY_BUDGET as usize + 1);
}

#[tokio::test]
async fn quiet_hours_follow_the_stored_window_even_when_it_wraps_midnight() {
    let mut conn = new_conn().await;
    prefs::set_prefs(
        &mut conn,
        json!({"quiet_start": "23:00", "quiet_end": "07:00"}),
    )
    .await
    .expect("set prefs");
    let fake = FakeNotifier::new();
    let late = dt(23, 30);
    let early = dt(2, 0);
    let midday = dt(12, 0);
    assert!(send_at(&mut conn, &fake, "поздно", CATEGORY_NUDGE, late)
        .await
        .is_none());
    assert!(send_at(&mut conn, &fake, "рано", CATEGORY_NUDGE, early)
        .await
        .is_none());
    // 07:00 is the exclusive end of the quiet window.
    assert!(
        send_at(&mut conn, &fake, "граница", CATEGORY_NUDGE, dt(7, 0))
            .await
            .is_some()
    );
    assert!(send_at(&mut conn, &fake, "днём", CATEGORY_NUDGE, midday)
        .await
        .is_some());
}

#[test]
fn quiet_window_can_wrap_past_midnight() {
    let start = Time::new(23, 0, 0, 0).expect("time");
    let end = Time::new(7, 0, 0, 0).expect("time");
    assert!(in_quiet_hours(
        Time::new(23, 30, 0, 0).expect("time"),
        start,
        end
    ));
    assert!(in_quiet_hours(
        Time::new(2, 0, 0, 0).expect("time"),
        start,
        end
    ));
    assert!(!in_quiet_hours(
        Time::new(12, 0, 0, 0).expect("time"),
        start,
        end
    ));

    let normal_start = Time::new(2, 0, 0, 0).expect("time");
    let normal_end = Time::new(10, 0, 0, 0).expect("time");
    assert!(in_quiet_hours(
        Time::new(2, 0, 0, 0).expect("time"),
        normal_start,
        normal_end
    ));
    assert!(!in_quiet_hours(
        Time::new(10, 0, 0, 0).expect("time"),
        normal_start,
        normal_end
    ));
    assert!(!in_quiet_hours(
        Time::new(10, 0, 0, 0).expect("time"),
        normal_start,
        normal_start
    ));
}

#[tokio::test]
async fn dedupe_key_makes_a_second_send_a_no_op() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    let first = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("бриф", CATEGORY_BRIEF)
            .dedupe_key("brief:2026-07-26")
            .now(noon()),
    )
    .await
    .expect("send")
    .expect("first send");
    let second = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("бриф", CATEGORY_BRIEF)
            .dedupe_key("brief:2026-07-26")
            .now(noon()),
    )
    .await
    .expect("send");
    assert!(second.is_none());
    assert_eq!(fake.sent_len(), 1);
    assert_eq!(first.dedupe_key.as_deref(), Some("brief:2026-07-26"));
    assert!(already_sent(&mut conn, "brief:2026-07-26")
        .await
        .expect("already"));
    assert!(!already_sent(&mut conn, "brief:2026-07-27")
        .await
        .expect("already"));
    let by_key = find_by_key(&mut conn, "brief:2026-07-26")
        .await
        .expect("find")
        .expect("row");
    assert_eq!(by_key.id, first.id);
}

#[tokio::test]
async fn a_failed_send_is_not_journalled_costs_no_budget_and_raises_then_clears_the_alert() {
    let mut conn = new_conn().await;
    let broken = FakeNotifier::failing();

    assert!(send_at(&mut conn, &broken, "нудж", CATEGORY_NUDGE, noon())
        .await
        .is_none());
    assert_eq!(notification_count(&mut conn).await, 0);
    assert_eq!(
        sent_today(&mut conn, Some(noon().date()), None)
            .await
            .expect("sent today"),
        0
    );
    let alerts = active_alerts(&mut conn, DELIVERY_ALERT_KEY).await;
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].str("severity").as_deref(), Some("warn"));
    assert_eq!(alerts[0].str("domain").as_deref(), Some("system"));
    assert_eq!(alerts[0].str("entity_ref").as_deref(), Some("telegram"));
    assert!(!alerts[0].str("message").unwrap_or_default().is_empty());

    // A follow-up failure refreshes the same active alert rather than piling up.
    assert!(send_at(&mut conn, &broken, "нудж", CATEGORY_NUDGE, noon())
        .await
        .is_none());
    assert_eq!(active_alerts(&mut conn, DELIVERY_ALERT_KEY).await.len(), 1);

    // Once a send succeeds the alert resolves itself.
    broken.set_fail(false);
    assert!(send_at(&mut conn, &broken, "нудж", CATEGORY_NUDGE, noon())
        .await
        .is_some());
    assert!(active_alerts(&mut conn, DELIVERY_ALERT_KEY)
        .await
        .is_empty());
    let resolved = conn
        .query_all(
            "SELECT * FROM system_alerts WHERE alert_key = ? AND resolved_at IS NOT NULL",
            params![DELIVERY_ALERT_KEY],
        )
        .await
        .expect("query");
    assert_eq!(resolved.len(), 1);
}

#[tokio::test]
async fn no_channel_configured_is_silence_not_an_error() {
    let mut conn = new_conn().await;
    let result = send(
        &mut conn,
        None,
        SendRequest::new("нудж", CATEGORY_NUDGE).now(noon()),
    )
    .await
    .expect("send");
    assert!(result.is_none());
}

#[tokio::test]
async fn blank_text_is_not_sent() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    assert!(send_at(&mut conn, &fake, "   ", CATEGORY_BRIEF, noon())
        .await
        .is_none());
    assert_eq!(fake.sent_len(), 0);
    assert_eq!(notification_count(&mut conn).await, 0);
}

#[tokio::test]
async fn disabled_bot_makes_the_bot_silent() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();

    prefs::set_prefs(&mut conn, json!({"bot_enabled": false}))
        .await
        .expect("set prefs");
    assert!(send(
        &mut conn,
        Some(&fake),
        SendRequest::new("бриф", CATEGORY_BRIEF)
    )
    .await
    .expect("send")
    .is_none());
    assert_eq!(fake.sent_len(), 0);

    prefs::set_prefs(&mut conn, json!({"bot_enabled": true}))
        .await
        .expect("set prefs");
    assert!(send(
        &mut conn,
        Some(&fake),
        SendRequest::new("бриф", CATEGORY_BRIEF)
    )
    .await
    .expect("send")
    .is_some());
    assert_eq!(fake.sent_texts(), vec!["бриф".to_string()]);
}

#[tokio::test]
async fn journal_queries_payload_and_meta() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();

    let buttons: Buttons = vec![("не то".to_string(), "mis:abc".to_string())];
    let row = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("Записал: факт", CATEGORY_ECHO)
            .buttons(buttons.clone())
            .meta(json!({"steps": 3466}))
            .reply_to("55")
            .now(noon()),
    )
    .await
    .expect("send")
    .expect("row");
    assert!(row.id > 0);
    assert_eq!(row.category, CATEGORY_ECHO);
    assert_eq!(row.channel, "telegram");
    assert_eq!(row.external_id.as_deref(), Some("701"));
    assert_eq!(
        row.payload,
        Some(json!({
            "text": "Записал: факт",
            "buttons": [["не то", "mis:abc"]],
            "meta": {"steps": 3466}
        }))
    );
    {
        let sent = fake.sent.lock().expect("sent lock");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].buttons.as_ref(), Some(&buttons));
        assert_eq!(sent[0].reply_to.as_deref(), Some("55"));
    }
    let json = row.to_json();
    assert_eq!(json["id"], json!(row.id));
    assert_eq!(json["category"], json!("echo"));
    assert_eq!(json["external_id"], json!("701"));
    assert!(json["sent_at"].as_str().expect("iso").contains('T'));
    assert!(json.get("dedupe_key").is_none());

    let second = send_at(&mut conn, &fake, "ответ", CATEGORY_REPLY, noon())
        .await
        .expect("second");
    assert_eq!(
        second.payload,
        Some(json!({"text": "ответ", "buttons": null}))
    );
    assert_eq!(second.dedupe_key, None);

    let found = find_sent(&mut conn, "701")
        .await
        .expect("find sent")
        .expect("row");
    assert_eq!(found.id, row.id);
    assert!(find_sent(&mut conn, "999").await.expect("find").is_none());

    let recent = recent_sent(&mut conn, 3).await.expect("recent");
    let recent_texts: Vec<String> = recent
        .iter()
        .map(|n| {
            n.payload
                .as_ref()
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        })
        .collect();
    assert_eq!(
        recent_texts,
        vec!["Записал: факт".to_string(), "ответ".to_string()]
    );
    let newest = list_recent(&mut conn, 1).await.expect("list recent");
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0].id, second.id);

    assert_eq!(
        sent_today(&mut conn, Some(noon().date()), Some(&[CATEGORY_ECHO]))
            .await
            .expect("sent today"),
        1
    );
    assert_eq!(
        sent_today(&mut conn, Some(noon().date()), None)
            .await
            .expect("sent today"),
        0
    );
    assert_eq!(
        sent_today(
            &mut conn,
            Some((noon() + SignedDuration::from_hours(24)).date()),
            None
        )
        .await
        .expect("sent today"),
        0
    );
}

#[tokio::test]
async fn send_payload_has_buttons_only_when_present() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    send(
        &mut conn,
        Some(&fake),
        SendRequest::new("текст", CATEGORY_REPLY)
            .buttons(Vec::new())
            .meta(json!({}))
            .now(noon()),
    )
    .await
    .expect("send");
    let row = conn
        .query_one("SELECT * FROM notifications LIMIT 1", vec![])
        .await
        .expect("query")
        .expect("row");
    assert_eq!(
        row.opt_json("payload"),
        Some(json!({"text": "текст", "buttons": null}))
    );

    // Also keep the SqlVal JSON helper path exercised.
    let probe = conn
        .query_one("SELECT ? AS v", vec![SqlVal::Json(json!({"ok": true}))])
        .await
        .expect("probe")
        .expect("row");
    assert_eq!(probe.json("v"), Some(json!({"ok": true})));
}

#[tokio::test]
async fn insert_failure_means_the_notifier_is_never_called() {
    let mut conn = new_conn().await;
    conn.execute("DROP TABLE notifications", vec![])
        .await
        .expect("drop notifications");
    let fake = FakeNotifier::new();
    let err = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("привет", CATEGORY_REPLY).now(noon()),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("notifications"), "{err}");
    assert_eq!(
        fake.sent_len(),
        0,
        "a failed journal intent INSERT must abort before network delivery"
    );
}

#[tokio::test]
async fn failed_send_releases_the_dedupe_reservation_for_retry() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    fake.set_fail(true);
    let first = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("важное", CATEGORY_REPLY)
            .dedupe_key("retry:1")
            .now(noon()),
    )
    .await
    .expect("first call");
    assert!(first.is_none());
    assert_eq!(notification_count(&mut conn).await, 0);
    assert!(!already_sent(&mut conn, "retry:1").await.expect("already"));

    fake.set_fail(false);
    let second = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("важное", CATEGORY_REPLY)
            .dedupe_key("retry:1")
            .now(noon()),
    )
    .await
    .expect("retry")
    .expect("sent on retry");
    assert_eq!(second.dedupe_key.as_deref(), Some("retry:1"));
    assert_eq!(fake.sent_len(), 1);

    let third = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("важное", CATEGORY_REPLY)
            .dedupe_key("retry:1")
            .now(noon()),
    )
    .await
    .expect("third");
    assert!(third.is_none());
    assert_eq!(fake.sent_len(), 1);
}

#[tokio::test]
async fn rollback_of_an_outer_transaction_does_not_erase_the_sent_journal() {
    let mut conn = new_conn().await;
    let fake = FakeNotifier::new();
    conn.begin().await.expect("begin outer");
    let sent = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("бриф", CATEGORY_BRIEF)
            .dedupe_key("outer-rollback:1")
            .now(noon()),
    )
    .await
    .expect("send")
    .expect("row");
    conn.rollback().await.expect("rollback outer");

    assert_eq!(
        notification_count(&mut conn).await,
        1,
        "the committed delivery journal must survive an outer rollback"
    );
    assert!(already_sent(&mut conn, "outer-rollback:1")
        .await
        .expect("already"));
    let again = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("бриф", CATEGORY_BRIEF)
            .dedupe_key("outer-rollback:1")
            .now(noon()),
    )
    .await
    .expect("second");
    assert!(again.is_none());
    assert_eq!(fake.sent_len(), 1);
    assert!(sent.id > 0);
}

struct ProbingNotifier {
    db: Db,
    seen_pending: Mutex<Option<Value>>,
}

#[async_trait]
impl Notifier for ProbingNotifier {
    fn channel(&self) -> &str {
        "telegram"
    }

    async fn send(
        &self,
        _text: &str,
        _buttons: Option<&Buttons>,
        _reply_to: Option<&str>,
    ) -> NotifyResult<String> {
        let mut conn = self.db.acquire().await.map_err(|e| e.to_string())?;
        let row = conn
            .query_one(
                "SELECT payload FROM notifications WHERE dedupe_key = ? LIMIT 1",
                params!["journal-first:1"],
            )
            .await
            .map_err(|e| e.to_string())?;
        *self.seen_pending.lock().expect("lock") = row.and_then(|r| r.opt_json("payload"));
        Ok("probe-1".to_string())
    }

    async fn answer_callback(&self, _callback_id: &str, _text: &str) -> NotifyResult<()> {
        Ok(())
    }

    async fn edit(
        &self,
        _message_id: &str,
        _text: &str,
        _buttons: Option<&Buttons>,
    ) -> NotifyResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn journal_intent_is_committed_on_a_separate_connection_before_send() {
    use vitals_core::migrate::migrate;
    let unique = format!(
        "vitals-delivery-{}-{}.sqlite",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let path = std::env::temp_dir().join(unique);
    let url = format!("sqlite://{}", path.to_string_lossy().replace('\\', "/"));
    let db = Db::connect(&url).await.expect("file db");
    migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("conn");
    let notifier = ProbingNotifier {
        db: db.clone(),
        seen_pending: Mutex::new(None),
    };
    let sent = send(
        &mut conn,
        Some(&notifier),
        SendRequest::new("журнал", CATEGORY_REPLY)
            .dedupe_key("journal-first:1")
            .now(noon()),
    )
    .await
    .expect("send")
    .expect("row");
    let seen = notifier.seen_pending.lock().expect("lock").clone();
    assert_eq!(
        seen.as_ref().and_then(|p| p.get("_delivery_pending")),
        Some(&json!(true)),
        "the pending journal row must already be committed in the DB when notifier.send runs"
    );
    assert_eq!(sent.external_id.as_deref(), Some("probe-1"));
    drop(conn);
    let _ = std::fs::remove_file(&path);
    let _ = db;
}

struct TimeoutNotifier {
    calls: Mutex<usize>,
}

#[async_trait]
impl Notifier for TimeoutNotifier {
    fn channel(&self) -> &str {
        "telegram"
    }

    async fn send(
        &self,
        _text: &str,
        _buttons: Option<&Buttons>,
        _reply_to: Option<&str>,
    ) -> NotifyResult<String> {
        let mut count = self.calls.lock().expect("calls lock");
        *count += 1;
        Err("Telegram request failed: operation timed out".to_string())
    }

    async fn answer_callback(&self, _callback_id: &str, _text: &str) -> NotifyResult<()> {
        Ok(())
    }

    async fn edit(
        &self,
        _message_id: &str,
        _text: &str,
        _buttons: Option<&Buttons>,
    ) -> NotifyResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn stale_pending_reservation_is_excluded_and_reclaimed() {
    let mut conn = new_conn().await;
    let stale_at =
        noon() - SignedDuration::from_secs(vitals_notify::delivery::PENDING_TTL_SECONDS + 10);
    conn.execute(
        "INSERT INTO notifications (sent_at, category, dedupe_key, channel, external_id, payload) \
         VALUES (?, ?, ?, ?, ?, ?)",
        vec![
            SqlVal::DateTime(stale_at),
            SqlVal::Text(CATEGORY_BRIEF.to_string()),
            SqlVal::Text("brief:stale".to_string()),
            SqlVal::Text("telegram".to_string()),
            SqlVal::NullText,
            SqlVal::Json(json!({ "_delivery_pending": true })),
        ],
    )
    .await
    .expect("seed stale pending");
    conn.commit().await.expect("commit");

    assert_eq!(
        sent_today(&mut conn, Some(noon().date()), None)
            .await
            .expect("sent today"),
        0
    );
    assert!(recent_sent(&mut conn, 5).await.expect("recent").is_empty());
    assert!(list_recent(&mut conn, 5).await.expect("list").is_empty());

    let fake = FakeNotifier::new();
    let resent = send(
        &mut conn,
        Some(&fake),
        SendRequest::new("бриф", CATEGORY_BRIEF)
            .dedupe_key("brief:stale")
            .now(noon()),
    )
    .await
    .expect("send")
    .expect("stale pending reclaimed");
    assert_eq!(resent.dedupe_key.as_deref(), Some("brief:stale"));
    assert_eq!(fake.sent_len(), 1);
}

#[tokio::test]
async fn ambiguous_timeout_keeps_reservation_to_prevent_duplicates() {
    let mut conn = new_conn().await;
    let notifier = TimeoutNotifier {
        calls: Mutex::new(0),
    };
    let first = send(
        &mut conn,
        Some(&notifier),
        SendRequest::new("важное", CATEGORY_REPLY)
            .dedupe_key("ambig:1")
            .now(noon()),
    )
    .await
    .expect("first send");
    assert!(first.is_none());
    let row = find_by_key(&mut conn, "ambig:1")
        .await
        .expect("find")
        .expect("reservation kept");
    assert_eq!(
        row.payload
            .as_ref()
            .and_then(|p| p.get("_delivery_status"))
            .and_then(Value::as_str),
        Some("ambiguous")
    );

    let second = send(
        &mut conn,
        Some(&notifier),
        SendRequest::new("важное", CATEGORY_REPLY)
            .dedupe_key("ambig:1")
            .now(noon() + SignedDuration::from_hours(1)),
    )
    .await
    .expect("second send");
    assert!(second.is_none());
    assert_eq!(*notifier.calls.lock().expect("calls lock"), 1);
}
