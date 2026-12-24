//! High-level Garmin Connect client facade covering the endpoints used by Vitals.

use super::error::{Error, Result};
use super::http::{
    build_http_client, Clock, HttpClient, SystemClock, DEFAULT_RATE_LIMIT_BACKOFF,
    DEFAULT_RATE_LIMIT_RETRIES,
};
use super::oauth1;
use super::token::{OAuth1Token, OAuth2Token};
use super::urls::Urls;
use jiff::civil::DateTime;
use jiff::tz::{Offset, TimeZone};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
pub const DEFAULT_REFRESH_DEADLINE: Duration = Duration::from_secs(90);

/// Garmin SSO credentials. Password is redacted in `Debug`.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Credentials {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Weight unit sent to Garmin's weigh-in endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeightUnit {
    Kilograms,
    #[allow(dead_code)]
    Pounds,
}

impl WeightUnit {
    const fn key(self) -> &'static str {
        match self {
            Self::Kilograms => "kg",
            Self::Pounds => "lbs",
        }
    }
}

/// Optional filters for `GarminConnect::search_activities`.
#[derive(Debug, Clone, Default)]
pub struct ActivityFilters {
    pub activity_type: Option<String>,
    pub sub_activity_type: Option<String>,
    pub start_date: Option<Timestamp>,
    pub end_date: Option<Timestamp>,
    pub ascending: bool,
    pub search: Option<String>,
}

impl ActivityFilters {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn start_date(mut self, day: Timestamp) -> Self {
        self.start_date = Some(day);
        self
    }

    #[must_use]
    pub const fn end_date(mut self, day: Timestamp) -> Self {
        self.end_date = Some(day);
        self
    }
}

/// Builder for [`GarminConnect`].
#[must_use = "a Builder does nothing until `build` is called"]
pub struct Builder {
    credentials: Credentials,
    urls: Urls,
    clock: Arc<dyn Clock>,
    request_timeout: Duration,
    refresh_deadline: Duration,
    rate_limit_retries: u32,
    rate_limit_backoff: Duration,
}

impl Builder {
    pub fn domain(mut self, domain: &str) -> Self {
        let consumer = self.urls.oauth_consumer_url();
        self.urls = Urls::new(domain).with_oauth_consumer_url(&consumer);
        self
    }

    pub fn base_urls(mut self, sso_origin: &str, connect_api: &str, connect_modern: &str) -> Self {
        let consumer = self.urls.oauth_consumer_url();
        self.urls = Urls::with_bases(sso_origin, connect_api, connect_modern)
            .with_oauth_consumer_url(&consumer);
        self
    }

    pub fn oauth_consumer_url(mut self, url: &str) -> Self {
        self.urls = self.urls.with_oauth_consumer_url(url);
        self
    }

    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn refresh_deadline(mut self, deadline: Duration) -> Self {
        self.refresh_deadline = deadline;
        self
    }

    pub fn rate_limit_retries(mut self, retries: u32) -> Self {
        self.rate_limit_retries = retries;
        self
    }

    #[allow(dead_code)]
    pub fn rate_limit_backoff(mut self, backoff: Duration) -> Self {
        self.rate_limit_backoff = backoff;
        self
    }

    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn build(self) -> Result<GarminConnect> {
        let http = build_http_client(self.request_timeout)?;
        let client = HttpClient::new(
            http,
            self.urls.clone(),
            self.clock.clone(),
            self.refresh_deadline,
        )
        .with_rate_limit(self.rate_limit_retries, self.rate_limit_backoff);
        Ok(GarminConnect {
            credentials: self.credentials,
            urls: self.urls,
            client,
            clock: self.clock,
            display_name: tokio::sync::OnceCell::new(),
        })
    }
}

/// Native Garmin Connect protocol client.
pub struct GarminConnect {
    credentials: Credentials,
    urls: Urls,
    client: HttpClient,
    clock: Arc<dyn Clock>,
    display_name: tokio::sync::OnceCell<String>,
}

impl fmt::Debug for GarminConnect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GarminConnect")
            .field("credentials", &self.credentials)
            .field("urls", &self.urls)
            .finish_non_exhaustive()
    }
}

fn format_date(dt: DateTime) -> String {
    format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day())
}

fn format_millis_stamp(dt: DateTime) -> String {
    let millis = dt.subsec_nanosecond() / 1_000_000;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        millis
    )
}

fn stamps_in_tz(
    method: &'static str,
    instant: Timestamp,
    time_zone: &str,
) -> Result<(String, String, String)> {
    let tz = TimeZone::get(time_zone).map_err(|_| {
        Error::in_method(
            method,
            Error::InvalidTimeZone(time_zone.to_owned()).to_string(),
        )
    })?;
    let local_dt = tz.to_datetime(instant);
    let gmt_dt = TimeZone::UTC.to_datetime(instant);
    Ok((
        format_date(local_dt),
        format_millis_stamp(local_dt),
        format_millis_stamp(gmt_dt),
    ))
}

fn day_in_tz(method: &'static str, instant: Timestamp, time_zone: &str) -> Result<String> {
    let tz = TimeZone::get(time_zone).map_err(|_| {
        Error::in_method(
            method,
            Error::InvalidTimeZone(time_zone.to_owned()).to_string(),
        )
    })?;
    Ok(format_date(tz.to_datetime(instant)))
}

fn checked_id(method: &'static str, name: &str, id: u64) -> Result<u64> {
    if id == 0 {
        return Err(Error::in_method(method, format!("Missing {name}")));
    }
    Ok(id)
}

fn checked_activity_id(method: &'static str, activity_id: u64) -> Result<u64> {
    if activity_id == 0 {
        return Err(Error::in_method(
            method,
            Error::MissingActivityId.to_string(),
        ));
    }
    Ok(activity_id)
}

impl GarminConnect {
    pub fn builder(credentials: Credentials) -> Builder {
        Builder {
            credentials,
            urls: Urls::default(),
            clock: Arc::new(SystemClock),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            refresh_deadline: DEFAULT_REFRESH_DEADLINE,
            rate_limit_retries: DEFAULT_RATE_LIMIT_RETRIES,
            rate_limit_backoff: DEFAULT_RATE_LIMIT_BACKOFF,
        }
    }

    pub fn urls(&self) -> &Urls {
        &self.urls
    }

    pub async fn login(&self) -> Result<()> {
        self.client
            .login(&self.credentials.username, &self.credentials.password)
            .await
    }

    pub async fn export_token_to_file(&self, dir: &Path) -> Result<()> {
        self.client.tokens().await.export_to_dir(dir)
    }

    pub async fn load_token_by_file(&self, dir: &Path) -> Result<()> {
        self.client.load_tokens_from_dir(dir).await
    }

    pub async fn export_token(&self) -> Result<(OAuth1Token, OAuth2Token)> {
        self.client.tokens().await.export()
    }

    pub async fn load_token(&self, oauth1: OAuth1Token, oauth2: OAuth2Token) {
        self.client.load_tokens(oauth1, oauth2).await;
    }

    pub async fn get_with_query(&self, url: &str, query: &[(&str, Option<&str>)]) -> Result<Value> {
        self.client.get_with_query(url, query).await
    }

    fn date_string(&self, date: Option<Timestamp>) -> String {
        let ms = date.map_or_else(|| self.clock.now_ms(), Timestamp::as_millisecond);
        let offset_secs = self.clock.offset_seconds_at(ms);
        Timestamp::from_millisecond(ms)
            .ok()
            .and_then(|ts| {
                Offset::from_seconds(offset_secs)
                    .ok()
                    .map(|o| o.to_datetime(ts))
            })
            .map(format_date)
            .unwrap_or_default()
    }

    fn instant(&self, when: Option<Timestamp>) -> Timestamp {
        when.unwrap_or_else(|| {
            Timestamp::from_millisecond(self.clock.now_ms()).unwrap_or(Timestamp::UNIX_EPOCH)
        })
    }

    async fn read(
        &self,
        method: &'static str,
        path: &str,
        query: &[(&str, Option<&str>)],
    ) -> Result<Value> {
        let url = self.urls.api_path(path);
        let answer = if query.is_empty() {
            self.client.get(&url).await
        } else {
            self.client.get_with_query(&url, query).await
        };
        answer.map_err(|e| Error::wrapped(method, e))
    }

    async fn read_day(
        &self,
        method: &'static str,
        prefix: &str,
        date: Option<Timestamp>,
    ) -> Result<Value> {
        let day = self.date_string(date);
        self.read(method, &format!("{prefix}/{day}"), &[]).await
    }

    async fn read_range(
        &self,
        method: &'static str,
        path: &str,
        start: Timestamp,
        end: Option<Timestamp>,
    ) -> Result<Value> {
        let (from, to) = (self.date_string(Some(start)), self.date_string(end));
        self.read(
            method,
            path,
            &[
                ("startDate", Some(from.as_str())),
                ("endDate", Some(to.as_str())),
            ],
        )
        .await
    }

    async fn display_name(&self) -> Result<&str> {
        self.display_name
            .get_or_try_init(|| async {
                let profile = self.get_user_profile().await?;
                profile
                    .get("displayName")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned)
                    .ok_or(Error::MissingDisplayName)
            })
            .await
            .map(String::as_str)
    }

    async fn display_name_for(&self, method: &'static str) -> Result<&str> {
        self.display_name()
            .await
            .map_err(|e| Error::wrapped(method, e))
    }

    // ── Profile & wellness reads ────────────────────────────────────────────

    pub async fn get_user_profile(&self) -> Result<Value> {
        self.client.get(&self.urls.user_profile()).await
    }

    pub async fn get_user_summary(&self, date: Option<Timestamp>) -> Result<Value> {
        const METHOD: &str = "getUserSummary";
        let name = self.display_name_for(METHOD).await?;
        let day = self.date_string(date);
        self.read(
            METHOD,
            &format!(
                "/usersummary-service/usersummary/daily/{}",
                oauth1::encode(name)
            ),
            &[("calendarDate", Some(day.as_str()))],
        )
        .await
    }

    pub async fn get_rhr_daily(&self, start: Timestamp, end: Option<Timestamp>) -> Result<Value> {
        const METHOD: &str = "getRhrDaily";
        let name = self.display_name_for(METHOD).await?;
        let (from, to) = (self.date_string(Some(start)), self.date_string(end));
        self.read(
            METHOD,
            &format!("/userstats-service/wellness/daily/{}", oauth1::encode(name)),
            &[
                ("fromDate", Some(from.as_str())),
                ("untilDate", Some(to.as_str())),
                ("metricId", Some("60")),
            ],
        )
        .await
    }

    pub async fn get_hrv_data(&self, date: Option<Timestamp>) -> Result<Value> {
        self.read_day("getHrvData", "/hrv-service/hrv", date).await
    }

    pub async fn get_stress_data(&self, date: Option<Timestamp>) -> Result<Value> {
        self.read_day(
            "getStressData",
            "/wellness-service/wellness/dailyStress",
            date,
        )
        .await
    }

    pub async fn get_training_readiness(&self, date: Option<Timestamp>) -> Result<Value> {
        self.read_day(
            "getTrainingReadiness",
            "/metrics-service/metrics/trainingreadiness",
            date,
        )
        .await
    }

    pub async fn get_max_metrics(&self, start: Timestamp, end: Option<Timestamp>) -> Result<Value> {
        let (from, to) = (self.date_string(Some(start)), self.date_string(end));
        self.read(
            "getMaxMetrics",
            &format!("/metrics-service/metrics/maxmet/daily/{from}/{to}"),
            &[],
        )
        .await
    }

    pub async fn get_training_status(&self, date: Option<Timestamp>) -> Result<Value> {
        self.read_day(
            "getTrainingStatus",
            "/metrics-service/metrics/trainingstatus/aggregated",
            date,
        )
        .await
    }

    pub async fn get_body_battery(
        &self,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
    ) -> Result<Value> {
        let start = self.instant(start);
        self.read_range(
            "getBodyBattery",
            "/wellness-service/wellness/bodyBattery/reports/daily",
            start,
            end,
        )
        .await
    }

    pub async fn get_weigh_ins(&self, start: Timestamp, end: Option<Timestamp>) -> Result<Value> {
        self.read_range(
            "getWeighIns",
            "/weight-service/weight/dateRange",
            start,
            end,
        )
        .await
    }

    // ── Weight writes ───────────────────────────────────────────────────────

    pub async fn add_weigh_in(
        &self,
        weight: f64,
        unit: WeightUnit,
        when: Option<Timestamp>,
        time_zone: &str,
    ) -> Result<Value> {
        const METHOD: &str = "addWeighIn";
        if !weight.is_finite() || weight <= 0.0 {
            return Err(Error::in_method(METHOD, "weight must be a positive number"));
        }
        let (day, local, gmt) = stamps_in_tz(METHOD, self.instant(when), time_zone)?;
        let body = json!({
            "date": day,
            "dateTimestamp": local,
            "gmtTimestamp": gmt,
            "unitKey": unit.key(),
            "sourceType": "MANUAL",
            "value": weight,
        });
        self.client
            .post(
                &self.urls.api_path("/weight-service/user-weight"),
                Some(&body),
            )
            .await
            .map_err(|e| Error::wrapped(METHOD, e))
    }

    pub async fn delete_weigh_in(
        &self,
        weight_pk: u64,
        date: Timestamp,
        time_zone: &str,
    ) -> Result<Value> {
        const METHOD: &str = "deleteWeighIn";
        checked_id(METHOD, "weightPk", weight_pk)?;
        let day = day_in_tz(METHOD, date, time_zone)?;
        self.client
            .delete_verb(&self.urls.api_path(&format!(
                "/weight-service/weight/{day}/byversion/{weight_pk}"
            )))
            .await
            .map_err(|e| Error::wrapped(METHOD, e))
    }

    // ── Activities ──────────────────────────────────────────────────────────

    pub async fn search_activities(
        &self,
        start: i64,
        limit: i64,
        filters: &ActivityFilters,
    ) -> Result<Value> {
        const METHOD: &str = "searchActivities";
        if start < 0 {
            return Err(Error::in_method(METHOD, "start must not be negative"));
        }
        if limit < 0 {
            return Err(Error::in_method(METHOD, "limit must not be negative"));
        }
        let (start, limit) = (start.to_string(), limit.to_string());
        let from = filters.start_date.map(|d| self.date_string(Some(d)));
        let to = filters.end_date.map(|d| self.date_string(Some(d)));
        let query = [
            ("start", Some(start.as_str())),
            ("limit", Some(limit.as_str())),
            ("activityType", filters.activity_type.as_deref()),
            ("subActivityType", filters.sub_activity_type.as_deref()),
            ("startDate", from.as_deref()),
            ("endDate", to.as_deref()),
            ("sortOrder", filters.ascending.then_some("asc")),
            ("search", filters.search.as_deref()),
        ];
        self.read(
            METHOD,
            "/activitylist-service/activities/search/activities",
            &query,
        )
        .await
    }

    pub async fn get_activity_hr_in_zones(&self, activity_id: u64) -> Result<Value> {
        const METHOD: &str = "getActivityHrInZones";
        let id = checked_activity_id(METHOD, activity_id)?;
        self.read(
            METHOD,
            &format!("/activity-service/activity/{id}/hrTimeInZones"),
            &[],
        )
        .await
    }

    pub async fn get_activity_splits(&self, activity_id: u64) -> Result<Value> {
        const METHOD: &str = "getActivitySplits";
        let id = checked_activity_id(METHOD, activity_id)?;
        self.read(
            METHOD,
            &format!("/activity-service/activity/{id}/splits"),
            &[],
        )
        .await
    }
}
