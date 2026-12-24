//! Environment configuration reads.
//!
//! Mirrors the env part of `vitals/config.py` without requiring the full
//! `CoreConfig` (which insists on `VITALS_DATABASE_URL`): every value is read
//! per use, so a profile/environment change applies without a restart.

use vitals_core::runtime_settings;

pub const DEFAULT_STATION: &str = "bedroom";
pub const DEFAULT_POLL_SECONDS: i64 = 10;
pub const POLL_SECONDS_RANGE: (i64, i64) = (5, 60);
pub const DEFAULT_CUBIC_INTERVAL_SECONDS: i64 = 30;
pub const CUBIC_INTERVAL_RANGE: (i64, i64) = (10, 300);
pub const DEFAULT_EFFECTIVE_DELAY_SECONDS: i64 = 45;
pub const DEFAULT_STALE_SECONDS: i64 = 90;

fn env_trim(name: &str) -> String {
    runtime_settings::env(name)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn env_int(name: &str, default: i64) -> i64 {
    match runtime_settings::env(name) {
        Some(raw) => raw.trim().parse::<i64>().unwrap_or(default),
        None => default,
    }
}

/// `VITALS_ENV_STATION_ID`, trimmed and capped at 16 chars, default `bedroom`.
pub fn station_id() -> String {
    let raw = runtime_settings::env("VITALS_ENV_STATION_ID")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_STATION.to_string());
    raw.trim().chars().take(16).collect()
}

pub fn station_url() -> String {
    env_trim("VITALS_ENV_STATION_URL")
}

pub fn station_user() -> String {
    runtime_settings::env("VITALS_ENV_STATION_USER").unwrap_or_default()
}

pub fn station_password() -> String {
    runtime_settings::env("VITALS_ENV_STATION_PASSWORD").unwrap_or_default()
}

/// Poll cadence, clamped to 5..=60 s.
pub fn poll_seconds() -> i64 {
    env_int("VITALS_ENV_POLL_SECONDS", DEFAULT_POLL_SECONDS)
        .clamp(POLL_SECONDS_RANGE.0, POLL_SECONDS_RANGE.1)
}

/// HelloCubic address (`VITALS_ENV_CUBIC_URL`, fallback `VITALS_CUBIC_URL`).
pub fn cubic_url() -> String {
    match runtime_settings::env("VITALS_ENV_CUBIC_URL") {
        Some(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => env_trim("VITALS_CUBIC_URL"),
    }
}

pub fn cubic_interval_seconds() -> i64 {
    env_int(
        "VITALS_ENV_CUBIC_INTERVAL_SECONDS",
        DEFAULT_CUBIC_INTERVAL_SECONDS,
    )
    .clamp(CUBIC_INTERVAL_RANGE.0, CUBIC_INTERVAL_RANGE.1)
}

/// The station a read is about: the one asked for, else the configured one
/// (with the same 16-char cap used by ingestion and jobs).
pub fn resolve_station(station_id: Option<&str>) -> String {
    match station_id {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => self::station_id(),
    }
}

/// The timezone string (`VITALS_TIMEZONE`, default UTC).
pub fn timezone() -> String {
    runtime_settings::env("VITALS_TIMEZONE")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "UTC".to_string())
}
