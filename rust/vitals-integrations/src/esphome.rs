//! Client for the environment station (an ESPHome box on the LAN).
//!
//! One whitelisted request, no redirects, bounded response size, and stable
//! error codes — the same safety contract as the Python client.

use crate::http::{read_response_capped, validate_origin_url, CappedBodyError};
use serde_json::{Map, Value};
use std::time::Duration;
use vitals_core::config::CoreConfig;

pub const SNAPSHOT_PATH: &str = "/text_sensor/env_snapshot";
pub const ALLOWED_PATHS: &[&str] = &[SNAPSHOT_PATH];

pub const CONTRACT_VERSION: i64 = 1;
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub const MAX_BOOT_CHARS: usize = 16;
pub const MAX_EXTRA_KEYS: usize = 32;
pub const MAX_EXTRA_KEY_CHARS: usize = 32;
pub const MAX_EXTRA_BYTES: usize = 2048;

pub const NOT_CONFIGURED: &str = "not_configured";
pub const TIMEOUT_ERR: &str = "timeout";
pub const UNREACHABLE: &str = "unreachable";
pub const UNAUTHORIZED: &str = "unauthorized";
pub const BAD_STATUS: &str = "bad_status";
pub const TOO_LARGE: &str = "too_large";
pub const BAD_RESPONSE: &str = "bad_response";
pub const UNSUPPORTED_VERSION: &str = "unsupported_version";

const NON_FINITE_SENTINEL: &str = "__vitals_non_finite__";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct StationError {
    pub code: String,
    pub message: String,
}

impl StationError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for StationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            f.write_str(&self.code)
        } else {
            f.write_str(&self.message)
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StationSnapshot {
    pub boot: String,
    pub seq: i64,
    pub t: Option<i64>,
    pub co2: Option<i64>,
    pub temp: Option<f64>,
    pub rh: Option<f64>,
    pub lux: Option<f64>,
    pub extra: Map<String, Value>,
}

fn bad(message: impl Into<String>) -> StationError {
    StationError::new(BAD_RESPONSE, message)
}

/// `http(s)://host[:port]` and nothing else; returns it without a trailing slash.
pub fn check_base_url(base_url: &str) -> Result<String, StationError> {
    validate_origin_url(base_url).ok_or_else(|| {
        StationError::new(
            NOT_CONFIGURED,
            "station address must look like http://host[:port]",
        )
    })
}

fn python_round(value: f64) -> f64 {
    value.round_ties_even()
}

/// Replace Python's non-standard `NaN` / `Infinity` / `-Infinity` tokens
/// outside strings with a marker so the rest of the contract validation can
/// treat them as non-finite numbers (missing readings, invalid `t`).
fn sanitize_non_finite(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some((index, ch)) = chars.next() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        let rest = &input[index..];
        if rest.starts_with("-Infinity") {
            out.push('"');
            out.push_str(NON_FINITE_SENTINEL);
            out.push('"');
            for _ in 0..8 {
                chars.next();
            }
            continue;
        }
        if rest.starts_with("Infinity") {
            out.push('"');
            out.push_str(NON_FINITE_SENTINEL);
            out.push('"');
            for _ in 0..7 {
                chars.next();
            }
            continue;
        }
        if rest.starts_with("NaN") {
            out.push('"');
            out.push_str(NON_FINITE_SENTINEL);
            out.push('"');
            for _ in 0..2 {
                chars.next();
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn reading(raw: Option<&Value>, name: &str) -> Result<Option<f64>, StationError> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(_)) => Err(bad(format!("{name} is not a number"))),
        Some(Value::Number(number)) => Ok(number.as_f64().filter(|value| value.is_finite())),
        Some(Value::String(text)) if text == NON_FINITE_SENTINEL => Ok(None),
        Some(_) => Err(bad(format!("{name} is not a number"))),
    }
}

/// The station's HTTP body → a validated snapshot (contract v1).
pub fn parse_snapshot(body: &[u8]) -> Result<StationSnapshot, StationError> {
    let text = std::str::from_utf8(body).map_err(|_| bad("response is not JSON"))?;
    let sanitized = sanitize_non_finite(text);
    let outer: Value = serde_json::from_str(&sanitized).map_err(|_| bad("response is not JSON"))?;
    let outer_map = outer
        .as_object()
        .ok_or_else(|| bad("response is not an object"))?;

    let inner_value = outer_map.get("value").unwrap_or(&outer).clone();
    let inner_value = if let Value::String(text) = inner_value {
        let sanitized = sanitize_non_finite(&text);
        serde_json::from_str::<Value>(&sanitized).map_err(|_| bad("snapshot value is not JSON"))?
    } else {
        inner_value
    };
    let inner = inner_value
        .as_object()
        .ok_or_else(|| bad("snapshot is not an object"))?;

    let version = match inner.get("v") {
        Some(Value::Number(number)) if number.is_i64() => number.as_i64().unwrap_or_default(),
        _ => return Err(bad("snapshot has no contract version")),
    };
    if version != CONTRACT_VERSION {
        return Err(StationError::new(
            UNSUPPORTED_VERSION,
            format!("unsupported contract version {version}"),
        ));
    }

    let boot = match inner.get("boot") {
        Some(Value::String(text)) if !text.is_empty() && text.chars().count() <= MAX_BOOT_CHARS => {
            text.clone()
        }
        _ => return Err(bad("snapshot has no valid boot id")),
    };

    let seq = match inner.get("seq") {
        Some(Value::Number(number)) if number.is_i64() => {
            let value = number.as_i64().unwrap_or(-1);
            if value < 0 {
                return Err(bad("snapshot has no valid seq"));
            }
            value
        }
        _ => return Err(bad("snapshot has no valid seq")),
    };

    let t = match inner.get("t") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(_)) => return Err(bad("t is not a number")),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(value) if value.is_finite() => {
                if value > 0.0 {
                    Some(value as i64)
                } else {
                    None
                }
            }
            _ => return Err(bad("t is not a number")),
        },
        Some(Value::String(text)) if text == NON_FINITE_SENTINEL => {
            return Err(bad("t is not a number"))
        }
        _ => return Err(bad("t is not a number")),
    };

    let co2 = reading(inner.get("co2"), "co2")?;
    let temp = reading(inner.get("temp"), "temp")?;
    let rh = reading(inner.get("rh"), "rh")?;
    let lux = reading(inner.get("lux"), "lux")?;

    let known = ["v", "boot", "seq", "t", "co2", "temp", "rh", "lux"];
    let mut extra = Map::new();
    for (key, value) in inner {
        if known.contains(&key.as_str()) {
            continue;
        }
        let value = if value.as_str() == Some(NON_FINITE_SENTINEL) {
            Value::Null
        } else {
            value.clone()
        };
        extra.insert(key.clone(), value);
    }
    if extra.len() > MAX_EXTRA_KEYS
        || extra
            .keys()
            .any(|key| key.chars().count() > MAX_EXTRA_KEY_CHARS)
    {
        return Err(bad("snapshot carries too many extra fields"));
    }
    let extra_json =
        serde_json::to_string(&Value::Object(extra.clone())).unwrap_or_else(|_| String::new());
    if extra_json.chars().count() > MAX_EXTRA_BYTES {
        return Err(bad("snapshot extras are too large"));
    }

    Ok(StationSnapshot {
        boot,
        seq,
        t,
        co2: co2.map(|value| python_round(value) as i64),
        temp,
        rh,
        lux,
        extra,
    })
}

pub struct StationClient {
    base_url: String,
    user: String,
    password: String,
    http: reqwest::Client,
}

impl StationClient {
    pub fn new(base_url: &str, user: &str, password: &str) -> Result<Self, StationError> {
        Self::with_timeouts(base_url, user, password, CONNECT_TIMEOUT, REQUEST_TIMEOUT)
    }

    pub fn with_timeouts(
        base_url: &str,
        user: &str,
        password: &str,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Result<Self, StationError> {
        let base_url = check_base_url(base_url)?;
        let http = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| {
                StationError::new(UNREACHABLE, "could not initialise station HTTP client")
            })?;
        Ok(Self {
            base_url,
            user: user.to_string(),
            password: password.to_string(),
            http,
        })
    }

    pub fn from_config(core: &CoreConfig) -> Result<Self, StationError> {
        Self::new(
            &core.env_station_url,
            &core.env_station_user,
            &core.env_station_password,
        )
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn network_error(error: &reqwest::Error) -> StationError {
        if error.is_timeout() {
            return StationError::new(TIMEOUT_ERR, "station did not answer in time");
        }
        let kind = if error.is_connect() {
            "ConnectError"
        } else if error.is_body() {
            "ReadError"
        } else if error.is_request() {
            "RequestError"
        } else {
            "TransportError"
        };
        StationError::new(UNREACHABLE, format!("station is unreachable ({kind})"))
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, StationError> {
        if !ALLOWED_PATHS.contains(&path) {
            return Err(bad("path is not allowed"));
        }
        let mut request = self.http.get(format!("{}{}", self.base_url, path));
        if !self.user.is_empty() {
            request = request.basic_auth(&self.user, Some(&self.password));
        }
        let response = request
            .send()
            .await
            .map_err(|error| Self::network_error(&error))?;

        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(StationError::new(
                UNAUTHORIZED,
                "station refused the credentials",
            ));
        }
        if status != reqwest::StatusCode::OK {
            return Err(StationError::new(
                BAD_STATUS,
                format!("station answered {}", status.as_u16()),
            ));
        }
        read_response_capped(response, MAX_RESPONSE_BYTES)
            .await
            .map_err(|err| match err {
                CappedBodyError::TooLarge { .. } => {
                    StationError::new(TOO_LARGE, "response is larger than 256 KB")
                }
                CappedBodyError::Request(error) => Self::network_error(&error),
            })
    }

    pub async fn snapshot(&self) -> Result<StationSnapshot, StationError> {
        parse_snapshot(&self.get(SNAPSHOT_PATH).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{recorded, spawn_mock, MockResponse};
    use base64::Engine as _;

    fn esphome_body(snapshot: &Value) -> Vec<u8> {
        let value = serde_json::to_string(snapshot).unwrap();
        serde_json::json!({
            "id": "text_sensor-env_snapshot",
            "value": value,
            "state": value
        })
        .to_string()
        .into_bytes()
    }

    fn snapshot() -> Value {
        serde_json::json!({
            "v": 1,
            "boot": "9f3a1c2e",
            "seq": 18234,
            "t": 1759600230,
            "up": 547020,
            "co2": 812,
            "temp": 21.4,
            "rh": 41.2,
            "lux": null,
            "rssi": -61,
            "heap": 142336,
            "fw": "env-1.1.0"
        })
    }

    fn error_code(result: Result<StationSnapshot, StationError>) -> String {
        result.unwrap_err().code
    }

    // ── Parsing the contract ──────────────────────────────────────────────

    #[test]
    fn documented_snapshot_parses_and_keeps_extras() {
        let snap = parse_snapshot(&esphome_body(&snapshot())).expect("snapshot");
        assert_eq!(snap.boot, "9f3a1c2e");
        assert_eq!(snap.seq, 18234);
        assert_eq!(snap.t, Some(1759600230));
        assert_eq!(snap.co2, Some(812));
        assert_eq!(snap.temp, Some(21.4));
        assert_eq!(snap.rh, Some(41.2));
        assert_eq!(snap.lux, None);
        assert_eq!(snap.extra.get("rssi"), Some(&serde_json::json!(-61)));
        assert_eq!(snap.extra.get("fw"), Some(&serde_json::json!("env-1.1.0")));
        assert!(!snap.extra.contains_key("lux"));
    }

    #[test]
    fn station_without_a_clock_has_no_t() {
        let mut body = snapshot();
        body["t"] = serde_json::json!(0);
        assert_eq!(parse_snapshot(&esphome_body(&body)).unwrap().t, None);
        body["t"] = Value::Null;
        assert_eq!(parse_snapshot(&esphome_body(&body)).unwrap().t, None);
    }

    #[test]
    fn unknown_fields_land_in_extra() {
        let mut body = snapshot();
        body["lux"] = serde_json::json!(3.5);
        body["lux_max"] = serde_json::json!(9.0);
        body["chip_t"] = serde_json::json!(38.5);
        let snap = parse_snapshot(&esphome_body(&body)).unwrap();
        assert_eq!(snap.lux, Some(3.5));
        assert_eq!(snap.extra.get("lux_max"), Some(&serde_json::json!(9.0)));
        assert_eq!(snap.extra.get("chip_t"), Some(&serde_json::json!(38.5)));
        assert!(!snap.extra.contains_key("lux"));
    }

    #[test]
    fn missing_sensor_values_are_none_not_zero() {
        let mut body = snapshot();
        body["co2"] = Value::Null;
        body["temp"] = Value::Null;
        body["rh"] = Value::Null;
        let snap = parse_snapshot(&esphome_body(&body)).unwrap();
        assert_eq!((snap.co2, snap.temp, snap.rh), (None, None, None));
    }

    #[test]
    fn non_finite_readings_are_missing() {
        let body = br#"{"v":1,"boot":"b","seq":3,"t":0,"co2":NaN,"temp":Infinity,"rh":41.0}"#;
        let snap = parse_snapshot(body).expect("non-finite readings");
        assert_eq!((snap.co2, snap.temp, snap.rh), (None, None, Some(41.0)));
        let body = br#"{"v":1,"boot":"b","seq":3,"t":-Infinity}"#;
        assert_eq!(error_code(parse_snapshot(body)), BAD_RESPONSE);
    }

    #[test]
    fn co2_rounds_half_to_even_like_python_round() {
        let mut body = snapshot();
        body["co2"] = serde_json::json!(812.5);
        assert_eq!(parse_snapshot(&esphome_body(&body)).unwrap().co2, Some(812));
        body["co2"] = serde_json::json!(813.5);
        assert_eq!(parse_snapshot(&esphome_body(&body)).unwrap().co2, Some(814));
        body["co2"] = serde_json::json!(812.6);
        assert_eq!(parse_snapshot(&esphome_body(&body)).unwrap().co2, Some(813));
    }

    #[test]
    fn snapshot_can_arrive_unwrapped() {
        let snap = parse_snapshot(snapshot().to_string().as_bytes()).unwrap();
        assert_eq!(snap.seq, 18234);
    }

    #[test]
    fn malformed_snapshots_are_rejected() {
        let malformed: Vec<Vec<u8>> = vec![
            b"not json".to_vec(),
            b"[]".to_vec(),
            br#"{"value": "not json either"}"#.to_vec(),
            br#"{"value": "[1, 2]"}"#.to_vec(),
            esphome_body(&{
                let mut body = snapshot();
                body["boot"] = serde_json::json!("");
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body["boot"] = serde_json::json!("x".repeat(MAX_BOOT_CHARS + 1));
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body["boot"] = serde_json::json!(5);
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body["seq"] = serde_json::json!(-1);
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body["seq"] = serde_json::json!(true);
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body["seq"] = serde_json::json!("12");
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body["co2"] = serde_json::json!("812");
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body["temp"] = serde_json::json!(true);
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body["t"] = serde_json::json!("soon");
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body.as_object_mut().unwrap().remove("v");
                body
            }),
            esphome_body(&{
                let mut body = snapshot();
                body.as_object_mut().unwrap().remove("boot");
                body
            }),
        ];
        for body in malformed {
            assert_eq!(
                error_code(parse_snapshot(&body)),
                BAD_RESPONSE,
                "body: {}",
                String::from_utf8_lossy(&body)
            );
        }
    }

    #[test]
    fn another_contract_version_is_named_as_such() {
        let mut body = snapshot();
        body["v"] = serde_json::json!(2);
        assert_eq!(
            error_code(parse_snapshot(&esphome_body(&body))),
            UNSUPPORTED_VERSION
        );
    }

    #[test]
    fn runaway_extras_are_refused() {
        let mut body = snapshot();
        for i in 0..=MAX_EXTRA_KEYS {
            body[format!("k{i}")] = serde_json::json!(1);
        }
        assert_eq!(
            error_code(parse_snapshot(&esphome_body(&body))),
            BAD_RESPONSE
        );

        let mut body = snapshot();
        body["x".repeat(MAX_EXTRA_KEY_CHARS + 1)] = serde_json::json!(1);
        assert_eq!(
            error_code(parse_snapshot(&esphome_body(&body))),
            BAD_RESPONSE
        );

        let mut body = snapshot();
        body["blob"] = serde_json::json!("x".repeat(MAX_EXTRA_BYTES + 1));
        assert_eq!(
            error_code(parse_snapshot(&esphome_body(&body))),
            BAD_RESPONSE
        );
    }

    #[test]
    fn base_url_must_be_a_bare_origin() {
        for url in [
            "",
            "station.test",
            "ftp://station.test",
            "http://user:pw@station.test",
            "http://station.test/admin",
            "http://station.test/?x=1",
            "http://station.test/#frag",
        ] {
            let err = StationClient::new(url, "", "").err().expect("rejected");
            assert_eq!(err.code, NOT_CONFIGURED, "url: {url}");
            assert!(!err.message.contains("station.test") || url == "station.test");
        }
        for url in [
            "http://station.test",
            "http://station.test/",
            "http://station.test:8080",
            "https://station.test",
        ] {
            StationClient::new(url, "", "").expect("valid station origin");
        }
    }

    // ── The network ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn poll_asks_for_exactly_the_snapshot_with_basic_auth() {
        let mut server = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            esphome_body(&snapshot()),
        )])
        .await;
        let client = StationClient::new(&server.base_url, "station", "s3cret").unwrap();
        let snap = client.snapshot().await.expect("snapshot");
        assert_eq!(snap.seq, 18234);
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].target, SNAPSHOT_PATH);
        let auth = reqs[0].header("authorization").expect("basic auth");
        let encoded = auth.strip_prefix("Basic ").expect("basic scheme");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("base64");
        assert_eq!(decoded, b"station:s3cret");
    }

    #[tokio::test]
    async fn no_credentials_means_no_authorization_header() {
        let mut server = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            esphome_body(&snapshot()),
        )])
        .await;
        let client = StationClient::new(&server.base_url, "", "").unwrap();
        client.snapshot().await.expect("snapshot");
        server.wait().await;
        let reqs = recorded(&server.requests);
        assert!(reqs[0].header("authorization").is_none());
    }

    #[tokio::test]
    async fn http_failures_are_coded() {
        for (status, reason, expected) in [
            (401, "Unauthorized", UNAUTHORIZED),
            (403, "Forbidden", UNAUTHORIZED),
            (404, "Not Found", BAD_STATUS),
            (500, "Internal Server Error", BAD_STATUS),
        ] {
            let mut server = spawn_mock(vec![MockResponse::json(status, reason, "{}")]).await;
            let client = StationClient::new(&server.base_url, "", "").unwrap();
            assert_eq!(
                client.snapshot().await.unwrap_err().code,
                expected,
                "status {status}"
            );
            server.wait().await;
        }
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let mut server = spawn_mock(vec![MockResponse::json(302, "Found", "{}")
            .with_header("Location", "http://elsewhere.test/steal")])
        .await;
        let client = StationClient::new(&server.base_url, "", "").unwrap();
        let err = client.snapshot().await.unwrap_err();
        assert_eq!(err.code, BAD_STATUS);
        server.wait().await;
        assert_eq!(recorded(&server.requests).len(), 1);
    }

    #[tokio::test]
    async fn timeout_is_coded_as_timeout() {
        let server = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            esphome_body(&snapshot()),
        )
        .with_delay(Duration::from_millis(300))])
        .await;
        let client = StationClient::with_timeouts(
            &server.base_url,
            "",
            "",
            Duration::from_millis(100),
            Duration::from_millis(50),
        )
        .unwrap();
        let err = client.snapshot().await.unwrap_err();
        assert_eq!(err.code, TIMEOUT_ERR);
    }

    #[tokio::test]
    async fn unreachable_station_does_not_leak_the_address() {
        let (_socket, addr) = crate::test_http::unreachable_endpoint();
        let base = format!("http://{addr}");
        let client = StationClient::new(&base, "", "").unwrap();
        let err = client.snapshot().await.unwrap_err();
        assert_eq!(err.code, UNREACHABLE);
        assert!(!err.message.contains(&addr.ip().to_string()));
        assert!(!err.message.contains(&base));
    }

    #[tokio::test]
    async fn oversized_response_is_refused_by_declared_length() {
        let server = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            esphome_body(&snapshot()),
        )
        .with_header("Content-Length", &(MAX_RESPONSE_BYTES + 1).to_string())])
        .await;
        let client = StationClient::new(&server.base_url, "", "").unwrap();
        assert_eq!(client.snapshot().await.unwrap_err().code, TOO_LARGE);
    }

    #[tokio::test]
    async fn oversized_response_is_refused_while_streaming() {
        let server = spawn_mock(vec![MockResponse::json(
            200,
            "OK",
            vec![b'x'; MAX_RESPONSE_BYTES + 10],
        )
        .without_content_length()])
        .await;
        let client = StationClient::new(&server.base_url, "", "").unwrap();
        assert_eq!(client.snapshot().await.unwrap_err().code, TOO_LARGE);
    }

    #[tokio::test]
    async fn only_whitelisted_paths_can_be_requested() {
        let client = StationClient::new("http://station.test", "", "").unwrap();
        assert_eq!(client.get("/restart").await.unwrap_err().code, BAD_RESPONSE);
        assert_eq!(
            client
                .get("http://other.test/text_sensor/env_snapshot")
                .await
                .unwrap_err()
                .code,
            BAD_RESPONSE
        );
    }
}
