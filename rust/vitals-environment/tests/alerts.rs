//! Air-quality alerts: when they fire, when they stay quiet, and that each
//! episode speaks once.
//!
//! `NOW` is 15:00 local (Chisinau, UTC+3) — outside quiet hours (02:00-10:00).
//! `NIGHT` is 03:00 local, inside them.

mod common;

use async_trait::async_trait;
use common::{add_sample_row, at, migrated_db};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use std::sync::Mutex;
use vitals_core::alerts_service;
use vitals_core::db::{Conn, DbRowHelpers};
use vitals_environment::alerts;
use vitals_environment::settings as env_settings;
use vitals_notify::channels::{Buttons, Notifier, NotifyResult};
use vitals_notify::delivery::Notification;
use vitals_runtime::RedisHandle;

fn now() -> Timestamp {
    at("2026-10-05T12:00:00")
}
fn night() -> Timestamp {
    at("2026-10-05T00:00:00") // 03:00 local
}

struct FakeNotifier {
    sent: Mutex<Vec<String>>,
    fail: bool,
}

impl FakeNotifier {
    fn new() -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            fail: false,
        }
    }
    fn failing() -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            fail: true,
        }
    }
    fn texts(&self) -> Vec<String> {
        self.sent
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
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
        _buttons: Option<&Buttons>,
        _reply_to: Option<&str>,
    ) -> NotifyResult<String> {
        if self.fail {
            return Err("telegram is having a bad minute".to_string());
        }
        let mut guard = self.sent.lock().map_err(|e| e.to_string())?;
        guard.push(text.to_string());
        Ok(format!("{}", 900 + guard.len()))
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

type Pick = Box<dyn Fn(usize) -> (Option<i64>, Option<f64>, Option<f64>)>;

/// Samples every 10 s ending at `now`, like the Python `lay` helper.
async fn lay(conn: &mut Conn, now: Timestamp, total_samples: usize, pick: Pick) {
    static NEXT_BOOT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let boot = format!(
        "lay{}",
        NEXT_BOOT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let mut i = 0;
    while i <= total_samples {
        let ts = now - SignedDuration::from_secs(10 * (total_samples - i) as i64);
        let (co2, temp, rh) = pick(i);
        add_sample_row(
            conn,
            ts,
            1_000_000 + i as i64,
            "bedroom",
            &boot,
            co2,
            temp,
            rh,
            None,
        )
        .await
        .expect("lay sample");
        i += 1;
    }
}

/// Segmented one-metric series: `(minutes, co2)`, an optional final flat tail.
async fn lay_segments(
    conn: &mut Conn,
    now: Timestamp,
    segments: &[(i64, i64)],
    temp: f64,
    rh: f64,
) {
    let total: i64 = segments.iter().map(|(minutes, _)| minutes * 6).sum();
    let bounds: Vec<i64> = segments
        .iter()
        .scan(0_i64, |acc, (minutes, _)| {
            *acc += minutes * 6;
            Some(*acc)
        })
        .collect();
    let segments = segments.to_vec();
    lay(
        conn,
        now,
        total as usize,
        Box::new(move |i| {
            let idx = i as i64;
            let mut value = segments.last().map(|(_, v)| *v).unwrap_or(600);
            for (bound, (_, v)) in bounds.iter().zip(segments.iter()) {
                if idx < *bound {
                    value = *v;
                    break;
                }
            }
            (Some(value), Some(temp), Some(rh))
        }),
    )
    .await;
}

async fn evaluate(
    conn: &mut Conn,
    notifier: Option<&FakeNotifier>,
    now: Timestamp,
    redis: Option<&RedisHandle>,
) -> Vec<Notification> {
    vitals_core::i18n::with_lang(
        "ru".to_string(),
        alerts::evaluate(
            conn,
            notifier.map(|n| n as &dyn Notifier),
            Some(now),
            redis,
            Some("bedroom"),
        ),
    )
    .await
    .expect("evaluate")
}

async fn active(conn: &mut Conn) -> std::collections::HashMap<String, vitals_core::db::DbRow> {
    alerts_service::list_active(conn, Some("environment"))
        .await
        .expect("active")
        .into_iter()
        .filter_map(|row| row.opt_str("alert_key").map(|key| (key, row)))
        .collect()
}

fn iso(dt: Timestamp) -> String {
    dt.to_string()
}

async fn set_state(redis: &RedisHandle, fields: &[(&str, String)]) {
    let pairs: Vec<(&str, Option<String>)> =
        fields.iter().map(|(k, v)| (*k, Some(v.clone()))).collect();
    vitals_environment::state::hset(Some(redis), "bedroom", &pairs).await;
}

// ── CO2: the stuffy-room message ──────────────────────────────────────────────

#[tokio::test]
async fn five_minutes_of_stuffy_air_sends_one_message_and_a_badge() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(20, 600), (5, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();

    let sent = evaluate(&mut conn, Some(&notifier), now(), None).await;

    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].category, "environment");
    assert_eq!(
        notifier.texts(),
        vec!["Душно: CO₂ 1500 ppm. Открой окно минут на 10."]
    );
    let active = active(&mut conn).await;
    assert_eq!(
        active["env_co2_bad"].str("severity").as_deref(),
        Some("warn")
    );
    assert_eq!(
        active["env_co2_bad"].str("domain").as_deref(),
        Some("environment")
    );
    assert!(!active.contains_key("env_co2_warn"));
}

#[tokio::test]
async fn the_episode_is_identified_by_when_it_began() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(20, 1000), (6, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    let sent = evaluate(&mut conn, Some(&notifier), now(), None).await;
    assert_eq!(sent.len(), 1);
    let began = TimeZone::UTC
        .to_datetime(now() - SignedDuration::from_mins(6))
        .strftime("%Y%m%dT%H%MZ")
        .to_string();
    assert_eq!(
        sent[0].dedupe_key.as_deref(),
        Some(format!("env:env_co2_bad:{began}").as_str())
    );
    assert_eq!(
        active(&mut conn).await["env_co2_bad"].opt_str("entity_ref"),
        Some(began)
    );
}

#[tokio::test]
async fn it_does_not_fire_without_a_sustained_breach() {
    let cases: Vec<(&str, Vec<(i64, i64)>)> = vec![
        ("only four minutes", vec![(20, 1000), (4, 1500)]),
        (
            "the newest snapshots dipped below the line",
            vec![(20, 1000), (4, 1500), (1, 1399)],
        ),
        (
            "one low stretch inside the window",
            vec![(3, 1500), (1, 1100), (2, 1500)],
        ),
        ("just under the threshold", vec![(5, 1399)]),
    ];
    for (why, segments) in cases {
        let db = migrated_db().await;
        let mut conn = db.acquire().await.expect("conn");
        lay_segments(&mut conn, now(), &segments, 22.0, 45.0).await;
        let notifier = FakeNotifier::new();
        assert!(
            evaluate(&mut conn, Some(&notifier), now(), None)
                .await
                .is_empty(),
            "{why}"
        );
        assert!(notifier.texts().is_empty(), "{why}");
        assert!(
            !active(&mut conn).await.contains_key("env_co2_bad"),
            "{why}"
        );
    }
}

#[tokio::test]
async fn the_threshold_itself_counts() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(6, 1400)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    assert_eq!(
        evaluate(&mut conn, Some(&notifier), now(), None)
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn a_reporting_gap_is_not_a_sustained_breach() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    for (i, s) in [300, 290, 20, 10, 0].iter().enumerate() {
        add_sample_row(
            &mut conn,
            now() - SignedDuration::from_secs(*s),
            100 + i as i64,
            "bedroom",
            "gap",
            Some(1500),
            Some(22.0),
            Some(45.0),
            None,
        )
        .await
        .expect("sample");
    }
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), None)
        .await
        .is_empty());
}

#[tokio::test]
async fn a_station_that_stopped_reporting_does_not_fire_on_old_readings() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(
        &mut conn,
        now() - SignedDuration::from_mins(3),
        &[(10, 1600)],
        22.0,
        45.0,
    )
    .await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), None)
        .await
        .is_empty());
}

#[tokio::test]
async fn a_second_pass_over_the_same_episode_says_nothing_more() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    for extra in 1..=5 {
        assert!(evaluate(
            &mut conn,
            Some(&notifier),
            now() + SignedDuration::from_secs(30 * extra),
            None
        )
        .await
        .is_empty());
    }
    assert_eq!(notifier.texts().len(), 1);
    assert_eq!(
        active(&mut conn)
            .await
            .values()
            .filter(|a| a.opt_str("alert_key").as_deref() == Some("env_co2_bad"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_long_episode_never_speaks_twice_even_after_the_cooldown() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    let later = now() + SignedDuration::from_hours(3);
    lay_segments(&mut conn, later, &[(200, 1500)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), later, None).await;
    assert_eq!(notifier.texts().len(), 1);
}

// ── Hysteresis and "back to normal" ───────────────────────────────────────────

#[tokio::test]
async fn the_badge_stays_until_the_air_is_clearly_better_and_then_one_note_goes() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;

    let t1 = now() + SignedDuration::from_mins(10);
    lay_segments(&mut conn, t1, &[(9, 1300)], 22.0, 45.0).await;
    assert!(evaluate(&mut conn, Some(&notifier), t1, None)
        .await
        .is_empty());
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
    assert_eq!(notifier.texts().len(), 1);

    let t2 = t1 + SignedDuration::from_mins(4);
    lay_segments(&mut conn, t2, &[(4, 1100)], 22.0, 45.0).await;
    let ok = evaluate(&mut conn, Some(&notifier), t2, None).await;
    assert_eq!(ok.len(), 1);
    assert_eq!(
        notifier.texts().last().map(String::as_str),
        Some("Уже лучше: CO₂ 1100 ppm, но ещё душновато")
    );
    assert!(ok[0]
        .dedupe_key
        .as_deref()
        .unwrap_or_default()
        .ends_with(":ok"));
    assert!(!active(&mut conn).await.contains_key("env_co2_bad"));

    assert!(evaluate(
        &mut conn,
        Some(&notifier),
        t2 + SignedDuration::from_secs(30),
        None
    )
    .await
    .is_empty());
    assert_eq!(notifier.texts().len(), 2);
}

#[tokio::test]
async fn no_back_to_normal_for_an_episode_that_never_spoke() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, night(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), night(), None).await; // quiet hours: badge only
    assert!(notifier.texts().is_empty());
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));

    let t2 = night() + SignedDuration::from_mins(14);
    lay_segments(&mut conn, t2, &[(5, 800)], 22.0, 45.0).await;
    assert!(evaluate(&mut conn, Some(&notifier), t2, None)
        .await
        .is_empty());
    assert!(notifier.texts().is_empty());
    assert!(!active(&mut conn).await.contains_key("env_co2_bad"));
}

#[tokio::test]
async fn back_to_normal_is_dropped_not_delayed_by_quiet_hours() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let evening = at("2026-10-04T22:50:00"); // 01:50 local, just before quiet hours
    lay_segments(&mut conn, evening, &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), evening, None).await;
    assert_eq!(notifier.texts().len(), 1);

    let back = evening + SignedDuration::from_mins(14); // 02:04 local: quiet
    lay_segments(&mut conn, back, &[(5, 800)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), back, None).await;
    assert!(!active(&mut conn).await.contains_key("env_co2_bad"));
    assert_eq!(notifier.texts().len(), 1);

    let morning = at("2026-10-05T08:00:00");
    lay_segments(&mut conn, morning, &[(30, 700)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), morning, None).await;
    assert_eq!(notifier.texts().len(), 1);
}

#[tokio::test]
async fn a_back_to_normal_sent_late_is_not_sent_at_all() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;

    let later = now() + SignedDuration::from_mins(40);
    lay_segments(&mut conn, later, &[(30, 700)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), later, None).await;
    assert_eq!(notifier.texts().len(), 1);
    assert!(!active(&mut conn).await.contains_key("env_co2_bad"));
}

// ── The cooldown ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_new_episode_inside_the_cooldown_raises_the_badge_but_stays_silent() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    let back = now() + SignedDuration::from_mins(15);
    lay_segments(&mut conn, back, &[(5, 700)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), back, None).await;
    assert_eq!(notifier.texts().len(), 2);

    let again = now() + SignedDuration::from_mins(45);
    lay_segments(&mut conn, again, &[(10, 1600)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), again, None).await;
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
    assert_eq!(notifier.texts().len(), 2);
}

#[tokio::test]
async fn after_the_cooldown_a_new_episode_speaks_again() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;

    let clear = now() + SignedDuration::from_hours(1);
    lay_segments(&mut conn, clear, &[(20, 700)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), clear, None).await;
    let again = now() + SignedDuration::from_hours(2) + SignedDuration::from_mins(5);
    lay_segments(&mut conn, again, &[(10, 1600)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), again, None).await;
    let stuffy: Vec<String> = notifier
        .texts()
        .into_iter()
        .filter(|m| m.starts_with("Душно"))
        .collect();
    assert_eq!(
        stuffy,
        vec![
            "Душно: CO₂ 1500 ppm. Открой окно минут на 10.".to_string(),
            "Душно: CO₂ 1600 ppm. Открой окно минут на 10.".to_string(),
        ]
    );
}

// ── Quiet hours ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn nothing_is_sent_at_night_but_the_badge_is_raised() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, night(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), night(), None)
        .await
        .is_empty());
    assert!(notifier.texts().is_empty());
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
}

#[tokio::test]
async fn a_room_still_stuffy_when_quiet_hours_end_gets_its_message_then() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, night(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), night(), None).await;

    let morning = at("2026-10-05T07:01:00"); // 10:01 local
    lay_segments(&mut conn, morning, &[(10, 1700)], 22.0, 45.0).await;
    let sent = evaluate(&mut conn, Some(&notifier), morning, None).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(
        notifier.texts(),
        vec!["Душно: CO₂ 1700 ppm. Открой окно минут на 10."]
    );
    assert!(sent[0]
        .dedupe_key
        .as_deref()
        .unwrap_or_default()
        .starts_with("env:env_co2_bad:"));
}

#[tokio::test]
async fn it_ignores_the_daily_budget_of_the_other_messages() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    for i in 0..4 {
        conn.execute(
            "INSERT INTO notifications (sent_at, category, dedupe_key, channel, external_id, payload) \
             VALUES (?, 'nudge', ?, 'telegram', NULL, NULL)",
            vitals_core::params![
                delivery_now_local(),
                format!("nudge:x{i}:2026-10-05T0{i}")
            ],
        )
        .await
        .expect("nudge");
    }
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    assert_eq!(
        evaluate(&mut conn, Some(&notifier), now(), None)
            .await
            .len(),
        1
    );
}

fn delivery_now_local() -> DateTime {
    vitals_core::timeutils::now_local()
}

// ── The switches ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn alerts_switched_off_raise_nothing_and_clear_what_shows() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));

    env_settings::set_settings(&mut conn, &json!({"alerts_enabled": false}))
        .await
        .expect("settings");
    let later = now() + SignedDuration::from_mins(5);
    lay_segments(&mut conn, later, &[(10, 1700)], 22.0, 45.0).await;
    assert!(evaluate(&mut conn, Some(&notifier), later, None)
        .await
        .is_empty());
    assert!(active(&mut conn).await.is_empty());
    assert_eq!(notifier.texts().len(), 1);
}

#[tokio::test]
async fn with_telegram_off_only_the_badge_appears() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    env_settings::set_settings(&mut conn, &json!({"alert_telegram": false}))
        .await
        .expect("settings");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), None)
        .await
        .is_empty());
    assert!(notifier.texts().is_empty());
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
}

#[tokio::test]
async fn the_category_toggle_in_proactive_settings_silences_the_message() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let stored = vitals_settings::prefs::get_prefs(&mut conn)
        .await
        .expect("prefs");
    let mut nudges = stored["nudges"].clone();
    nudges["environment"] = json!(false);
    let mut patched = stored.clone();
    patched["nudges"] = nudges;
    vitals_settings::prefs::set_prefs(&mut conn, &patched)
        .await
        .expect("prefs");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), None)
        .await
        .is_empty());
    assert!(notifier.texts().is_empty());
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
}

#[tokio::test]
async fn without_a_channel_the_badges_still_work() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    assert!(evaluate(&mut conn, None, now(), None).await.is_empty());
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
}

#[tokio::test]
async fn the_bot_master_switch_silences_the_messages_but_not_the_badge() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    vitals_settings::prefs::set_prefs(&mut conn, &json!({"bot_enabled": false}))
        .await
        .expect("prefs");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), None)
        .await
        .is_empty());
    assert!(notifier.texts().is_empty());
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
}

// ── The other rules ───────────────────────────────────────────────────────────

#[tokio::test]
async fn warn_level_co2_is_a_badge_without_a_message() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(16, 1100)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), None)
        .await
        .is_empty());
    let badge = &active(&mut conn).await["env_co2_warn"];
    assert_eq!(badge.str("severity").as_deref(), Some("info"));
    assert!(notifier.texts().is_empty());
    assert!(!active(&mut conn).await.contains_key("env_co2_bad"));
}

#[tokio::test]
async fn back_to_normal_says_normal_only_below_the_stuffy_line() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    let t1 = now() + SignedDuration::from_mins(10);
    lay_segments(&mut conn, t1, &[(4, 850)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), t1, None).await;
    assert_eq!(
        notifier.texts().last().map(String::as_str),
        Some("Воздух в норме: 850 ppm")
    );
}

#[tokio::test]
async fn the_stuffy_badge_clears_when_the_screen_stops_calling_it_stuffy() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(16, 1100)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    assert!(active(&mut conn).await.contains_key("env_co2_warn"));
    let t1 = now() + SignedDuration::from_mins(10);
    lay_segments(&mut conn, t1, &[(4, 950)], 22.0, 45.0).await;
    evaluate(&mut conn, Some(&notifier), t1, None).await;
    assert!(!active(&mut conn).await.contains_key("env_co2_warn"));
}

async fn lay_temp(conn: &mut Conn, at: Timestamp, minutes: i64, temp: f64) {
    lay(
        conn,
        at,
        (minutes * 6) as usize,
        Box::new(move |_| (Some(600), Some(temp), Some(45.0))),
    )
    .await;
}

#[tokio::test]
async fn a_hot_room_fires_one_degree_past_the_comfort_limit() {
    for (temp, fires, text) in [
        (27.0, true, Some("В комнате 27,0 °C, жарковато.")),
        (27.2, true, Some("В комнате 27,2 °C, жарковато.")),
        (26.9, false, None),
    ] {
        let db = migrated_db().await;
        let mut conn = db.acquire().await.expect("conn");
        lay_temp(&mut conn, now(), 16, temp).await;
        let notifier = FakeNotifier::new();
        evaluate(&mut conn, Some(&notifier), now(), None).await;
        assert_eq!(
            active(&mut conn).await.contains_key("env_temp_high"),
            fires,
            "temp {temp}"
        );
        assert_eq!(
            notifier.texts(),
            text.map(|t| vec![t.to_string()]).unwrap_or_default(),
            "temp {temp}"
        );
    }
}

#[tokio::test]
async fn a_cool_room_fires_one_degree_below_the_comfort_limit() {
    for (temp, fires) in [(17.0, true), (16.4, true), (17.1, false)] {
        let db = migrated_db().await;
        let mut conn = db.acquire().await.expect("conn");
        lay_temp(&mut conn, now(), 16, temp).await;
        let notifier = FakeNotifier::new();
        evaluate(&mut conn, Some(&notifier), now(), None).await;
        assert_eq!(
            active(&mut conn).await.contains_key("env_temp_low"),
            fires,
            "temp {temp}"
        );
        let expected = if fires {
            vec![format!(
                "В комнате {} °C, прохладно.",
                format!("{temp:.1}").replace('.', ",")
            )]
        } else {
            vec![]
        };
        assert_eq!(notifier.texts(), expected, "temp {temp}");
    }
}

#[tokio::test]
async fn temperature_follows_the_owners_comfort_range() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    env_settings::set_settings(&mut conn, &json!({"temp_day_max": 23.0}))
        .await
        .expect("settings");
    lay_temp(&mut conn, now(), 16, 24.5).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    assert_eq!(notifier.texts(), vec!["В комнате 24,5 °C, жарковато."]);
}

#[tokio::test]
async fn the_sleeping_range_never_alerts() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_temp(&mut conn, now(), 30, 21.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    assert!(notifier.texts().is_empty());
    assert!(!active(&mut conn)
        .await
        .keys()
        .any(|k| k.starts_with("env_temp")));
}

#[tokio::test]
async fn a_temperature_episode_ends_with_its_own_note() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_temp(&mut conn, now(), 16, 27.5).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    let back = now() + SignedDuration::from_mins(5);
    lay_temp(&mut conn, back, 5, 25.0).await;
    evaluate(&mut conn, Some(&notifier), back, None).await;
    assert_eq!(
        notifier.texts().last().map(String::as_str),
        Some("Температура в норме: 25,0 °C")
    );
    assert!(!active(&mut conn).await.contains_key("env_temp_high"));
}

async fn lay_rh(conn: &mut Conn, at: Timestamp, minutes: i64, rh: f64) {
    lay(
        conn,
        at,
        (minutes * 6) as usize,
        Box::new(move |_| (Some(600), Some(22.0), Some(rh))),
    )
    .await;
}

#[tokio::test]
async fn dry_air_needs_an_hour_below_the_alert_level() {
    for (rh, fires) in [(29.9, true), (30.0, false), (12.0, true)] {
        let db = migrated_db().await;
        let mut conn = db.acquire().await.expect("conn");
        lay_rh(&mut conn, now(), 61, rh).await;
        let notifier = FakeNotifier::new();
        evaluate(&mut conn, Some(&notifier), now(), None).await;
        assert_eq!(
            active(&mut conn).await.contains_key("env_rh_low"),
            fires,
            "rh {rh}"
        );
        let expected = if fires {
            vec![format!("Сухой воздух: {}%.", rh.round() as i64)]
        } else {
            vec![]
        };
        assert_eq!(notifier.texts(), expected, "rh {rh}");
    }
}

#[tokio::test]
async fn dry_air_for_less_than_an_hour_is_not_an_alert() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_rh(&mut conn, now(), 40, 20.0).await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), None)
        .await
        .is_empty());
}

#[tokio::test]
async fn humid_air_needs_an_hour_above_the_alert_level() {
    for (rh, fires) in [(70.1, true), (70.0, false), (85.0, true)] {
        let db = migrated_db().await;
        let mut conn = db.acquire().await.expect("conn");
        lay_rh(&mut conn, now(), 61, rh).await;
        let notifier = FakeNotifier::new();
        evaluate(&mut conn, Some(&notifier), now(), None).await;
        assert_eq!(
            active(&mut conn).await.contains_key("env_rh_high"),
            fires,
            "rh {rh}"
        );
        let expected = if fires {
            vec![format!("Влажно: {}%.", rh.round() as i64)]
        } else {
            vec![]
        };
        assert_eq!(notifier.texts(), expected, "rh {rh}");
    }
}

#[tokio::test]
async fn humidity_hysteresis_is_ten_percent() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_rh(&mut conn, now(), 61, 75.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    let t1 = now() + SignedDuration::from_mins(5);
    lay_rh(&mut conn, t1, 5, 64.0).await;
    evaluate(&mut conn, Some(&notifier), t1, None).await;
    assert!(active(&mut conn).await.contains_key("env_rh_high"));
    let t2 = t1 + SignedDuration::from_mins(5);
    lay_rh(&mut conn, t2, 5, 55.0).await;
    evaluate(&mut conn, Some(&notifier), t2, None).await;
    assert!(!active(&mut conn).await.contains_key("env_rh_high"));
    assert_eq!(
        notifier.texts().last().map(String::as_str),
        Some("Влажность в норме: 55%")
    );
}

// ── The station falling silent ────────────────────────────────────────────────

#[tokio::test]
async fn a_silent_station_raises_a_badge_and_one_message_per_episode() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    lay_segments(
        &mut conn,
        now() - SignedDuration::from_mins(20),
        &[(5, 700)],
        22.0,
        45.0,
    )
    .await;
    set_state(
        &redis,
        &[("last_error_at", iso(now() - SignedDuration::from_mins(1)))],
    )
    .await;
    let notifier = FakeNotifier::new();
    let sent = evaluate(&mut conn, Some(&notifier), now(), Some(&redis)).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(
        notifier.texts(),
        vec!["Станция молчит 20 мин: проверь питание и Wi-Fi."]
    );
    let badge = &active(&mut conn).await["env_station_silent"];
    assert_eq!(badge.str("severity").as_deref(), Some("warn"));
    assert!(sent[0]
        .dedupe_key
        .as_deref()
        .unwrap_or_default()
        .contains(&badge.opt_str("entity_ref").unwrap_or_default()));

    assert!(evaluate(
        &mut conn,
        Some(&notifier),
        now() + SignedDuration::from_mins(5),
        Some(&redis)
    )
    .await
    .is_empty());
    assert_eq!(notifier.texts().len(), 1);
}

#[tokio::test]
async fn a_station_that_is_back_clears_the_badge_without_a_message() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    lay_segments(
        &mut conn,
        now() - SignedDuration::from_mins(20),
        &[(5, 700)],
        22.0,
        45.0,
    )
    .await;
    set_state(
        &redis,
        &[("last_error_at", iso(now() - SignedDuration::from_mins(1)))],
    )
    .await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), Some(&redis)).await;
    let back = now() + SignedDuration::from_mins(2);
    lay_segments(&mut conn, back, &[(1, 700)], 22.0, 45.0).await;
    assert!(evaluate(&mut conn, Some(&notifier), back, Some(&redis))
        .await
        .is_empty());
    assert!(!active(&mut conn).await.contains_key("env_station_silent"));
    assert_eq!(notifier.texts().len(), 1);
}

#[tokio::test]
async fn fifteen_minutes_is_the_line() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    lay_segments(
        &mut conn,
        now() - SignedDuration::from_mins(14),
        &[(5, 700)],
        22.0,
        45.0,
    )
    .await;
    set_state(&redis, &[("last_error_at", iso(now()))]).await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), Some(&redis))
        .await
        .is_empty());
    assert!(!active(&mut conn).await.contains_key("env_station_silent"));
}

#[tokio::test]
async fn vitals_being_down_is_not_the_station_being_silent() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    lay_segments(
        &mut conn,
        now() - SignedDuration::from_mins(30),
        &[(5, 700)],
        22.0,
        45.0,
    )
    .await;
    set_state(
        &redis,
        &[("last_ok_at", iso(now() - SignedDuration::from_mins(29)))],
    )
    .await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), Some(&redis))
        .await
        .is_empty());
    assert!(!active(&mut conn).await.contains_key("env_station_silent"));
}

#[tokio::test]
async fn a_station_that_never_reported_is_not_silent() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    set_state(&redis, &[("last_error_at", iso(now()))]).await;
    let notifier = FakeNotifier::new();
    assert!(evaluate(&mut conn, Some(&notifier), now(), Some(&redis))
        .await
        .is_empty());
}

#[tokio::test]
async fn silence_at_night_waits_for_the_morning() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    let redis = RedisHandle::memory();
    lay_segments(
        &mut conn,
        night() - SignedDuration::from_mins(30),
        &[(5, 700)],
        22.0,
        45.0,
    )
    .await;
    set_state(&redis, &[("last_error_at", iso(night()))]).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), night(), Some(&redis)).await;
    assert!(notifier.texts().is_empty());
    assert!(active(&mut conn).await.contains_key("env_station_silent"));

    let morning = at("2026-10-05T07:10:00");
    set_state(&redis, &[("last_error_at", iso(morning))]).await;
    evaluate(&mut conn, Some(&notifier), morning, Some(&redis)).await;
    assert_eq!(notifier.texts().len(), 1);
    assert!(notifier.texts()[0].starts_with("Станция молчит "));
}

// ── Badge texts ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_badge_speaks_the_owners_language() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    for (lang, text) in [
        ("ru", "CO₂ в комнате выше 1400 ppm — пора проветрить."),
        ("en", "Room CO₂ is above 1400 ppm — time to air it out."),
    ] {
        vitals_core::i18n::set_current_lang(lang);
        let notifier = FakeNotifier::new();
        alerts::evaluate(
            &mut conn,
            Some(&notifier as &dyn Notifier),
            Some(now()),
            None,
            Some("bedroom"),
        )
        .await
        .expect("evaluate");
        assert_eq!(
            active(&mut conn).await["env_co2_bad"]
                .str("message")
                .as_deref(),
            Some(text),
            "lang {lang}"
        );
        alerts_service::resolve_all(&mut conn, Some("environment"))
            .await
            .expect("clear");
    }
    vitals_core::i18n::set_current_lang("en");
}

// ── Robustness ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_dismissed_badge_comes_back_for_the_same_episode_without_a_new_message() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    let badge = active(&mut conn).await["env_co2_bad"].clone();
    let episode = badge.opt_str("entity_ref");
    alerts_service::resolve_alert(&mut conn, badge.int("id").expect("id"))
        .await
        .expect("dismiss");

    let later = now() + SignedDuration::from_mins(1);
    lay_segments(&mut conn, later, &[(10, 1500)], 22.0, 45.0).await;
    assert!(evaluate(&mut conn, Some(&notifier), later, None)
        .await
        .is_empty());
    assert_eq!(
        active(&mut conn).await["env_co2_bad"].opt_str("entity_ref"),
        episode
    );
    assert_eq!(notifier.texts().len(), 1);
}

#[tokio::test]
async fn a_broken_rule_does_not_silence_the_others() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(20, 1500)], 30.0, 45.0).await;
    // Journal writes fail, so the CO2 and heat rules break after their badges.
    conn.execute("DROP TABLE notifications", vec![])
        .await
        .expect("drop notifications");
    let notifier = FakeNotifier::new();
    let sent = alerts::evaluate(
        &mut conn,
        Some(&notifier),
        Some(now()),
        None,
        Some("bedroom"),
    )
    .await
    .expect("a broken rule is logged and skipped");
    assert!(sent.is_empty());
    let badges = active(&mut conn).await;
    assert!(badges.contains_key("env_co2_bad"));
    assert!(badges.contains_key("env_temp_high"));
}

#[tokio::test]
async fn a_telegram_outage_raises_the_delivery_alert_without_failing_the_job() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::failing();
    let sent = alerts::evaluate(
        &mut conn,
        Some(&notifier),
        Some(now()),
        None,
        Some("bedroom"),
    )
    .await
    .expect("the delivery alert already reports the outage");
    assert!(sent.is_empty());
    let system_alerts = alerts_service::list_active(&mut conn, Some("system"))
        .await
        .expect("system alerts");
    assert!(system_alerts.iter().any(|a| {
        a.opt_str("alert_key").as_deref() == Some(vitals_notify::delivery::DELIVERY_ALERT_KEY)
    }));
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
}

#[tokio::test]
async fn alerts_are_in_the_environment_domain() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    evaluate(&mut conn, Some(&notifier), now(), None).await;
    let rows = conn
        .query_all("SELECT * FROM system_alerts", vec![])
        .await
        .expect("alerts");
    assert!(!rows.is_empty());
    assert!(rows
        .iter()
        .all(|r| r.str("domain").as_deref() == Some("environment")));
    let journal = conn
        .query_all("SELECT * FROM notifications ORDER BY id", vec![])
        .await
        .expect("journal");
    assert_eq!(journal[0].str("category").as_deref(), Some("environment"));
}

// ── The job ───────────────────────────────────────────────────────────────────

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn with_station_url<R>(url: &str, f: impl std::future::Future<Output = R>) -> R {
    vitals_core::runtime_settings::set_env("VITALS_ENV_STATION_URL", url);
    vitals_core::runtime_settings::set_env("VITALS_ENV_STATION_ID", "bedroom");
    let result = f.await;
    vitals_core::runtime_settings::discard("VITALS_ENV_STATION_URL");
    vitals_core::runtime_settings::discard("VITALS_ENV_STATION_ID");
    result
}

#[tokio::test]
async fn the_job_does_nothing_without_a_station() {
    let _guard = ENV_LOCK.lock().await;
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    vitals_core::runtime_settings::discard("VITALS_ENV_STATION_URL");
    let notifier = FakeNotifier::new();
    alerts::alerts_job_with(
        &mut conn,
        None,
        Some(&notifier as &dyn Notifier),
        Some(now()),
    )
    .await
    .expect("job");
    assert!(active(&mut conn).await.is_empty());
}

#[tokio::test]
async fn the_job_with_the_module_off_clears_stale_badges() {
    let _guard = ENV_LOCK.lock().await;
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    alerts_service::raise_alert(
        &mut conn,
        "environment",
        "warn",
        "x",
        "env_co2_bad",
        "e",
        false,
    )
    .await
    .expect("raise");
    vitals_settings::modules_service::set_module_enabled(&mut conn, None, "environment", false)
        .await
        .expect("module");
    with_station_url("http://station.test", async {
        let notifier = FakeNotifier::new();
        alerts::alerts_job_with(
            &mut conn,
            None,
            Some(&notifier as &dyn Notifier),
            Some(now()),
        )
        .await
        .expect("job");
    })
    .await;
    assert!(active(&mut conn).await.is_empty());
}

#[tokio::test]
async fn the_job_evaluates_with_the_module_on() {
    let _guard = ENV_LOCK.lock().await;
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    vitals_settings::modules_service::set_module_enabled(&mut conn, None, "environment", true)
        .await
        .expect("module");
    lay_segments(&mut conn, now(), &[(10, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();
    with_station_url("http://station.test", async {
        alerts::alerts_job_with(
            &mut conn,
            None,
            Some(&notifier as &dyn Notifier),
            Some(now()),
        )
        .await
        .expect("job");
    })
    .await;
    assert_eq!(
        notifier.texts(),
        vec!["Stuffy air: CO₂ 1500 ppm. Open a window for ~10 min."]
    );
    assert!(active(&mut conn).await.contains_key("env_co2_bad"));
}

#[tokio::test]
async fn stuffy_air_sends_english_message_when_lang_is_en() {
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    lay_segments(&mut conn, now(), &[(20, 600), (5, 1500)], 22.0, 45.0).await;
    let notifier = FakeNotifier::new();

    let sent = vitals_core::i18n::with_lang(
        "en".to_string(),
        alerts::evaluate(
            &mut conn,
            Some(&notifier as &dyn Notifier),
            Some(now()),
            None,
            Some("bedroom"),
        ),
    )
    .await
    .expect("evaluate");

    assert_eq!(sent.len(), 1);
    assert_eq!(
        notifier.texts(),
        vec!["Stuffy air: CO₂ 1500 ppm. Open a window for ~10 min."]
    );
}
