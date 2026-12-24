//! Security primitives shared by the Rust rewrite of Vitals.
//!
//! * [`serializer`] — Python `itsdangerous.URLSafeTimedSerializer`-compatible
//!   signed tokens (byte-compatible with itsdangerous 2.x defaults).
//! * [`passwords`] — bcrypt hashing/verification with Python's 72-byte UTF-8
//!   truncation and test/production rounds.
//! * [`twofa_service`] — RFC 6238 TOTP state, verification and replay store.
//! * [`passkey_service`] — WebAuthn relying party, options, verification,
//!   credential storage and Redis ceremonies.
//!
//! The top-level session/token helpers mirror `web/auth.py` and
//! `web/routers/oauth.py` so the web crate does not re-implement token
//! formatting by hand.

pub mod passkey_service;
pub mod passwords;
pub mod serializer;
pub mod twofa_service;

pub use passkey_service::{
    authentication_options, ceremony_key, credential_id_text, delete_passkey,
    finish_authentication, finish_registration, get_user_handle, list_passkeys, peek_user_handle,
    registration_options, relying_party, rename_passkey, start_ceremony, take_ceremony,
    user_handle_text, Passkey, PasskeyError, RelyingParty, CEREMONY_TTL, LOGIN, NAME_MAX, REGISTER,
    RP_NAME, USER_HANDLE_KEY,
};
pub use passwords::{
    bcrypt_rounds, encode_password, hash_password, hash_password_async, hash_password_with_cost,
    verify_password, verify_password_async, verify_password_dummy, verify_password_dummy_async,
    BCRYPT_MAX_BYTES, BCRYPT_ROUNDS, BCRYPT_TEST_ROUNDS,
};
pub use serializer::{
    is_strong_secret, mcp_token_issued_at, token_issued_at, unix_now, SerializerError,
    URLSafeTimedSerializer, MAX_TOKEN_PAYLOAD_BYTES, MIN_SECRET_LENGTH, SALT_MCP, SALT_PENDING_2FA,
    SALT_REPORT, SALT_SESSION,
};
pub use twofa_service::{
    code_at, confirm_enrolment, confirm_enrolment_with_replay, consume_step, disable,
    disable_with_replay, enable, format_secret, generate_secret, get_state, provisioning_uri,
    qr_svg, start_enrolment, verify_code, verify_code_at, TwoFAState, DIGITS, ISSUER,
    REPLAY_TTL_SECONDS, SECRET_BYTES, SETTINGS_KEY, STEP_SECONDS, VALID_WINDOW,
};
pub use vitals_core::config::{
    DEFAULT_SESSION_TTL, PASSKEY_CEREMONY_COOKIE, PASSKEY_CEREMONY_TTL, PENDING_2FA_COOKIE,
    PENDING_2FA_TTL, SESSION_COOKIE,
};

use serde_json::{Map, Value};
use subtle::ConstantTimeEq;

/// MCP OAuth access-token lifetime (1 year), matching `/oauth/token`.
pub const MCP_ACCESS_TOKEN_TTL: i64 = 31_536_000;
/// Public report unlock cookie lifetime (6 hours), matching `public_report.py`.
pub const REPORT_ACCESS_TTL: i64 = 6 * 3600;

/// Create a session token (salt `vitals-session`, bare username payload).
pub fn create_session(secret: &str, username: &str) -> Result<String, SerializerError> {
    URLSafeTimedSerializer::new(secret, SALT_SESSION).dumps(username)
}

/// Read a session token (salt `vitals-session`) with the configured TTL.
///
/// Returns `None` for missing/expired/tampered tokens and for non-string
/// payloads (an MCP access token presented as a session cookie).
pub fn read_session(secret: &str, token: Option<&str>, max_age: i64) -> Option<String> {
    let token = token.filter(|token| !token.is_empty())?;
    URLSafeTimedSerializer::new(secret, SALT_SESSION)
        .loads(token, Some(max_age))
        .ok()?
        .as_str()
        .map(ToString::to_string)
}

/// Create the short-lived pending-2FA handle (salt `vitals-2fa`).
pub fn create_pending_2fa(secret: &str, username: &str) -> Result<String, SerializerError> {
    URLSafeTimedSerializer::new(secret, SALT_PENDING_2FA).dumps(username)
}

/// Read a pending-2FA handle using the 300-second Python TTL.
pub fn read_pending_2fa(secret: &str, token: Option<&str>) -> Option<String> {
    let token = token.filter(|token| !token.is_empty())?;
    URLSafeTimedSerializer::new(secret, SALT_PENDING_2FA)
        .loads(token, Some(PENDING_2FA_TTL))
        .ok()?
        .as_str()
        .map(ToString::to_string)
}

/// Create an MCP OAuth access token with Python's exact payload keys:
/// `{username, client_id, type: "mcp_access_token"}` (insertion order preserved).
pub fn create_mcp_access_token(
    secret: &str,
    username: &str,
    client_id: &str,
) -> Result<String, SerializerError> {
    let mut payload = Map::new();
    payload.insert("username".to_string(), Value::String(username.to_string()));
    payload.insert(
        "client_id".to_string(),
        Value::String(client_id.to_string()),
    );
    payload.insert(
        "type".to_string(),
        Value::String("mcp_access_token".to_string()),
    );
    URLSafeTimedSerializer::new(secret, SALT_MCP).dumps(&Value::Object(payload))
}

/// A decoded MCP OAuth access token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpAccessToken {
    /// Username the OAuth flow authorized (Python includes it in the payload).
    pub username: String,
    /// OAuth client id (`cfg.mcp_client_id`).
    pub client_id: String,
    /// The `type` field, always `"mcp_access_token"`.
    pub token_type: String,
}

/// Read an MCP access token, enforcing `max_age`, the dedicated salt and the
/// `{"type": "mcp_access_token", "client_id": ...}` payload shape.
pub fn read_mcp_access_token(
    secret: &str,
    token: Option<&str>,
    max_age: i64,
) -> Option<McpAccessToken> {
    let token = token.filter(|token| !token.is_empty())?;
    let value = URLSafeTimedSerializer::new(secret, SALT_MCP)
        .loads(token, Some(max_age))
        .ok()?;
    let object = value.as_object()?;
    let token_type = object.get("type")?.as_str()?;
    if token_type != "mcp_access_token" {
        return None;
    }
    Some(McpAccessToken {
        username: object
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        client_id: object.get("client_id")?.as_str()?.to_string(),
        token_type: token_type.to_string(),
    })
}

/// Read an MCP access token with the standard one-year lifetime.
pub fn read_mcp_token(secret: &str, token: Option<&str>) -> Option<McpAccessToken> {
    read_mcp_access_token(secret, token, MCP_ACCESS_TOKEN_TTL)
}

/// Read and validate an MCP access token for a specific OAuth client id.
///
/// The client-id comparison is constant-time, mirroring the Python middleware.
pub fn validate_mcp_access_token(
    secret: &str,
    token: Option<&str>,
    expected_client_id: &str,
    max_age: i64,
) -> Option<McpAccessToken> {
    let token = read_mcp_access_token(secret, token, max_age)?;
    if constant_time_eq_str(&token.client_id, expected_client_id) {
        Some(token)
    } else {
        None
    }
}

/// Create the public report unlock token (salt `vitals-report`, integer id).
pub fn create_report_token(secret: &str, report_id: i64) -> Result<String, SerializerError> {
    URLSafeTimedSerializer::new(secret, SALT_REPORT).dumps(&report_id)
}

/// Read a public report unlock token; returns the report id it grants access
/// to. The id is inside the signature, so one report's cookie opens no other.
pub fn read_report_token(secret: &str, token: Option<&str>, max_age: i64) -> Option<i64> {
    let token = token.filter(|token| !token.is_empty())?;
    URLSafeTimedSerializer::new(secret, SALT_REPORT)
        .loads(token, Some(max_age))
        .ok()?
        .as_i64()
}

/// Confine a post-login redirect to a local path (open-redirect guard).
///
/// Accepts only a value beginning with a single `/` with no scheme/host and
/// no backslash (browsers normalise `\` to `/`, turning `/\evil.com` into a
/// protocol-relative off-site redirect). Everything else falls back to `/`,
/// matching `web/auth.py::safe_next`.
pub fn safe_next(next: Option<&str>) -> String {
    let Some(next) = next else {
        return "/".to_string();
    };
    if next.is_empty()
        || !next.starts_with('/')
        || next.starts_with("//")
        || next.contains('\\')
        || next.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return "/".to_string();
    }
    let candidate = format!("https://vitals.invalid{next}");
    match url::Url::parse(&candidate) {
        Ok(url)
            if url.scheme() == "https"
                && url.host_str() == Some("vitals.invalid")
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none() =>
        {
            next.to_string()
        }
        _ => "/".to_string(),
    }
}

/// Constant-time byte-slice equality. Different lengths return false without
/// touching the contents.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    bool::from(left.ct_eq(right))
}

/// Constant-time UTF-8 string equality (same semantics as `secrets.compare_digest`).
pub fn constant_time_eq_str(left: &str, right: &str) -> bool {
    constant_time_eq(left.as_bytes(), right.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "unit-test-secret";

    #[test]
    fn session_token_round_trip_and_cross_salt_rejection() {
        let token = create_session(SECRET, "tester").unwrap();
        assert_eq!(
            read_session(SECRET, Some(&token), DEFAULT_SESSION_TTL).as_deref(),
            Some("tester")
        );
        assert_eq!(read_session(SECRET, None, DEFAULT_SESSION_TTL), None);
        // An MCP token must not authenticate as a session cookie.
        let mcp = create_mcp_access_token(SECRET, "tester", "vitals-claude-connector").unwrap();
        assert_eq!(read_session(SECRET, Some(&mcp), DEFAULT_SESSION_TTL), None);
        assert_eq!(read_mcp_token(SECRET, Some(&token)), None);
    }

    #[test]
    fn pending_twofa_handle_round_trip() {
        let token = create_pending_2fa(SECRET, "tester").unwrap();
        assert_eq!(
            read_pending_2fa(SECRET, Some(&token)).as_deref(),
            Some("tester")
        );
        assert_eq!(read_pending_2fa(SECRET, None), None);
    }

    #[test]
    fn mcp_token_payload_and_client_validation() {
        let token = create_mcp_access_token(SECRET, "tester", "vitals-claude-connector").unwrap();
        let parsed = validate_mcp_access_token(
            SECRET,
            Some(&token),
            "vitals-claude-connector",
            MCP_ACCESS_TOKEN_TTL,
        )
        .expect("valid token");
        assert_eq!(parsed.username, "tester");
        assert_eq!(parsed.client_id, "vitals-claude-connector");
        assert_eq!(parsed.token_type, "mcp_access_token");
        assert!(validate_mcp_access_token(
            SECRET,
            Some(&token),
            "another-client",
            MCP_ACCESS_TOKEN_TTL
        )
        .is_none());
    }

    #[test]
    fn report_token_is_bound_to_one_report() {
        let token = create_report_token(SECRET, 42).unwrap();
        assert_eq!(
            read_report_token(SECRET, Some(&token), REPORT_ACCESS_TTL),
            Some(42)
        );
        // A different report id inside the signature does not validate.
        let other = create_report_token(SECRET, 43).unwrap();
        assert_eq!(
            read_report_token(SECRET, Some(&other), REPORT_ACCESS_TTL),
            Some(43)
        );
    }

    #[test]
    fn safe_next_rejects_offsite_targets() {
        assert_eq!(safe_next(Some("/weight")), "/weight");
        assert_eq!(safe_next(Some("/glp1?tab=1")), "/glp1?tab=1");
        for value in [
            "//evil.com",
            "/\\evil.com",
            "https://evil.com",
            "http://evil.com",
            "/\t/evil.com",
            "/\r\n/evil.com",
            "/weight\n",
            "",
        ] {
            assert_eq!(safe_next(Some(value)), "/", "{value:?}");
        }
        assert_eq!(safe_next(None), "/");
    }

    #[test]
    fn constant_time_comparisons() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq_str("vitals", "vitals"));
        assert!(!constant_time_eq_str("vitals", "vitalz"));
    }
}
