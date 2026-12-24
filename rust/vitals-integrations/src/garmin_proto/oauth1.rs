//! OAuth 1.0a HMAC-SHA1 request signing for Garmin Connect token exchange.

use super::error::{Error, Result};
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use rand::RngExt as _;
use sha1::Sha1;
use std::fmt::Write as _;

const NONCE_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const NONCE_LENGTH: usize = 32;

/// A consumer or token key/secret pair. Never prints secrets in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct KeySecret {
    pub key: String,
    pub secret: String,
}

impl std::fmt::Debug for KeySecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeySecret").finish_non_exhaustive()
    }
}

impl KeySecret {
    #[must_use]
    pub fn new(key: &str, secret: &str) -> Self {
        Self {
            key: key.to_owned(),
            secret: secret.to_owned(),
        }
    }
}

/// One OAuth/query parameter value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamValue {
    One(String),
    Many(Vec<String>),
}

/// Signed OAuth 1.0a parameters merged with request data and URL query params.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthParams(Vec<(String, ParamValue)>);

impl OAuthParams {
    #[cfg(test)]
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&ParamValue> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Format the `Authorization: OAuth ...` header (sorted `oauth_*` keys).
    #[must_use]
    pub fn to_header(&self) -> String {
        let fields: Vec<String> = sorted(&self.0)
            .into_iter()
            .filter(|(k, _)| k.starts_with("oauth_"))
            .map(|(k, v)| {
                let v = match v {
                    ParamValue::One(s) => s.as_str(),
                    ParamValue::Many(_) => "",
                };
                format!("{}=\"{}\"", encode(k), encode(v))
            })
            .collect();
        format!("OAuth {}", fields.join(", "))
    }

    /// Query-encode only the `oauth_*` parameters (keeping body params out of the URL).
    #[must_use]
    pub fn to_oauth_query(&self) -> String {
        Self(
            self.0
                .iter()
                .filter(|(k, _)| k.starts_with("oauth_"))
                .cloned()
                .collect(),
        )
        .to_query()
    }

    /// Query-encode all parameters in insertion order.
    #[must_use]
    pub fn to_query(&self) -> String {
        let mut parts = Vec::new();
        for (k, v) in &self.0 {
            match v {
                ParamValue::One(s) => parts.push(format!("{}={}", encode(k), encode(s))),
                ParamValue::Many(list) => {
                    for (i, s) in list.iter().enumerate() {
                        parts.push(format!("{}={}", encode(&format!("{k}[{i}]")), encode(s)));
                    }
                }
            }
        }
        parts.join("&")
    }
}

/// Sign an HTTP request with OAuth 1.0a HMAC-SHA1.
pub fn sign(
    method: &str,
    url: &str,
    data: &[(String, String)],
    consumer: &KeySecret,
    token: Option<&KeySecret>,
    nonce: &str,
    timestamp: u64,
) -> Result<OAuthParams> {
    let mut params: Vec<(String, ParamValue)> = vec![
        (
            "oauth_consumer_key".into(),
            ParamValue::One(consumer.key.clone()),
        ),
        ("oauth_nonce".into(), ParamValue::One(nonce.to_owned())),
        (
            "oauth_signature_method".into(),
            ParamValue::One("HMAC-SHA1".into()),
        ),
        (
            "oauth_timestamp".into(),
            ParamValue::One(timestamp.to_string()),
        ),
        ("oauth_version".into(), ParamValue::One("1.0".into())),
    ];
    if let Some(t) = token {
        params.push(("oauth_token".into(), ParamValue::One(t.key.clone())));
    }

    let mut extra: Vec<(String, ParamValue)> = data
        .iter()
        .map(|(k, v)| (k.clone(), ParamValue::One(v.clone())))
        .collect();
    for (k, v) in de_param_url(url)? {
        insert(&mut extra, k, v);
    }
    for (k, v) in extra {
        insert(&mut params, k, v);
    }

    let base = format!(
        "{}&{}&{}",
        method.to_uppercase(),
        encode(url.split('?').next().unwrap_or_default()),
        encode(&parameter_string(&params))
    );
    let key = signing_key(&consumer.secret, token.map(|t| t.secret.as_str()));
    let mut mac = Hmac::<Sha1>::new_from_slice(key.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC accepts keys of any length"));
    mac.update(base.as_bytes());
    let signature = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    params.push(("oauth_signature".into(), ParamValue::One(signature)));
    Ok(OAuthParams(params))
}

/// Generate a 32-character alphanumeric nonce.
#[must_use]
pub fn nonce() -> String {
    let mut rng = rand::rng();
    (0..NONCE_LENGTH)
        .map(|_| char::from(NONCE_CHARS[rng.random_range(0..NONCE_CHARS.len())]))
        .collect()
}

/// Current Unix timestamp in seconds.
#[must_use]
pub fn timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// RFC 3986 unreserved percent-encoding: keeps `A-Z a-z 0-9 - _ . ~`, encodes all other bytes.
pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(*byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strict percent-decoding matching `decodeURIComponent`.
pub(crate) fn decode_strict(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).copied().and_then(hex_val);
            let lo = bytes.get(i + 2).copied().and_then(hex_val);
            match (hi, lo) {
                (Some(h), Some(l)) => {
                    out.push((h << 4) | l);
                    i += 3;
                }
                _ => return Err(Error::UriMalformed),
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| Error::UriMalformed)
}

/// Lenient form-urlencoded decoding (`+` -> space, invalid `%` escapes kept verbatim).
pub(crate) fn decode_form_lenient(s: &str) -> String {
    let replaced = s.replace('+', " ");
    if !replaced.contains('%') {
        return replaced;
    }
    decode_strict(&replaced).unwrap_or(replaced)
}

fn signing_key(consumer_secret: &str, token_secret: Option<&str>) -> String {
    format!(
        "{}&{}",
        encode(consumer_secret),
        encode(token_secret.unwrap_or_default())
    )
}

fn insert(list: &mut Vec<(String, ParamValue)>, key: String, value: ParamValue) {
    match list.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => list.push((key, value)),
    }
}

fn de_param_url(url: &str) -> Result<Vec<(String, ParamValue)>> {
    let mut out: Vec<(String, ParamValue)> = Vec::new();
    let Some((_, query)) = url.split_once('?') else {
        return Ok(out);
    };
    let query = query.split('?').next().unwrap_or_default();
    for item in query.split('&') {
        let mut parts = item.split('=');
        let key = parts.next().unwrap_or_default().to_owned();
        let raw = parts.next().unwrap_or_default();
        let value = decode_strict(raw)?;
        let Some(i) = out.iter().position(|(k, _)| *k == key) else {
            out.push((key, ParamValue::One(value)));
            continue;
        };
        let slot = &mut out[i].1;
        *slot = match std::mem::replace(slot, ParamValue::One(String::new())) {
            ParamValue::One(first) if !first.is_empty() => ParamValue::Many(vec![first, value]),
            ParamValue::One(_) => ParamValue::One(value),
            ParamValue::Many(mut list) => {
                list.push(value);
                ParamValue::Many(list)
            }
        };
    }
    Ok(out)
}

fn parameter_string(params: &[(String, ParamValue)]) -> String {
    let encoded: Vec<(String, ParamValue)> = params
        .iter()
        .map(|(k, v)| {
            let v = match v {
                ParamValue::One(s) => ParamValue::One(encode(s)),
                ParamValue::Many(list) => {
                    ParamValue::Many(list.iter().map(|s| encode(s)).collect())
                }
            };
            (encode(k), v)
        })
        .collect();
    let mut out = String::new();
    for (k, v) in sorted(&encoded) {
        match v {
            ParamValue::One(s) => {
                let _ = write!(out, "{k}={s}&");
            }
            ParamValue::Many(list) => {
                let mut list = list.clone();
                list.sort();
                for s in list {
                    let _ = write!(out, "{k}={s}&");
                }
            }
        }
    }
    out.pop();
    out
}

fn sorted(params: &[(String, ParamValue)]) -> Vec<(&String, &ParamValue)> {
    let mut v: Vec<(&String, &ParamValue)> = params.iter().map(|(k, v)| (k, v)).collect();
    v.sort_by(|a, b| a.0.cmp(b.0));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc5849_hmac_sha1_signature_vector() {
        // RFC 5849 Section 3.4 / standard OAuth 1.0a test vector:
        // GET http://photos.example.net/photos?file=vacation.jpg&size=original
        let consumer = KeySecret::new("dpf43f3p2l4k3l03", "kd94hf93k423kf44");
        let token = KeySecret::new("nnch734d00sl2jdk", "pfkkdhi9sl3r4s00");
        let params = sign(
            "GET",
            "http://photos.example.net/photos?file=vacation.jpg&size=original",
            &[],
            &consumer,
            Some(&token),
            "kllo9940pd9333jh",
            1191242096,
        )
        .expect("sign");
        assert_eq!(
            params.get("oauth_signature"),
            Some(&ParamValue::One("tR3+Ty81lMeYAr/Fid0kMTYa/WM=".to_string()))
        );
        let header = params.to_header();
        assert!(header.starts_with("OAuth "));
        assert!(header.contains(r#"oauth_signature="tR3%2BTy81lMeYAr%2FFid0kMTYa%2FWM%3D""#));
        assert!(!header.contains("vacation.jpg"));
    }

    #[test]
    fn oauth_query_excludes_body_data_and_malformed_escape_errors() {
        let consumer = KeySecret::new("ck", "cs");
        let token = KeySecret::new("tk", "ts");
        let params = sign(
            "POST",
            "https://connectapi.garmin.com/oauth-service/oauth/exchange/user/2.0",
            &[("mfa_token".into(), "mfa-123".into())],
            &consumer,
            Some(&token),
            "fixednonce",
            1_700_000_000,
        )
        .expect("sign");
        let oauth_query = params.to_oauth_query();
        assert!(!oauth_query.contains("mfa_token"));
        assert!(oauth_query.contains("oauth_consumer_key=ck"));
        assert!(oauth_query.contains("oauth_signature="));

        let err = sign(
            "GET",
            "https://example.com/?bad=%ZZ",
            &[],
            &consumer,
            None,
            "n",
            1,
        )
        .unwrap_err();
        assert!(matches!(err, Error::UriMalformed));
    }

    #[test]
    fn key_secret_debug_is_redacted() {
        let ks = KeySecret::new("my-key", "my-secret");
        let rendered = format!("{ks:?}");
        assert!(!rendered.contains("my-key"));
        assert!(!rendered.contains("my-secret"));
    }
}
