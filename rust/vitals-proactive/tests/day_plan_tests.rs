mod common;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::*;
use jiff::civil::{Date, DateTime};
use jiff::ToSpan;
use serde_json::{json, Value};

use vitals_core::db::{DbRowHelpers, SqlVal};
use vitals_core::timeutils::local_naive_to_utc;
use vitals_garmin::garmin_service::{self, GarminApi, GarminError, GarminWeightApi};
use vitals_garmin::models::GarminDaily;
use vitals_notify::channels::Notifier;
use vitals_notify::delivery;
use vitals_proactive::brief::{self, BriefJobDeps, BriefSyncMode};
use vitals_proactive::day_plan::{self, EveningDeps};
use vitals_proactive::llm::Llm;
use vitals_signals::signals_service;

fn day() -> Date {
    date(2026, 7, 26) // Sunday
}

fn garmin_raw() -> Value {
    json!({
        "summary": {
            "totalSteps": 8412,
            "activeKilocalories": 520,
            "moderateIntensityMinutes": 30,
            "vigorousIntensityMinutes": 15,
            "restingHeartRate": 52,
            "bodyBatteryHighestValue": 84
        },
        "sleep": {"dailySleepDTO": {"sleepScores": {"overall": {"value": 80}}}},
        "hrv": {"hrvSummary": {"lastNightAvg": 61}}
    })
}

fn late(d: Date) -> DateTime {
    d.at(23, 45, 0, 0)
}

fn gmt(local: DateTime) -> String {
    let utc = local_naive_to_utc(local);
    format!("{}.000Z", utc.strftime("%Y-%m-%dT%H:%M:%S"))
}

struct FakeGarmin {
    configured: bool,
    summary: Value,
    calls: Mutex<Vec<Date>>,
}

impl FakeGarmin {
    fn new(summary: Value) -> Self {
        Self {
            configured: true,
            summary,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<Date> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl GarminWeightApi for FakeGarmin {
    fn is_configured(&self) -> bool {
        self.configured
    }

    async fn fetch_daily_weigh_ins(&self, _on_date: Date) -> Result<Value, GarminError> {
        Ok(json!({}))
    }

    async fn add_weigh_in(
        &self,
        _weight_kg: f64,
        _measured_at: DateTime,
    ) -> Result<Value, GarminError> {
        Err(GarminError::Upstream("not used".into()))
    }

    async fn delete_weigh_in(
        &self,
        _sample_pk: &str,
        _on_date: Date,
    ) -> Result<Value, GarminError> {
        Err(GarminError::Upstream("not used".into()))
    }
}

#[async_trait]
impl GarminApi for FakeGarmin {
    async fn fetch_daily(&self, _on_date: Date) -> Result<Value, GarminError> {
        Ok(json!({}))
    }

    async fn fetch_summary(&self, on_date: Date) -> Result<Value, GarminError> {
        self.calls.lock().unwrap().push(on_date);
        Ok(self.summary.clone())
    }

    async fn fetch_activities(&self, _start: Date, _end: Date) -> Result<Vec<Value>, GarminError> {
        Ok(Vec::new())
    }

    async fn fetch_activity_details(&self, _activity_id: &Value) -> Result<Value, GarminError> {
        Ok(json!({}))
    }
}

fn evening_deps(
    notifier: Arc<FakeNotifier>,
    now: DateTime,
    today: Date,
    pulse: Option<&dyn GarminApi>,
) -> EveningDeps<'_> {
    let notifier_dyn: Arc<dyn Notifier> = notifier;
    EveningDeps {
        notifier: Some(notifier_dyn),
        now,
        today,
        pulse,
    }
}

fn brief_deps(
    notifier: Arc<FakeNotifier>,
    llm: Arc<FakeLlm>,
    today: Date,
    now: DateTime,
) -> BriefJobDeps {
    let notifier_dyn: Arc<dyn Notifier> = notifier;
    let llm_dyn: Arc<dyn Llm> = llm;
    BriefJobDeps {
        notifier: Some(notifier_dyn),
        llm: llm_dyn,
        today,
        now,
        sync_mode: BriefSyncMode::Skip,
    }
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
async fn evening_block_asks_about_calendar_tomorrow() {
    let db = setup().await;
    let d = day();
    let tomorrow = d + 1.day();
    {
        let mut conn = conn_of(&db).await;
        garmin_service::ingest_daily(&mut conn, d, garmin_raw())
            .await
            .expect("garmin");
    }
    let notifier = FakeNotifier::new();
    day_plan::evening_job_with(&db, None, evening_deps(notifier.clone(), late(d), d, None))
        .await
        .expect("evening");

    let sent = notifier.sent_list();
    assert_eq!(sent.len(), 2);
    let recap = &sent[0];
    let plan = &sent[1];
    assert!(recap.text.contains("8412 шагов"), "{}", recap.text);
    assert!(recap.text.contains("520 ккал актив"), "{}", recap.text);
    assert!(
        recap.text.contains("45 мин интенсивности"),
        "{}",
        recap.text
    );
    assert!(recap.text.contains("Как день?"), "{}", recap.text);
    assert!(recap.text.ends_with(day_plan::ASK_DAY), "{}", recap.text);
    assert!(!recap.text.contains("Завтра:"));
    assert_eq!(
        labels(recap),
        vec!["лёгкий день", "обычный день", "тяжёлый день"]
    );
    let recap_payloads = payloads(recap);
    assert!(!recap_payloads.is_empty());
    for payload in &recap_payloads {
        assert!(
            payload.starts_with(&format!("ctx:{}:load:", d.strftime("%Y-%m-%d"))),
            "{payload}"
        );
    }

    assert!(plan.text.contains("Завтра:"), "{}", plan.text);
    assert!(plan.text.ends_with(day_plan::HINT_FIX), "{}", plan.text);
    assert!(!plan.text.contains("Как день?"));
    let plan_payloads = payloads(plan);
    assert!(!plan_payloads.is_empty());
    for payload in &plan_payloads {
        assert!(
            payload.starts_with(&format!("ctx:{}:", tomorrow.strftime("%Y-%m-%d"))),
            "{payload}"
        );
        assert!(!payload.contains(":load:"), "{payload}");
    }

    let mut conn = conn_of(&db).await;
    let rows = conn
        .query_all(
            "SELECT category, dedupe_key FROM notifications ORDER BY id",
            vec![],
        )
        .await
        .expect("journal");
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].str("category").as_deref(),
        Some(delivery::CATEGORY_EVENING)
    );
    assert_eq!(
        rows[0].opt_str("dedupe_key").as_deref(),
        Some(day_plan::dedupe_key(d).as_str())
    );
    assert_eq!(
        rows[1].opt_str("dedupe_key").as_deref(),
        Some(day_plan::plan_dedupe_key(d).as_str())
    );
}

#[tokio::test]
async fn late_evening_job_on_uses_scheduled_date_for_recap_and_plan() {
    let db = setup().await;
    let d = day();
    let scheduled = d; // tick was scheduled for day d at 23:45
    let expected_tomorrow = d + 1.day();
    day_plan::evening_job_on(&db, None, Some(scheduled))
        .await
        .expect("evening on scheduled date");
    let mut conn = conn_of(&db).await;
    let plan = signals_service::get_day_context(&mut conn, expected_tomorrow)
        .await
        .expect("ctx")
        .expect("plan recorded for scheduled date + 1");
    assert_eq!(plan.planned, Some(day_plan::default_day().clone()));
    assert!(
        signals_service::get_day_context(&mut conn, expected_tomorrow + 1.day())
            .await
            .expect("ctx next")
            .is_none(),
        "must not plan the day after the scheduled one"
    );
}

#[tokio::test]
async fn evening_block_parks_guess_and_runs_twice_sends_once() {
    let db = setup().await;
    let d = day();
    let tomorrow = d + 1.day();
    let notifier = FakeNotifier::new();
    for _ in 0..2 {
        day_plan::evening_job_with(&db, None, evening_deps(notifier.clone(), late(d), d, None))
            .await
            .expect("evening");
    }
    assert_eq!(notifier.sent_list().len(), 2);

    let mut conn = conn_of(&db).await;
    let row = signals_service::get_day_context(&mut conn, tomorrow)
        .await
        .expect("ctx")
        .expect("some");
    assert_eq!(row.planned, Some(day_plan::default_day().clone()));
    assert_eq!(row.answers, json!({}));
    assert_eq!(row.source, "template");

    // No Garmin row: recap still asks, just without a summary line.
    let db2 = setup().await;
    let notifier2 = FakeNotifier::new();
    day_plan::evening_job_with(
        &db2,
        None,
        evening_deps(notifier2.clone(), late(d), d, None),
    )
    .await
    .expect("evening");
    let sent = notifier2.sent_list();
    assert_eq!(sent.len(), 2);
    assert!(!sent[0].text.contains("Итог дня"));
    assert!(sent[0].text.contains("Как день?"));
    assert!(sent[1].text.contains("Завтра:"));
}

#[tokio::test]
async fn evening_block_keeps_asking_what_is_still_unanswered() {
    let db = setup().await;
    let d = day();
    let tomorrow = d + 1.day();
    {
        let mut conn = conn_of(&db).await;
        day_plan::record_answer(&mut conn, tomorrow, "gym", json!(true))
            .await
            .expect("answer");
    }
    let notifier = FakeNotifier::new();
    day_plan::evening_job_with(&db, None, evening_deps(notifier.clone(), late(d), d, None))
        .await
        .expect("evening");
    let sent = notifier.sent_list();
    assert_eq!(sent.len(), 2);
    let plan_payloads = payloads(&sent[1]);
    assert!(!plan_payloads.iter().any(|p| p.contains(":gym:")));
    assert!(plan_payloads.contains(&format!(
        "ctx:{}:where:remote",
        tomorrow.strftime("%Y-%m-%d")
    )));
    assert!(sent[1].text.ends_with(day_plan::HINT_FIX));
}

#[tokio::test]
async fn the_recap_pulls_the_days_steps_first_and_keeps_the_night() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        garmin_service::ingest_daily(&mut conn, d, garmin_raw())
            .await
            .expect("garmin");
    }
    let now = late(d);
    let garmin = FakeGarmin::new(json!({
        "totalSteps": 9300,
        "lastSyncTimestampGMT": gmt(now)
    }));
    let notifier = FakeNotifier::new();
    day_plan::evening_job_with(
        &db,
        None,
        evening_deps(notifier.clone(), now, d, Some(&garmin)),
    )
    .await
    .expect("evening");

    assert_eq!(garmin.calls(), vec![d]);
    let recap = &notifier.sent_list()[0];
    assert!(recap.text.contains("9300 шагов"), "{}", recap.text);
    assert!(!recap.text.contains("часы синкались"));

    {
        let mut conn = conn_of(&db).await;
        let row = delivery::find_by_key(&mut conn, &day_plan::dedupe_key(d))
            .await
            .expect("row")
            .expect("some");
        let payload = row.payload.expect("payload");
        assert_eq!(payload.get("meta"), Some(&json!({"steps": 9300})));
        let daily = garmin_service::get_daily(&mut conn, d)
            .await
            .expect("daily")
            .expect("row");
        assert_eq!(daily.sleep_score, Some(80));
    }

    // Replay: neither message nor upstream call repeats.
    day_plan::evening_job_with(
        &db,
        None,
        evening_deps(notifier.clone(), now, d, Some(&garmin)),
    )
    .await
    .expect("evening replay");
    assert_eq!(garmin.calls(), vec![d]);
    assert_eq!(notifier.sent_list().len(), 2);
}

#[tokio::test]
async fn the_recap_says_when_the_watch_stopped_uploading() {
    let db = setup().await;
    let d = day();
    let now = late(d);
    let stale = d.at(19, 40, 0, 0);
    let garmin = FakeGarmin::new(json!({
        "totalSteps": 3466,
        "lastSyncTimestampGMT": gmt(stale)
    }));
    let notifier = FakeNotifier::new();
    day_plan::evening_job_with(
        &db,
        None,
        evening_deps(notifier.clone(), now, d, Some(&garmin)),
    )
    .await
    .expect("evening");
    let recap = &notifier.sent_list()[0];
    assert!(recap.text.contains("3466 шагов"), "{}", recap.text);
    assert!(
        recap
            .text
            .contains("⚠️ часы синкались в 19:40 — итог неполный, открой Garmin Connect"),
        "{}",
        recap.text
    );

    let mut row = GarminDaily::new(d);
    row.steps = Some(120);
    let cross_day = day_plan::summary_line(Some(&row), Some(now - 1.day() - 2.hours()), Some(now));
    assert!(
        cross_day.contains("часы синкались в 25.07 21:45"),
        "{cross_day}"
    );
}

#[tokio::test]
async fn taps_overwrite_answer_and_keep_the_guess() {
    let db = setup().await;
    let d = day();
    let tomorrow = d + 1.day();
    let mut conn = conn_of(&db).await;
    day_plan::record_plan(
        &mut conn,
        tomorrow,
        &json!({"where": "office", "gym": false}),
    )
    .await
    .expect("plan");
    day_plan::record_answer(&mut conn, tomorrow, "gym", json!(true))
        .await
        .expect("gym");
    day_plan::record_answer(&mut conn, tomorrow, "load", json!("heavy"))
        .await
        .expect("load");
    let row = signals_service::get_day_context(&mut conn, tomorrow)
        .await
        .expect("ctx")
        .expect("some");
    assert_eq!(row.answers, json!({"gym": true, "load": "heavy"}));
    assert_eq!(row.planned, Some(json!({"where": "office", "gym": false})));
    assert_eq!(row.source, "manual");

    // A tap on an unasked day still records what the template thought.
    day_plan::record_answer(&mut conn, d, "where", json!("remote"))
        .await
        .expect("answer");
    let row = signals_service::get_day_context(&mut conn, d)
        .await
        .expect("ctx")
        .expect("some");
    assert_eq!(row.answers, json!({"where": "remote"}));
    assert_eq!(
        row.planned,
        day_plan::default_template().get("sun").cloned()
    );
    assert_eq!(row.source, "manual");
}

#[tokio::test]
async fn exception_buttons_and_describe_follow_the_registry() {
    let d = day();
    let current = json!({"where": "office", "gym": false, "load": "normal"});
    let answered = BTreeSet::new();
    let buttons = day_plan::exception_buttons(&current, d, &answered, &day_plan::plan_questions());
    let by_payload: std::collections::HashMap<String, String> = buttons
        .into_iter()
        .map(|(label, data)| (data, label))
        .collect();
    assert!(by_payload.contains_key(&format!("ctx:{}:where:remote", d.strftime("%Y-%m-%d"))));
    assert!(by_payload.contains_key(&format!("ctx:{}:where:off", d.strftime("%Y-%m-%d"))));
    assert!(by_payload.contains_key(&format!("ctx:{}:gym:1", d.strftime("%Y-%m-%d"))));
    assert!(!by_payload.contains_key(&format!("ctx:{}:where:office", d.strftime("%Y-%m-%d"))));
    assert!(!by_payload.keys().any(|p| p.contains(":load:")));

    let recap_current = json!({"where": "office", "gym": false});
    let recap_buttons =
        day_plan::exception_buttons(&recap_current, d, &answered, &day_plan::recap_questions());
    let recap_payloads: BTreeSet<String> =
        recap_buttons.into_iter().map(|(_, data)| data).collect();
    let expected: BTreeSet<String> = ["light", "normal", "heavy"]
        .into_iter()
        .map(|v| format!("ctx:{}:load:{v}", d.strftime("%Y-%m-%d")))
        .collect();
    assert_eq!(recap_payloads, expected);

    assert_eq!(
        day_plan::describe(&json!({"where": "remote", "gym": false})),
        "удалёнка · без зала"
    );
    assert_eq!(day_plan::describe(&json!({"where": "off"})), "выходной");
}

#[tokio::test]
async fn template_is_stored_per_weekday_and_sanitized() {
    let db = setup().await;
    let d = day();
    let mut conn = conn_of(&db).await;
    day_plan::set_week_template(
        &mut conn,
        &json!({"sun": {"where": "remote", "gym": true, "луна": 1}, "junk": {}}),
    )
    .await
    .expect("set");
    let template = day_plan::get_week_template(&mut conn).await.expect("get");
    let keys: BTreeSet<String> = template.as_object().unwrap().keys().cloned().collect();
    let expected_keys: BTreeSet<String> = day_plan::WEEKDAYS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(keys, expected_keys);
    assert_eq!(template["sun"], json!({"where": "remote", "gym": true}));
    assert_eq!(template["mon"], *day_plan::default_day());
    assert_eq!(day_plan::guess_for(&template, d), template["sun"]);

    assert!(day_plan::default_day().get("load").is_none());
    assert!(!day_plan::template_questions()
        .iter()
        .any(|q| q.key == "load"));
    let clean = day_plan::set_week_template(&mut conn, &json!({"sun": {"load": "heavy"}}))
        .await
        .expect("set");
    assert!(clean["sun"].get("load").is_none());
    let template = day_plan::get_week_template(&mut conn).await.expect("get");
    assert!(template["sun"].get("load").is_none());

    assert_eq!(day_plan::default_template()["sat"]["where"], "off");
    assert_eq!(day_plan::default_template()["sun"]["where"], "off");
    assert_eq!(day_plan::default_template()["mon"]["where"], "office");
    let clean = day_plan::set_week_template(&mut conn, &json!({"mon": {"where": "off"}}))
        .await
        .expect("set");
    assert_eq!(clean["mon"]["where"], "off");
    assert!(day_plan::describe(&clean["mon"]).starts_with("выходной"));

    let clean = day_plan::set_week_template(&mut conn, &json!({"sun": {"where": "на луне"}}))
        .await
        .expect("set");
    assert_eq!(clean["sun"]["where"], "off");
}

#[tokio::test]
async fn broken_template_row_degrades_to_defaults() {
    let db = setup().await;
    {
        let mut conn = conn_of(&db).await;
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?, ?)",
            vec![
                SqlVal::from(day_plan::SETTINGS_KEY),
                SqlVal::Text("не-т-не-json".to_string()),
            ],
        )
        .await
        .expect("insert");
    }
    let mut conn = conn_of(&db).await;
    let template = day_plan::get_week_template(&mut conn).await.expect("get");
    assert_eq!(&template, day_plan::default_template());
}

#[tokio::test]
async fn brief_prefers_his_answer_to_the_template_and_keeps_other_guesses() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        garmin_service::ingest_daily(&mut conn, d, garmin_raw())
            .await
            .expect("garmin");
        day_plan::set_week_template(
            &mut conn,
            &json!({"sun": {"where": "remote", "gym": false}}),
        )
        .await
        .expect("template");
        day_plan::record_answer(&mut conn, d, "gym", json!(true))
            .await
            .expect("answer");
    }
    let llm = FakeLlm::with_answer("Норм.");
    let mut conn = conn_of(&db).await;
    let row = brief::generate_brief(&mut conn, llm.as_ref(), Some(d), "manual")
        .await
        .expect("brief")
        .expect("some");
    assert!(
        row.content.contains("Сегодня: удалёнка · зал"),
        "{}",
        row.content
    );
    assert!(!row.content.contains("по шаблону"), "{}", row.content);
    let calls = llm.calls_list();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].prompt.contains("\"source\": \"manual\"")
            || calls[0].prompt.contains("\"source\":\"manual\""),
        "{}",
        calls[0].prompt
    );
    let day_ctx = row
        .context_json
        .as_ref()
        .and_then(|c| c.get("day"))
        .cloned();
    let buttons = day_plan::buttons_from_context(day_ctx.as_ref(), d).expect("buttons");
    let payloads: Vec<String> = buttons.into_iter().map(|(_, data)| data).collect();
    assert!(!payloads.iter().any(|p| p.contains(":gym:")));
    assert!(payloads.contains(&format!("ctx:{}:where:office", d.strftime("%Y-%m-%d"))));
    assert!(!payloads.iter().any(|p| p.contains(":load:")));
}

#[tokio::test]
async fn brief_job_falls_back_to_template_and_offers_exceptions() {
    let db = setup().await;
    let d = day();
    {
        let mut conn = conn_of(&db).await;
        day_plan::set_week_template(&mut conn, &json!({"sun": {"where": "remote"}}))
            .await
            .expect("template");
        garmin_service::ingest_daily(&mut conn, d, garmin_raw())
            .await
            .expect("garmin");
    }
    let notifier = FakeNotifier::new();
    let llm = FakeLlm::with_answer("Норм.");
    let now = d.at(11, 0, 0, 0);
    brief::brief_job_with(&db, None, brief_deps(notifier.clone(), llm.clone(), d, now))
        .await
        .expect("brief job");
    let sent = notifier.sent_list();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .text
            .contains("Сегодня по шаблону: удалёнка · без зала"),
        "{}",
        sent[0].text
    );
    assert!(sent[0].buttons.is_some());
    for payload in payloads(&sent[0]) {
        assert!(
            payload.starts_with(&format!("ctx:{}:", d.strftime("%Y-%m-%d"))),
            "{payload}"
        );
    }
}
