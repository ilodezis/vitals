//! HelloCubic-Lite display: rendering, signatures, double buffering and the job.

mod common;

use async_trait::async_trait;
use common::{add_samples, at, migrated_db, spec};
use jiff::{SignedDuration, Timestamp};
use std::sync::Mutex;
use vitals_environment::cubic::{self, AirFrame, FrameUploader};
use vitals_environment::settings::EnvSettings;
use vitals_environment::types::STATUS_STALE;
use vitals_runtime::RedisHandle;

fn now() -> Timestamp {
    at("2026-10-05T12:00:00")
}

struct Recorder {
    calls: Mutex<Vec<(String, String)>>,
    fail: bool,
}

impl Recorder {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail: false,
        }
    }
    fn failing() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail: true,
        }
    }
    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

#[async_trait]
impl FrameUploader for Recorder {
    async fn upload(&self, base_url: &str, filename: &str, _jpeg: &[u8]) -> Result<(), String> {
        if self.fail {
            return Err("HelloCubic request failed: Device unreachable".to_string());
        }
        if let Ok(mut guard) = self.calls.lock() {
            guard.push((base_url.to_string(), filename.to_string()));
        }
        Ok(())
    }
}

async fn enable_environment(conn: &mut vitals_core::db::Conn) {
    vitals_settings::modules_service::set_module_enabled(conn, None, "environment", true)
        .await
        .expect("enable");
}

// ── Rendering ─────────────────────────────────────────────────────────────────

#[test]
fn render_air_frame_returns_valid_jpeg() {
    let frame = AirFrame::new(Some(650.0), Some(21.4), Some(54.2), "down", "good");
    let raw = cubic::render_air_frame(&frame);
    assert!(raw.len() > 1000);
    assert!(raw.len() < 30000);
    let img = image::load_from_memory(&raw).expect("jpeg");
    assert_eq!((img.width(), img.height()), (240, 240));
    assert_eq!(img.color(), image::ColorType::Rgb8);
}

#[test]
fn render_air_frame_all_zones() {
    for (zone, co2) in [
        ("good", 550.0),
        ("ok", 920.0),
        ("warn", 1250.0),
        ("bad", 1850.0),
    ] {
        let frame = AirFrame::new(Some(co2), Some(20.0), Some(50.0), "up", zone);
        let raw = cubic::render_air_frame(&frame);
        assert_eq!(image::load_from_memory(&raw).expect("jpeg").width(), 240);
    }
}

#[test]
fn render_air_frame_with_missing_values_renders_dashes() {
    let frame = AirFrame::new(None, None, None, "flat", "none");
    let raw = cubic::render_air_frame(&frame);
    assert_eq!(image::load_from_memory(&raw).expect("jpeg").width(), 240);
}

#[test]
fn render_status_frame_both_languages() {
    for lang in ["en", "ru"] {
        for label in ["OFFLINE", "NO DATA"] {
            let raw = cubic::render_status_frame(label, Some("08.12 22:15"), lang);
            assert!(raw.len() > 1000 && raw.len() < 20000);
            let img = image::load_from_memory(&raw).expect("jpeg");
            assert_eq!((img.width(), img.height()), (240, 240));
        }
    }
}

#[test]
fn a_bad_frame_lights_the_arc_red() {
    let frame = AirFrame::new(Some(1580.0), Some(24.0), Some(40.0), "flat", "bad")
        .slope(Some(200.0))
        .lang("ru");
    let raw = cubic::render_air_frame(&frame);
    let img = image::load_from_memory(&raw).expect("jpeg").to_rgb8();
    let mut found = false;
    for y in 4..24 {
        for x in 96..144 {
            let p = img.get_pixel(x, y);
            if p[0] > 150 && p[0] as f32 > p[1] as f32 * 1.6 && p[0] as f32 > p[2] as f32 * 1.2 {
                found = true;
            }
        }
    }
    assert!(found, "expected a red arc block near the top apex");
}

// ── Signatures ────────────────────────────────────────────────────────────────

#[test]
fn round_eta_buckets_to_protect_flash() {
    assert_eq!(cubic::round_eta(0.2), None);
    assert_eq!(cubic::round_eta(8.4), Some(8));
    assert_eq!(cubic::round_eta(23.0), Some(25));
    assert_eq!(cubic::round_eta(61.0), None);
}

#[test]
fn state_sig_rounds_values_the_python_way() {
    let sig = cubic::build_state_sig(
        Some(652.0),
        Some(20.58),
        Some(50.1),
        "down",
        "good",
        false,
        None,
        "en",
        None,
    );
    assert_eq!(sig, "650:20.6:50:down:good");
}

#[test]
fn state_sig_carries_stale_slope_language_and_settings() {
    let settings = EnvSettings::default();
    let sig = cubic::build_state_sig(
        Some(700.0),
        Some(21.0),
        Some(45.0),
        "flat",
        "good",
        true,
        Some(45.0),
        "ru",
        Some(&settings),
    );
    assert!(sig.contains(":stale:"), "{sig}");
    assert!(sig.contains(":s=40"), "{sig}");
    assert!(sig.contains(":l=ru"), "{sig}");
    assert!(sig.contains(":v=3"), "{sig}");
}

#[test]
fn status_sig_is_localized_and_versioned() {
    assert_eq!(cubic::status_sig("OFFLINE", None, "en"), "status:OFFLINE:");
    assert_eq!(
        cubic::status_sig("NO DATA", Some("08.12 22:15"), "ru"),
        "status:NO DATA:08.12 22:15:ru:v=3"
    );
}

#[test]
fn arc_lit_caps_at_sixteen_blocks() {
    let cfg = EnvSettings::default();
    assert_eq!(cubic::arc_lit(None, &cfg), 0);
    assert_eq!(cubic::arc_lit(Some(300.0), &cfg), 1);
    assert_eq!(cubic::arc_lit(Some(5000.0), &cfg), 16);
}

// ── Uploading ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn push_to_cubic_empty_url_is_false() {
    let recorder = Recorder::new();
    let frame = AirFrame::new(Some(650.0), Some(20.0), Some(50.0), "flat", "good");
    assert!(!cubic::push_to_cubic_with(&recorder, "", &frame, None).await);
}

#[tokio::test]
async fn push_to_cubic_uploads_and_alternates_buffer() {
    let recorder = Recorder::new();
    let redis = RedisHandle::memory();
    let frame = AirFrame::new(Some(650.0), Some(20.6), Some(50.0), "down", "good");
    let ok = cubic::push_to_cubic_with(&recorder, "http://cubic.local", &frame, Some(&redis)).await;
    assert!(ok);
    let calls = recorder.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "vitals-air-a.jpg");
    let (sig, buffer) = cubic::cached_cubic_state(&redis).await;
    assert_eq!(sig.as_deref(), Some("650:20.6:50:down:good"));
    assert_eq!(buffer.as_deref(), Some("a"));
}

#[tokio::test]
async fn push_to_cubic_dedupes_identical_state() {
    let recorder = Recorder::new();
    let redis = RedisHandle::memory();
    let first = AirFrame::new(Some(650.0), Some(20.6), Some(50.0), "down", "good");
    let second = AirFrame::new(Some(652.0), Some(20.58), Some(50.1), "down", "good");
    assert!(cubic::push_to_cubic_with(&recorder, "http://cubic.local", &first, Some(&redis)).await);
    assert!(
        cubic::push_to_cubic_with(&recorder, "http://cubic.local", &second, Some(&redis)).await
    );
    assert_eq!(recorder.calls().len(), 1);
}

#[tokio::test]
async fn push_to_cubic_flips_buffer_to_b() {
    let recorder = Recorder::new();
    let redis = RedisHandle::memory();
    redis.set(cubic::CUBIC_LAST_STATE_KEY, "old_state").await;
    redis.set(cubic::CUBIC_BUFFER_KEY, "a").await;
    let frame = AirFrame::new(Some(700.0), Some(21.0), Some(55.0), "up", "good");
    assert!(cubic::push_to_cubic_with(&recorder, "http://cubic.local", &frame, Some(&redis)).await);
    let calls = recorder.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "vitals-air-b.jpg");
}

#[tokio::test]
async fn push_to_cubic_handles_network_failure_gracefully() {
    let recorder = Recorder::failing();
    let redis = RedisHandle::memory();
    let frame = AirFrame::new(Some(650.0), Some(20.0), Some(50.0), "flat", "good");
    let ok = cubic::push_to_cubic_with(&recorder, "http://cubic.local", &frame, Some(&redis)).await;
    assert!(!ok);
    let (sig, buffer) = cubic::cached_cubic_state(&redis).await;
    assert_eq!(sig, None);
    assert_eq!(buffer, None);
}

#[tokio::test]
async fn push_to_cubic_dedupes_minor_slope_jitter() {
    let recorder = Recorder::new();
    let redis = RedisHandle::memory();
    let first = AirFrame::new(Some(695.0), Some(21.4), Some(46.0), "flat", "good")
        .slope(Some(10.0))
        .lang("ru");
    let second = AirFrame::new(Some(696.0), Some(21.42), Some(46.2), "flat", "good")
        .slope(Some(28.0))
        .lang("ru");
    assert!(cubic::push_to_cubic_with(&recorder, "http://cubic.local", &first, Some(&redis)).await);
    assert!(
        cubic::push_to_cubic_with(&recorder, "http://cubic.local", &second, Some(&redis)).await
    );
    assert_eq!(recorder.calls().len(), 1);
}

// ── The job ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_job_skips_when_no_url() {
    let recorder = Recorder::new();
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    cubic::cubic_job_with(&mut conn, None, &recorder, "", Some("bedroom"), Some(now()))
        .await
        .expect("job");
    assert!(recorder.calls().is_empty());
}

#[tokio::test]
async fn an_online_station_pushes_an_air_frame() {
    let recorder = Recorder::new();
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(5), 30).co2(650),
    )
    .await
    .expect("samples");
    let redis = RedisHandle::memory();
    cubic::cubic_job_with(
        &mut conn,
        Some(&redis),
        &recorder,
        "http://cubic.local",
        Some("bedroom"),
        Some(now()),
    )
    .await
    .expect("job");
    assert_eq!(recorder.calls().len(), 1);
    let (sig, _) = cubic::cached_cubic_state(&redis).await;
    assert!(
        sig.as_deref()
            .unwrap_or_default()
            .starts_with("650:21.0:45"),
        "{sig:?}"
    );
}

#[tokio::test]
async fn an_offline_station_replaces_the_last_reading_with_a_status_frame() {
    let recorder = Recorder::new();
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(30), 5).co2(640),
    )
    .await
    .expect("samples");
    let redis = RedisHandle::memory();
    for _ in 0..3 {
        cubic::cubic_job_with(
            &mut conn,
            Some(&redis),
            &recorder,
            "http://cubic.local",
            Some("bedroom"),
            Some(now()),
        )
        .await
        .expect("job");
    }
    assert_eq!(recorder.calls().len(), 1);
    let (sig, _) = cubic::cached_cubic_state(&redis).await;
    assert!(
        sig.as_deref()
            .unwrap_or_default()
            .starts_with("status:OFFLINE:"),
        "{sig:?}"
    );
}

#[tokio::test]
async fn never_reported_station_shows_no_data() {
    let recorder = Recorder::new();
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    let redis = RedisHandle::memory();
    cubic::cubic_job_with(
        &mut conn,
        Some(&redis),
        &recorder,
        "http://cubic.local",
        Some("bedroom"),
        Some(now()),
    )
    .await
    .expect("job");
    assert_eq!(recorder.calls().len(), 1);
    let (sig, _) = cubic::cached_cubic_state(&redis).await;
    assert!(
        sig.as_deref()
            .unwrap_or_default()
            .starts_with("status:NO DATA:"),
        "{sig:?}"
    );
}

#[tokio::test]
async fn stale_station_marks_the_reading_stale() {
    let recorder = Recorder::new();
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(2), 5).co2(700),
    )
    .await
    .expect("samples");
    let redis = RedisHandle::memory();
    cubic::cubic_job_with(
        &mut conn,
        Some(&redis),
        &recorder,
        "http://cubic.local",
        Some("bedroom"),
        Some(now()),
    )
    .await
    .expect("job");
    let (sig, _) = cubic::cached_cubic_state(&redis).await;
    assert!(
        sig.as_deref().unwrap_or_default().contains(":stale:"),
        "{sig:?}"
    );
    assert_eq!(STATUS_STALE, "stale");
}

#[tokio::test]
async fn the_job_passes_slope_language_and_settings() {
    let recorder = Recorder::new();
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    enable_environment(&mut conn).await;
    vitals_settings::language_service::set_language(&mut conn, "ru", None)
        .await
        .expect("language");
    vitals_environment::settings::set_settings(
        &mut conn,
        &serde_json::json!({"co2_ok_max": 750, "co2_warn": 950, "co2_bad": 1350}),
    )
    .await
    .expect("settings");
    // 15 minutes of a +1 ppm/10 s rise → +360 ppm/h.
    add_samples(
        &mut conn,
        spec(now() - SignedDuration::from_mins(15), 91).co2_fn(|i| Some(600 + i as i64)),
    )
    .await
    .expect("samples");
    let redis = RedisHandle::memory();
    cubic::cubic_job_with(
        &mut conn,
        Some(&redis),
        &recorder,
        "http://cubic.local",
        Some("bedroom"),
        Some(now()),
    )
    .await
    .expect("job");
    let (sig, _) = cubic::cached_cubic_state(&redis).await;
    let sig = sig.unwrap_or_default();
    assert!(sig.contains(":l=ru"), "{sig}");
    assert!(sig.contains(":s=360"), "{sig}");
    assert!(sig.contains(":t=750,950,1350,"), "{sig}");
    assert!(sig.contains(":v=3"), "{sig}");
}

#[tokio::test]
async fn the_job_does_nothing_with_the_module_off() {
    let recorder = Recorder::new();
    let db = migrated_db().await;
    let mut conn = db.acquire().await.expect("conn");
    vitals_settings::modules_service::set_module_enabled(&mut conn, None, "environment", false)
        .await
        .expect("disable");
    add_samples(&mut conn, spec(now() - SignedDuration::from_mins(5), 5))
        .await
        .expect("samples");
    cubic::cubic_job_with(
        &mut conn,
        None,
        &recorder,
        "http://cubic.local",
        Some("bedroom"),
        Some(now()),
    )
    .await
    .expect("job");
    assert!(recorder.calls().is_empty());
}
