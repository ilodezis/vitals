mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::*;
use jiff::civil::{Date, DateTime};
use serde_json::{json, Value};

use vitals_core::alerts_service;
use vitals_core::db::DbRowHelpers;
use vitals_core::raw_payload_service;
use vitals_integrations::llm::{CompleteOptions, ExtractOptions, LlmError};
use vitals_notify::delivery;
use vitals_proactive::day_plan;
use vitals_proactive::digest_service;
use vitals_proactive::inbound;
use vitals_proactive::llm::Llm;
use vitals_settings::prefs;
use vitals_signals::signals_service::{self, ParseFuture, Parser};

struct StubParser {
    result: Mutex<Result<Vec<Value>, String>>,
    calls: AtomicUsize,
}

impl StubParser {
    fn ok(items: Vec<Value>) -> Self {
        Self {
            result: Mutex::new(Ok(items)),
            calls: AtomicUsize::new(0),
        }
    }

    fn err(message: &str) -> Self {
        Self {
            result: Mutex::new(Err(message.to_string())),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Parser for StubParser {
    fn parse<'a>(&'a self, _text: &'a str) -> ParseFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let result = self.result.lock().unwrap().clone();
        Box::pin(async move { result })
    }
}

struct DownLlm;

#[async_trait::async_trait]
impl Llm for DownLlm {
    fn digest_model(&self) -> Option<String> {
        None
    }

    fn brief_model(&self) -> Option<String> {
        None
    }

    async fn complete_text(
        &self,
        _prompt: &str,
        _options: CompleteOptions,
    ) -> Result<String, LlmError> {
        Err(LlmError::Request("no key".to_string()))
    }

    async fn extract_json(
        &self,
        _prompt: &str,
        _options: ExtractOptions,
    ) -> Result<Value, LlmError> {
        Err(LlmError::Request("no key".to_string()))
    }
}

fn noon() -> DateTime {
    date(2026, 7, 26).at(12, 0, 0, 0)
}

fn text_update(update_id: i64, text: &str) -> Value {
    json!({
        "update_id": update_id,
        "message": {"message_id": update_id, "text": text}
    })
}

fn text_update_reply(update_id: i64, text: &str, reply_to: &str) -> Value {
    json!({
        "update_id": update_id,
        "message": {
            "message_id": update_id,
            "text": text,
            "reply_to_message": {"message_id": reply_to}
        }
    })
}

fn tap_update(
    update_id: i64,
    data: &str,
    callback_id: &str,
    message_id: i64,
    text: Option<&str>,
) -> Value {
    let mut message = json!({"message_id": message_id});
    if let Some(text) = text {
        message["text"] = json!(text);
    }
    json!({
        "update_id": update_id,
        "callback_query": {
            "id": callback_id,
            "data": data,
            "message": message
        }
    })
}

async fn signals_on(db: &vitals_core::db::Db) {
    let mut conn = conn_of(db).await;
    vitals_settings::modules_service::set_module_enabled(&mut conn, None, "signals", true)
        .await
        .expect("module");
}

#[tokio::test]
async fn text_becomes_signals_plus_an_echo_with_an_undo_button() {
    let db = setup().await;
    signals_on(&db).await;
    let parser = StubParser::ok(vec![
        json!({"kind": "symptom", "key": "headache", "value_num": 4, "note": "голова раскалывается"}),
        json!({"kind": "exposure", "key": "caffeine_late", "at_time": "22:00", "note": "кофе в 22"}),
    ]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "Голова раскалывается, кофе в 22"),
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("update");

    let rows = signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
        .await
        .expect("signals");
    let keys: std::collections::BTreeSet<String> = rows.iter().map(|r| r.key.clone()).collect();
    assert_eq!(
        keys,
        ["caffeine_late".to_string(), "headache".to_string()]
            .into_iter()
            .collect()
    );
    let batch_ids: std::collections::BTreeSet<String> =
        rows.iter().map(|r| r.batch_id.clone()).collect();
    assert_eq!(batch_ids.len(), 1);

    let raw = raw_payload_service::find_raw_payload(&mut conn, "signals", "telegram", "tg:1")
        .await
        .expect("raw")
        .expect("row");
    let payload = raw.json("payload").unwrap_or(Value::Null);
    assert!(payload["text"].as_str().unwrap_or("").starts_with("Голова"));

    let sent = notifier.sent_list();
    assert_eq!(sent.len(), 1);
    let echo = &sent[0];
    assert!(
        echo.text.contains("голова раскалывается → headache 4/5"),
        "{}",
        echo.text
    );
    assert!(
        echo.text.contains("кофе в 22 → caffeine_late в 22:00"),
        "{}",
        echo.text
    );
    let button = echo.buttons.as_ref().unwrap()[0].clone();
    assert_eq!(button.0, "не то");
    assert_eq!(button.1, format!("mis:{}", rows[0].batch_id));
}

#[tokio::test]
async fn a_message_with_no_facts_is_kept_and_answered_without_alarm() {
    let db = setup().await;
    signals_on(&db).await;
    let parser = StubParser::ok(vec![]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "ну такое"),
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("update");

    assert!(
        signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
            .await
            .expect("signals")
            .is_empty()
    );
    let raw = raw_payload_service::find_raw_payload(&mut conn, "signals", "telegram", "tg:1")
        .await
        .expect("raw");
    assert!(raw.is_some());
    let sent = notifier.sent_list();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text.starts_with("Записал."), "{}", sent[0].text);
    assert!(!sent[0].text.contains("не смог"));
    assert!(sent[0].buttons.is_none());
    assert!(alerts_service::list_active(&mut conn, None)
        .await
        .expect("alerts")
        .is_empty());
}

#[tokio::test]
async fn the_off_switch_stops_the_parse_and_the_reply_but_keeps_the_text() {
    let db = setup().await;
    {
        let mut conn = conn_of(&db).await;
        vitals_settings::modules_service::set_module_enabled(&mut conn, None, "signals", false)
            .await
            .expect("module");
    }
    let parser = StubParser::ok(vec![
        json!({"kind": "state", "key": "sleepiness", "value_num": 5}),
    ]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    assert!(!vitals_settings::modules_service::is_enabled(&mut conn, "signals", None).await);
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "башка трещит"),
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("update");

    assert_eq!(parser.calls(), 0);
    assert!(
        signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
            .await
            .expect("signals")
            .is_empty()
    );
    assert!(notifier.sent_list().is_empty());
    let raw = raw_payload_service::find_raw_payload(&mut conn, "signals", "telegram", "tg:1")
        .await
        .expect("raw")
        .expect("some");
    assert_eq!(raw.json("payload").unwrap()["text"], "башка трещит");
    assert!(raw.opt_datetime("processed_at").is_none());

    // With the proactive emergency switch off (proactive settings `bot_enabled`),
    // a slash command is still stored already processed and not answered.
    let mut settings = prefs::get_prefs(&mut conn).await.expect("prefs");
    settings["bot_enabled"] = json!(false);
    prefs::set_prefs(&mut conn, &settings).await.expect("prefs");
    inbound::handle_update_with(
        &mut conn,
        &text_update(2, "/start"),
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("update2");
    let raw = raw_payload_service::find_raw_payload(&mut conn, "signals", "telegram", "tg:2")
        .await
        .expect("raw")
        .expect("some");
    assert!(raw.opt_datetime("processed_at").is_some());
    assert!(notifier.sent_list().is_empty());
}

#[tokio::test]
async fn a_tap_while_the_module_is_off_is_ignored() {
    let db = setup().await;
    {
        let mut conn = conn_of(&db).await;
        vitals_settings::modules_service::set_module_enabled(&mut conn, None, "signals", false)
            .await
            .expect("module");
    }
    let tomorrow = date(2026, 7, 27);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            1,
            &format!("ctx:{}:where:remote", tomorrow.strftime("%Y-%m-%d")),
            "cb-1",
            9,
            None,
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    assert!(signals_service::get_day_context(&mut conn, tomorrow)
        .await
        .expect("ctx")
        .is_none());
    let acks = notifier.acks_list();
    assert_eq!(acks.len(), 1);
    assert!(acks[0].1.contains("выключен"));
}

#[tokio::test]
async fn repeated_update_id_is_not_processed_twice() {
    let db = setup().await;
    signals_on(&db).await;
    let parser = StubParser::ok(vec![
        json!({"kind": "state", "key": "sleepiness", "value_num": 5}),
    ]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let update = text_update(77, "спать пиздец хочу");
    let mut conn = conn_of(&db).await;
    for _ in 0..2 {
        inbound::handle_update_with(
            &mut conn,
            &update,
            Some(notifier.as_ref()),
            Some(&parser),
            llm.as_ref(),
        )
        .await
        .expect("update");
    }
    let rows = signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
        .await
        .expect("signals");
    assert_eq!(rows.len(), 1);
    assert_eq!(notifier.sent_list().len(), 1);
}

#[tokio::test]
async fn a_message_after_midnight_lands_on_the_day_that_just_ended() {
    let local = |h: i8, m: i8| date(2026, 7, 27).at(h, m, 0, 0);
    assert_eq!(
        inbound::conversation_day(Some(local(0, 30))),
        date(2026, 7, 26)
    );
    assert_eq!(
        inbound::conversation_day(Some(local(3, 59))),
        date(2026, 7, 26)
    );
    assert_eq!(
        inbound::conversation_day(Some(local(4, 0))),
        date(2026, 7, 27)
    );
    assert_eq!(
        inbound::conversation_day(Some(local(12, 0))),
        date(2026, 7, 27)
    );

    let db = setup().await;
    signals_on(&db).await;
    let parser = StubParser::ok(vec![json!({
        "kind": "exposure", "key": "caffeine_late", "note": "кофе поздно"
    })]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_text_with(
        &mut conn,
        "кофе поздно",
        Some(notifier.as_ref()),
        Some("tg:1"),
        Some("1"),
        None,
        Some(&parser),
        Some(date(2026, 7, 26)),
        llm.as_ref(),
    )
    .await
    .expect("text1");
    inbound::handle_text_with(
        &mut conn,
        "кофе поздно",
        Some(notifier.as_ref()),
        Some("tg:2"),
        Some("2"),
        None,
        Some(&parser),
        Some(date(2026, 7, 27)),
        llm.as_ref(),
    )
    .await
    .expect("text2");
    let rows = signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
        .await
        .expect("signals");
    let mut dates: Vec<Date> = rows.iter().map(|r| r.date).collect();
    dates.sort();
    assert_eq!(dates, vec![date(2026, 7, 26), date(2026, 7, 27)]);
}

#[tokio::test]
async fn undo_tap_flags_the_whole_batch_but_keeps_it() {
    let db = setup().await;
    signals_on(&db).await;
    let parser = StubParser::ok(vec![
        json!({"kind": "state", "key": "sleepiness", "value_num": 5}),
        json!({"kind": "symptom", "key": "headache", "value_num": 2}),
    ]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "всё плохо"),
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("text");
    let rows = signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
        .await
        .expect("signals");
    assert_eq!(rows.len(), 2);
    let batch_id = rows[0].batch_id.clone();

    inbound::handle_update_with(
        &mut conn,
        &tap_update(2, &format!("mis:{batch_id}"), "cb-1", 9, None),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    let rows = signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
        .await
        .expect("signals all");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.misparse));
    assert!(
        signals_service::list_signals(&mut conn, None, None, None, None, false, 10)
            .await
            .expect("visible")
            .is_empty()
    );
    assert_eq!(notifier.acks_list().last().unwrap().1, "Убрал из графиков");
}

#[tokio::test]
async fn context_tap_answers_the_day_it_was_asked_about() {
    let db = setup().await;
    signals_on(&db).await;
    let tomorrow = date(2026, 7, 27);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            1,
            &format!("ctx:{}:where:remote", tomorrow.strftime("%Y-%m-%d")),
            "cb-1",
            9,
            None,
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap1");
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            2,
            &format!("ctx:{}:gym:0", tomorrow.strftime("%Y-%m-%d")),
            "cb-2",
            9,
            None,
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap2");
    let ctx = signals_service::get_day_context(&mut conn, tomorrow)
        .await
        .expect("ctx")
        .expect("some");
    assert_eq!(ctx.answers, json!({"where": "remote", "gym": false}));
    assert_eq!(
        notifier.acks_list().last().unwrap(),
        &("cb-2".to_string(), "Записал".to_string())
    );
}

#[tokio::test]
async fn slash_command_is_answered_not_captured_and_retried_once() {
    let db = setup().await;
    signals_on(&db).await;
    let parser = StubParser::ok(vec![
        json!({"kind": "state", "key": "sleepiness", "value_num": 5}),
    ]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let update = text_update(1, "/start");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &update,
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("update");
    inbound::handle_update_with(
        &mut conn,
        &update,
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("update reply");
    assert_eq!(parser.calls(), 0);
    assert!(
        signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
            .await
            .expect("signals")
            .is_empty()
    );
    let sent = notifier.sent_list();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, inbound::COMMAND_REPLY);
    let raw = raw_payload_service::find_raw_payload(&mut conn, "signals", "telegram", "tg:1")
        .await
        .expect("raw")
        .expect("some");
    assert!(raw.opt_datetime("processed_at").is_some());
}

#[tokio::test]
async fn tap_outside_question_registry_is_dropped() {
    let db = setup().await;
    signals_on(&db).await;
    let tomorrow = date(2026, 7, 27);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            1,
            &format!("ctx:{}:remote:1", tomorrow.strftime("%Y-%m-%d")),
            "cb-1",
            9,
            None,
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap1");
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            2,
            &format!("ctx:{}:where:луна", tomorrow.strftime("%Y-%m-%d")),
            "cb-2",
            9,
            None,
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap2");
    assert!(signals_service::get_day_context(&mut conn, tomorrow)
        .await
        .expect("ctx")
        .is_none());
}

#[tokio::test]
async fn tap_redraws_the_message_and_rebuilds_its_keyboard() {
    let db = setup().await;
    signals_on(&db).await;
    let monday = date(2026, 7, 27);
    let evening_plan = format!("Завтра: в офисе · без зала\n{}", day_plan::HINT_FIX);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            1,
            &format!("ctx:{}:where:remote", monday.strftime("%Y-%m-%d")),
            "cb-1",
            9,
            Some(&evening_plan),
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    let edits = notifier.edits_list();
    assert_eq!(edits.len(), 1);
    let edit = &edits[0];
    assert_eq!(edit.message_id, "9");
    assert!(
        edit.text.contains("Завтра: удалёнка · без зала"),
        "{}",
        edit.text
    );
    let payloads: Vec<String> = edit
        .buttons
        .as_ref()
        .map(|b| b.iter().map(|(_, d)| d.clone()).collect())
        .unwrap_or_default();
    assert!(!payloads.iter().any(|p| p.contains(":where:")));
    assert!(payloads.iter().any(|p| p.contains(":gym:")));
    assert!(!payloads.iter().any(|p| p.contains(":load:")));
}

#[tokio::test]
async fn tap_on_recap_rebuilds_recap_keyboard() {
    let db = setup().await;
    signals_on(&db).await;
    let monday = date(2026, 7, 27);
    let recap = format!("Итог дня: 8000 шагов\n\n{}", day_plan::ASK_DAY);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            1,
            &format!("ctx:{}:load:heavy", monday.strftime("%Y-%m-%d")),
            "cb-1",
            9,
            Some(&recap),
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    let edit = notifier.edits_list().last().unwrap().clone();
    assert!(edit.buttons.is_none());
    assert!(edit.text.contains(day_plan::ASK_DAY));
    assert!(!edit.text.contains("Завтра"));
}

#[tokio::test]
async fn last_answer_takes_keyboard_and_hint_with_it() {
    let db = setup().await;
    signals_on(&db).await;
    let monday = date(2026, 7, 27);
    let mut text = format!("Завтра: в офисе · без зала\n{}", day_plan::HINT_FIX);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    for (i, (key, value)) in [("where", "remote"), ("gym", "1")].into_iter().enumerate() {
        let update = tap_update(
            i as i64 + 1,
            &format!("ctx:{}:{key}:{value}", monday.strftime("%Y-%m-%d")),
            &format!("cb-{i}"),
            9,
            Some(&text),
        );
        inbound::handle_update_with(
            &mut conn,
            &update,
            Some(notifier.as_ref()),
            None,
            llm.as_ref(),
        )
        .await
        .expect("tap");
        text = notifier.edits_list().last().unwrap().text.clone();
    }
    let edit = notifier.edits_list().last().unwrap().clone();
    assert!(edit.buttons.is_none());
    assert!(!text.contains(day_plan::HINT_FIX));
    assert!(text.contains("Завтра: удалёнка · зал"), "{text}");
}

#[tokio::test]
async fn tap_on_brief_stops_calling_the_answer_a_template() {
    let db = setup().await;
    signals_on(&db).await;
    let monday = date(2026, 7, 27);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            1,
            &format!("ctx:{}:where:remote", monday.strftime("%Y-%m-%d")),
            "cb-1",
            9,
            Some("Сегодня по шаблону: в офисе · без зала"),
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    assert_eq!(
        notifier.edits_list().last().unwrap().text,
        "Сегодня: удалёнка · без зала"
    );
}

#[tokio::test]
async fn a_refused_redraw_does_not_lose_the_answer() {
    let db = setup().await;
    signals_on(&db).await;
    let monday = date(2026, 7, 27);
    let notifier = FakeNotifier::new();
    notifier.refuse_edits();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &tap_update(
            1,
            &format!("ctx:{}:where:remote", monday.strftime("%Y-%m-%d")),
            "cb-1",
            9,
            Some(&format!(
                "Завтра: в офисе · без зала\n{}",
                day_plan::HINT_FIX
            )),
        ),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("tap");
    let ctx = signals_service::get_day_context(&mut conn, monday)
        .await
        .expect("ctx")
        .expect("some");
    assert_eq!(ctx.answers, json!({"where": "remote"}));
    assert!(notifier.edits_list().is_empty());
}

#[tokio::test]
async fn reply_to_our_message_is_answered_not_captured() {
    let db = setup().await;
    signals_on(&db).await;
    let notifier = FakeNotifier::new();
    let parser = StubParser::ok(vec![
        json!({"kind": "state", "key": "sleepiness", "value_num": 5}),
    ]);
    let mut conn = conn_of(&db).await;
    let sent_row = delivery::send(
        &mut conn,
        Some(notifier.as_ref()),
        delivery::SendRequest::new("Утро: сон 6:10, HRV 42.", delivery::CATEGORY_BRIEF).now(noon()),
    )
    .await
    .expect("send")
    .expect("some");
    let llm = FakeLlm::with_answer("HRV чуть ниже твоей нормы.");
    inbound::handle_update_with(
        &mut conn,
        &text_update_reply(
            1,
            "а HRV это плохо?",
            sent_row.external_id.as_deref().unwrap(),
        ),
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("reply");
    assert_eq!(parser.calls(), 0);
    assert!(
        signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
            .await
            .expect("signals")
            .is_empty()
    );
    let calls = llm.calls_list();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].prompt.contains("а HRV это плохо?"));
    assert!(calls[0].prompt.contains("HRV 42"), "{}", calls[0].prompt);
    assert_eq!(
        notifier.sent_list().last().unwrap().text,
        "HRV чуть ниже твоей нормы."
    );
}

#[tokio::test]
async fn reply_falls_back_to_a_line_when_the_model_is_down() {
    let db = setup().await;
    signals_on(&db).await;
    let notifier = FakeNotifier::new();
    let llm = DownLlm;
    let mut conn = conn_of(&db).await;
    let sent_row = delivery::send(
        &mut conn,
        Some(notifier.as_ref()),
        delivery::SendRequest::new("Утро: сон 6:10.", delivery::CATEGORY_BRIEF).now(noon()),
    )
    .await
    .expect("send")
    .expect("some");
    inbound::handle_update_with(
        &mut conn,
        &text_update_reply(1, "почему?", sent_row.external_id.as_deref().unwrap()),
        Some(notifier.as_ref()),
        None,
        &llm,
    )
    .await
    .expect("reply");
    let last = notifier.sent_list().last().unwrap().clone();
    assert_eq!(last.text, inbound::NO_LLM_REPLY);
    assert!(last.text.contains("Сейчас не отвечу"));
}

#[tokio::test]
async fn question_typed_without_reply_is_answered_not_parsed() {
    let db = setup().await;
    signals_on(&db).await;
    let parser = StubParser::ok(vec![
        json!({"kind": "state", "key": "sleepiness", "value_num": 5}),
    ]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::with_answer("HRV просел после позднего кофеина.");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "почему hrv просел?"),
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("question");
    assert_eq!(parser.calls(), 0);
    assert!(
        signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
            .await
            .expect("signals")
            .is_empty()
    );
    let calls = llm.calls_list();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].prompt.contains("почему hrv просел?"));
    assert_eq!(
        notifier.sent_list().last().unwrap().text,
        "HRV просел после позднего кофеина."
    );
}

#[test]
fn looks_like_question_matches_words_not_prefixes() {
    assert!(inbound::looks_like_question("почему hrv просел?"));
    assert!(inbound::looks_like_question(
        "что за ключ странный на второе"
    ));
    assert!(inbound::looks_like_question("стоит ли пить кофе"));
    assert!(inbound::looks_like_question("а HRV это плохо?"));
    assert!(!inbound::looks_like_question("что-то тошнит"));
    assert!(!inbound::looks_like_question("голова болит"));
    assert!(!inbound::looks_like_question(""));
}

#[tokio::test]
async fn fact_that_opens_with_a_question_word_is_still_captured() {
    let db = setup().await;
    signals_on(&db).await;
    let parser = StubParser::ok(vec![json!({
        "kind": "symptom", "key": "nausea", "value_num": 3, "note": "что-то тошнит"
    })]);
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "что-то тошнит"),
        Some(notifier.as_ref()),
        Some(&parser),
        llm.as_ref(),
    )
    .await
    .expect("update");
    let rows = signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
        .await
        .expect("signals");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, "nausea");
    assert!(llm.calls_list().is_empty());
}

#[tokio::test]
async fn question_path_is_given_the_days_numbers() {
    let db = setup().await;
    signals_on(&db).await;
    {
        let mut conn = conn_of(&db).await;
        digest_service::insert_weekly_digest(
            &mut conn,
            date(2026, 7, 26),
            "manual",
            "daily_brief",
            "Утро: разбор дня.",
            Some(&json!({"hrv": 42, "sleep_hours": 6.1})),
            None,
        )
        .await
        .expect("digest");
    }
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::with_answer("HRV 42 — ниже твоей нормы.");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "почему hrv просел?"),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("question");
    let calls = llm.calls_list();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].prompt.contains("42"), "{}", calls[0].prompt);
    assert!(calls[0].prompt.contains("6.1"), "{}", calls[0].prompt);
    assert!(calls[0].prompt.contains("почему hrv просел?"));
    assert_eq!(
        notifier.sent_list().last().unwrap().text,
        "HRV 42 — ниже твоей нормы."
    );
}

#[tokio::test]
async fn question_without_reply_sees_what_the_bot_just_said() {
    let db = setup().await;
    signals_on(&db).await;
    let notifier = FakeNotifier::new();
    {
        let mut conn = conn_of(&db).await;
        delivery::send(
            &mut conn,
            Some(notifier.as_ref()),
            delivery::SendRequest::new("Утро: разбор дня.", delivery::CATEGORY_BRIEF).now(noon()),
        )
        .await
        .expect("send1");
        delivery::send(
            &mut conn,
            Some(notifier.as_ref()),
            delivery::SendRequest::new(
                "Записал:\n• спать охота → sleepiness 3/5\n• энергос → sugar 1 serving в 17:00",
                delivery::CATEGORY_ECHO,
            )
            .now(noon()),
        )
        .await
        .expect("send2");
    }
    let llm = FakeLlm::with_answer("sugar — ключ для сахара, 1 порция.");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "что за ключ странный на второе"),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("question");
    let calls = llm.calls_list();
    assert_eq!(calls.len(), 1);
    let prompt = &calls[0].prompt;
    assert!(prompt.contains("sugar 1 serving"), "{prompt}");
    assert!(prompt.find("Утро").unwrap() < prompt.find("Записал").unwrap());
    assert_eq!(
        notifier.sent_list().last().unwrap().text,
        "sugar — ключ для сахара, 1 порция."
    );
}

#[tokio::test]
async fn dead_parser_raises_alert_that_clears_on_recovery() {
    let db = setup().await;
    signals_on(&db).await;
    let broken = StubParser::err("parser exploded");
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::new("ok");
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "болит голова"),
        Some(notifier.as_ref()),
        Some(&broken),
        llm.as_ref(),
    )
    .await
    .expect("update");
    assert!(
        signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
            .await
            .expect("signals")
            .is_empty()
    );
    let alerts = alerts_service::list_active(&mut conn, None)
        .await
        .expect("alerts");
    assert!(alerts.iter().any(
        |a| a.opt_str("alert_key").as_deref() == Some(signals_service::PARSER_FAILED_ALERT_KEY)
    ));
    let raw = raw_payload_service::find_raw_payload(&mut conn, "signals", "telegram", "tg:1")
        .await
        .expect("raw")
        .expect("some");
    assert!(raw.opt_datetime("processed_at").is_none());

    let working = StubParser::ok(vec![
        json!({"kind": "symptom", "key": "headache", "value_num": 3}),
    ]);
    inbound::handle_update_with(
        &mut conn,
        &text_update(2, "голова болит"),
        Some(notifier.as_ref()),
        Some(&working),
        llm.as_ref(),
    )
    .await
    .expect("update2");
    let alerts = alerts_service::list_active(&mut conn, None)
        .await
        .expect("alerts");
    assert!(!alerts.iter().any(
        |a| a.opt_str("alert_key").as_deref() == Some(signals_service::PARSER_FAILED_ALERT_KEY)
    ));
}

#[tokio::test]
async fn unparsed_llm_json_marks_parse_failure_and_keeps_raw_pending() {
    let db = setup().await;
    signals_on(&db).await;
    let llm = FakeLlm::new("unused");
    llm.set_json_result(json!({
        "_unparsed": "sorry, I can't do JSON",
        "_truncated": true
    }));
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    inbound::handle_update_with(
        &mut conn,
        &text_update(1, "голова раскалывается"),
        Some(notifier.as_ref()),
        None,
        llm.as_ref(),
    )
    .await
    .expect("update");

    assert!(
        signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
            .await
            .expect("signals")
            .is_empty()
    );
    let alerts = alerts_service::list_active(&mut conn, None)
        .await
        .expect("alerts");
    assert!(
        alerts
            .iter()
            .any(|a| a.opt_str("alert_key").as_deref()
                == Some(signals_service::PARSER_FAILED_ALERT_KEY)),
        "_unparsed model output must raise/preserve signal_parser_failed"
    );
    let raw = raw_payload_service::find_raw_payload(&mut conn, "signals", "telegram", "tg:1")
        .await
        .expect("raw")
        .expect("some");
    assert!(
        raw.opt_datetime("processed_at").is_none(),
        "raw text must stay pending for re-parse"
    );

    // Direct parser helpers must return Err rather than an empty signal list.
    let llm_dyn: Arc<dyn Llm> = llm.clone();
    let parser = inbound::SignalParser::new(llm_dyn, &[]);
    assert!(parser.parse("текст").await.is_err());
    assert!(inbound::extract_json(llm.as_ref(), "текст", &[])
        .await
        .is_err());
}

#[tokio::test]
async fn reply_to_evening_block_is_captured_not_answered() {
    let db = setup().await;
    signals_on(&db).await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    let sent_row = delivery::send(
        &mut conn,
        Some(notifier.as_ref()),
        delivery::SendRequest::new("Как день?", delivery::CATEGORY_EVENING).now(noon()),
    )
    .await
    .expect("send")
    .expect("some");
    let parser = StubParser::ok(vec![json!({
        "kind": "state", "key": "fatigue", "value_num": 4, "note": "устал под вечер"
    })]);
    let llm = FakeLlm::new("should not answer");
    inbound::handle_text_with(
        &mut conn,
        "устал под вечер",
        Some(notifier.as_ref()),
        Some("tg:1"),
        Some("1"),
        sent_row.external_id.as_deref(),
        Some(&parser),
        Some(date(2026, 7, 26)),
        llm.as_ref(),
    )
    .await
    .expect("reply");
    assert_eq!(parser.calls(), 1);
    assert!(llm.calls_list().is_empty());
    let rows = signals_service::list_signals(&mut conn, None, None, None, None, true, 10)
        .await
        .expect("signals");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, "fatigue");
}

#[tokio::test]
async fn signal_parser_prompt_carries_vocabulary_and_json() {
    let llm = FakeLlm::new("unused");
    llm.set_json_result(
        json!({"signals": [{"kind": "state", "key": "sleepiness", "value_num": 5}]}),
    );
    let llm_dyn: Arc<dyn Llm> = llm.clone();
    let known = vec!["sleepiness".to_string(), "headache".to_string()];
    let parser = inbound::SignalParser::new(llm_dyn, &known);
    let out = parser.parse("спать хочу").await.expect("parse");
    assert_eq!(out.len(), 1);
    let calls = llm.calls_list();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].extract);
    assert_eq!(calls[0].prompt, "спать хочу");
    let system = calls[0].system.clone().unwrap_or_default();
    assert!(system.contains("sleepiness, headache"), "{system}");

    let llm2 = FakeLlm::new("unused");
    let llm2_dyn: Arc<dyn Llm> = llm2.clone();
    let empty = inbound::SignalParser::new(llm2_dyn, &[]);
    let _ = empty.parse("привет").await.expect("parse");
    let system = llm2.calls_list()[0].system.clone().unwrap_or_default();
    assert!(system.contains("пока пусто"), "{system}");

    let llm3 = FakeLlm::new("unused");
    llm3.set_json_result(json!({"signals": [{"kind": "exposure", "key": "alcohol"}]}));
    let extracted = inbound::extract_json(llm3.as_ref(), "выпил", &[])
        .await
        .expect("extract");
    assert_eq!(extracted.len(), 1);

    llm3.set_json_error("bad json");
    assert!(inbound::extract_json(llm3.as_ref(), "выпил", &[])
        .await
        .is_err());
}

#[tokio::test]
async fn reparse_pending_turns_stored_text_into_signals() {
    let db = setup().await;
    {
        let mut conn = conn_of(&db).await;
        signals_service::store_raw_text(&mut conn, "спать хочу", Some("tg:9"), "telegram", false)
            .await
            .expect("store raw");
    }
    let llm = FakeLlm::new("unused");
    llm.set_json_result(
        json!({"signals": [{"kind": "state", "key": "sleepiness", "value_num": 5}]}),
    );
    let llm_dyn: Arc<dyn Llm> = llm.clone();
    let mut conn = conn_of(&db).await;
    let rows = inbound::reparse_pending_with(&mut conn, llm_dyn)
        .await
        .expect("reparse");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, "sleepiness");
    let raw = raw_payload_service::find_raw_payload(&mut conn, "signals", "telegram", "tg:9")
        .await
        .expect("raw")
        .expect("some");
    assert!(raw.opt_datetime("processed_at").is_some());
}

#[tokio::test]
async fn skincare_callback_respects_module_flag_and_answers_disabled_taps() {
    let db = setup().await;
    let notifier = FakeNotifier::new();
    let mut conn = conn_of(&db).await;
    vitals_settings::modules_service::set_module_enabled(&mut conn, None, "skincare", false)
        .await
        .expect("disable skincare");
    let update = json!({
        "update_id": 501,
        "callback_query": {
            "id": "cb-501",
            "data": "sk:2026-10-21:evening:1",
            "message": {"message_id": 10}
        }
    });
    inbound::handle_update_with(
        &mut conn,
        &update,
        Some(notifier.as_ref()),
        None,
        FakeLlm::new("x").as_ref(),
    )
    .await
    .expect("handle callback");
    let acks = notifier.acks.lock().expect("acks");
    assert_eq!(acks.len(), 1);
    assert!(acks[0].1.contains("выключен"));
}

#[test]
fn day_facts_compaction_always_emits_valid_json() {
    let mut big = json!({
        "date": "2026-10-21",
        "garmin": {"sleep_score": 82, "hrv_avg": 55},
        "weight": {"latest_kg": 82.0},
    });
    let padding = "x".repeat(5000);
    big["training"] = json!({"notes": padding});
    let out = inbound::compact_day_facts_for_test(&big, 4000);
    let parsed: Value = serde_json::from_str(&out).expect("valid JSON");
    assert_eq!(parsed["date"], "2026-10-21");
    assert!(parsed.get("training").is_none());
}

#[tokio::test]
async fn answer_reply_prompt_only_carries_what_exists() {
    let llm = FakeLlm::with_answer("ответ");
    let out = inbound::answer_reply_with(llm.as_ref(), "вопрос", "", "")
        .await
        .expect("answer");
    assert_eq!(out, "ответ");
    let calls = llm.calls_list();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].prompt, "Вопрос:\nвопрос");
    assert_eq!(calls[0].max_tokens, Some(800));
    assert!(calls[0]
        .system
        .as_deref()
        .unwrap_or("")
        .contains("Ты отвечаешь"));

    let llm2 = FakeLlm::with_answer("ответ");
    let _ = inbound::answer_reply_with(llm2.as_ref(), "вопрос", "контекст", "факты")
        .await
        .expect("answer");
    let prompt = &llm2.calls_list()[0].prompt;
    assert!(prompt.contains("Последние сообщения бота:\nконтекст"));
    assert!(prompt.contains("Данные последнего разбора дня (JSON):\nфакты"));
    assert!(prompt.ends_with("Вопрос:\nвопрос"));
}

#[test]
fn chat_id_of_reads_all_update_shapes() {
    assert_eq!(
        inbound::chat_id_of(&json!({"message": {"chat": {"id": 42}}})),
        Some("42".to_string())
    );
    assert_eq!(
        inbound::chat_id_of(&json!({"edited_message": {"chat": {"id": "43"}}})),
        Some("43".to_string())
    );
    assert_eq!(
        inbound::chat_id_of(&json!({"callback_query": {"message": {"chat": {"id": 44}}}})),
        Some("44".to_string())
    );
    assert_eq!(inbound::chat_id_of(&json!({})), None);
}
