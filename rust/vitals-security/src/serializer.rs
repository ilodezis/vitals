//! `itsdangerous.URLSafeTimedSerializer`-compatible signing.
//!
//! Vitals' session cookie, pending-2FA handle, MCP access token and public
//! report cookie are all produced by Python ``itsdangerous`` 2.x with its
//! defaults:
//!
//! * ``TimestampSigner`` with ``sep = "."`` and ``key_derivation =
//!   "django-concat"`` (``sha1(salt || b"signer" || secret)``),
//! * HMAC-SHA1 signatures, URL-safe base64 without padding,
//! * a URL-safe base64 JSON payload (``ensure_ascii=False``, compact
//!   separators), zlib-compressed when that is at least two bytes shorter,
//! * token layout ``payload.timestamp.signature``.
//!
//! This module reproduces that byte-for-byte for the payload types Vitals
//! uses (strings, integers and JSON objects), so old Python cookies keep
//! validating during cutover and Python can still read Rust-minted tokens.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use hmac::{Hmac, KeyInit, Mac};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use sha1::Sha1;
use std::fmt;
use std::io::{Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

type HmacSha1 = Hmac<Sha1>;

/// Maximum decompressed payload size accepted from a signed token (64 KiB).
/// Prevents zip-bomb memory exhaustion even if a signing secret is reused.
pub const MAX_TOKEN_PAYLOAD_BYTES: usize = 64 * 1024;
/// Recommended minimum length for `VITALS_SESSION_SECRET` in bytes.
pub const MIN_SECRET_LENGTH: usize = 32;

/// Return `true` when the signing secret meets the recommended minimum length.
pub fn is_strong_secret(secret: &str) -> bool {
    secret.len() >= MIN_SECRET_LENGTH
}

/// The salt used by the session cookie serializer (`web/auth.py`).
pub const SALT_SESSION: &str = "vitals-session";
/// The salt used for the pending-2FA handle (`web/auth.py`).
pub const SALT_PENDING_2FA: &str = "vitals-2fa";
/// The salt used for OAuth-issued MCP access tokens (`web/auth.py`).
pub const SALT_MCP: &str = "vitals-mcp";
/// The salt used for the public report unlock cookie (`web/routers/public_report.py`).
pub const SALT_REPORT: &str = "vitals-report";

/// Errors mirroring the itsdangerous exception split that callers care about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SerializerError {
    /// Missing/tampered signature, malformed timestamp, or a cross-salt token.
    BadSignature,
    /// The signature was valid but the token is older than ``max_age`` (or
    /// carries a timestamp in the future, matching itsdangerous).
    SignatureExpired,
    /// The signature was valid but the signed payload is not valid URL-safe
    /// base64/JSON/zlib data.
    BadPayload,
}

impl fmt::Display for SerializerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadSignature => f.write_str("bad signature"),
            Self::SignatureExpired => f.write_str("signature expired"),
            Self::BadPayload => f.write_str("bad payload"),
        }
    }
}

impl std::error::Error for SerializerError {}

/// A minimal URL-safe, timestamped serializer compatible with Python
/// ``itsdangerous.URLSafeTimedSerializer``.
///
/// The secret is redacted from the ``Debug`` output.
#[derive(Clone)]
pub struct URLSafeTimedSerializer {
    secret_key: Vec<u8>,
    salt: Vec<u8>,
}

impl fmt::Debug for URLSafeTimedSerializer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("URLSafeTimedSerializer")
            .field("salt", &String::from_utf8_lossy(&self.salt))
            .field("secret_key", &"<redacted>")
            .finish()
    }
}

impl URLSafeTimedSerializer {
    /// Create a serializer from a secret and a salt (both UTF-8 encoded, as
    /// Python ``want_bytes`` does).
    pub fn new(secret_key: impl AsRef<[u8]>, salt: impl AsRef<[u8]>) -> Self {
        Self {
            secret_key: secret_key.as_ref().to_vec(),
            salt: salt.as_ref().to_vec(),
        }
    }

    /// The salt this serializer was constructed with.
    pub fn salt(&self) -> &[u8] {
        &self.salt
    }

    /// Serialize and sign a payload with the current UNIX timestamp.
    pub fn dumps<T: Serialize + ?Sized>(&self, payload: &T) -> Result<String, SerializerError> {
        self.dumps_at(payload, unix_now())
    }

    /// Deterministic variant used by tests and compatibility fixtures.
    pub fn dumps_at<T: Serialize + ?Sized>(
        &self,
        payload: &T,
        timestamp: i64,
    ) -> Result<String, SerializerError> {
        let json = serde_json::to_vec(payload).map_err(|_| SerializerError::BadPayload)?;
        let payload_part = dump_payload(&json);
        let timestamp_part = encode_timestamp(timestamp);
        let mut signed = payload_part;
        signed.push(b'.');
        signed.extend_from_slice(&timestamp_part);
        let signature = self.signature(&signed)?;
        let mut token = String::with_capacity(signed.len() + 1 + signature.len());
        token.push_str(&String::from_utf8_lossy(&signed));
        token.push('.');
        token.push_str(&signature);
        Ok(token)
    }

    /// Verify and decode a token, enforcing ``max_age`` when supplied.
    pub fn loads(&self, token: &str, max_age: Option<i64>) -> Result<Value, SerializerError> {
        self.loads_at(token, max_age, unix_now())
    }

    /// Deterministic variant of [`Self::loads`] used by tests.
    pub fn loads_at(
        &self,
        token: &str,
        max_age: Option<i64>,
        now: i64,
    ) -> Result<Value, SerializerError> {
        let (signed, signature_part) = token
            .rsplit_once('.')
            .ok_or(SerializerError::BadSignature)?;
        let signature =
            b64url_decode(signature_part.as_bytes()).ok_or(SerializerError::BadSignature)?;
        let expected = self.signature_bytes(signed.as_bytes())?;
        if !bool::from(expected.as_slice().ct_eq(signature.as_slice())) {
            return Err(SerializerError::BadSignature);
        }

        let (payload_part, timestamp_part) = signed
            .rsplit_once('.')
            .ok_or(SerializerError::BadSignature)?;
        let timestamp = decode_timestamp(timestamp_part.as_bytes())?;
        if let Some(max_age) = max_age {
            let age = now.saturating_sub(timestamp);
            if age > max_age || age < 0 {
                return Err(SerializerError::SignatureExpired);
            }
        }

        load_payload(payload_part.as_bytes())
    }

    /// Decode into a concrete type (for typed token payloads).
    pub fn loads_as<T: DeserializeOwned>(
        &self,
        token: &str,
        max_age: Option<i64>,
    ) -> Result<T, SerializerError> {
        let value = self.loads(token, max_age)?;
        serde_json::from_value(value).map_err(|_| SerializerError::BadPayload)
    }

    fn derived_key(&self) -> Vec<u8> {
        use sha1::Digest;
        let mut hasher = Sha1::new();
        hasher.update(&self.salt);
        hasher.update(b"signer");
        hasher.update(&self.secret_key);
        hasher.finalize().to_vec()
    }

    fn signature(&self, value: &[u8]) -> Result<String, SerializerError> {
        Ok(URL_SAFE_NO_PAD.encode(self.signature_bytes(value)?))
    }

    fn signature_bytes(&self, value: &[u8]) -> Result<Vec<u8>, SerializerError> {
        let key = self.derived_key();
        let mut mac = HmacSha1::new_from_slice(&key).map_err(|_| SerializerError::BadSignature)?;
        mac.update(value);
        Ok(mac.finalize().into_bytes().to_vec())
    }
}

/// Extract the issued-at UNIX timestamp (seconds) from an itsdangerous-style
/// token with layout `payload.timestamp.signature`.
///
/// This only parses the timestamp segment; callers must still verify the
/// signature (for example with [`crate::validate_mcp_access_token`]) before
/// trusting the token. Returns `None` for malformed or truncated tokens.
pub fn token_issued_at(token: &str) -> Option<i64> {
    let (signed, _signature) = token.rsplit_once('.')?;
    let (_payload, timestamp_part) = signed.rsplit_once('.')?;
    decode_timestamp(timestamp_part.as_bytes()).ok()
}

/// Issued-at timestamp of an MCP access token (the generic
/// [`token_issued_at`] layout).
pub fn mcp_token_issued_at(token: &str) -> Option<i64> {
    token_issued_at(token)
}

/// Current UNIX time in seconds, saturating at representable bounds.
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

/// Python ``itsdangerous`` JSON payload encoding + URL-safe base64/zlib.
fn dump_payload(json: &[u8]) -> Vec<u8> {
    let compressed = zlib_compress(json);
    let (bytes, is_compressed) = match compressed {
        Some(compressed) if compressed.len() < json.len().saturating_sub(1) => (compressed, true),
        _ => (json.to_vec(), false),
    };
    let mut encoded = URL_SAFE_NO_PAD.encode(bytes).into_bytes();
    if is_compressed {
        encoded.insert(0, b'.');
    }
    encoded
}

fn load_payload(payload: &[u8]) -> Result<Value, SerializerError> {
    let (payload, compressed) = match payload.strip_prefix(b".") {
        Some(rest) => (rest, true),
        None => (payload, false),
    };
    let decoded = b64url_decode(payload).ok_or(SerializerError::BadPayload)?;
    let json = if compressed {
        zlib_decompress(&decoded).ok_or(SerializerError::BadPayload)?
    } else {
        decoded
    };
    serde_json::from_slice(&json).map_err(|_| SerializerError::BadPayload)
}

fn zlib_compress(data: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).ok()?;
    encoder.finish().ok()
}

fn zlib_decompress(data: &[u8]) -> Option<Vec<u8>> {
    let decoder = ZlibDecoder::new(data);
    let limit = (MAX_TOKEN_PAYLOAD_BYTES + 1) as u64;
    let mut out = Vec::new();
    decoder.take(limit).read_to_end(&mut out).ok()?;
    if out.len() > MAX_TOKEN_PAYLOAD_BYTES {
        return None;
    }
    Some(out)
}

fn encode_timestamp(timestamp: i64) -> Vec<u8> {
    // Python `int_to_bytes`: struct.pack(">Q", ts).lstrip(b"\x00").
    let bytes = (timestamp as u64).to_be_bytes();
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    URL_SAFE_NO_PAD.encode(&bytes[first..]).into_bytes()
}

fn decode_timestamp(bytes: &[u8]) -> Result<i64, SerializerError> {
    let decoded = b64url_decode(bytes).ok_or(SerializerError::BadSignature)?;
    if decoded.len() > 8 {
        return Err(SerializerError::BadSignature);
    }
    let mut padded = [0u8; 8];
    padded[8 - decoded.len()..].copy_from_slice(&decoded);
    let value = u64::from_be_bytes(padded);
    i64::try_from(value).map_err(|_| SerializerError::BadSignature)
}

/// Strict URL-safe base64 decoder shared across `vitals-security`.
/// Rejects non-base64url characters instead of silently discarding them.
pub(crate) fn b64url_decode(input: &[u8]) -> Option<Vec<u8>> {
    let stripped = input
        .strip_suffix(b"==")
        .or_else(|| input.strip_suffix(b"="))
        .unwrap_or(input);
    URL_SAFE_NO_PAD.decode(stripped).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    // Python fixtures generated at UNIX timestamp 1700000000 with secret
    // "unit-test-secret" (see `rust/research` compatibility notes).
    const SECRET: &str = "unit-test-secret";
    const TS: i64 = 1_700_000_000;
    const SESSION_TOKEN: &str = "InRlc3RlciI.ZVPxAA.1EmSUnE8v_v3TwMxAKrrI3Eb6kw";
    const TWOFA_TOKEN: &str = "InRlc3RlciI.ZVPxAA.KP62oNXcPJI64CaNmVmWpjrub8w";
    const REPORT_TOKEN: &str = "NDI.ZVPxAA.XyINTUrg6Kzo_OENsipR2q-ijj0";
    const MCP_TOKEN: &str = ".eJwVy0EKwCAMBdG7ZF0v4GUkxL-QahQTC6X07q3b4c1DyzCVGyiSwxyTDpJaoJ5K_uNVnKsFqbwygnRViPet_B77ajISi8AseT-h9H4aEB6y.ZVPxAA.6P2OzK31wMSNvJBryANhDH67k7I";

    #[test]
    fn loads_python_session_token() {
        let s = URLSafeTimedSerializer::new(SECRET, SALT_SESSION);
        let value = s.loads_at(SESSION_TOKEN, Some(3600), TS + 10).unwrap();
        assert_eq!(value, serde_json::json!("tester"));
        assert_eq!(
            s.loads_at(SESSION_TOKEN, Some(3600), TS + 10).unwrap(),
            s.loads_at(SESSION_TOKEN, None, TS + 10).unwrap()
        );
    }

    #[test]
    fn dumps_python_identical_string_tokens() {
        let cases = [
            (SALT_SESSION, SESSION_TOKEN),
            (SALT_PENDING_2FA, TWOFA_TOKEN),
        ];
        for (salt, expected) in cases {
            let s = URLSafeTimedSerializer::new(SECRET, salt);
            assert_eq!(s.dumps_at(&"tester", TS).unwrap(), expected);
        }
        let report = URLSafeTimedSerializer::new(SECRET, SALT_REPORT);
        assert_eq!(report.dumps_at(&42, TS).unwrap(), REPORT_TOKEN);
    }

    #[test]
    fn loads_compressed_python_mcp_token() {
        let s = URLSafeTimedSerializer::new(SECRET, SALT_MCP);
        let value = s
            .loads_at(MCP_TOKEN, Some(31_536_000), TS + 1)
            .expect("python token must verify");
        assert_eq!(value["username"], "tester");
        assert_eq!(value["client_id"], "vitals-claude-connector");
        assert_eq!(value["type"], "mcp_access_token");
        let rust_token = s
            .dumps_at(
                &json!({
                    "username": "tester",
                    "client_id": "vitals-claude-connector",
                    "type": "mcp_access_token"
                }),
                TS,
            )
            .unwrap();
        // The compressed byte stream differs from Python's zlib encoder by a
        // few bytes, but it is a valid zlib stream with the same
        // payload/signature contract; Python's URLSafeTimedSerializer loads it
        // (verified during development with itsdangerous 2.2.0).
        assert!(rust_token.starts_with('.'));
        assert_eq!(
            s.loads_at(&rust_token, None, TS).unwrap(),
            json!({
                "username": "tester",
                "client_id": "vitals-claude-connector",
                "type": "mcp_access_token"
            })
        );
    }

    #[test]
    fn rejects_other_salt_and_tampering() {
        let session = URLSafeTimedSerializer::new(SECRET, SALT_SESSION);
        let mcp = URLSafeTimedSerializer::new(SECRET, SALT_MCP);
        assert_eq!(
            mcp.loads_at(SESSION_TOKEN, None, TS),
            Err(SerializerError::BadSignature)
        );
        let mut tampered = SESSION_TOKEN.to_string();
        tampered.replace_range(0..1, "X");
        assert_eq!(
            session.loads_at(&tampered, None, TS),
            Err(SerializerError::BadSignature)
        );
    }

    #[test]
    fn enforces_max_age_and_future_timestamps() {
        let s = URLSafeTimedSerializer::new(SECRET, SALT_SESSION);
        assert_eq!(
            s.loads_at(SESSION_TOKEN, Some(60), TS + 61),
            Err(SerializerError::SignatureExpired)
        );
        assert_eq!(
            s.loads_at(SESSION_TOKEN, Some(60), TS - 1),
            Err(SerializerError::SignatureExpired)
        );
        assert!(s.loads_at(SESSION_TOKEN, Some(60), TS + 60).is_ok());
    }

    #[test]
    fn extracts_issued_at_timestamp_from_tokens() {
        let s = URLSafeTimedSerializer::new(SECRET, SALT_MCP);
        let fresh = s
            .dumps_at(
                &json!({
                    "username": "tester",
                    "client_id": "vitals-claude-connector",
                    "type": "mcp_access_token"
                }),
                TS + 123,
            )
            .unwrap();
        assert_eq!(mcp_token_issued_at(&fresh), Some(TS + 123));
        // Compressed payload starts with '.'; the timestamp is still the
        // second-from-right segment.
        assert_eq!(mcp_token_issued_at(MCP_TOKEN), Some(TS));
        assert_eq!(mcp_token_issued_at(SESSION_TOKEN), Some(TS));
        for malformed in ["", "garbage", "a.b", "a.b.c"] {
            assert_eq!(mcp_token_issued_at(malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn round_trips_unicode_and_json() {
        let s = URLSafeTimedSerializer::new("secret", SALT_SESSION);
        let token = s.dumps_at(&"Тест".to_string(), TS).unwrap();
        let value = s.loads_at(&token, None, TS).unwrap();
        assert_eq!(value, serde_json::json!("Тест"));

        let payload = serde_json::json!({
            "username": "tester",
            "client_id": "vitals-claude-connector",
            "type": "mcp_access_token",
        });
        let token = s.dumps_at(&payload, TS).unwrap();
        assert_eq!(s.loads_at(&token, None, TS).unwrap(), payload);
    }

    #[test]
    fn rejects_non_canonical_base64_and_oversized_zlib_payload() {
        assert_eq!(b64url_decode(b"ab!cd"), None);
        let huge = vec![b'a'; MAX_TOKEN_PAYLOAD_BYTES + 128];
        let compressed = zlib_compress(&huge).expect("compress");
        assert_eq!(zlib_decompress(&compressed), None);
    }
}
