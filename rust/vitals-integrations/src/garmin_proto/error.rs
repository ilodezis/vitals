//! Error types for the native Garmin Connect protocol client.

use std::path::Path;

/// Errors returned by the Garmin Connect protocol layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A `%` escape in a URL is not valid UTF-8.
    #[error("URIError: URI malformed")]
    UriMalformed,
    /// `load_from_dir` on a path that is not a directory.
    #[error("loadTokenByFile: Directory not found: {0}")]
    DirectoryNotFound(String),
    /// `export` without both tokens present.
    #[error("exportToken: Token not found")]
    TokenNotFound,
    /// Activity endpoint called with activity id 0.
    #[error("Missing activityId")]
    MissingActivityId,
    /// Endpoint error wrapped with the logical Garmin method name while keeping
    /// the underlying source error inspectable.
    #[error("Error in {method}: {message}")]
    InMethod {
        method: &'static str,
        message: String,
        #[source]
        source: Option<Box<Error>>,
    },
    /// Unknown IANA timezone identifier.
    #[error("Invalid time zone specified: {0}")]
    InvalidTimeZone(String),
    /// User profile response did not contain a non-empty `displayName`.
    #[error("The profile has no displayName")]
    MissingDisplayName,
    /// Non-numeric `expires_in` returned by the OAuth2 exchange endpoint.
    #[error("fromSeconds requires a numerical input")]
    FromSecondsNotNumeric,
    /// Reading or writing a token file failed.
    #[error("{path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    /// The sign-in page did not contain a `_csrf` input token.
    #[error("login - csrf not found")]
    CsrfNotFound,
    /// Garmin reported the account as locked.
    #[error("login failed (AccountLocked), please open connect web page to unlock your account")]
    AccountLocked,
    /// Garmin asked to update the phone number before signing in.
    #[error("login failed (Update Phone number), please update your phone number")]
    UpdatePhoneNumber,
    /// Sign-in response had no service ticket (typically wrong credentials).
    #[error("login failed (Ticket not found or MFA), please check username and password")]
    TicketNotFound,
    /// Garmin requested a multi-factor code during SSO sign-in.
    #[error("login needs a multi-factor code (MFA)")]
    MfaRequired,
    /// Submitted MFA code was rejected by Garmin.
    #[error("the multi-factor code was not accepted; try again with a new code")]
    MfaCodeRejected,
    /// Non-2xx HTTP status: `ERROR: (<status>), <statusText>, <body>`.
    #[error("{0}")]
    Http(String),
    /// Non-2xx status from the OAuth consumer key endpoint.
    #[error("Request failed with status code {0}")]
    RequestFailed(u16),
    /// OAuth consumer key/secret missing or empty.
    #[error("No OAUTH_CONSUMER")]
    NoOauthConsumer,
    /// Refresh attempted without both OAuth1 and OAuth2 tokens.
    #[error("No Oauth2Token or Oauth1Token")]
    NoTokens,
    /// 401 received while the client holds no OAuth2 token.
    #[error("Garmin answered 401 and the client holds no OAuth2 token: log in first")]
    NotLoggedIn,
    /// Rate limited (HTTP 429 or 427) after exhausting retries or exceeding wait cap.
    #[error(
        "Garmin is rate limiting this client (HTTP {status}){}; slow down and try later",
        retry_after_secs.map_or_else(String::new, |s| format!(", retry after {s} s"))
    )]
    RateLimited {
        status: u16,
        retry_after_secs: Option<u64>,
    },
    /// Token refresh did not complete within the configured deadline.
    #[error("Garmin token refresh timed out after {0}ms")]
    RefreshTimeout(u128),
    /// Concurrent request waited on an in-flight refresh that failed.
    #[error("{0}")]
    RefreshFailed(String),
    /// Network, timeout, or TLS failure (URL stripped so credentials never leak).
    #[error("transport: {0}")]
    Transport(#[source] TransportError),
    /// JSON parsing or serialization failure.
    #[error("JSON: {0}")]
    Json(#[source] serde_json::Error),
}

/// Transport error wrapper that strips request URLs to prevent credential leaks.
#[derive(Debug)]
pub struct TransportError {
    source: reqwest::Error,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.source, f)
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.source()
    }
}

impl Error {
    pub(crate) fn transport(e: reqwest::Error) -> Self {
        Self::Transport(TransportError {
            source: e.without_url(),
        })
    }

    pub(crate) fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            source,
        }
    }

    pub(crate) fn wrapped(method: &'static str, source: Self) -> Self {
        Self::InMethod {
            method,
            message: source.to_string(),
            source: Some(Box::new(source)),
        }
    }

    pub(crate) fn in_method(method: &'static str, message: impl Into<String>) -> Self {
        Self::InMethod {
            method,
            message: message.into(),
            source: None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
