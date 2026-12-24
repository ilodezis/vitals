//! Authenticated HTTP transport, OAuth1->OAuth2 token exchange, single-flight
//! 401 refresh, and 429/427 rate-limit retry handling.

use super::error::{Error, Result};
use super::oauth1::{self, KeySecret};
use super::sso;
use super::token::{OAuth1Token, OAuth2Token, Tokens};
use super::urls::Urls;
use jiff::tz::TimeZone;
use jiff::Timestamp;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, USER_AGENT};
use reqwest::{Method, StatusCode};
use serde_json::{Map, Value};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const AXIOS_ACCEPT: &str = "application/json, text/plain, */*";
const AXIOS_USER_AGENT: &str = "axios/1.18.1";
const USER_AGENT_CONNECTMOBILE: &str = "com.garmin.android.apps.connectmobile";

pub const DEFAULT_RATE_LIMIT_RETRIES: u32 = 3;
pub const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);
const MAX_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(30);

/// Clock abstraction for OAuth1 nonces/timestamps and timezone-aware dates.
pub trait Clock: Send + Sync {
    fn nonce(&self) -> String;
    fn timestamp(&self) -> u64;
    fn now_ms(&self) -> i64;
    /// Local-minus-UTC offset in seconds at epoch millisecond `ms`.
    fn offset_seconds_at(&self, ms: i64) -> i32;
}

/// Default wall-clock implementation using system time and local timezone.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn nonce(&self) -> String {
        oauth1::nonce()
    }

    fn timestamp(&self) -> u64 {
        oauth1::timestamp()
    }

    fn now_ms(&self) -> i64 {
        Timestamp::now().as_millisecond()
    }

    fn offset_seconds_at(&self, ms: i64) -> i32 {
        Timestamp::from_millisecond(ms)
            .map(|ts| TimeZone::system().to_offset(ts).seconds())
            .unwrap_or(0)
    }
}

/// Build the underlying `reqwest::Client` with standard Garmin headers and timeout.
pub fn build_http_client(timeout: Duration) -> Result<reqwest::Client> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(AXIOS_ACCEPT));
    headers.insert(USER_AGENT, HeaderValue::from_static(AXIOS_USER_AGENT));
    reqwest::Client::builder()
        .default_headers(headers)
        .timeout(timeout)
        .build()
        .map_err(Error::transport)
}

async fn body_text(response: reqwest::Response) -> Result<String> {
    let text = response.text().await.map_err(Error::transport)?;
    Ok(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_owned(),
        None => text,
    })
}

pub(crate) async fn send_text(request: reqwest::RequestBuilder) -> Result<String> {
    send_text_with_cookies(request).await.map(|(text, _)| text)
}

pub(crate) async fn send_text_with_cookies(
    request: reqwest::RequestBuilder,
) -> Result<(String, Vec<(String, String)>)> {
    let response = request.send().await.map_err(Error::transport)?;
    let status = response.status();
    let cookies = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let text = body_text(response).await?;
    if status.is_success() {
        Ok((text, cookies))
    } else {
        Err(http_error(status, &text))
    }
}

pub(crate) fn http_error(status: StatusCode, body: &str) -> Error {
    let data = match serde_json::from_str::<Value>(body) {
        Ok(v) => v.to_string(),
        Err(_) => Value::String(body.to_owned()).to_string(),
    };
    Error::Http(format!(
        "ERROR: ({}), {}, {data}",
        status.as_u16(),
        status.canonical_reason().unwrap_or_default()
    ))
}

fn axios_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.as_bytes() {
        if *byte == b' ' {
            out.push('+');
        } else if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' | b':' | b'$' | b','
            )
        {
            out.push(char::from(*byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub(crate) fn with_query(url: &str, query: &[(&str, Option<&str>)]) -> String {
    let serialized = query
        .iter()
        .filter_map(|(k, v)| v.map(|v| format!("{}={}", axios_encode(k), axios_encode(v))))
        .collect::<Vec<_>>()
        .join("&");
    if serialized.is_empty() {
        return url.to_owned();
    }
    let base = url.split_once('#').map_or(url, |(b, _)| b);
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}{serialized}")
}

/// Manages Garmin OAuth consumer credentials, OAuth1/OAuth2 exchange, and refresh.
pub(crate) struct Auth {
    http: reqwest::Client,
    urls: Urls,
    clock: Arc<dyn Clock>,
    consumer: Option<KeySecret>,
    tokens: Tokens,
}

impl Auth {
    pub(crate) fn new(http: reqwest::Client, urls: Urls, clock: Arc<dyn Clock>) -> Self {
        Self {
            http,
            urls,
            clock,
            consumer: None,
            tokens: Tokens::default(),
        }
    }

    pub(crate) fn tokens(&self) -> &Tokens {
        &self.tokens
    }

    pub(crate) fn tokens_mut(&mut self) -> &mut Tokens {
        &mut self.tokens
    }

    pub(crate) async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        self.fetch_oauth_consumer().await?;
        let ticket = sso::login_ticket(&self.http, &self.urls, username, password).await?;
        let oauth1 = self.get_oauth1_token(&ticket).await?;
        self.exchange(&oauth1).await
    }

    pub(crate) async fn fetch_oauth_consumer(&mut self) -> Result<()> {
        let response = self
            .http
            .get(self.urls.oauth_consumer_url())
            .send()
            .await
            .map_err(Error::transport)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::RequestFailed(status.as_u16()));
        }
        let body: Value = response.json().await.map_err(Error::transport)?;
        let field = |k: &str| match body.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        };
        let (key, secret) = (field("consumer_key"), field("consumer_secret"));
        if key.is_empty() || secret.is_empty() {
            return Err(Error::NoOauthConsumer);
        }
        self.consumer = Some(KeySecret::new(&key, &secret));
        Ok(())
    }

    async fn get_oauth1_token(&mut self, ticket: &str) -> Result<OAuth1Token> {
        let consumer = self.consumer.clone().ok_or(Error::NoOauthConsumer)?;
        let query = [
            ("ticket", ticket.to_owned()),
            ("login-url", self.urls.garmin_sso_embed()),
            ("accepts-mfa-tokens", "true".to_owned()),
        ]
        .iter()
        .map(|(k, v)| format!("{}={}", oauth1::encode(k), oauth1::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
        let url = format!("{}/preauthorized?{query}", self.urls.oauth_url());
        let params = oauth1::sign(
            "GET",
            &url,
            &[],
            &consumer,
            None,
            &self.clock.nonce(),
            self.clock.timestamp(),
        )?;
        let body = send_text(
            self.http
                .get(&url)
                .header(reqwest::header::AUTHORIZATION, params.to_header())
                .header(USER_AGENT, USER_AGENT_CONNECTMOBILE),
        )
        .await?;
        let token = parse_oauth1_body(&body);
        self.tokens.oauth1 = Some(token.clone());
        Ok(token)
    }

    async fn exchange(&mut self, oauth1: &OAuth1Token) -> Result<()> {
        self.tokens.oauth2 = None;
        let token = self.exchange_request(oauth1).await?;
        self.tokens.oauth2 = Some(token);
        Ok(())
    }

    pub(crate) async fn refresh_oauth2_token(&mut self) -> Result<()> {
        if self.consumer.is_none() {
            self.fetch_oauth_consumer().await?;
        }
        let (Some(oauth1), Some(_)) = (self.tokens.oauth1.clone(), self.tokens.oauth2.as_ref())
        else {
            return Err(Error::NoTokens);
        };
        let token = self.exchange_request(&oauth1).await?;
        self.tokens.oauth2 = Some(token);
        Ok(())
    }

    async fn exchange_request(&self, oauth1: &OAuth1Token) -> Result<OAuth2Token> {
        let consumer = self.consumer.clone().ok_or(Error::NoOauthConsumer)?;
        let token = KeySecret::new(
            oauth1.oauth_token().unwrap_or_default(),
            oauth1.oauth_token_secret().unwrap_or_default(),
        );
        let base = format!("{}/exchange/user/2.0", self.urls.oauth_url());
        let mfa = oauth1
            .as_map()
            .get("mfa_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty());
        let data: Vec<(String, String)> = mfa
            .map(|t| vec![("mfa_token".to_owned(), t.to_owned())])
            .unwrap_or_default();
        let params = oauth1::sign(
            "POST",
            &base,
            &data,
            &consumer,
            Some(&token),
            &self.clock.nonce(),
            self.clock.timestamp(),
        )?;
        let request = self
            .http
            .post(format!("{base}?{}", params.to_oauth_query()))
            .header(USER_AGENT, USER_AGENT_CONNECTMOBILE)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            );
        let request = match mfa {
            Some(t) => request.body(format!("mfa_token={}", oauth1::encode(t))),
            None => request.header(reqwest::header::CONTENT_LENGTH, "0"),
        };
        let body = send_text(request).await?;
        let response: Map<String, Value> = serde_json::from_str(&body).map_err(Error::Json)?;
        let now = self.clock.now_ms();
        OAuth2Token::from_exchange(response, now, self.clock.offset_seconds_at(now))
    }
}

/// Parse Garmin's flat form-urlencoded OAuth1 response (`oauth_token=...&oauth_token_secret=...`).
pub(crate) fn parse_oauth1_body(body: &str) -> OAuth1Token {
    let mut map: Map<String, Value> = Map::new();
    for part in body.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        let (k, v) = (
            oauth1::decode_form_lenient(k),
            oauth1::decode_form_lenient(v),
        );
        if k.is_empty() {
            continue;
        }
        let entry = map.remove(&k);
        let value = match entry {
            None => Value::String(v),
            Some(Value::Array(mut list)) => {
                list.push(Value::String(v));
                Value::Array(list)
            }
            Some(first) => Value::Array(vec![first, Value::String(v)]),
        };
        map.insert(k, value);
    }
    OAuth1Token::from_map(map)
}

struct State {
    auth: Auth,
    epoch: u64,
    last_refresh_error: Option<String>,
}

enum Body<'a> {
    Empty,
    Json(&'a Value),
}

/// Authenticated Garmin HTTP client with single-flight 401 refresh and rate-limit retries.
pub(crate) struct HttpClient {
    http: reqwest::Client,
    state: tokio::sync::Mutex<State>,
    refresh_deadline: Duration,
    rate_limit_retries: u32,
    rate_limit_backoff: Duration,
}

impl HttpClient {
    pub(crate) fn new(
        http: reqwest::Client,
        urls: Urls,
        clock: Arc<dyn Clock>,
        refresh_deadline: Duration,
    ) -> Self {
        let auth = Auth::new(http.clone(), urls, clock);
        Self {
            http,
            state: tokio::sync::Mutex::new(State {
                auth,
                epoch: 0,
                last_refresh_error: None,
            }),
            refresh_deadline,
            rate_limit_retries: DEFAULT_RATE_LIMIT_RETRIES,
            rate_limit_backoff: DEFAULT_RATE_LIMIT_BACKOFF,
        }
    }

    #[must_use]
    pub(crate) fn with_rate_limit(mut self, retries: u32, backoff: Duration) -> Self {
        self.rate_limit_retries = retries;
        self.rate_limit_backoff = backoff;
        self
    }

    pub(crate) async fn login(&self, username: &str, password: &str) -> Result<()> {
        self.state.lock().await.auth.login(username, password).await
    }

    pub(crate) async fn tokens(&self) -> Tokens {
        self.state.lock().await.auth.tokens().clone()
    }

    pub(crate) async fn load_tokens(&self, oauth1: OAuth1Token, oauth2: OAuth2Token) {
        self.state
            .lock()
            .await
            .auth
            .tokens_mut()
            .load(oauth1, oauth2);
    }

    pub(crate) async fn load_tokens_from_dir(&self, dir: &Path) -> Result<()> {
        self.state.lock().await.auth.tokens_mut().load_from_dir(dir)
    }

    pub(crate) async fn get(&self, url: &str) -> Result<Value> {
        finish(self.request(Method::GET, url, Body::Empty).await?).await
    }

    pub(crate) async fn get_with_query(
        &self,
        url: &str,
        query: &[(&str, Option<&str>)],
    ) -> Result<Value> {
        self.get(&with_query(url, query)).await
    }

    pub(crate) async fn post(&self, url: &str, data: Option<&Value>) -> Result<Value> {
        finish(self.request(Method::POST, url, body_of(data)).await?).await
    }

    pub(crate) async fn delete_verb(&self, url: &str) -> Result<Value> {
        finish(self.request(Method::DELETE, url, Body::Empty).await?).await
    }

    async fn request(
        &self,
        method: Method,
        url: &str,
        body: Body<'_>,
    ) -> Result<reqwest::Response> {
        let (sent, epoch) = {
            let s = self.state.lock().await;
            (access_token(&s.auth), s.epoch)
        };
        let response = self
            .send_limited(&method, url, &body, sent.as_deref())
            .await?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let Some(sent) = sent else {
            return Err(Error::NotLoggedIn);
        };
        let fresh = self.token_after_401(&sent, epoch).await?;
        self.send_limited(&method, url, &body, Some(&fresh)).await
    }

    async fn send_limited(
        &self,
        method: &Method,
        url: &str,
        body: &Body<'_>,
        token: Option<&str>,
    ) -> Result<reqwest::Response> {
        let mut attempt: u32 = 0;
        loop {
            let response = self.send(method, url, body, token).await?;
            let status = response.status().as_u16();
            if status != 429 && status != 427 {
                return Ok(response);
            }
            let retry_after_secs = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let wait = match retry_after_secs {
                Some(secs) => Duration::from_secs(secs),
                None => self
                    .rate_limit_backoff
                    .saturating_mul(2u32.saturating_pow(attempt))
                    .min(MAX_RATE_LIMIT_BACKOFF),
            };
            if attempt >= self.rate_limit_retries || wait > MAX_RATE_LIMIT_WAIT {
                return Err(Error::RateLimited {
                    status,
                    retry_after_secs,
                });
            }
            attempt += 1;
            tokio::time::sleep(wait).await;
        }
    }

    async fn token_after_401(&self, sent: &str, seen_epoch: u64) -> Result<String> {
        let mut s = self.state.lock().await;
        match access_token(&s.auth) {
            Some(current) if current != sent => return Ok(current),
            None => return Err(Error::NotLoggedIn),
            Some(_) => {}
        }
        if s.epoch != seen_epoch {
            let text = s
                .last_refresh_error
                .clone()
                .unwrap_or_else(|| Error::NoTokens.to_string());
            return Err(Error::RefreshFailed(text));
        }
        let outcome = match tokio::time::timeout(
            self.refresh_deadline,
            s.auth.refresh_oauth2_token(),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(Error::RefreshTimeout(self.refresh_deadline.as_millis())),
        };
        s.epoch += 1;
        match outcome {
            Ok(()) => {
                s.last_refresh_error = None;
                access_token(&s.auth).ok_or(Error::NoTokens)
            }
            Err(e) => {
                s.last_refresh_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    async fn send(
        &self,
        method: &Method,
        url: &str,
        body: &Body<'_>,
        token: Option<&str>,
    ) -> Result<reqwest::Response> {
        let mut request = self.http.request(method.clone(), url);
        if let Some(t) = token {
            let bearer = format!("Bearer {t}");
            request = match HeaderValue::from_str(&bearer) {
                Ok(mut value) => {
                    value.set_sensitive(true);
                    request.header(reqwest::header::AUTHORIZATION, value)
                }
                Err(_) => request.header(reqwest::header::AUTHORIZATION, bearer),
            };
        }
        request = match body {
            Body::Empty if *method == Method::GET || *method == Method::DELETE => request,
            Body::Empty => request
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .header(reqwest::header::CONTENT_LENGTH, "0"),
            Body::Json(v) => request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(v.to_string()),
        };
        request.send().await.map_err(Error::transport)
    }
}

fn body_of(data: Option<&Value>) -> Body<'_> {
    match data {
        None | Some(Value::Null) => Body::Empty,
        Some(v) => Body::Json(v),
    }
}

fn access_token(auth: &Auth) -> Option<String> {
    auth.tokens()
        .oauth2
        .as_ref()
        .and_then(|t| t.access_token())
        .map(str::to_owned)
}

async fn finish(response: reqwest::Response) -> Result<Value> {
    let status = response.status();
    let text = body_text(response).await?;
    if !status.is_success() {
        return Err(http_error(status, &text));
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_query_matches_axios_encoding_and_strips_fragments() {
        assert_eq!(
            with_query("http://x/a?b=1#frag", &[("c", Some("2"))]),
            "http://x/a?b=1&c=2"
        );
        assert_eq!(with_query("http://x/a#f", &[("k", None)]), "http://x/a#f");
        assert_eq!(
            with_query("http://x/a", &[("scorecard ids", Some("1"))]),
            "http://x/a?scorecard+ids=1"
        );
    }

    #[test]
    fn parse_oauth1_body_parses_tokens_and_mfa() {
        let token =
            parse_oauth1_body("oauth_token=abc%2B1&oauth_token_secret=sec+ret&mfa_token=mfa99");
        assert_eq!(token.oauth_token(), Some("abc+1"));
        assert_eq!(token.oauth_token_secret(), Some("sec ret"));
        assert_eq!(
            token.as_map().get("mfa_token").and_then(Value::as_str),
            Some("mfa99")
        );
    }
}
