//! Garmin Connect endpoint URLs.

const DEFAULT_DOMAIN: &str = "garmin.com";
const OAUTH_CONSUMER_URL: &str = "https://thegarth.s3.amazonaws.com/oauth_consumer.json";

/// Endpoint base URLs for Garmin Connect (`garmin.com`, `garmin.cn`, or mock/proxy overrides).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Urls {
    sso_origin: String,
    api: String,
    modern: String,
    oauth_consumer: String,
}

impl Default for Urls {
    fn default() -> Self {
        Self::new(DEFAULT_DOMAIN)
    }
}

impl Urls {
    #[must_use]
    pub fn new(domain: &str) -> Self {
        Self::with_bases(
            &format!("https://sso.{domain}"),
            &format!("https://connectapi.{domain}"),
            &format!("https://connect.{domain}/modern"),
        )
    }

    #[must_use]
    pub fn with_bases(sso_origin: &str, connect_api: &str, connect_modern: &str) -> Self {
        Self {
            sso_origin: sso_origin.to_owned(),
            api: connect_api.to_owned(),
            modern: connect_modern.to_owned(),
            oauth_consumer: OAUTH_CONSUMER_URL.to_owned(),
        }
    }

    #[must_use]
    pub fn with_oauth_consumer_url(mut self, url: &str) -> Self {
        url.clone_into(&mut self.oauth_consumer);
        self
    }

    #[must_use]
    pub fn gc_modern(&self) -> String {
        self.modern.clone()
    }

    #[must_use]
    pub fn garmin_sso_origin(&self) -> String {
        self.sso_origin.clone()
    }

    #[must_use]
    pub fn garmin_sso(&self) -> String {
        format!("{}/sso", self.sso_origin)
    }

    #[must_use]
    pub fn garmin_sso_embed(&self) -> String {
        format!("{}/sso/embed", self.sso_origin)
    }

    #[must_use]
    pub fn signin_url(&self) -> String {
        format!("{}/signin", self.garmin_sso())
    }

    #[must_use]
    pub fn oauth_url(&self) -> String {
        format!("{}/oauth-service/oauth", self.api)
    }

    #[must_use]
    pub fn user_profile(&self) -> String {
        format!("{}/userprofile-service/socialProfile", self.api)
    }

    #[must_use]
    pub fn api_path(&self, path: &str) -> String {
        format!("{}{path}", self.api)
    }

    #[must_use]
    pub fn oauth_consumer_url(&self) -> String {
        self.oauth_consumer.clone()
    }
}
