//! Self-contained native Garmin Connect protocol client (SSO, OAuth1 HMAC-SHA1,
//! OAuth2 exchange/refresh, token persistence, and API endpoints).

pub(crate) mod endpoints;
pub(crate) mod error;
pub(crate) mod http;
pub(crate) mod oauth1;
pub(crate) mod sso;
pub(crate) mod token;
pub(crate) mod urls;

pub(crate) use endpoints::{ActivityFilters, Credentials, GarminConnect, WeightUnit};
pub(crate) use error::Error;
pub(crate) use http::Clock;
#[cfg(test)]
pub(crate) use token::Tokens;
pub(crate) use token::{OAuth1Token, OAuth2Token};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::{recorded, spawn_mock, MockResponse};
    use jiff::Timestamp;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;

    struct FixedClock {
        now_ms: i64,
        offset_secs: i32,
    }

    impl Clock for FixedClock {
        fn nonce(&self) -> String {
            "fixednonce0123456789abcdefghijkl".to_string()
        }
        fn timestamp(&self) -> u64 {
            (self.now_ms / 1000) as u64
        }
        fn now_ms(&self) -> i64 {
            self.now_ms
        }
        fn offset_seconds_at(&self, _ms: i64) -> i32 {
            self.offset_secs
        }
    }

    fn build_mock_gc(base_url: &str, creds: Credentials) -> GarminConnect {
        GarminConnect::builder(creds)
            .base_urls(base_url, base_url, base_url)
            .oauth_consumer_url(&format!("{base_url}/consumer"))
            .rate_limit_retries(0)
            .request_timeout(Duration::from_secs(5))
            .clock(Arc::new(FixedClock {
                now_ms: 1_786_826_700_123,
                offset_secs: 3 * 3600,
            }))
            .build()
            .expect("build client")
    }

    #[tokio::test]
    async fn full_sso_login_oauth1_preauth_and_oauth2_exchange() {
        let mut server = spawn_mock(vec![
            // 1. OAuth consumer
            MockResponse::json(
                200,
                "OK",
                r#"{"consumer_key":"ck-1","consumer_secret":"cs-1"}"#,
            ),
            // 2. SSO embed
            MockResponse::json(200, "OK", "<html>embed</html>")
                .with_header("Set-Cookie", "SESSION=abc; Path=/"),
            // 3. SSO signin form with CSRF
            MockResponse::json(
                200,
                "OK",
                r#"<input type="hidden" name="_csrf" value="CSRF_TOKEN_42">"#,
            ),
            // 4. SSO signin POST returning ticket
            MockResponse::json(
                200,
                "OK",
                r#"<html><title>Success</title><script>var url = "https://connect.garmin.com/modern?ticket=ST-999-xyz";</script></html>"#,
            ),
            // 5. OAuth1 preauthorized
            MockResponse::json(
                200,
                "OK",
                "oauth_token=o1-tok&oauth_token_secret=o1-sec&mfa_token=mfa-tok",
            ),
            // 6. OAuth2 exchange
            MockResponse::json(
                200,
                "OK",
                r#"{"access_token":"o2-acc","token_type":"Bearer","refresh_token":"o2-ref","expires_in":3600,"refresh_token_expires_in":86400}"#,
            ),
        ])
        .await;

        let gc = build_mock_gc(&server.base_url, Credentials::new("u@test.com", "pw"));
        gc.login().await.expect("login succeeds");
        let (o1, o2) = gc.export_token().await.expect("tokens");
        assert_eq!(o1.oauth_token(), Some("o1-tok"));
        assert_eq!(o1.oauth_token_secret(), Some("o1-sec"));
        assert_eq!(o2.access_token(), Some("o2-acc"));
        assert_eq!(
            o2.as_map().get("last_update_date").and_then(Value::as_str),
            Some("2026-08-15T23:45:00.123+03:00")
        );

        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 6);
        assert_eq!(reqs[0].target, "/consumer");
        assert!(reqs[1].target.starts_with("/sso/embed?"));
        assert!(reqs[2].target.starts_with("/sso/signin?"));
        assert_eq!(reqs[3].method, "POST");
        assert!(String::from_utf8_lossy(&reqs[3].body).contains("CSRF_TOKEN_42"));
        assert!(reqs[4]
            .target
            .starts_with("/oauth-service/oauth/preauthorized?ticket=ST-999-xyz"));
        assert!(reqs[4]
            .header("authorization")
            .is_some_and(|h| h.starts_with("OAuth ") && h.contains("oauth_signature=")));
        assert_eq!(reqs[5].method, "POST");
        assert!(reqs[5]
            .target
            .starts_with("/oauth-service/oauth/exchange/user/2.0?"));
        assert_eq!(String::from_utf8_lossy(&reqs[5].body), "mfa_token=mfa-tok");
    }

    #[tokio::test]
    async fn sso_detects_mfa_and_missing_csrf_and_locked_and_rate_limit() {
        // MFA page
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", r#"{"consumer_key":"k","consumer_secret":"s"}"#),
            MockResponse::json(200, "OK", "embed"),
            MockResponse::json(200, "OK", r#"name="_csrf" value="c1""#),
            MockResponse::json(
                200,
                "OK",
                r#"<title>Garmin Connect MFA</title><input name="_csrf" value="c2">"#,
            ),
        ])
        .await;
        let gc = build_mock_gc(&server.base_url, Credentials::new("u", "p"));
        assert!(matches!(gc.login().await, Err(Error::MfaRequired)));
        server.wait().await;

        // Missing CSRF
        let mut server = spawn_mock(vec![
            MockResponse::json(200, "OK", r#"{"consumer_key":"k","consumer_secret":"s"}"#),
            MockResponse::json(200, "OK", "embed"),
            MockResponse::json(200, "OK", "<html>no csrf here</html>"),
        ])
        .await;
        let gc = build_mock_gc(&server.base_url, Credentials::new("u", "p"));
        assert!(matches!(gc.login().await, Err(Error::CsrfNotFound)));
        server.wait().await;

        // Rate limit 429 with Retry-After on API call
        let mut server = spawn_mock(vec![
            MockResponse::json(429, "Too Many Requests", "{}").with_header("Retry-After", "42")
        ])
        .await;
        let gc = build_mock_gc(&server.base_url, Credentials::new("", ""));
        let err = gc.get_user_profile().await.unwrap_err();
        assert!(matches!(
            err,
            Error::RateLimited {
                status: 429,
                retry_after_secs: Some(42)
            }
        ));
        server.wait().await;
    }

    #[tokio::test]
    async fn token_refresh_on_401_retries_once_with_new_token_and_timeout_is_reported() {
        let mut server = spawn_mock(vec![
            MockResponse::json(401, "Unauthorized", "{}"),
            MockResponse::json(200, "OK", r#"{"consumer_key":"k","consumer_secret":"s"}"#),
            MockResponse::json(
                200,
                "OK",
                r#"{"access_token":"fresh-access","token_type":"Bearer","expires_in":3600}"#,
            ),
            MockResponse::json(200, "OK", r#"{"displayName":"refreshed-user"}"#),
        ])
        .await;
        let gc = build_mock_gc(&server.base_url, Credentials::new("", ""));
        let o1: OAuth1Token =
            serde_json::from_value(json!({"oauth_token":"t1","oauth_token_secret":"s1"})).unwrap();
        let o2: OAuth2Token =
            serde_json::from_value(json!({"access_token":"stale-access"})).unwrap();
        gc.load_token(o1.clone(), o2.clone()).await;

        let profile = gc.get_user_profile().await.expect("refreshed profile");
        assert_eq!(profile["displayName"], "refreshed-user");
        let (_, updated_o2) = gc.export_token().await.expect("updated tokens");
        assert_eq!(updated_o2.access_token(), Some("fresh-access"));
        server.wait().await;

        // Refresh timeout leaves old token intact and reports RefreshTimeout
        let mut server = spawn_mock(vec![
            MockResponse::json(401, "Unauthorized", "{}"),
            MockResponse::json(200, "OK", r#"{"consumer_key":"k","consumer_secret":"s"}"#)
                .with_delay(Duration::from_millis(250)),
        ])
        .await;
        let gc = GarminConnect::builder(Credentials::new("", ""))
            .base_urls(&server.base_url, &server.base_url, &server.base_url)
            .oauth_consumer_url(&format!("{}/consumer", server.base_url))
            .refresh_deadline(Duration::from_millis(40))
            .rate_limit_retries(0)
            .build()
            .expect("build");
        gc.load_token(o1, o2).await;
        let err = gc.get_user_profile().await.unwrap_err();
        assert!(matches!(err, Error::RefreshTimeout(_)), "{err:?}");
        let (_, kept_o2) = gc.export_token().await.expect("old token preserved");
        assert_eq!(kept_o2.access_token(), Some("stale-access"));
        server.abort();
    }

    #[tokio::test]
    async fn weigh_in_stamps_respect_winter_and_summer_dst_offsets() {
        let mut server = spawn_mock(vec![
            MockResponse::json(204, "No Content", ""),
            MockResponse::json(204, "No Content", ""),
            MockResponse::json(204, "No Content", ""),
        ])
        .await;
        let gc = build_mock_gc(&server.base_url, Credentials::new("", ""));
        let o1: OAuth1Token =
            serde_json::from_value(json!({"oauth_token":"t1","oauth_token_secret":"s1"})).unwrap();
        let o2: OAuth2Token = serde_json::from_value(json!({"access_token":"acc"})).unwrap();
        gc.load_token(o1, o2).await;

        // Winter (Europe/Chisinau = UTC+2): 2026-01-15T22:30:00.456Z -> 2026-01-16T00:30:00.456 local
        let winter: Timestamp = "2026-01-15T22:30:00.456Z".parse().unwrap();
        gc.add_weigh_in(80.1, WeightUnit::Kilograms, Some(winter), "Europe/Chisinau")
            .await
            .expect("winter add");

        // Summer (Europe/Chisinau = UTC+3): 2026-07-15T21:15:00.789Z -> 2026-07-16T00:15:00.789 local
        let summer: Timestamp = "2026-07-15T21:15:00.789Z".parse().unwrap();
        gc.add_weigh_in(79.4, WeightUnit::Kilograms, Some(summer), "Europe/Chisinau")
            .await
            .expect("summer add");

        // Delete uses local day in configured timezone (2026-07-16, not 2026-07-15 UTC)
        gc.delete_weigh_in(987654, summer, "Europe/Chisinau")
            .await
            .expect("delete");

        server.wait().await;
        let reqs = recorded(&server.requests);
        assert_eq!(reqs.len(), 3);
        let winter_body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(
            winter_body,
            json!({
                "date": "2026-01-16",
                "dateTimestamp": "2026-01-16T00:30:00.456",
                "gmtTimestamp": "2026-01-15T22:30:00.456",
                "unitKey": "kg",
                "sourceType": "MANUAL",
                "value": 80.1
            })
        );
        let summer_body: Value = serde_json::from_slice(&reqs[1].body).unwrap();
        assert_eq!(
            summer_body,
            json!({
                "date": "2026-07-16",
                "dateTimestamp": "2026-07-16T00:15:00.789",
                "gmtTimestamp": "2026-07-15T21:15:00.789",
                "unitKey": "kg",
                "sourceType": "MANUAL",
                "value": 79.4
            })
        );
        assert_eq!(reqs[2].method, "DELETE");
        assert_eq!(
            reqs[2].target,
            "/weight-service/weight/2026-07-16/byversion/987654"
        );
    }
}
