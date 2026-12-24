//! Alerts for the bedroom air: a badge in the app and, for what is worth it, a
//! Telegram message.
//!
//! Seven rules (stuffy, warn-level CO2, hot, cool, dry, humid, station silent),
//! checked every 30 seconds against the stored samples. Each one is a
//! *condition that has held for a while*, not a reading: a window has to be
//! covered by snapshots, every one of them past the threshold, before anything
//! fires — a single spike or a station that reported twice proves nothing.
//!
//! An **episode** is one continuous stretch of the condition. It starts when a
//! rule fires and ends only once the value is clearly back (hysteresis: ten per
//! cent past the threshold, half a degree for temperature), so a CO2 hovering
//! around 1400 does not flap a message on and off. Its identity is the moment
//! it began, taken from the data itself.
//!
//! Ported from `vitals/services/environment/alerts.py`.

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use std::collections::HashMap;

use vitals_core::alerts_service;
use vitals_core::db::{Conn, DbRow, DbRowHelpers};
use vitals_core::enums::Severity;
use vitals_core::i18n;
use vitals_core::timeutils::{as_utc, local_naive_to_utc, now_utc, to_local_naive};
use vitals_core::CoreResult;
use vitals_notify::channels::Notifier;
use vitals_notify::delivery::{self, Notification, SendRequest};
use vitals_settings::prefs;

use crate::config;
use crate::rollup::{load_rows, SampleRow};
use crate::settings::{self as env_settings, EnvSettings};
use crate::state;
use crate::stats;
use crate::util::{py_g, py_int, truthy};

pub const DOMAIN: &str = "environment";

// A newest snapshot older than this means the station is not reporting right
// now, whatever the older ones said.
pub const DATA_FRESH_S: f64 = 90.0;
// Share of a rule's window that has to be covered by snapshots before it can fire.
pub const MIN_COVERAGE: f64 = 0.8;
// How long the value must stay clearly back before an episode counts as over.
pub const RELEASE_WINDOW_MIN: i64 = 3;
// "Back to normal" is only sent within this long of becoming true.
pub const OK_MESSAGE_WINDOW_MIN: i64 = 10;
// The longest window any rule looks at, and how far back an episode's start is
// searched for when it has to be recovered from the data.
pub const TRIGGER_LOOKBACK_MIN: i64 = 60;
pub const EPISODE_LOOKBACK_HOURS: i64 = 6;
// Snapshots further apart than this are not the same continuous stretch.
pub const EPISODE_MAX_GAP_S: f64 = 120.0;

pub const SILENT_AFTER_MIN: i64 = 15;
// The station's silence only counts while Vitals has been asking: a poll (or a
// failed one) recorded this recently. Long enough to span the poll back-off.
pub const POLL_EVIDENCE_S: f64 = 6.0 * 60.0;

pub const KEY_STATION_SILENT: &str = "env_station_silent";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Co2,
    Temp,
    Rh,
}

impl Metric {
    fn value(self, row: &SampleRow) -> Option<f64> {
        match self {
            Metric::Co2 => row.co2.map(|v| v as f64),
            Metric::Temp => row.temp,
            Metric::Rh => row.rh,
        }
    }
}

pub type TriggerFn = fn(&EnvSettings) -> f64;
pub type TextFn = fn(f64) -> String;
pub type OkTextFn = fn(f64, &EnvSettings) -> String;

#[derive(Clone)]
pub struct Rule {
    pub key: &'static str,
    pub metric: Metric,
    /// Fires when the value is above the trigger (else below it).
    pub above: bool,
    /// `>` / `<` instead of `>=` / `<=`.
    pub strict: bool,
    pub window_min: i64,
    pub severity: &'static str,
    /// The badge text.
    pub i18n_key: &'static str,
    pub trigger: TriggerFn,
    pub release: TriggerFn,
    /// Telegram: `None` = badge only. Both take the current value.
    pub cooldown_h: Option<f64>,
    pub text: Option<TextFn>,
    pub ok_text: Option<OkTextFn>,
}

impl Rule {
    pub fn breached(&self, value: f64, cfg: &EnvSettings) -> bool {
        let limit = (self.trigger)(cfg);
        if self.above {
            if self.strict {
                value > limit
            } else {
                value >= limit
            }
        } else if self.strict {
            value < limit
        } else {
            value <= limit
        }
    }

    /// Clearly back, not merely under the line again.
    pub fn released(&self, value: f64, cfg: &EnvSettings) -> bool {
        let limit = (self.release)(cfg);
        if self.above {
            value < limit
        } else {
            value > limit
        }
    }

    fn limit_text(&self, cfg: &EnvSettings) -> String {
        py_g((self.trigger)(cfg))
    }
}

// ── The rules ─────────────────────────────────────────────────────────────────

fn is_ru() -> bool {
    i18n::current_lang() == "ru"
}

fn temp_text(value: f64) -> String {
    let formatted = format!("{value:.1}");
    if is_ru() {
        formatted.replace('.', ",")
    } else {
        formatted
    }
}

fn co2_ok_text(value: f64, cfg: &EnvSettings) -> String {
    if value >= cfg.co2_warn as f64 {
        if is_ru() {
            format!("Уже лучше: CO₂ {} ppm, но ещё душновато", py_int(value))
        } else {
            format!("Improving: CO₂ {} ppm, still a bit stuffy", py_int(value))
        }
    } else if is_ru() {
        format!("Воздух в норме: {} ppm", py_int(value))
    } else {
        format!("Air is back to normal: {} ppm", py_int(value))
    }
}

fn co2_bad_trigger(c: &EnvSettings) -> f64 {
    c.co2_bad as f64
}
fn co2_bad_release(c: &EnvSettings) -> f64 {
    c.co2_bad as f64 * 0.9
}
fn co2_warn_trigger(c: &EnvSettings) -> f64 {
    c.co2_warn as f64
}
fn co2_warn_release(c: &EnvSettings) -> f64 {
    c.co2_warn as f64 * 0.97
}
fn temp_high_trigger(c: &EnvSettings) -> f64 {
    c.temp_day_max + 1.0
}
fn temp_high_release(c: &EnvSettings) -> f64 {
    c.temp_day_max + 0.5
}
fn temp_low_trigger(c: &EnvSettings) -> f64 {
    c.temp_day_min - 1.0
}
fn temp_low_release(c: &EnvSettings) -> f64 {
    c.temp_day_min - 0.5
}
fn rh_low_trigger(c: &EnvSettings) -> f64 {
    c.rh_alert_low
}
fn rh_low_release(c: &EnvSettings) -> f64 {
    c.rh_alert_low * 1.1
}
fn rh_high_trigger(c: &EnvSettings) -> f64 {
    c.rh_alert_high
}
fn rh_high_release(c: &EnvSettings) -> f64 {
    c.rh_alert_high * 0.9
}

fn co2_bad_text(v: f64) -> String {
    if is_ru() {
        format!("Душно: CO₂ {} ppm. Открой окно минут на 10.", py_int(v))
    } else {
        format!(
            "Stuffy air: CO₂ {} ppm. Open a window for ~10 min.",
            py_int(v)
        )
    }
}
fn temp_high_text(v: f64) -> String {
    if is_ru() {
        format!("В комнате {} °C, жарковато.", temp_text(v))
    } else {
        format!("Room is {} °C, getting warm.", temp_text(v))
    }
}
fn temp_low_text(v: f64) -> String {
    if is_ru() {
        format!("В комнате {} °C, прохладно.", temp_text(v))
    } else {
        format!("Room is {} °C, getting cool.", temp_text(v))
    }
}
fn rh_low_text(v: f64) -> String {
    if is_ru() {
        format!("Сухой воздух: {}%.", py_int(v))
    } else {
        format!("Dry air: {}%.", py_int(v))
    }
}
fn rh_high_text(v: f64) -> String {
    if is_ru() {
        format!("Влажно: {}%.", py_int(v))
    } else {
        format!("Humid air: {}%.", py_int(v))
    }
}
fn temp_ok_text(v: f64, _c: &EnvSettings) -> String {
    if is_ru() {
        format!("Температура в норме: {} °C", temp_text(v))
    } else {
        format!("Temperature is back to normal: {} °C", temp_text(v))
    }
}
fn rh_ok_text(v: f64, _c: &EnvSettings) -> String {
    if is_ru() {
        format!("Влажность в норме: {}%", py_int(v))
    } else {
        format!("Humidity is back to normal: {}%", py_int(v))
    }
}

pub static RULES: &[Rule] = &[
    Rule {
        key: "env_co2_bad",
        metric: Metric::Co2,
        above: true,
        strict: false,
        window_min: 5,
        severity: "warn",
        i18n_key: "alert.env_co2_bad",
        trigger: co2_bad_trigger,
        release: co2_bad_release,
        cooldown_h: Some(2.0),
        text: Some(co2_bad_text),
        ok_text: Some(co2_ok_text),
    },
    Rule {
        key: "env_co2_warn",
        metric: Metric::Co2,
        above: true,
        strict: false,
        window_min: 15,
        severity: "info",
        i18n_key: "alert.env_co2_warn",
        trigger: co2_warn_trigger,
        release: co2_warn_release,
        cooldown_h: None,
        text: None,
        ok_text: None,
    },
    Rule {
        key: "env_temp_high",
        metric: Metric::Temp,
        above: true,
        strict: false,
        window_min: 15,
        severity: "warn",
        i18n_key: "alert.env_temp_high",
        trigger: temp_high_trigger,
        release: temp_high_release,
        cooldown_h: Some(3.0),
        text: Some(temp_high_text),
        ok_text: Some(temp_ok_text),
    },
    Rule {
        key: "env_temp_low",
        metric: Metric::Temp,
        above: false,
        strict: false,
        window_min: 15,
        severity: "info",
        i18n_key: "alert.env_temp_low",
        trigger: temp_low_trigger,
        release: temp_low_release,
        cooldown_h: Some(3.0),
        text: Some(temp_low_text),
        ok_text: Some(temp_ok_text),
    },
    Rule {
        key: "env_rh_low",
        metric: Metric::Rh,
        above: false,
        strict: true,
        window_min: 60,
        severity: "info",
        i18n_key: "alert.env_rh_low",
        trigger: rh_low_trigger,
        release: rh_low_release,
        cooldown_h: Some(6.0),
        text: Some(rh_low_text),
        ok_text: Some(rh_ok_text),
    },
    Rule {
        key: "env_rh_high",
        metric: Metric::Rh,
        above: true,
        strict: true,
        window_min: 60,
        severity: "info",
        i18n_key: "alert.env_rh_high",
        trigger: rh_high_trigger,
        release: rh_high_release,
        cooldown_h: Some(6.0),
        text: Some(rh_high_text),
        ok_text: Some(rh_ok_text),
    },
];

// ── Reading the data ──────────────────────────────────────────────────────────

pub type Series = Vec<(Timestamp, f64)>;

pub fn series(rows: &[SampleRow], metric: Metric) -> Series {
    rows.iter()
        .filter_map(|row| metric.value(row).map(|value| (row.ts, value)))
        .collect()
}

/// Has `ok` held for every snapshot of the last `window_min` minutes, with
/// those snapshots actually covering the window and the newest one recent?
pub fn sustained<F: Fn(f64) -> bool>(
    values: &[(Timestamp, f64)],
    window_min: i64,
    now: Timestamp,
    ok: F,
) -> bool {
    let start = now - SignedDuration::from_mins(window_min);
    let window: Vec<&(Timestamp, f64)> = values.iter().filter(|(ts, _)| *ts >= start).collect();
    if window.is_empty() {
        return false;
    }
    let newest = window[window.len() - 1].0;
    if (now - newest).as_millis() as f64 / 1000.0 > DATA_FRESH_S {
        return false;
    }
    if !window.iter().all(|(_, value)| ok(*value)) {
        return false;
    }
    let timestamps: Vec<Timestamp> = window.iter().map(|(ts, _)| *ts).collect();
    stats::covered_seconds(&timestamps, start, now) >= MIN_COVERAGE * window_min as f64 * 60.0
}

/// When the current unbroken run of "clearly back" snapshots began, if the
/// newest snapshots are one.
pub fn release_streak_start<F: Fn(f64) -> bool>(
    values: &[(Timestamp, f64)],
    released: F,
) -> Option<Timestamp> {
    let mut start = None;
    for (ts, value) in values.iter().rev() {
        if !released(*value) {
            break;
        }
        start = Some(*ts);
    }
    start
}

/// An episode's identity: the minute it began, UTC. No colons — it is part of a
/// dedupe key that is split on them.
pub fn stamp(ts: Timestamp) -> String {
    TimeZone::UTC
        .to_datetime(ts)
        .strftime("%Y%m%dT%H%MZ")
        .to_string()
}

/// When the current stretch of this condition began, from the data.
async fn episode_start(
    conn: &mut Conn,
    station_id: &str,
    rule: &Rule,
    cfg: &EnvSettings,
    now: Timestamp,
) -> CoreResult<String> {
    let rows = load_rows(
        conn,
        station_id,
        now - SignedDuration::from_hours(EPISODE_LOOKBACK_HOURS),
        now + SignedDuration::from_secs(1),
    )
    .await?;
    let mut began: Option<Timestamp> = None;
    let mut newer: Option<Timestamp> = None;
    for (ts, value) in series(&rows, rule.metric).iter().rev() {
        if let Some(newer) = newer {
            if (newer - *ts).as_millis() as f64 / 1000.0 > EPISODE_MAX_GAP_S {
                break;
            }
        }
        if rule.released(*value, cfg) {
            break;
        }
        began = Some(*ts);
        newer = Some(*ts);
    }
    Ok(stamp(began.unwrap_or(now)))
}

// ── Telegram ──────────────────────────────────────────────────────────────────

pub fn breach_key(rule_key: &str, episode: &str) -> String {
    format!("env:{rule_key}:{episode}")
}

async fn last_breach_sent(conn: &mut Conn, rule_key: &str) -> CoreResult<Option<Notification>> {
    let row = conn
        .query_one(
            "SELECT * FROM notifications WHERE dedupe_key LIKE ? \
             AND dedupe_key NOT LIKE ? ORDER BY id DESC LIMIT 1",
            vitals_core::params![format!("env:{rule_key}:%"), "%:ok".to_string()],
        )
        .await?;
    row.as_ref().map(Notification::from_row).transpose()
}

#[allow(clippy::too_many_arguments)]
async fn send_breach(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    rule: &Rule,
    episode: &str,
    value: f64,
    now_utc: Timestamp,
    local_now: DateTime,
) -> CoreResult<Option<Notification>> {
    let last = last_breach_sent(conn, rule.key).await?;
    if let Some(last) = &last {
        let cooldown = SignedDuration::from_secs((rule.cooldown_h.unwrap_or(0.0) * 3600.0) as i64);
        let last_sent_utc = local_naive_to_utc(last.sent_at);
        if now_utc - last_sent_utc < cooldown {
            return Ok(None);
        }
    }
    let Some(text) = rule.text else {
        return Ok(None);
    };
    delivery::send(
        conn,
        notifier,
        SendRequest::new(text(value), delivery::CATEGORY_ENVIRONMENT)
            .dedupe_key(breach_key(rule.key, episode))
            .now(local_now),
    )
    .await
}

/// One "back to normal" — only for an episode that actually spoke, and only
/// once.
#[allow(clippy::too_many_arguments)]
async fn send_ok(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    rule: &Rule,
    episode: Option<&str>,
    value: f64,
    now_utc: Timestamp,
    local_now: DateTime,
    cfg: &EnvSettings,
) -> CoreResult<Option<Notification>> {
    let last = last_breach_sent(conn, rule.key).await?;
    let Some(last) = last else {
        return Ok(None);
    };
    if let Some(episode) = episode {
        if last.dedupe_key.as_deref() != Some(breach_key(rule.key, episode).as_str()) {
            return Ok(None);
        }
    } else if now_utc - local_naive_to_utc(last.sent_at) > SignedDuration::from_hours(6) {
        return Ok(None);
    }
    let Some(ok_text) = rule.ok_text else {
        return Ok(None);
    };
    let dedupe_key = match &last.dedupe_key {
        Some(key) => format!("{key}:ok"),
        None => return Ok(None),
    };
    delivery::send(
        conn,
        notifier,
        SendRequest::new(ok_text(value, cfg), delivery::CATEGORY_ENVIRONMENT)
            .dedupe_key(dedupe_key)
            .now(local_now),
    )
    .await
}

// ── One rule, one tick ────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_rule(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    rule: &Rule,
    rows: &[SampleRow],
    cfg: &EnvSettings,
    active: &HashMap<String, DbRow>,
    telegram: bool,
    station_id: &str,
    now: Timestamp,
    local_now: DateTime,
) -> CoreResult<Vec<Notification>> {
    let values = series(rows, rule.metric);
    let alert = active.get(rule.key);
    let mut sent = Vec::new();

    if sustained(&values, rule.window_min, now, |v| rule.breached(v, cfg)) {
        let episode = match alert {
            Some(row) => match row.opt_str("entity_ref") {
                Some(entity) if !entity.is_empty() => entity,
                _ => episode_start(conn, station_id, rule, cfg, now).await?,
            },
            None => episode_start(conn, station_id, rule, cfg, now).await?,
        };
        let message = i18n::t(rule.i18n_key, &[("limit", rule.limit_text(cfg))]);
        alerts_service::raise_alert(
            conn,
            DOMAIN,
            rule.severity,
            &message,
            rule.key,
            &episode,
            false,
        )
        .await?;
        if telegram && rule.text.is_some() {
            if let Some((_, last)) = values.last() {
                if let Some(row) =
                    send_breach(conn, notifier, rule, &episode, *last, now, local_now).await?
                {
                    sent.push(row);
                }
            }
        }
        return Ok(sent);
    }

    let released = |v: f64| rule.released(v, cfg);
    if !sustained(&values, RELEASE_WINDOW_MIN, now, released) {
        // Still inside the hysteresis band, or no fresh data: no change.
        return Ok(sent);
    }

    if let Some(row) = alert {
        alerts_service::resolve_by_key(
            conn,
            rule.key,
            &row.opt_str("entity_ref").unwrap_or_default(),
        )
        .await?;
    }
    if telegram && rule.ok_text.is_some() {
        let began = release_streak_start(&values, |v| rule.released(v, cfg));
        if let Some(began) = began {
            if now - began <= SignedDuration::from_mins(OK_MESSAGE_WINDOW_MIN) {
                let episode = alert.and_then(|row| row.opt_str("entity_ref"));
                if let Some((_, last)) = values.last() {
                    if let Some(row) = send_ok(
                        conn,
                        notifier,
                        rule,
                        episode.as_deref(),
                        *last,
                        now,
                        local_now,
                        cfg,
                    )
                    .await?
                    {
                        sent.push(row);
                    }
                }
            }
        }
    }
    Ok(sent)
}

// ── The station falling silent ────────────────────────────────────────────────

/// Has Vitals been asking the station recently? Without that, a quiet table may
/// just mean Vitals itself was down — not that the station is.
async fn poll_evidence(
    redis: Option<&vitals_runtime::RedisHandle>,
    station_id: &str,
    now: Timestamp,
) -> bool {
    let Some(redis) = redis else { return true };
    let state_fields = state::hgetall(Some(redis), station_id).await;
    let mut stamps: Vec<Timestamp> = Vec::new();
    for field in ["last_ok_at", "last_error_at"] {
        if let Some(raw) = state_fields.get(field).and_then(serde_json::Value::as_str) {
            if !raw.is_empty() {
                if let Some(ts) = crate::util::parse_utc(raw) {
                    stamps.push(ts);
                }
            }
        }
    }
    if stamps.is_empty() {
        return false;
    }
    let newest = *stamps.iter().max().unwrap_or(&now);
    (now - newest).as_millis() as f64 / 1000.0 <= POLL_EVIDENCE_S
}

#[allow(clippy::too_many_arguments)]
async fn run_silent(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    active: &HashMap<String, DbRow>,
    telegram: bool,
    station_id: &str,
    redis: Option<&vitals_runtime::RedisHandle>,
    now: Timestamp,
    local_now: DateTime,
) -> CoreResult<Vec<Notification>> {
    let row = conn
        .query_one(
            "SELECT ts FROM environment_samples WHERE station_id = ? ORDER BY ts DESC LIMIT 1",
            vitals_core::params![station_id],
        )
        .await?;
    let Some(last_ts) = row.and_then(|r| r.datetime("ts")).map(as_utc) else {
        // Never reported: that is "not set up yet", not "went quiet".
        return Ok(Vec::new());
    };
    let quiet_for = now - last_ts;
    let alert = active.get(KEY_STATION_SILENT);

    let silent = quiet_for >= SignedDuration::from_mins(SILENT_AFTER_MIN)
        && poll_evidence(redis, station_id, now).await;
    if !silent {
        if let Some(alert) = alert {
            if quiet_for < SignedDuration::from_mins(SILENT_AFTER_MIN) {
                alerts_service::resolve_by_key(
                    conn,
                    KEY_STATION_SILENT,
                    &alert.opt_str("entity_ref").unwrap_or_default(),
                )
                .await?;
            }
        }
        return Ok(Vec::new());
    }

    let episode = stamp(last_ts); // the silence began with the last snapshot
    let message = i18n::t(
        "alert.env_station_silent",
        &[("minutes", SILENT_AFTER_MIN.to_string())],
    );
    alerts_service::raise_alert(
        conn,
        DOMAIN,
        Severity::Warn.as_str(),
        &message,
        KEY_STATION_SILENT,
        &episode,
        false,
    )
    .await?;
    if !telegram {
        return Ok(Vec::new());
    }
    let minutes = (quiet_for.as_millis() as f64 / 1000.0 / 60.0) as i64;
    let text = if is_ru() {
        format!("Станция молчит {minutes} мин: проверь питание и Wi-Fi.")
    } else {
        format!("Station has been silent for {minutes} min: check power and Wi-Fi.")
    };
    let sent = delivery::send(
        conn,
        notifier,
        SendRequest::new(text, delivery::CATEGORY_ENVIRONMENT)
            .dedupe_key(breach_key(KEY_STATION_SILENT, &episode))
            .now(local_now),
    )
    .await?;
    Ok(sent.into_iter().collect())
}

// ── Entry points ──────────────────────────────────────────────────────────────

fn nudges_environment_enabled(prefs_value: &serde_json::Value) -> bool {
    prefs_value
        .get("nudges")
        .and_then(|nudges| nudges.get(prefs::CATEGORY_ENVIRONMENT))
        .map(truthy)
        .unwrap_or(true)
}

/// Walk the rules once. Returns the journal rows of what went out. Flushes; the
/// caller commits.
pub async fn evaluate(
    conn: &mut Conn,
    notifier: Option<&dyn Notifier>,
    now: Option<Timestamp>,
    redis: Option<&vitals_runtime::RedisHandle>,
    station_id: Option<&str>,
) -> CoreResult<Vec<Notification>> {
    let now = now.unwrap_or_else(now_utc);
    let local_now = to_local_naive(Some(now)).unwrap_or_else(|| TimeZone::UTC.to_datetime(now));
    let station_id = config::resolve_station(station_id);
    let cfg = env_settings::get_settings(conn).await;

    let active_rows = alerts_service::list_active(conn, Some(DOMAIN)).await?;
    let mut active: HashMap<String, DbRow> = HashMap::new();
    for row in active_rows {
        if let Some(key) = row.opt_str("alert_key") {
            active.insert(key, row);
        }
    }
    if !cfg.alerts_enabled {
        for alert in active.values() {
            alerts_service::resolve_by_key(
                conn,
                &alert.opt_str("alert_key").unwrap_or_default(),
                &alert.opt_str("entity_ref").unwrap_or_default(),
            )
            .await?;
        }
        return Ok(Vec::new());
    }

    let proactive = prefs::get_prefs(conn).await?;
    let telegram =
        cfg.alert_telegram && notifier.is_some() && nudges_environment_enabled(&proactive);

    let rows = load_rows(
        conn,
        &station_id,
        now - SignedDuration::from_mins(TRIGGER_LOOKBACK_MIN),
        now + SignedDuration::from_secs(1),
    )
    .await?;
    let mut sent: Vec<Notification> = Vec::new();
    for rule in RULES {
        match run_rule(
            conn,
            notifier,
            rule,
            &rows,
            &cfg,
            &active,
            telegram,
            &station_id,
            now,
            local_now,
        )
        .await
        {
            Ok(mut rows) => sent.append(&mut rows),
            // One broken rule must not silence the others, or roll back their badges.
            Err(err) => tracing::warn!("environment rule {} failed; skipped: {err}", rule.key),
        }
    }
    match run_silent(
        conn,
        notifier,
        &active,
        telegram,
        &station_id,
        redis,
        now,
        local_now,
    )
    .await
    {
        Ok(mut rows) => sent.append(&mut rows),
        Err(err) => tracing::warn!("environment silent-station rule failed; skipped: {err}"),
    }
    Ok(sent)
}

/// The job's logic without the commit (tests/scheduler reuse).
pub async fn alerts_job_with(
    conn: &mut Conn,
    redis: Option<&vitals_runtime::RedisHandle>,
    notifier: Option<&dyn Notifier>,
    now: Option<Timestamp>,
) -> CoreResult<Vec<Notification>> {
    let station_url = config::station_url();
    if station_url.is_empty() {
        return Ok(Vec::new());
    }
    let enabled = vitals_settings::modules_service::get_enabled_modules(conn, redis).await;
    if !enabled
        .get(env_settings::MODULE_KEY)
        .copied()
        .unwrap_or(false)
    {
        alerts_service::resolve_all(conn, Some(DOMAIN)).await?;
        return Ok(Vec::new());
    }
    // The badge and Telegram texts are translated at raise time, so a job needs
    // the owner's language the way a request does.
    let lang = vitals_settings::language_service::get_language(conn, redis).await;
    let station_id = config::station_id();
    i18n::with_lang(
        lang,
        evaluate(conn, notifier, now, redis, Some(&station_id)),
    )
    .await
}

/// Every 30 seconds. Does nothing without a configured station; with the module
/// off it only makes sure no stale badge is left showing. A missing Telegram
/// channel still raises the badges — only the messages need it.
pub async fn environment_alerts_job(state: &vitals_runtime::AppState) -> CoreResult<()> {
    if config::station_url().is_empty() {
        return Ok(());
    }
    let mut conn = state.db.acquire().await?;
    let notifier = vitals_notify::channels::build_notifier(None);
    conn.begin().await?;
    let sent = alerts_job_with(&mut conn, Some(&state.redis), notifier.as_deref(), None).await;
    match sent {
        Ok(_) => conn.commit().await?,
        Err(err) => {
            conn.rollback().await.ok();
            return Err(err);
        }
    }
    Ok(())
}
