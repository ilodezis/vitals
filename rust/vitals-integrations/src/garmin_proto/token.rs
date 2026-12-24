//! OAuth1/OAuth2 token types and disk persistence.
//!
//! 100% backward compatible with `garmin-connect` 1.0.1 token files
//! (`oauth1_token.json` and `oauth2_token.json`) and Redis JSON sessions
//! (`{"oauth1": ..., "oauth2": ...}`).

use super::error::{Error, Result};
use jiff::tz::Offset;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use std::path::Path;

const OAUTH1_FILE: &str = "oauth1_token.json";
const OAUTH2_FILE: &str = "oauth2_token.json";

/// The OAuth1 token parsed from Garmin's `preauthorized` response.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OAuth1Token(Map<String, Value>);

impl std::fmt::Debug for OAuth1Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuth1Token")
            .field("fields", &self.0.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl OAuth1Token {
    #[must_use]
    pub fn from_map(map: Map<String, Value>) -> Self {
        Self(map)
    }

    pub fn oauth_token(&self) -> Option<&str> {
        self.0.get("oauth_token").and_then(Value::as_str)
    }

    pub fn oauth_token_secret(&self) -> Option<&str> {
        self.0.get("oauth_token_secret").and_then(Value::as_str)
    }

    #[must_use]
    pub fn as_map(&self) -> &Map<String, Value> {
        &self.0
    }
}

/// The OAuth2 token returned by `exchange/user/2.0` plus computed expiry fields.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OAuth2Token(Map<String, Value>);

impl std::fmt::Debug for OAuth2Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuth2Token")
            .field("fields", &self.0.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl OAuth2Token {
    /// Populate `last_update_date`, `expires_date`, `expires_at`, and
    /// `refresh_token_expires_at` matching the exact schema of `oauth2_token.json`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    pub fn from_exchange(
        mut response: Map<String, Value>,
        now_ms: i64,
        offset_secs: i32,
    ) -> Result<Self> {
        let now_s = now_ms as f64 / 1000.0;
        response.insert(
            "last_update_date".into(),
            Value::String(luxon_iso(now_ms, offset_secs)),
        );
        let expires = js_add(now_s, response.get("expires_in"));
        let expires_date = match &expires {
            JsValue::Num(s) if s.is_finite() => luxon_iso((s * 1000.0).round() as i64, offset_secs),
            JsValue::Num(_) => "Invalid DateTime".to_owned(),
            JsValue::Str(_) => return Err(Error::FromSecondsNotNumeric),
        };
        response.insert("expires_date".into(), Value::String(expires_date));
        response.insert("expires_at".into(), expires.into_json());
        let refresh = js_add(now_s, response.get("refresh_token_expires_in"));
        response.insert("refresh_token_expires_at".into(), refresh.into_json());
        Ok(Self(response))
    }

    pub fn access_token(&self) -> Option<&str> {
        self.0.get("access_token").and_then(Value::as_str)
    }

    #[cfg(test)]
    pub fn expires_at(&self) -> Option<f64> {
        self.0.get("expires_at").and_then(Value::as_f64)
    }

    #[cfg(test)]
    #[must_use]
    pub fn as_map(&self) -> &Map<String, Value> {
        &self.0
    }
}

/// Pair of OAuth1 and OAuth2 tokens held by a client.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tokens {
    pub oauth1: Option<OAuth1Token>,
    pub oauth2: Option<OAuth2Token>,
}

impl Tokens {
    #[cfg(test)]
    #[must_use]
    pub const fn new(oauth1: Option<OAuth1Token>, oauth2: Option<OAuth2Token>) -> Self {
        Self { oauth1, oauth2 }
    }

    /// Write `oauth1_token.json` and `oauth2_token.json` atomically (`0600` on Unix).
    pub fn export_to_dir(&self, dir: &Path) -> Result<()> {
        if !is_directory(dir) {
            std::fs::create_dir(dir).map_err(|e| Error::io(dir, e))?;
        }
        if let Some(t) = &self.oauth1 {
            write_private(&dir.join(OAUTH1_FILE), &to_json(t)?)?;
        }
        if let Some(t) = &self.oauth2 {
            write_private(&dir.join(OAUTH2_FILE), &to_json(t)?)?;
        }
        Ok(())
    }

    /// Load both token files atomically; leaves existing tokens untouched on failure.
    pub fn load_from_dir(&mut self, dir: &Path) -> Result<()> {
        if !is_directory(dir) {
            return Err(Error::DirectoryNotFound(dir.display().to_string()));
        }
        let oauth1 = read_json(&dir.join(OAUTH1_FILE))?;
        let oauth2 = read_json(&dir.join(OAUTH2_FILE))?;
        self.oauth1 = Some(oauth1);
        self.oauth2 = Some(oauth2);
        Ok(())
    }

    pub fn export(&self) -> Result<(OAuth1Token, OAuth2Token)> {
        match (&self.oauth1, &self.oauth2) {
            (Some(a), Some(b)) => Ok((a.clone(), b.clone())),
            _ => Err(Error::TokenNotFound),
        }
    }

    pub fn load(&mut self, oauth1: OAuth1Token, oauth2: OAuth2Token) {
        self.oauth1 = Some(oauth1);
        self.oauth2 = Some(oauth2);
    }
}

fn is_directory(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_dir())
}

fn to_json<T: Serialize>(t: &T) -> Result<String> {
    serde_json::to_string(t).map_err(Error::Json)
}

fn read_json<T: for<'de> Deserialize<'de>>(p: &Path) -> Result<T> {
    let text = std::fs::read_to_string(p).map_err(|e| Error::io(p, e))?;
    serde_json::from_str(&text).map_err(Error::Json)
}

fn write_private(p: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut tmp = p.as_os_str().to_owned();
    tmp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let tmp = std::path::PathBuf::from(tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())
                .and_then(|()| file.sync_all())
        })
        .and_then(|()| std::fs::rename(&tmp, p));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io(p, e));
    }
    Ok(())
}

/// Format an epoch millisecond timestamp as `YYYY-MM-DDTHH:mm:ss.SSS±HH:MM`
/// matching Luxon's `DateTime.toLocal().toString()`.
pub(crate) fn luxon_iso(ms: i64, offset_secs: i32) -> String {
    let Ok(ts) = Timestamp::from_millisecond(ms) else {
        return "Invalid DateTime".to_owned();
    };
    let Ok(offset) = Offset::from_seconds(offset_secs) else {
        return "Invalid DateTime".to_owned();
    };
    let dt = offset.to_datetime(ts);
    let millis = dt.subsec_nanosecond() / 1_000_000;
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    let off_h = abs / 3600;
    let off_m = (abs % 3600) / 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}{sign}{off_h:02}:{off_m:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        millis
    )
}

enum JsValue {
    Num(f64),
    Str(String),
}

impl JsValue {
    #[allow(clippy::cast_possible_truncation)]
    fn into_json(self) -> Value {
        match self {
            JsValue::Str(s) => Value::String(s),
            JsValue::Num(n) if !n.is_finite() => Value::Null,
            JsValue::Num(n) if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => {
                Value::Number(Number::from(n as i64))
            }
            JsValue::Num(n) => Number::from_f64(n).map_or(Value::Null, Value::Number),
        }
    }
}

fn js_add(now: f64, value: Option<&Value>) -> JsValue {
    match value {
        None | Some(Value::Array(_) | Value::Object(_)) => JsValue::Num(f64::NAN),
        Some(Value::Null) => JsValue::Num(now),
        Some(Value::Bool(b)) => JsValue::Num(now + f64::from(u8::from(*b))),
        Some(Value::Number(n)) => JsValue::Num(now + n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => JsValue::Str(format!("{}{s}", js_number_string(now))),
    }
}

#[allow(clippy::cast_possible_truncation)]
fn js_number_string(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn from_exchange_populates_compatible_expiry_fields() {
        let mut map = Map::new();
        map.insert("access_token".into(), json!("acc-1"));
        map.insert("token_type".into(), json!("Bearer"));
        map.insert("refresh_token".into(), json!("ref-1"));
        map.insert("expires_in".into(), json!(3600));
        map.insert("refresh_token_expires_in".into(), json!(86400));

        // 2026-08-15T20:45:00.123Z in UTC+3 -> 2026-08-15T23:45:00.123+03:00
        let now_ms: i64 = 1_786_826_700_123;
        let token = OAuth2Token::from_exchange(map, now_ms, 3 * 3600).expect("token");
        assert_eq!(token.access_token(), Some("acc-1"));
        assert_eq!(
            token
                .as_map()
                .get("last_update_date")
                .and_then(Value::as_str),
            Some("2026-08-15T23:45:00.123+03:00")
        );
        assert_eq!(
            token.as_map().get("expires_date").and_then(Value::as_str),
            Some("2026-08-16T00:45:00.123+03:00")
        );
        assert_eq!(token.expires_at(), Some(1_786_830_300.123));
        assert_eq!(
            token
                .as_map()
                .get("refresh_token_expires_at")
                .and_then(Value::as_f64),
            Some(1_786_913_100.123)
        );
    }

    #[test]
    fn luxon_iso_handles_utc_and_negative_offsets() {
        let ms: i64 = 1_786_826_700_123;
        assert_eq!(luxon_iso(ms, 0), "2026-08-15T20:45:00.123+00:00");
        assert_eq!(luxon_iso(ms, -4 * 3600), "2026-08-15T16:45:00.123-04:00");
    }

    #[test]
    fn from_exchange_rejects_string_expires_in_and_tolerates_missing() {
        let mut string_exp = Map::new();
        string_exp.insert("expires_in".into(), json!("3600"));
        assert!(matches!(
            OAuth2Token::from_exchange(string_exp, 1_000, 0),
            Err(Error::FromSecondsNotNumeric)
        ));

        let missing_exp = Map::new();
        let token = OAuth2Token::from_exchange(missing_exp, 1_000, 0).expect("missing ok");
        assert_eq!(
            token.as_map().get("expires_date").and_then(Value::as_str),
            Some("Invalid DateTime")
        );
        assert_eq!(token.as_map().get("expires_at"), Some(&Value::Null));
    }

    #[test]
    fn loads_legacy_garmin_connect_token_files_verbatim() {
        let dir = std::env::temp_dir().join(format!(
            "vitals-garmin-proto-tokens-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_oauth1 = r#"{"oauth_token":"tok1","oauth_token_secret":"sec1","mfa_token":"mfa1","domain":"garmin.com"}"#;
        let raw_oauth2 = r#"{"scope":"CONNECT_READ","jti":"abc","token_type":"bearer","access_token":"acc1","refresh_token":"ref1","expires_in":3599,"expires_at":2000000000.5,"refresh_token_expires_in":2591999,"refresh_token_expires_at":2002591999.5,"last_update_date":"2026-08-15T23:45:00.123+03:00","expires_date":"2026-08-16T00:44:59.123+03:00"}"#;
        std::fs::write(dir.join("oauth1_token.json"), raw_oauth1).unwrap();
        std::fs::write(dir.join("oauth2_token.json"), raw_oauth2).unwrap();

        let mut tokens = Tokens::default();
        tokens.load_from_dir(&dir).expect("load legacy files");
        let (o1, o2) = tokens.export().expect("export");
        assert_eq!(o1.oauth_token(), Some("tok1"));
        assert_eq!(o1.oauth_token_secret(), Some("sec1"));
        assert_eq!(
            o1.as_map().get("mfa_token").and_then(Value::as_str),
            Some("mfa1")
        );
        assert_eq!(o2.access_token(), Some("acc1"));
        assert_eq!(o2.expires_at(), Some(2_000_000_000.5));
        assert_eq!(o2.as_map().get("jti").and_then(Value::as_str), Some("abc"));

        let out_dir = dir.join("roundtrip");
        tokens.export_to_dir(&out_dir).expect("export to dir");
        let mut reloaded = Tokens::default();
        reloaded.load_from_dir(&out_dir).expect("reload");
        assert_eq!(reloaded, tokens);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
