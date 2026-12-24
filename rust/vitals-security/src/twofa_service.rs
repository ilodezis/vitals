//! TOTP two-factor authentication (RFC 6238), ported from
//! `vitals/services/twofa_service.py`.
//!
//! State lives in one `app_settings` row keyed `twofa_secret` (the key
//! deliberately contains "secret" so the backup exporter excludes it):
//! `{"secret": "<base32>", "confirmed": <bool>}`. A freshly minted secret is
//! unconfirmed and grants nothing until a code proves the authenticator holds
//! it.
//!
//! Replay protection uses `twofa:used:{step}` in Redis with a 120-second TTL,
//! `SET NX EX`; like Python it fails **open** when Redis is unavailable so a
//! dead cache cannot lock the owner out.

use crate::constant_time_eq;
use hmac::{Hmac, KeyInit, Mac};
use rand::Rng;
use serde_json::{json, Value};
use sha1::Sha1;
use std::time::{SystemTime, UNIX_EPOCH};
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::CoreResult;
use vitals_runtime::RedisHandle;

type HmacSha1 = Hmac<Sha1>;

/// `app_settings` key holding the TOTP secret state.
pub const SETTINGS_KEY: &str = "twofa_secret";
/// Number of digits in a generated code.
pub const DIGITS: u32 = 6;
/// TOTP time step in seconds.
pub const STEP_SECONDS: i64 = 30;
/// Accepted clock-drift window in steps (±1 step, about 90 seconds total).
pub const VALID_WINDOW: i64 = 1;
/// RFC 4226's recommended HMAC-SHA1 secret size.
pub const SECRET_BYTES: usize = 20;
/// Issuer shown in the provisioning URI.
pub const ISSUER: &str = "Vitals";
/// How long a spent step is remembered: `(1*2 + 1)*30 + 30 = 120` seconds.
pub const REPLAY_TTL_SECONDS: u64 = ((VALID_WINDOW * 2 + 1) * STEP_SECONDS + 30) as u64;

/// Stored 2FA state. A missing/malformed row reads as `TwoFAState::default()`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TwoFAState {
    /// Base32 secret; `None` when 2FA has never been started.
    pub secret: Option<String>,
    /// Whether a code generated from `secret` was successfully confirmed.
    pub confirmed: bool,
}

impl TwoFAState {
    /// Enrolment finished — the login flow must ask for a code.
    pub fn enabled(&self) -> bool {
        self.secret
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false)
            && self.confirmed
    }

    /// A secret was minted but never confirmed. Grants nothing.
    pub fn pending(&self) -> bool {
        self.secret
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false)
            && !self.confirmed
    }
}

/// A fresh base32 shared secret (20 random bytes, uppercase, no padding).
pub fn generate_secret() -> String {
    let mut bytes = [0u8; SECRET_BYTES];
    rand::rng().fill_bytes(&mut bytes);
    base32_encode(&bytes)
}

/// A fresh random base32 secret with readability spaces every four chars.
pub fn format_secret(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    chars
        .chunks(4)
        .map(|chunk| chunk.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `otpauth://` provisioning URI an authenticator app enrols from.
pub fn provisioning_uri(secret: &str, account: &str) -> String {
    let label = percent_encode_quote(&format!("{ISSUER}:{account}"));
    let issuer = percent_encode_quote(ISSUER);
    format!(
        "otpauth://totp/{label}?secret={secret}&issuer={issuer}&algorithm=SHA1&digits={DIGITS}&period={STEP_SECONDS}"
    )
}

/// The 6-digit code for a specific 30-second counter.
///
/// Returns `None` for an undecodable secret or a negative counter (Python's
/// `struct.pack(">Q", ...)` rejects negatives too).
pub fn code_at(secret: &str, counter: i64) -> Option<String> {
    let key = base32_decode(secret)?;
    code_for_key(&key, counter)
}

/// Verify a code against a secret using the current time and ±1 step.
pub fn verify_code(secret: Option<&str>, code: &str) -> Option<i64> {
    verify_code_at_unix(secret, code, unix_now(), VALID_WINDOW)
}

/// Verify a code at an explicit UNIX timestamp (float seconds preserved for
/// API compatibility), returning the matched step.
///
/// Malformed codes, empty secrets and corrupt base32 all return `None`;
/// candidate comparisons are constant-time.
pub fn verify_code_at(secret: Option<&str>, code: &str, now: f64, window: i64) -> Option<i64> {
    if !now.is_finite() {
        return None;
    }
    verify_code_at_unix(secret, code, now.floor() as i64, window)
}

fn verify_code_at_unix(secret: Option<&str>, code: &str, now: i64, window: i64) -> Option<i64> {
    let secret = secret.filter(|s| !s.is_empty())?;
    let normalized = code.trim().replace(' ', "");
    if normalized.len() != DIGITS as usize || !normalized.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let key = match base32_decode(secret) {
        Some(key) => key,
        None => {
            tracing::warn!("2FA secret is not decodable; treating every code as wrong");
            return None;
        }
    };
    let counter = now.div_euclid(STEP_SECONDS);
    for offset in -window..=window {
        let step = counter.saturating_add(offset);
        if step < 0 {
            continue;
        }
        if let Some(candidate) = code_for_key(&key, step) {
            if constant_time_eq(candidate.as_bytes(), normalized.as_bytes()) {
                return Some(step);
            }
        }
    }
    None
}

/// Current 2FA state; a missing row means off.
pub async fn get_state(conn: &mut Conn) -> CoreResult<TwoFAState> {
    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            vec![SqlVal::from(SETTINGS_KEY)],
        )
        .await?;
    Ok(parse_state(row.and_then(|r| r.json("value")).as_ref()))
}

/// Mint a fresh unconfirmed secret, replacing any previous pending one.
///
/// Flushes/executes immediately; the caller owns the transaction/commit.
pub async fn start_enrolment(conn: &mut Conn) -> CoreResult<String> {
    let secret = generate_secret();
    store(conn, json!({"secret": secret, "confirmed": false})).await?;
    Ok(secret)
}

/// Switch 2FA on if `code` proves the pending secret reached an authenticator.
pub async fn confirm_enrolment(conn: &mut Conn, code: &str) -> CoreResult<bool> {
    confirm_enrolment_with_replay(conn, None, code).await
}

/// Switch 2FA on and record the matched step in the replay store when provided.
pub async fn confirm_enrolment_with_replay(
    conn: &mut Conn,
    redis: Option<&RedisHandle>,
    code: &str,
) -> CoreResult<bool> {
    let state = get_state(conn).await?;
    if !state.pending() {
        return Ok(false);
    }
    let Some(step) = verify_code(state.secret.as_deref(), code) else {
        return Ok(false);
    };
    if !consume_step(redis, step).await {
        return Ok(false);
    }
    let secret = state.secret.unwrap_or_default();
    store(conn, json!({"secret": secret, "confirmed": true})).await?;
    Ok(true)
}

/// Alias for [`confirm_enrolment`] matching the settings API wording.
pub async fn enable(conn: &mut Conn, code: &str) -> CoreResult<bool> {
    confirm_enrolment(conn, code).await
}

/// Turn 2FA off. A confirmed setup requires a current code; a pending
/// enrolment can be cancelled without proof.
pub async fn disable(conn: &mut Conn, code: &str) -> CoreResult<bool> {
    disable_with_replay(conn, None, code).await
}

/// Turn 2FA off and record the matched step in the replay store when provided.
pub async fn disable_with_replay(
    conn: &mut Conn,
    redis: Option<&RedisHandle>,
    code: &str,
) -> CoreResult<bool> {
    let state = get_state(conn).await?;
    if state.pending() {
        clear(conn).await?;
        return Ok(true);
    }
    if !state.enabled() {
        return Ok(false);
    }
    let Some(step) = verify_code(state.secret.as_deref(), code) else {
        return Ok(false);
    };
    if !consume_step(redis, step).await {
        return Ok(false);
    }
    clear(conn).await?;
    Ok(true)
}

/// Claim a TOTP time-step for replay protection in a single Redis round-trip.
///
/// Returns `false` only when the step is already spent. With no Redis, or when
/// the store cannot be reached, returns `true` (fail-open so a dead cache
/// cannot lock the owner out).
pub async fn consume_step(redis: Option<&RedisHandle>, step: i64) -> bool {
    let Some(redis) = redis else {
        return true;
    };
    let key = format!("twofa:used:{step}");
    match redis.set_nx_ex_result(&key, "1", REPLAY_TTL_SECONDS).await {
        Ok(true) => true,
        Ok(false) => false,
        Err(err) => {
            tracing::warn!(error = %err, "2FA replay store unavailable; accepting the code");
            true
        }
    }
}

/// Render the provisioning URI as an inline SVG QR code.
///
/// Uses the `qrcode` crate to build a real ISO/IEC 18004 symbol (error
/// correction M, automatic version) and emits a compact, single-path SVG with
/// a four-module quiet zone, fixed 185x185 CSS size, dark `#1A1520` modules on
/// `#fff` for strong scanner contrast, and `role="img"` for accessibility.
/// Returns an empty string only if the URI cannot be encoded.
pub fn qr_svg(uri: &str) -> String {
    let Ok(code) = qrcode::QrCode::new(uri.as_bytes()) else {
        return String::new();
    };
    let modules = code.width();
    let colors = code.to_colors();
    let quiet = 4usize;
    let total = modules + quiet * 2;
    let mut path = String::new();
    for y in 0..modules {
        let mut x = 0;
        while x < modules {
            if colors[y * modules + x] != qrcode::Color::Dark {
                x += 1;
                continue;
            }
            let start = x;
            while x < modules && colors[y * modules + x] == qrcode::Color::Dark {
                x += 1;
            }
            let run = x - start;
            use std::fmt::Write as _;
            let _ = write!(path, "M{} {}h{}v1h-{}z", start + quiet, y + quiet, run, run);
        }
    }
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"185\" height=\"185\" viewBox=\"0 0 {total} {total}\" role=\"img\" aria-label=\"QR code\" shape-rendering=\"crispEdges\"><rect width=\"{total}\" height=\"{total}\" fill=\"#fff\"/><path d=\"{path}\" fill=\"#1A1520\"/></svg>"
    )
}

fn parse_state(raw: Option<&Value>) -> TwoFAState {
    let Some(Value::Object(map)) = raw else {
        return TwoFAState::default();
    };
    let secret = match map.get("secret").and_then(|v| v.as_str()) {
        Some(secret) if !secret.is_empty() => secret.to_string(),
        _ => return TwoFAState::default(),
    };
    let confirmed = map
        .get("confirmed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    TwoFAState {
        secret: Some(secret),
        confirmed,
    }
}

async fn store(conn: &mut Conn, value: Value) -> CoreResult<()> {
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES (?, ?) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = CURRENT_TIMESTAMP",
        vec![SqlVal::from(SETTINGS_KEY), SqlVal::Json(value)],
    )
    .await?;
    Ok(())
}

async fn clear(conn: &mut Conn) -> CoreResult<()> {
    conn.execute(
        "DELETE FROM app_settings WHERE key = ?",
        vec![SqlVal::from(SETTINGS_KEY)],
    )
    .await?;
    Ok(())
}

fn code_for_key(key: &[u8], counter: i64) -> Option<String> {
    if counter < 0 {
        return None;
    }
    let mut mac = HmacSha1::new_from_slice(key).ok()?;
    mac.update(&(counter as u64).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    if digest.len() < 20 {
        return None;
    }
    let offset = (digest[19] & 0x0f) as usize;
    let truncated = u32::from_be_bytes([
        digest[offset],
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]) & 0x7fff_ffff;
    Some(format!("{:06}", truncated % 1_000_000))
}

fn base32_encode(data: &[u8]) -> String {
    data_encoding::BASE32_NOPAD.encode(data)
}

fn base32_decode(secret: &str) -> Option<Vec<u8>> {
    let cleaned = secret
        .trim()
        .replace(' ', "")
        .to_ascii_uppercase()
        .trim_end_matches('=')
        .to_string();
    data_encoding::BASE32_NOPAD.decode(cleaned.as_bytes()).ok()
}

/// RFC 3986 unreserved-only percent encoding for `otpauth://` query values.
fn percent_encode_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vitals_core::db::Db;
    use vitals_core::migrate::migrate;

    // RFC 6238 Appendix B secret: ASCII "12345678901234567890" in base32.
    const RFC_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    const RFC_VECTORS: [(i64, &str); 5] = [
        (59, "287082"),
        (1_111_111_109, "081804"),
        (1_111_111_111, "050471"),
        (1_234_567_890, "005924"),
        (2_000_000_000, "279037"),
    ];

    #[test]
    fn matches_rfc6238_vectors() {
        for (at, expected) in RFC_VECTORS {
            assert_eq!(
                code_at(RFC_SECRET, at / STEP_SECONDS).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn verify_accepts_current_and_neighbouring_steps() {
        for (at, expected) in RFC_VECTORS {
            assert!(verify_code_at(Some(RFC_SECRET), expected, at as f64, 1).is_some());
            let step = at / STEP_SECONDS;
            let previous = code_at(RFC_SECRET, step - 1).expect("code");
            let following = code_at(RFC_SECRET, step + 1).expect("code");
            assert!(verify_code_at(Some(RFC_SECRET), &previous, at as f64, 1).is_some());
            assert!(verify_code_at(Some(RFC_SECRET), &following, at as f64, 1).is_some());
            if step >= 2 {
                let stale = code_at(RFC_SECRET, step - 2).expect("code");
                assert!(verify_code_at(Some(RFC_SECRET), &stale, at as f64, 1).is_none());
            }
        }
    }

    #[test]
    fn returns_the_matched_step_for_replay_tracking() {
        let at = 1_234_567_890;
        assert_eq!(
            verify_code_at(Some(RFC_SECRET), "005924", at as f64, 1),
            Some(at / STEP_SECONDS)
        );
    }

    #[test]
    fn rejects_malformed_codes_and_secrets() {
        for code in ["", "12345", "1234567", "abcdef", "12 34 5", "１２３４５６"] {
            assert!(verify_code_at(Some(RFC_SECRET), code, 59.0, 1).is_none());
        }
        assert!(verify_code_at(None, "287082", 59.0, 1).is_none());
        assert!(verify_code_at(Some(""), "287082", 59.0, 1).is_none());
        assert!(verify_code_at(Some("not-valid-base32!!"), "287082", 59.0, 1).is_none());
    }

    #[test]
    fn generated_secret_round_trips_and_uri_matches_python() {
        let secret = generate_secret();
        assert_eq!(secret.len(), 32);
        assert!(secret
            .chars()
            .all(|c| c.is_ascii_uppercase() || ('2'..='7').contains(&c)));
        let code = code_at(&secret, 1).expect("code");
        assert!(verify_code_at(Some(&secret), &code, 59.0, 1).is_some());
        let grouped = format_secret(RFC_SECRET);
        assert_eq!(grouped, "GEZD GNBV GY3T QOJQ GEZD GNBV GY3T QOJQ");
        assert!(verify_code_at(Some(&grouped), "287082", 59.0, 1).is_some());
        assert_eq!(
            provisioning_uri(RFC_SECRET, "owner"),
            "otpauth://totp/Vitals%3Aowner?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Vitals&algorithm=SHA1&digits=6&period=30"
        );
    }

    #[tokio::test]
    async fn enrolment_state_machine_and_clear() {
        let db = Db::connect_memory().await.expect("db");
        migrate(&db).await.expect("migrate");
        let mut conn = db.acquire().await.expect("conn");
        assert!(!get_state(&mut conn).await.unwrap().enabled());

        let secret = start_enrolment(&mut conn).await.unwrap();
        let raw = conn
            .query_one(
                "SELECT value FROM app_settings WHERE key = ?",
                vec![SqlVal::from(SETTINGS_KEY)],
            )
            .await
            .unwrap()
            .and_then(|row| row.json("value"))
            .expect("stored 2FA row");
        assert_eq!(raw["secret"], secret);
        assert_eq!(raw["confirmed"], false);
        let state = get_state(&mut conn).await.unwrap();
        assert!(state.pending());
        assert!(!state.enabled());
        assert_eq!(state.secret.as_deref(), Some(secret.as_str()));
        assert!(!confirm_enrolment(&mut conn, "000000").await.unwrap());

        let code = code_at(&secret, unix_now() / STEP_SECONDS).unwrap();
        assert!(confirm_enrolment(&mut conn, &code).await.unwrap());
        assert!(get_state(&mut conn).await.unwrap().enabled());
        assert!(!disable(&mut conn, "000000").await.unwrap());
        assert!(get_state(&mut conn).await.unwrap().enabled());
        let code = code_at(&secret, unix_now() / STEP_SECONDS).unwrap();
        assert!(disable(&mut conn, &code).await.unwrap());
        assert!(!get_state(&mut conn).await.unwrap().enabled());
    }

    #[tokio::test]
    async fn pending_enrolment_cancels_without_a_code_and_restart_replaces() {
        let db = Db::connect_memory().await.expect("db");
        migrate(&db).await.expect("migrate");
        let mut conn = db.acquire().await.expect("conn");
        let first = start_enrolment(&mut conn).await.unwrap();
        let second = start_enrolment(&mut conn).await.unwrap();
        assert_ne!(first, second);
        assert_eq!(get_state(&mut conn).await.unwrap().secret, Some(second));
        assert!(disable(&mut conn, "").await.unwrap());
        assert!(!get_state(&mut conn).await.unwrap().pending());
    }

    #[tokio::test]
    async fn corrupt_stored_value_reads_as_off() {
        let db = Db::connect_memory().await.expect("db");
        migrate(&db).await.expect("migrate");
        let mut conn = db.acquire().await.expect("conn");
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?, ?)",
            vec![
                SqlVal::from(SETTINGS_KEY),
                SqlVal::Json(serde_json::json!({"nope": true})),
            ],
        )
        .await
        .unwrap();
        let state = get_state(&mut conn).await.unwrap();
        assert!(!state.enabled());
        assert!(!state.pending());
    }

    #[tokio::test]
    async fn replay_step_can_only_be_spent_once() {
        let redis = RedisHandle::memory();
        let step = 58_000_000;
        assert!(consume_step(Some(&redis), step).await);
        assert!(!consume_step(Some(&redis), step).await);
        assert!(consume_step(Some(&redis), step + 1).await);
        assert!(consume_step(None, step).await);
    }

    /// Parse the single-path SVG emitted by [`qr_svg`] back into a module
    /// matrix and decode it with a real QR reader.
    fn decode_qr_svg(svg: &str) -> String {
        assert!(svg.contains("role=\"img\""), "missing role=img: {svg}");
        assert!(svg.contains("aria-label=\"QR code\""));
        assert!(svg.contains("width=\"185\" height=\"185\""));
        let view_box = svg
            .split("viewBox=\"0 0 ")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("viewBox");
        let mut dims = view_box.split_whitespace();
        let total: usize = dims.next().expect("viewBox width").parse().expect("width");
        assert_eq!(
            dims.next().and_then(|v| v.parse::<usize>().ok()),
            Some(total)
        );
        let path = svg
            .split("<path d=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("qr path");
        let mut dark = vec![vec![false; total]; total];
        for segment in path.split('M').skip(1) {
            let (xy, rest) = segment.split_once('h').expect("M x y h width");
            let mut coords = xy.split_whitespace();
            let x: usize = coords.next().expect("x").parse().expect("x");
            let y: usize = coords.next().expect("y").parse().expect("y");
            let run: usize = rest
                .split_once('v')
                .expect("h width v height")
                .0
                .parse()
                .expect("width");
            assert!(rest.contains("v1h-"), "module rect must be one row high");
            assert!(y < total, "module row out of bounds");
            for (px, cell) in dark[y].iter_mut().enumerate().skip(x).take(run) {
                assert!(!*cell, "overlapping module at {px},{y}");
                *cell = true;
            }
        }
        let scale = 4usize;
        let side = total * scale;
        let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(side, side, |x, y| {
            if dark[y / scale][x / scale] {
                0
            } else {
                255
            }
        });
        let grids = prepared.detect_grids();
        assert_eq!(grids.len(), 1, "expected exactly one QR grid");
        let (_meta, content) = grids[0].decode().expect("QR must decode");
        content
    }

    #[tokio::test]
    async fn confirm_and_disable_consume_replay_step() {
        let db = Db::connect_memory().await.expect("db");
        migrate(&db).await.expect("migrate");
        let mut conn = db.acquire().await.expect("conn");
        let redis = RedisHandle::memory();
        let secret = start_enrolment(&mut conn).await.unwrap();
        let step = unix_now() / STEP_SECONDS;
        let code = code_at(&secret, step).unwrap();
        assert!(
            confirm_enrolment_with_replay(&mut conn, Some(&redis), &code)
                .await
                .unwrap()
        );
        assert!(!consume_step(Some(&redis), step).await);
        assert!(!disable_with_replay(&mut conn, Some(&redis), &code)
            .await
            .unwrap());
        assert!(get_state(&mut conn).await.unwrap().enabled());
    }

    #[test]
    fn qr_svg_is_a_real_scannable_qr_for_the_provisioning_uri() {
        let uri = provisioning_uri(RFC_SECRET, "owner");
        let svg = qr_svg(&uri);
        assert_eq!(decode_qr_svg(&svg), uri);
        // Different secrets produce different symbols, not a static stub.
        let other_uri = provisioning_uri(&generate_secret(), "owner");
        let other_svg = qr_svg(&other_uri);
        assert_ne!(svg, other_svg);
        assert_eq!(decode_qr_svg(&other_svg), other_uri);
    }

    #[test]
    fn qr_svg_handles_unencodable_input_without_panicking() {
        let huge = "x".repeat(10_000);
        assert!(qr_svg(&huge).is_empty());
    }
}
