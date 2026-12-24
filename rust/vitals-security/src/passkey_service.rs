//! Passkeys / WebAuthn, ported from `vitals/services/passkey_service.py`.
//!
//! The storage format matches Python's ``passkeys`` table:
//!
//! * `credential_id` and `public_key` are binary columns (`SqlVal::Bytes` /
//!   `row.bytes`; the dynamic DB layer exposes BYTEA/BLOB as base64 text),
//! * `public_key` is the raw COSE CBOR key bytes py_webauthn stores,
//! * `transports` is a JSON array of strings,
//! * `sign_count`, `backed_up`, `name`, `aaguid`, `last_used_at` are updated
//!   after a successful assertion.
//!
//! Verification is done by `webauthn-rs-core` 0.6 (the pure-Rust engine used
//! by webauthn-rs), configured exactly like the Python layer: attestation
//! ``none``, UV required, no allow-list for sign-in (discoverable credentials),
//! and exact origin/RP checks. Options JSON is emitted in py_webauthn's flat
//! shape so `server-pages.js` can pass it straight to
//! `navigator.credentials.get({publicKey: options})`.
//!
//! Challenges live in Redis as `passkey:ceremony:{id}` with
//! `{"kind": "...", "challenge": "<base64url>"}` for 300 seconds and are
//! single-use. Redis failures fail **closed** (passkeys are unavailable; the
//! password form still works).

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jiff::civil::DateTime;
use rand::Rng;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::time::Duration;
use url::{Host, Url};
use vitals_core::db::{Conn, DbRowHelpers, SqlVal};
use vitals_core::timeutils::{db_now, now_local};
use vitals_runtime::RedisHandle;
use webauthn_rs_core::proto::{
    AttestationFormat, AuthenticationState, AuthenticatorTransport, COSEAlgorithm, COSEKey,
    Credential, ParsedAttestation, PublicKeyCredential, RegisterPublicKeyCredential,
    RegisteredExtensions, RegistrationState, UserVerificationPolicy,
};
use webauthn_rs_core::WebauthnCore;

/// `app_settings` key holding the WebAuthn user handle (base64url string).
pub const USER_HANDLE_KEY: &str = "passkey_user_handle";
/// Relying-party display name.
pub const RP_NAME: &str = "Vitals";
/// Challenge / ceremony lifetime in seconds.
pub const CEREMONY_TTL: u64 = 300;
/// Passkey display-name limit (Python `NAME_MAX`).
pub const NAME_MAX: usize = 64;
/// Redis ceremony kind for sign-in.
pub const LOGIN: &str = "login";
/// Redis ceremony kind for registration.
pub const REGISTER: &str = "register";

const USER_HANDLE_BYTES: usize = 32;
// webauthn-rs-core 0.6 can parse EdDSA keys but rejects their signatures.
// Use one list for both the browser's options and registration verification.
const REGISTRATION_ALGORITHMS: [COSEAlgorithm; 2] = [COSEAlgorithm::ES256, COSEAlgorithm::RS256];
const VALID_TRANSPORTS: &[&str] = &[
    "usb",
    "nfc",
    "ble",
    "smart-card",
    "internal",
    "cable",
    "hybrid",
];

/// A validated relying party: RP ID is the host, origin has no trailing slash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelyingParty {
    /// WebAuthn RP ID (hostname, never an IP address).
    pub rp_id: String,
    /// Exact browser origin, e.g. `https://vitals.example.com:8443`.
    pub origin: String,
}

/// A ceremony that must not complete. Codes match the Python service:
/// `invalid`, `already_registered`, `unknown_credential`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasskeyError {
    /// The credential, challenge, origin, RP, UV flag or signature was bad.
    Invalid,
    /// The credential ID is already stored.
    AlreadyRegistered,
    /// No stored passkey has the assertion's credential ID.
    UnknownCredential,
    /// A database/storage error (web layer should answer 500, not 400).
    Internal(String),
}

impl PasskeyError {
    /// The Python-compatible client error code (internal errors map to
    /// `invalid`; check [`Self::is_internal`] first if status matters).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid | Self::Internal(_) => "invalid",
            Self::AlreadyRegistered => "already_registered",
            Self::UnknownCredential => "unknown_credential",
        }
    }

    /// True for storage failures, which should not be reported as a bad
    /// browser credential.
    pub fn is_internal(&self) -> bool {
        matches!(self, Self::Internal(_))
    }
}

impl std::fmt::Display for PasskeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => f.write_str("invalid"),
            Self::AlreadyRegistered => f.write_str("already_registered"),
            Self::UnknownCredential => f.write_str("unknown_credential"),
            Self::Internal(message) => write!(f, "internal passkey error: {message}"),
        }
    }
}

impl std::error::Error for PasskeyError {}

impl From<vitals_core::CoreError> for PasskeyError {
    fn from(error: vitals_core::CoreError) -> Self {
        Self::Internal(error.to_string())
    }
}

/// A stored passkey row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passkey {
    /// Database primary key.
    pub id: i64,
    /// Authenticator credential ID (binary in the DB; base64url to clients).
    pub credential_id: Vec<u8>,
    /// Raw COSE public key bytes, as py_webauthn stores them.
    pub public_key: Vec<u8>,
    /// Signature counter as reported by the authenticator.
    pub sign_count: i64,
    /// Browser transport hints (`usb`, `nfc`, `internal`, `hybrid`, ...).
    pub transports: Vec<String>,
    /// Authenticator AAGUID as a hyphenated lowercase UUID string.
    pub aaguid: String,
    /// Backup state (WebAuthn BS flag) at registration/last use.
    pub backed_up: bool,
    /// Owner-visible display name (trimmed, max 64 characters).
    pub name: String,
    /// Last successful assertion, local naive time.
    pub last_used_at: Option<DateTime>,
    /// Row creation time.
    pub created_at: Option<DateTime>,
    /// Row update time.
    pub updated_at: Option<DateTime>,
}

/// Parse `VITALS_PUBLIC_ORIGIN` into the relying party, or `None` when
/// passkeys cannot work.
///
/// Accepts a bare https origin, or `http://localhost[:port]` (the only
/// plain-http secure context). Rejects credentials, paths, queries, fragments,
/// IP literals, IPv6 and non-secure hosts.
pub fn relying_party(public_origin: Option<&str>) -> Option<RelyingParty> {
    let raw = public_origin.unwrap_or("").trim().trim_end_matches('/');
    if raw.is_empty() {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    if url.path() != "/" {
        return None;
    }
    let scheme = url.scheme();
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let host = match url.host()? {
        Host::Domain(host) => host.to_ascii_lowercase(),
        // Browsers refuse IP addresses as RP IDs.
        Host::Ipv4(_) | Host::Ipv6(_) => return None,
    };
    if host.is_empty() || host.contains(':') {
        return None;
    }
    let without_dots = host.replace('.', "");
    if !without_dots.is_empty() && without_dots.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if scheme == "http" && host != "localhost" {
        return None;
    }

    let mut origin = format!("{scheme}://{host}");
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Some(RelyingParty {
        rp_id: host,
        origin,
    })
}

/// The owner's stable WebAuthn user handle, if one has been minted.
pub async fn peek_user_handle(conn: &mut Conn) -> Result<Option<Vec<u8>>, PasskeyError> {
    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            vec![SqlVal::from(USER_HANDLE_KEY)],
        )
        .await
        .map_err(PasskeyError::from)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let value = row
        .json("value")
        .or_else(|| row.opt_str("value").map(Value::String));
    let Some(Value::String(text)) = value else {
        return Ok(None);
    };
    Ok(b64url_decode(&text).filter(|bytes| !bytes.is_empty()))
}

/// The owner's WebAuthn user handle, minted once on first use (32 random
/// bytes). Stored in `app_settings` key `passkey_user_handle` as base64url.
pub async fn get_user_handle(conn: &mut Conn) -> Result<Vec<u8>, PasskeyError> {
    if let Some(handle) = peek_user_handle(conn).await? {
        return Ok(handle);
    }
    let mut handle = [0u8; USER_HANDLE_BYTES];
    rand::rng().fill_bytes(&mut handle);
    let text = b64url_encode(&handle);
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES (?, ?) \
         ON CONFLICT (key) DO NOTHING",
        vec![
            SqlVal::from(USER_HANDLE_KEY),
            SqlVal::Json(Value::String(text)),
        ],
    )
    .await
    .map_err(PasskeyError::from)?;
    // Re-read so concurrent first registrations converge on the winning handle.
    if let Some(existing) = peek_user_handle(conn).await? {
        return Ok(existing);
    }
    Ok(handle.to_vec())
}

/// All registered passkeys, oldest first (`created_at`, then `id`).
pub async fn list_passkeys(conn: &mut Conn) -> Result<Vec<Passkey>, PasskeyError> {
    let rows = conn
        .query_all("SELECT * FROM passkeys ORDER BY created_at, id", Vec::new())
        .await
        .map_err(PasskeyError::from)?;
    Ok(rows.iter().filter_map(row_to_passkey).collect())
}

/// Delete a passkey by database id. Returns false when it did not exist.
pub async fn delete_passkey(conn: &mut Conn, passkey_id: i64) -> Result<bool, PasskeyError> {
    let affected = conn
        .execute(
            "DELETE FROM passkeys WHERE id = ?",
            vec![SqlVal::from(passkey_id)],
        )
        .await
        .map_err(PasskeyError::from)?;
    Ok(affected > 0)
}

/// Rename a passkey (trimmed, max 64 characters). Returns false if absent.
pub async fn rename_passkey(
    conn: &mut Conn,
    passkey_id: i64,
    name: &str,
) -> Result<bool, PasskeyError> {
    let name = truncate_name(name);
    let affected = conn
        .execute(
            "UPDATE passkeys SET name = ?, updated_at = ? WHERE id = ?",
            vec![
                SqlVal::from(name),
                SqlVal::DateTime(db_now()),
                SqlVal::from(passkey_id),
            ],
        )
        .await
        .map_err(PasskeyError::from)?;
    Ok(affected > 0)
}

/// Options for `navigator.credentials.create()` as py_webauthn-shaped JSON,
/// plus the raw challenge to store in a ceremony.
pub async fn registration_options(
    conn: &mut Conn,
    rp: &RelyingParty,
    username: &str,
) -> Result<(String, Vec<u8>), PasskeyError> {
    let existing = list_passkeys(conn).await?;
    let handle = get_user_handle(conn).await?;
    let challenge = random_challenge();

    let mut root = Map::new();
    root.insert("rp".to_string(), json!({"name": RP_NAME, "id": rp.rp_id}));
    root.insert(
        "user".to_string(),
        json!({
            "id": b64url_encode(&handle),
            "name": username,
            "displayName": username,
        }),
    );
    root.insert(
        "challenge".to_string(),
        Value::String(b64url_encode(&challenge)),
    );
    root.insert(
        "pubKeyCredParams".to_string(),
        Value::Array(
            REGISTRATION_ALGORITHMS
                .into_iter()
                .map(|alg| json!({"type": "public-key", "alg": alg as i64}))
                .collect(),
        ),
    );
    root.insert("timeout".to_string(), json!(CEREMONY_TTL * 1000));
    let mut exclude = Vec::with_capacity(existing.len());
    for passkey in &existing {
        let mut descriptor = Map::new();
        descriptor.insert(
            "id".to_string(),
            Value::String(b64url_encode(&passkey.credential_id)),
        );
        descriptor.insert("type".to_string(), Value::String("public-key".into()));
        let transports = valid_transports(&passkey.transports);
        if !transports.is_empty() {
            descriptor.insert("transports".to_string(), json!(transports));
        }
        exclude.push(Value::Object(descriptor));
    }
    root.insert("excludeCredentials".to_string(), Value::Array(exclude));
    root.insert(
        "authenticatorSelection".to_string(),
        json!({
            "residentKey": "required",
            "requireResidentKey": true,
            "userVerification": "required"
        }),
    );
    root.insert("attestation".to_string(), Value::String("none".into()));

    let options = serde_json::to_string(&Value::Object(root))
        .map_err(|e| PasskeyError::Internal(e.to_string()))?;
    Ok((options, challenge))
}

/// Options for `navigator.credentials.get()` as py_webauthn-shaped JSON, plus
/// the raw challenge. No allow-list: discoverable credentials/autofill work.
pub fn authentication_options(rp: &RelyingParty) -> (String, Vec<u8>) {
    let challenge = random_challenge();
    let mut root = Map::new();
    root.insert(
        "challenge".to_string(),
        Value::String(b64url_encode(&challenge)),
    );
    root.insert("timeout".to_string(), json!(CEREMONY_TTL * 1000));
    root.insert("rpId".to_string(), Value::String(rp.rp_id.clone()));
    root.insert("allowCredentials".to_string(), Value::Array(Vec::new()));
    root.insert(
        "userVerification".to_string(),
        Value::String("required".into()),
    );
    // Order matches py_webauthn's options_to_json output.
    let options = serde_json::to_string(&Value::Object(root)).unwrap_or_else(|_| "{}".to_string());
    (options, challenge)
}

/// Verify a registration response and store the new passkey.
///
/// `challenge` is the raw challenge previously stored in the ceremony. Flushes
/// immediately; the caller owns the transaction/commit.
pub async fn finish_registration(
    conn: &mut Conn,
    rp: &RelyingParty,
    credential: &Value,
    challenge: &[u8],
    name: &str,
) -> Result<Passkey, PasskeyError> {
    let parsed: RegisterPublicKeyCredential =
        serde_json::from_value(credential.clone()).map_err(|_| PasskeyError::Invalid)?;
    let attestation_object = parsed.response.attestation_object.clone();
    let transports = parsed
        .response
        .transports
        .as_ref()
        .map(|items| {
            items
                .iter()
                .map(ToString::to_string)
                .filter(|value| VALID_TRANSPORTS.contains(&value.as_str()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let core = webauthn_core(rp).ok_or(PasskeyError::Invalid)?;
    let builder = core
        .new_challenge_register_builder(b"vitals", "vitals", RP_NAME)
        .map_err(|_| PasskeyError::Invalid)?
        .attestation(webauthn_rs_core::proto::AttestationConveyancePreference::None)
        .credential_algorithms(REGISTRATION_ALGORITHMS.to_vec())
        .require_resident_key(true)
        .user_verification_policy(UserVerificationPolicy::Required)
        .exclude_credentials(None)
        .extensions(None);
    let (_options, state) = core
        .generate_challenge_register(builder)
        .map_err(|_| PasskeyError::Invalid)?;
    let state: RegistrationState =
        replace_challenge(&state, challenge).ok_or(PasskeyError::Invalid)?;

    let verified = core
        .register_credential(&parsed, &state, None)
        .map_err(|error| {
            tracing::info!("passkey registration rejected: {error:?}");
            PasskeyError::Invalid
        })?;

    if find_by_credential_id(conn, &verified.cred_id)
        .await?
        .is_some()
    {
        return Err(PasskeyError::AlreadyRegistered);
    }

    let auth_data =
        auth_data_from_attestation_object(&attestation_object).ok_or(PasskeyError::Invalid)?;
    let (aaguid, public_key) =
        extract_attested_credential(&auth_data).ok_or(PasskeyError::Invalid)?;
    let aaguid = uuid::Uuid::from_bytes(aaguid).to_string();
    let name = truncate_name(name);
    let created_at = now_local();
    let sign_count = i64::from(verified.counter);
    let backed_up = verified.backup_state;

    let id = match conn
        .insert(
            "INSERT INTO passkeys \
             (credential_id, public_key, sign_count, transports, aaguid, backed_up, name, \
              last_used_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?, ?) RETURNING id",
            vec![
                SqlVal::Bytes(verified.cred_id.clone()),
                SqlVal::Bytes(public_key.clone()),
                SqlVal::Int(sign_count),
                SqlVal::Json(json!(transports)),
                SqlVal::from(aaguid.clone()),
                SqlVal::Bool(backed_up),
                SqlVal::from(name.clone()),
                SqlVal::DateTime(created_at),
                SqlVal::DateTime(db_now()),
            ],
        )
        .await
    {
        Ok(id) => id,
        Err(err) => {
            let msg = err.to_string().to_ascii_lowercase();
            if msg.contains("unique") || msg.contains("duplicate key") || msg.contains("23505") {
                return Err(PasskeyError::AlreadyRegistered);
            }
            return Err(PasskeyError::from(err));
        }
    };

    Ok(Passkey {
        id,
        credential_id: verified.cred_id,
        public_key,
        sign_count,
        transports,
        aaguid,
        backed_up,
        name,
        last_used_at: None,
        created_at: Some(created_at),
        updated_at: Some(created_at),
    })
}

/// Verify a signed assertion and return the passkey that made it.
///
/// Updates `sign_count`, `backed_up`, `last_used_at` and `updated_at`.
pub async fn finish_authentication(
    conn: &mut Conn,
    rp: &RelyingParty,
    credential: &Value,
    challenge: &[u8],
) -> Result<Passkey, PasskeyError> {
    let parsed: PublicKeyCredential =
        serde_json::from_value(credential.clone()).map_err(|_| PasskeyError::Invalid)?;
    let row = find_by_credential_id(conn, &parsed.raw_id)
        .await?
        .ok_or(PasskeyError::UnknownCredential)?;

    // The passkeys table (matching Python) stores only BS (`backed_up`), not
    // BE. webauthn-rs re-checks BE consistency, so seed the verification
    // credential's BE bit from the assertion itself; BS without BE is still
    // rejected by the verifier, and the stored `backed_up` is the old BS.
    let flags = parsed
        .response
        .authenticator_data
        .get(32)
        .copied()
        .ok_or(PasskeyError::Invalid)?;
    let assertion_backup_eligible = flags & 0x08 != 0;

    let cose_value: serde_cbor_2::Value =
        serde_cbor_2::from_slice(&row.public_key).map_err(|_| PasskeyError::Invalid)?;
    let cose_key = COSEKey::try_from(&cose_value).map_err(|_| PasskeyError::Invalid)?;
    let transports = row
        .transports
        .iter()
        .filter_map(|value| value.parse::<AuthenticatorTransport>().ok())
        .collect::<Vec<_>>();
    let verification_credential = Credential {
        cred_id: row.credential_id.clone(),
        cred: cose_key,
        counter: u32::try_from(row.sign_count).map_err(|_| PasskeyError::Invalid)?,
        transports: if transports.is_empty() {
            None
        } else {
            Some(transports)
        },
        user_verified: true,
        backup_eligible: assertion_backup_eligible,
        backup_state: row.backed_up,
        registration_policy: UserVerificationPolicy::Required,
        extensions: RegisteredExtensions::none(),
        attestation: ParsedAttestation::default(),
        attestation_format: AttestationFormat::None,
    };

    let core = webauthn_core(rp).ok_or(PasskeyError::Invalid)?;
    let builder = core
        .new_challenge_authenticate_builder(
            vec![verification_credential.clone()],
            Some(UserVerificationPolicy::Required),
        )
        .map_err(|_| PasskeyError::Invalid)?
        .allow_backup_eligible_upgrade(true);
    let (_options, state) = core
        .generate_challenge_authenticate(builder)
        .map_err(|_| PasskeyError::Invalid)?;
    let state: AuthenticationState =
        replace_challenge(&state, challenge).ok_or(PasskeyError::Invalid)?;

    let result = core
        .authenticate_single_credential(&parsed, &state, &verification_credential)
        .map_err(|error| {
            tracing::info!("passkey sign-in rejected for passkey {}: {error:?}", row.id);
            PasskeyError::Invalid
        })?;

    let used_at = now_local();
    let new_sign_count = i64::from(result.counter());
    let new_backed_up = result.backup_state();
    conn.execute(
        "UPDATE passkeys SET sign_count = ?, backed_up = ?, last_used_at = ?, updated_at = ? \
         WHERE id = ?",
        vec![
            SqlVal::Int(new_sign_count),
            SqlVal::Bool(new_backed_up),
            SqlVal::DateTime(used_at),
            SqlVal::DateTime(db_now()),
            SqlVal::Int(row.id),
        ],
    )
    .await
    .map_err(PasskeyError::from)?;

    Ok(Passkey {
        sign_count: new_sign_count,
        backed_up: new_backed_up,
        last_used_at: Some(used_at),
        updated_at: Some(used_at),
        ..row
    })
}

/// The credential id as the browser spells it (base64url, no padding).
pub fn credential_id_text(passkey: &Passkey) -> String {
    b64url_encode(&passkey.credential_id)
}

/// The user handle as the browser spells it (base64url, no padding).
pub fn user_handle_text(handle: &[u8]) -> String {
    b64url_encode(handle)
}

/// The Redis key for a ceremony.
pub fn ceremony_key(ceremony_id: &str) -> String {
    format!("passkey:ceremony:{ceremony_id}")
}

/// Remember a challenge for 300 seconds; return the random ceremony id.
///
/// Fails closed: a ceremony that cannot be stored cannot be completed.
pub async fn start_ceremony(
    redis: &RedisHandle,
    kind: &str,
    challenge: &[u8],
) -> Result<String, String> {
    let mut id_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut id_bytes);
    let ceremony_id = b64url_encode(&id_bytes);
    let payload = json!({
        "kind": kind,
        "challenge": b64url_encode(challenge),
    })
    .to_string();
    if redis
        .set_ex(&ceremony_key(&ceremony_id), &payload, CEREMONY_TTL)
        .await
    {
        Ok(ceremony_id)
    } else {
        Err("passkey ceremony store unavailable".to_string())
    }
}

/// Spend a ceremony and return its challenge.
///
/// Single-use even under a race (`GET` + compare-and-delete), kind-checked,
/// and fail-closed on missing/expired/malformed/Redis-unavailable ceremonies.
pub async fn take_ceremony(
    redis: Option<&RedisHandle>,
    ceremony_id: Option<&str>,
    kind: &str,
) -> Option<Vec<u8>> {
    let redis = redis?;
    let ceremony_id = ceremony_id.filter(|id| !id.is_empty())?;
    let key = ceremony_key(ceremony_id);
    let raw = redis.get(&key).await?;
    // RedisHandle has no GETDEL; del_if_eq is an atomic compare-and-delete, so
    // only one concurrent consumer wins. If the key vanished in between, fail.
    if !redis.del_if_eq(&key, &raw).await {
        return None;
    }
    let data: Value = serde_json::from_str(&raw).ok()?;
    if data.get("kind")?.as_str()? != kind {
        return None;
    }
    b64url_decode(data.get("challenge")?.as_str()?)
}

fn row_to_passkey(row: &vitals_core::db::DbRow) -> Option<Passkey> {
    Some(Passkey {
        id: row.int("id")?,
        credential_id: row.bytes("credential_id")?,
        public_key: row.bytes("public_key")?,
        sign_count: row.int("sign_count").unwrap_or(0),
        transports: row
            .json("transports")
            .map(value_to_transports)
            .unwrap_or_default(),
        aaguid: row.str("aaguid").unwrap_or_default(),
        backed_up: row.opt_bool("backed_up").unwrap_or(false),
        name: row.str("name").unwrap_or_default(),
        last_used_at: row.opt_datetime("last_used_at"),
        created_at: row.opt_datetime("created_at"),
        updated_at: row.opt_datetime("updated_at"),
    })
}

fn value_to_transports(value: Value) -> Vec<String> {
    match value {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| item.as_str().map(ToString::to_string))
            .collect(),
        Value::String(text) => serde_json::from_str::<Vec<String>>(&text).unwrap_or_default(),
        _ => Vec::new(),
    }
}

async fn find_by_credential_id(
    conn: &mut Conn,
    credential_id: &[u8],
) -> Result<Option<Passkey>, PasskeyError> {
    let row = conn
        .query_one(
            "SELECT * FROM passkeys WHERE credential_id = ?",
            vec![SqlVal::Bytes(credential_id.to_vec())],
        )
        .await
        .map_err(PasskeyError::from)?;
    Ok(row.as_ref().and_then(row_to_passkey))
}

fn webauthn_core(rp: &RelyingParty) -> Option<WebauthnCore> {
    let origin = Url::parse(&rp.origin).ok()?;
    Some(WebauthnCore::new_unsafe_experts_only(
        RP_NAME,
        &rp.rp_id,
        vec![origin],
        Duration::from_secs(CEREMONY_TTL),
        Some(false),
        Some(false),
    ))
}

fn random_challenge() -> Vec<u8> {
    let mut challenge = [0u8; 32];
    rand::rng().fill_bytes(&mut challenge);
    challenge.to_vec()
}

fn replace_challenge<T>(state: &T, challenge: &[u8]) -> Option<T>
where
    T: Serialize + DeserializeOwned,
{
    let mut value = serde_json::to_value(state).ok()?;
    let object = value.as_object_mut()?;
    object.insert(
        "challenge".to_string(),
        Value::String(b64url_encode(challenge)),
    );
    serde_json::from_value(value).ok()
}

fn truncate_name(name: &str) -> String {
    name.trim().chars().take(NAME_MAX).collect()
}

fn valid_transports(values: &[String]) -> Vec<String> {
    values
        .iter()
        .filter(|value| VALID_TRANSPORTS.contains(&value.as_str()))
        .cloned()
        .collect()
}

fn auth_data_from_attestation_object(bytes: &[u8]) -> Option<Vec<u8>> {
    let value: serde_cbor_2::Value = serde_cbor_2::from_slice(bytes).ok()?;
    let map = match value {
        serde_cbor_2::Value::Map(map) => map,
        _ => return None,
    };
    match map.get(&serde_cbor_2::Value::Text("authData".to_string()))? {
        serde_cbor_2::Value::Bytes(auth_data) => Some(auth_data.clone()),
        _ => None,
    }
}

fn extract_attested_credential(auth_data: &[u8]) -> Option<([u8; 16], Vec<u8>)> {
    if auth_data.len() < 55 {
        return None;
    }
    let flags = auth_data[32];
    if flags & 0x40 == 0 {
        return None;
    }
    let mut aaguid = [0u8; 16];
    aaguid.copy_from_slice(&auth_data[37..53]);
    let credential_id_len = usize::from(u16::from_be_bytes([auth_data[53], auth_data[54]]));
    let public_key_start = 55usize.checked_add(credential_id_len)?;
    if public_key_start >= auth_data.len() {
        return None;
    }
    let public_key_len = cbor_item_len(&auth_data[public_key_start..], 0)?;
    let public_key_end = public_key_start.checked_add(public_key_len)?;
    if public_key_end > auth_data.len() {
        return None;
    }
    Some((aaguid, auth_data[public_key_start..public_key_end].to_vec()))
}

/// Length of one definite-length CBOR item, used to slice the COSE key out of
/// authenticator data without re-encoding it (keeping py_webauthn's bytes).
fn cbor_item_len(data: &[u8], depth: u8) -> Option<usize> {
    if depth > 16 {
        return None;
    }
    let first = *data.first()?;
    let major = first >> 5;
    let additional = first & 0x1f;
    let (length, header) = match additional {
        0..=23 => (u64::from(additional), 1usize),
        24 => (u64::from(*data.get(1)?), 2),
        25 => (
            u64::from(u16::from_be_bytes([*data.get(1)?, *data.get(2)?])),
            3,
        ),
        26 => (
            u64::from(u32::from_be_bytes([
                *data.get(1)?,
                *data.get(2)?,
                *data.get(3)?,
                *data.get(4)?,
            ])),
            5,
        ),
        27 => (
            u64::from_be_bytes([
                *data.get(1)?,
                *data.get(2)?,
                *data.get(3)?,
                *data.get(4)?,
                *data.get(5)?,
                *data.get(6)?,
                *data.get(7)?,
                *data.get(8)?,
            ]),
            9,
        ),
        // Indefinite-length CBOR is not used by WebAuthn credential keys.
        _ => return None,
    };
    let payload = match major {
        // unsigned/negative integer, simple value/float: the additional
        // information is the value, not a content length.
        0 | 1 | 7 => 0,
        // byte string / text string: `length` content bytes.
        2 | 3 => usize::try_from(length).ok()?,
        // array: `length` items; map: `length` key/value pairs (two items each)
        4 => {
            let mut offset = header;
            for _ in 0..length {
                offset = offset.checked_add(cbor_item_len(data.get(offset..)?, depth + 1)?)?;
            }
            return Some(offset);
        }
        5 => {
            let mut offset = header;
            for _ in 0..length.checked_mul(2)? {
                offset = offset.checked_add(cbor_item_len(data.get(offset..)?, depth + 1)?)?;
            }
            return Some(offset);
        }
        // tag: one tagged item follows
        6 => cbor_item_len(data.get(header..)?, depth + 1)?,
        _ => return None,
    };
    header.checked_add(payload)
}

fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    crate::serializer::b64url_decode(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::SigningKey;
    use sha2::Digest;
    use std::collections::BTreeMap;
    use vitals_core::db::Db;
    use vitals_core::migrate::migrate;

    const ORIGIN: &str = "https://vitals.test";
    const RP_ID: &str = "vitals.test";

    /// A real P-256 software authenticator, the Rust counterpart of Python's
    /// tests/test_passkeys.py SoftAuthenticator. It signs the same bytes a
    /// browser hands over: authenticator data + SHA-256(clientDataJSON), with
    /// a CBOR "none" attestation object and a COSE ES256 public key.
    struct SoftAuthenticator {
        key: SigningKey,
        credential_id: Vec<u8>,
        synced: bool,
        counter: u32,
        user_handle: Option<String>,
    }

    impl SoftAuthenticator {
        fn new(seed: u8, synced: bool) -> Self {
            let mut scalar = [0u8; 32];
            scalar[0] = seed.max(1);
            scalar[31] = 1;
            let key = SigningKey::from_slice(&scalar).expect("test scalar");
            Self {
                key,
                credential_id: vec![seed; 16],
                synced,
                counter: 0,
                user_handle: None,
            }
        }

        fn next_count(&mut self) -> u32 {
            if self.synced {
                0
            } else {
                self.counter += 1;
                self.counter
            }
        }

        fn flags(&self, uv: bool, attested: bool) -> u8 {
            let mut flags = 0x01; // UP
            if uv {
                flags |= 0x04;
            }
            if attested {
                flags |= 0x40;
            }
            if self.synced {
                flags |= 0x08 | 0x10; // BE | BS
            }
            flags
        }

        fn cose_key(&self) -> Vec<u8> {
            let point = self.key.verifying_key().to_sec1_point(false);
            let bytes = point.as_ref();
            let x = bytes[1..33].to_vec();
            let y = bytes[33..65].to_vec();
            let mut map = BTreeMap::new();
            map.insert(
                serde_cbor_2::Value::Integer(1),
                serde_cbor_2::Value::Integer(2),
            );
            map.insert(
                serde_cbor_2::Value::Integer(3),
                serde_cbor_2::Value::Integer(-7),
            );
            map.insert(
                serde_cbor_2::Value::Integer(-1),
                serde_cbor_2::Value::Integer(1),
            );
            map.insert(
                serde_cbor_2::Value::Integer(-2),
                serde_cbor_2::Value::Bytes(x),
            );
            map.insert(
                serde_cbor_2::Value::Integer(-3),
                serde_cbor_2::Value::Bytes(y),
            );
            serde_cbor_2::to_vec(&serde_cbor_2::Value::Map(map)).expect("cose cbor")
        }

        fn client_data(&self, kind: &str, challenge: &str, origin: &str) -> Vec<u8> {
            serde_json::to_vec(&json!({
                "type": kind,
                "challenge": challenge,
                "origin": origin,
                "crossOrigin": false
            }))
            .expect("client data")
        }

        fn create(&mut self, options: &Value, origin: &str, uv: bool) -> Value {
            self.user_handle = options["user"]["id"].as_str().map(ToString::to_string);
            let rp_id = options["rp"]["id"].as_str().unwrap_or(RP_ID);
            let challenge = options["challenge"].as_str().unwrap_or_default();
            let mut auth_data = sha2::Sha256::digest(rp_id.as_bytes()).to_vec();
            auth_data.push(self.flags(uv, true));
            auth_data.extend_from_slice(&self.next_count().to_be_bytes());
            auth_data.extend_from_slice(&[0u8; 16]); // AAGUID: none
            auth_data.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
            auth_data.extend_from_slice(&self.credential_id);
            auth_data.extend_from_slice(&self.cose_key());
            let mut attestation = BTreeMap::new();
            attestation.insert(
                serde_cbor_2::Value::Text("fmt".into()),
                serde_cbor_2::Value::Text("none".into()),
            );
            attestation.insert(
                serde_cbor_2::Value::Text("attStmt".into()),
                serde_cbor_2::Value::Map(BTreeMap::new()),
            );
            attestation.insert(
                serde_cbor_2::Value::Text("authData".into()),
                serde_cbor_2::Value::Bytes(auth_data),
            );
            let attestation =
                serde_cbor_2::to_vec(&serde_cbor_2::Value::Map(attestation)).expect("attestation");
            let client_data = self.client_data("webauthn.create", challenge, origin);
            json!({
                "id": b64url_encode(&self.credential_id),
                "rawId": b64url_encode(&self.credential_id),
                "type": "public-key",
                "response": {
                    "clientDataJSON": b64url_encode(&client_data),
                    "attestationObject": b64url_encode(&attestation),
                    "transports": ["internal", "hybrid"]
                },
                "clientExtensionResults": {}
            })
        }

        fn get(&mut self, options: &Value, origin: &str, rp_id: Option<&str>, uv: bool) -> Value {
            let rp_id = rp_id.unwrap_or_else(|| options["rpId"].as_str().unwrap_or(RP_ID));
            let challenge = options["challenge"].as_str().unwrap_or_default();
            let mut auth_data = sha2::Sha256::digest(rp_id.as_bytes()).to_vec();
            auth_data.push(self.flags(uv, false));
            auth_data.extend_from_slice(&self.next_count().to_be_bytes());
            let client_data = self.client_data("webauthn.get", challenge, origin);
            let mut signed = auth_data.clone();
            signed.extend_from_slice(&sha2::Sha256::digest(&client_data));
            let signature: p256::ecdsa::Signature = self.key.sign(&signed);
            let der = signature.to_der();
            json!({
                "id": b64url_encode(&self.credential_id),
                "rawId": b64url_encode(&self.credential_id),
                "type": "public-key",
                "response": {
                    "clientDataJSON": b64url_encode(&client_data),
                    "authenticatorData": b64url_encode(&auth_data),
                    "signature": b64url_encode(der.as_bytes()),
                    "userHandle": self.user_handle
                },
                "clientExtensionResults": {}
            })
        }
    }

    async fn fresh_conn() -> vitals_core::db::Conn {
        let db = Db::connect_memory().await.unwrap();
        migrate(&db).await.unwrap();
        db.acquire().await.unwrap()
    }

    #[test]
    fn relying_party_accepts_only_valid_origins() {
        let cases = [
            (
                "https://vitals.example.com",
                "vitals.example.com",
                "https://vitals.example.com",
            ),
            (
                "https://Vitals.Example.com/",
                "vitals.example.com",
                "https://vitals.example.com",
            ),
            (
                "https://vitals.example.com:443",
                "vitals.example.com",
                "https://vitals.example.com",
            ),
            (
                "https://vitals.example.com:8443",
                "vitals.example.com",
                "https://vitals.example.com:8443",
            ),
            (
                "http://localhost:8000",
                "localhost",
                "http://localhost:8000",
            ),
        ];
        for (input, rp_id, origin) in cases {
            assert_eq!(
                relying_party(Some(input)),
                Some(RelyingParty {
                    rp_id: rp_id.to_string(),
                    origin: origin.to_string()
                })
            );
        }
        for input in [
            "",
            "vitals.example.com",
            "http://vitals.example.com",
            "https://vitals.example.com/app",
            "https://vitals.example.com/?x=1",
            "https://user@vitals.example.com",
            "https://192.168.1.10",
            "http://127.0.0.1:8000",
            "https://[::1]",
            "ftp://vitals.example.com",
        ] {
            assert_eq!(relying_party(Some(input)), None, "{input}");
        }
        assert_eq!(relying_party(None), None);
    }

    #[test]
    fn options_shapes_match_python_frontend_contract() {
        let rp = relying_party(Some("https://vitals.test")).unwrap();
        let (auth, challenge) = authentication_options(&rp);
        assert_eq!(challenge.len(), 32);
        let auth: Value = serde_json::from_str(&auth).unwrap();
        assert_eq!(auth["rpId"], "vitals.test");
        assert_eq!(auth["userVerification"], "required");
        assert_eq!(auth["allowCredentials"], json!([]));
        assert_eq!(auth["timeout"], 300_000);
        assert!(auth.get("publicKey").is_none());
        let challenge_text = auth["challenge"].as_str().unwrap();
        assert_eq!(b64url_decode(challenge_text).unwrap(), challenge);
    }

    #[test]
    fn cbor_slicer_reads_a_cose_key() {
        // {"1": 2, "3": -7, "-1": 1, "-2": h'00', "-3": h'01'}
        let cose = [
            0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x41, 0x00, 0x22, 0x41, 0x01,
        ];
        assert_eq!(cbor_item_len(&cose, 0), Some(cose.len()));
    }

    // Fixtures generated by py_webauthn's test authenticator (P-256, none
    // attestation) at build time of this port. The same bytes are covered by
    // Python's tests/test_passkeys.py.
    const REGISTRATION: &str = r#"{"id":"AAECAwQFBgcICQoLDA0ODw","rawId":"AAECAwQFBgcICQoLDA0ODw","type":"public-key","response":{"clientDataJSON":"eyJ0eXBlIjogIndlYmF1dGhuLmNyZWF0ZSIsICJjaGFsbGVuZ2UiOiAiQUFFQ0F3UUZCZ2NJQ1FvTERBME9EeEFSRWhNVUZSWVhHQmthR3h3ZEhoOCIsICJvcmlnaW4iOiAiaHR0cHM6Ly92aXRhbHMudGVzdCIsICJjcm9zc09yaWdpbiI6IGZhbHNlfQ","attestationObject":"o2NmbXRkbm9uZWdhdHRTdG10oGhhdXRoRGF0YViUw1nwcYy93hYRKXOQ4QVPqONOLHxLfm_W0J4igPOT-LFFAAAAAQAAAAAAAAAAAAAAAAAAAAAAEAABAgMEBQYHCAkKCwwNDg-lAQIDJiABIVggQVlDnYGL-1jd5rjchvlXMQKt5r_xWMtGyYbKAOlzewwiWCBiAWNBnalgqLEaxMU7oU6iixpRl6Vuh2kMkjn9whoMSw","transports":["usb","nfc"]},"clientExtensionResults":{}}"#;
    const ASSERTION: &str = r#"{"id":"AAECAwQFBgcICQoLDA0ODw","rawId":"AAECAwQFBgcICQoLDA0ODw","type":"public-key","response":{"clientDataJSON":"eyJ0eXBlIjogIndlYmF1dGhuLmdldCIsICJjaGFsbGVuZ2UiOiAiSUNFaUl5UWxKaWNvS1NvckxDMHVMekF4TWpNME5UWTNPRGs2T3p3OVBqOCIsICJvcmlnaW4iOiAiaHR0cHM6Ly92aXRhbHMudGVzdCIsICJjcm9zc09yaWdpbiI6IGZhbHNlfQ","authenticatorData":"w1nwcYy93hYRKXOQ4QVPqONOLHxLfm_W0J4igPOT-LEFAAAAAg","signature":"MEYCIQDHdFsVTnv1q8hwS6sIjHBcuqBuTkvxXo2fB8Q7P9GHTQIhAK9-o3hh8_JKjr3VlJPVPV3jOupfLnwAkjpKCdAuq-G6","userHandle":"QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI"},"clientExtensionResults":{}}"#;
    const REG_CHALLENGE: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";
    const AUTH_CHALLENGE: &str = "ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8";

    #[tokio::test]
    async fn verifies_python_fixture_registration_and_assertion() {
        let db = vitals_core::db::Db::connect_memory().await.unwrap();
        vitals_core::migrate::migrate(&db).await.unwrap();
        let mut conn = db.acquire().await.unwrap();
        let rp = relying_party(Some("https://vitals.test")).unwrap();
        let registration: Value = serde_json::from_str(REGISTRATION).unwrap();
        let challenge = b64url_decode(REG_CHALLENGE).unwrap();
        let passkey = finish_registration(&mut conn, &rp, &registration, &challenge, "iPhone")
            .await
            .expect("python registration fixture must verify");
        assert_eq!(passkey.id, 1);
        assert_eq!(passkey.sign_count, 1);
        assert!(!passkey.backed_up);
        assert_eq!(passkey.aaguid, "00000000-0000-0000-0000-000000000000");
        assert_eq!(passkey.transports, vec!["usb", "nfc"]);
        assert_eq!(
            passkey.public_key,
            base64::engine::general_purpose::STANDARD
                .decode("pQECAyYgASFYIEFZQ52Bi/tY3ea43Ib5VzECrea/8VjLRsmGygDpc3sMIlggYgFjQZ2pYKixGsTFO6FOoosaUZelbodpDJI5/cIaDEs=")
                .unwrap()
        );
        let stored_rows = list_passkeys(&mut conn).await.unwrap();
        assert_eq!(stored_rows.len(), 1, "expected one passkey");
        let stored = &stored_rows[0];
        assert_eq!(stored.credential_id, passkey.credential_id);
        assert_eq!(stored.name, "iPhone");

        let assertion: Value = serde_json::from_str(ASSERTION).unwrap();
        let challenge = b64url_decode(AUTH_CHALLENGE).unwrap();
        let used = finish_authentication(&mut conn, &rp, &assertion, &challenge)
            .await
            .expect("python assertion fixture must verify");
        assert_eq!(used.sign_count, 2);
        assert!(used.last_used_at.is_some());

        // The same credential cannot be registered twice.
        let duplicate = finish_registration(
            &mut conn,
            &rp,
            &serde_json::from_str(REGISTRATION).unwrap(),
            &b64url_decode(REG_CHALLENGE).unwrap(),
            "second",
        )
        .await;
        assert_eq!(duplicate, Err(PasskeyError::AlreadyRegistered));
    }

    #[tokio::test]
    async fn dynamic_registration_authentication_and_discovery() {
        let mut conn = fresh_conn().await;
        let rp = relying_party(Some(ORIGIN)).unwrap();
        let redis = RedisHandle::memory();

        let (options_json, challenge) = registration_options(&mut conn, &rp, "tester")
            .await
            .expect("registration options");
        let options: Value = serde_json::from_str(&options_json).unwrap();
        assert_eq!(options["rp"]["id"], RP_ID);
        assert_eq!(options["rp"]["name"], "Vitals");
        assert_eq!(
            options["pubKeyCredParams"],
            json!([
                {"type": "public-key", "alg": -7},
                {"type": "public-key", "alg": -257}
            ])
        );
        assert_eq!(options["authenticatorSelection"]["residentKey"], "required");
        assert_eq!(
            options["authenticatorSelection"]["userVerification"],
            "required"
        );
        assert_eq!(options["attestation"], "none");
        assert_eq!(
            b64url_decode(options["user"]["id"].as_str().unwrap())
                .unwrap()
                .len(),
            32
        );
        assert_eq!(
            b64url_decode(options["challenge"].as_str().unwrap()).unwrap(),
            challenge
        );
        assert_eq!(options["excludeCredentials"], json!([]));
        let handle = peek_user_handle(&mut conn)
            .await
            .unwrap()
            .expect("user handle minted");
        assert_eq!(handle.len(), 32);
        assert_eq!(
            user_handle_text(&handle),
            options["user"]["id"].as_str().unwrap()
        );

        let ceremony = start_ceremony(&redis, REGISTER, &challenge)
            .await
            .expect("store ceremony");
        // A registration challenge cannot complete a sign-in and is consumed.
        assert!(take_ceremony(Some(&redis), Some(&ceremony), LOGIN)
            .await
            .is_none());
        assert!(take_ceremony(Some(&redis), Some(&ceremony), REGISTER)
            .await
            .is_none());

        let ceremony = start_ceremony(&redis, REGISTER, &challenge)
            .await
            .expect("store ceremony");
        let stored_challenge = take_ceremony(Some(&redis), Some(&ceremony), REGISTER)
            .await
            .expect("ceremony challenge");
        assert_eq!(stored_challenge, challenge);
        assert!(
            take_ceremony(Some(&redis), Some(&ceremony), REGISTER)
                .await
                .is_none(),
            "a ceremony is single-use"
        );

        let mut authenticator = SoftAuthenticator::new(7, true);
        let registration = authenticator.create(&options, ORIGIN, true);
        let passkey = finish_registration(
            &mut conn,
            &rp,
            &registration,
            &stored_challenge,
            "  iPhone  ",
        )
        .await
        .expect("dynamic registration must verify");
        assert_eq!(passkey.name, "iPhone");
        assert!(passkey.backed_up);
        assert_eq!(passkey.sign_count, 0);
        assert_eq!(passkey.transports, vec!["internal", "hybrid"]);

        // A second-device registration keeps the user handle and excludes the
        // first credential, like Python's options builder.
        let (options2_json, _) = registration_options(&mut conn, &rp, "tester")
            .await
            .unwrap();
        let options2: Value = serde_json::from_str(&options2_json).unwrap();
        assert_eq!(options2["user"]["id"], options["user"]["id"]);
        assert_eq!(
            options2["excludeCredentials"][0]["id"],
            b64url_encode(&authenticator.credential_id)
        );

        let (auth_json, auth_challenge) = authentication_options(&rp);
        let auth_options: Value = serde_json::from_str(&auth_json).unwrap();
        let assertion = authenticator.get(&auth_options, ORIGIN, None, true);
        let used = finish_authentication(&mut conn, &rp, &assertion, &auth_challenge)
            .await
            .expect("dynamic assertion must verify");
        assert_eq!(used.sign_count, 0);
        assert!(used.backed_up);
        assert!(used.last_used_at.is_some());
    }

    #[tokio::test]
    async fn assertions_and_registrations_refuse_bad_ceremonies() {
        let mut conn = fresh_conn().await;
        let rp = relying_party(Some(ORIGIN)).unwrap();

        // Registration without UV is invalid.
        let (options_json, challenge) = registration_options(&mut conn, &rp, "tester")
            .await
            .unwrap();
        let options: Value = serde_json::from_str(&options_json).unwrap();
        let mut authenticator = SoftAuthenticator::new(21, false);
        let no_uv = authenticator.create(&options, ORIGIN, false);
        assert_eq!(
            finish_registration(&mut conn, &rp, &no_uv, &challenge, "bad").await,
            Err(PasskeyError::Invalid)
        );
        assert!(list_passkeys(&mut conn).await.unwrap().is_empty());

        // Registration from another origin is invalid.
        let (options_json, challenge) = registration_options(&mut conn, &rp, "tester")
            .await
            .unwrap();
        let options: Value = serde_json::from_str(&options_json).unwrap();
        let wrong_origin = authenticator.create(&options, "https://evil.example", true);
        assert_eq!(
            finish_registration(&mut conn, &rp, &wrong_origin, &challenge, "bad").await,
            Err(PasskeyError::Invalid)
        );

        // Register a hardware passkey, then exercise sign-in rejections.
        let (options_json, challenge) = registration_options(&mut conn, &rp, "tester")
            .await
            .unwrap();
        let options: Value = serde_json::from_str(&options_json).unwrap();
        let mut authenticator = SoftAuthenticator::new(23, false);
        let registration = authenticator.create(&options, ORIGIN, true);
        finish_registration(&mut conn, &rp, &registration, &challenge, "YubiKey")
            .await
            .unwrap();

        let (auth_json, auth_challenge) = authentication_options(&rp);
        let auth_options: Value = serde_json::from_str(&auth_json).unwrap();

        // Wrong origin / RP ID are refused.
        for (origin, rp_id) in [
            ("https://evil.example", None),
            (ORIGIN, Some("evil.example")),
        ] {
            let assertion = authenticator.get(&auth_options, origin, rp_id, true);
            assert_eq!(
                finish_authentication(&mut conn, &rp, &assertion, &auth_challenge).await,
                Err(PasskeyError::Invalid)
            );
        }

        // No UV cannot sign in.
        let assertion = authenticator.get(&auth_options, ORIGIN, None, false);
        assert_eq!(
            finish_authentication(&mut conn, &rp, &assertion, &auth_challenge).await,
            Err(PasskeyError::Invalid)
        );

        // Signature over another challenge is refused.
        let assertion = authenticator.get(&auth_options, ORIGIN, None, true);
        let other_challenge = random_challenge();
        assert_eq!(
            finish_authentication(&mut conn, &rp, &assertion, &other_challenge).await,
            Err(PasskeyError::Invalid)
        );

        // Unknown credential id is named for the browser's keychain cleanup.
        let mut stranger = SoftAuthenticator::new(24, false);
        let unknown = stranger.get(&auth_options, ORIGIN, None, true);
        assert_eq!(
            finish_authentication(&mut conn, &rp, &unknown, &auth_challenge).await,
            Err(PasskeyError::UnknownCredential)
        );

        // A valid sign-in updates the counter...
        authenticator.counter = 1; // failed attempts above did not advance the DB
        let assertion = authenticator.get(&auth_options, ORIGIN, None, true);
        let used = finish_authentication(&mut conn, &rp, &assertion, &auth_challenge)
            .await
            .unwrap();
        assert_eq!(used.sign_count, 2);

        // ...and a counter that goes backwards reads as a cloned key.
        authenticator.counter = 0;
        let (auth_json, auth_challenge) = authentication_options(&rp);
        let auth_options: Value = serde_json::from_str(&auth_json).unwrap();
        let replayed = authenticator.get(&auth_options, ORIGIN, None, true);
        assert_eq!(
            finish_authentication(&mut conn, &rp, &replayed, &auth_challenge).await,
            Err(PasskeyError::Invalid)
        );

        // Forged signature with the right credential id.
        let mut impostor = SoftAuthenticator::new(25, false);
        impostor.credential_id = vec![23; 16];
        let (auth_json, auth_challenge) = authentication_options(&rp);
        let auth_options: Value = serde_json::from_str(&auth_json).unwrap();
        let forged = impostor.get(&auth_options, ORIGIN, None, true);
        assert_eq!(
            finish_authentication(&mut conn, &rp, &forged, &auth_challenge).await,
            Err(PasskeyError::Invalid)
        );
    }

    #[tokio::test]
    async fn ceremonies_fail_closed_and_are_kind_bound() {
        let redis = RedisHandle::memory();
        let challenge = random_challenge();
        let ceremony = start_ceremony(&redis, LOGIN, &challenge).await.unwrap();
        assert!(take_ceremony(None, Some(&ceremony), LOGIN).await.is_none());
        assert!(take_ceremony(Some(&redis), Some("missing"), LOGIN)
            .await
            .is_none());
        assert_eq!(
            take_ceremony(Some(&redis), Some(&ceremony), LOGIN).await,
            Some(challenge.clone())
        );
        assert!(take_ceremony(Some(&redis), Some(&ceremony), LOGIN)
            .await
            .is_none());
        let ceremony = start_ceremony(&redis, LOGIN, &challenge).await.unwrap();
        // Wrong kind is consumed rather than left for a later attempt.
        assert!(take_ceremony(Some(&redis), Some(&ceremony), REGISTER)
            .await
            .is_none());
        assert!(take_ceremony(Some(&redis), Some(&ceremony), LOGIN)
            .await
            .is_none());
    }

    #[test]
    fn cbor_slicer_rejects_bad_items() {
        assert_eq!(cbor_item_len(&[], 0), None);
        assert_eq!(cbor_item_len(&[0xff, 0xff], 0), None);
        assert_eq!(cbor_item_len(&[0x9f], 0), None);
        assert_eq!(cbor_item_len(&[0x82, 0x01], 0), None);
    }

    // RSA-2048 RS256 fixture generated with Python cryptography + cbor2,
    // using the same WebAuthn bytes py_webauthn verifies.
    const RS256_REGISTRATION: &str = r#"{"id":"EBESExQVFhcYGRobHB0eHw","rawId":"EBESExQVFhcYGRobHB0eHw","type":"public-key","response":{"clientDataJSON":"eyJ0eXBlIjogIndlYmF1dGhuLmNyZWF0ZSIsICJjaGFsbGVuZ2UiOiAiUUVGQ1EwUkZSa2RJU1VwTFRFMU9UMUJSVWxOVVZWWlhXRmxhVzF4ZFhsOCIsICJvcmlnaW4iOiAiaHR0cHM6Ly92aXRhbHMudGVzdCIsICJjcm9zc09yaWdpbiI6IGZhbHNlfQ","attestationObject":"o2NmbXRkbm9uZWdhdHRTdG10oGhhdXRoRGF0YVkBV8NZ8HGMvd4WESlzkOEFT6jjTix8S35v1tCeIoDzk_ixRQAAAAUAAAAAAAAAAAAAAAAAAAAAABAQERITFBUWFxgZGhscHR4fpAEDAzkBACBZAQDR2DJEm2PwBvtHK-1g7FiNRxM1E47sf8fsaZFHaZ_u3llV3dN3KH2xEPoX_OHbtJixsUrOoYL4MlvxpfQESbdL4hAb1TvIutx0_cFFPq65oIvPUXH9gCv_CyG8e63-yOuuqNIeHBqXiPz_ALblsaEis1pQud56WlPhP0ng1TZycCitC6kK7dn2F9SDrfs7YRplYFU_aeQjUxBtMGmbbbFMp1gW7fe3rhAzHBvCpaI3gjILXT9O5fBr-7Ry7YuXXjv03Neq9J0suGrT8m0sQyUgZ9BDSiEYj1zUB4S8b_L_LEHc6rnGhyuElEF63VErfzIyLHiv-Jnxhwfh6jzQloFDIUMBAAE","transports":["usb"]},"clientExtensionResults":{}}"#;
    const RS256_ASSERTION: &str = r#"{"id":"EBESExQVFhcYGRobHB0eHw","rawId":"EBESExQVFhcYGRobHB0eHw","type":"public-key","response":{"clientDataJSON":"eyJ0eXBlIjogIndlYmF1dGhuLmdldCIsICJjaGFsbGVuZ2UiOiAiWUdGaVkyUmxabWRvYVdwcmJHMXViM0J4Y25OMGRYWjNlSGw2ZTN4OWZuOCIsICJvcmlnaW4iOiAiaHR0cHM6Ly92aXRhbHMudGVzdCIsICJjcm9zc09yaWdpbiI6IGZhbHNlfQ","authenticatorData":"w1nwcYy93hYRKXOQ4QVPqONOLHxLfm_W0J4igPOT-LEFAAAABg","signature":"JXozsnNVPs0KbObAlnHmHouqgIN6P0GZerYrUTihTkXpMxcGLapsz8ZXT0BuzRWcEdPDeFLoMi4u6-AToX4f34971fppaohq7rBNpNR6gwGaSZhyhb2Utl8zphV_fSxmr7VZJc0ABLWePesxsIGB4N4Aa4xGjEquy_Y0ZswyV-OrOaYlVJBd-7ijfxwkBoNGy9rQPvXftzHMV8HHr6AU0j9KW6h8nakJ51Q5qpDJJkp-7nGuV1rGHIcQj2E9e_P_bfQGqFOyaIv_kxtuEMJMV3xrmEvxhfD-w9xOntUJ78utWnkkC5t3rFGmqgtOdCpuZ0F0Eb3pVgzFMalhGSq3Ow","userHandle":null},"clientExtensionResults":{}}"#;
    const RS256_REG_CHALLENGE: &str = "QEFCQ0RFRkdISUpLTE1OT1BRUlNUVVZXWFlaW1xdXl8";
    const RS256_AUTH_CHALLENGE: &str = "YGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn8";

    #[tokio::test]
    async fn verifies_rs256_registration_and_assertion() {
        let mut conn = fresh_conn().await;
        let rp = relying_party(Some(ORIGIN)).unwrap();
        let registration: Value = serde_json::from_str(RS256_REGISTRATION).unwrap();
        let passkey = finish_registration(
            &mut conn,
            &rp,
            &registration,
            &b64url_decode(RS256_REG_CHALLENGE).unwrap(),
            "RSA key",
        )
        .await
        .expect("RS256 registration must verify");
        assert_eq!(passkey.sign_count, 5);
        assert_eq!(passkey.transports, vec!["usb"]);
        let assertion: Value = serde_json::from_str(RS256_ASSERTION).unwrap();
        let used = finish_authentication(
            &mut conn,
            &rp,
            &assertion,
            &b64url_decode(RS256_AUTH_CHALLENGE).unwrap(),
        )
        .await
        .expect("RS256 assertion must verify");
        assert_eq!(used.sign_count, 6);
    }

    #[tokio::test]
    async fn delete_and_rename_passkey() {
        let mut conn = fresh_conn().await;
        let rp = relying_party(Some(ORIGIN)).unwrap();
        let (options_json, challenge) = registration_options(&mut conn, &rp, "tester")
            .await
            .unwrap();
        let options: Value = serde_json::from_str(&options_json).unwrap();
        let registration = SoftAuthenticator::new(31, true).create(&options, ORIGIN, true);
        let passkey = finish_registration(&mut conn, &rp, &registration, &challenge, "Phone")
            .await
            .unwrap();
        assert!(rename_passkey(&mut conn, passkey.id, "  New name  ")
            .await
            .unwrap());
        assert_eq!(list_passkeys(&mut conn).await.unwrap()[0].name, "New name");
        assert!(delete_passkey(&mut conn, passkey.id).await.unwrap());
        assert!(!delete_passkey(&mut conn, passkey.id).await.unwrap());
        assert!(list_passkeys(&mut conn).await.unwrap().is_empty());
        assert!(!rename_passkey(&mut conn, passkey.id, "ghost")
            .await
            .unwrap());
    }
}
