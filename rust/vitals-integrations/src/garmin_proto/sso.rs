//! Garmin Connect SSO login flow (CSRF fetch, credential POST, ticket/MFA extraction).

use super::error::{Error, Result};
use super::http::send_text_with_cookies;
use super::oauth1::encode;
use super::urls::Urls;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

static CSRF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"name="_csrf"\s+value="([^\n\r\u{2028}\u{2029}]+?)""#)
        .unwrap_or_else(|e| unreachable!("{e}"))
});
static TICKET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"ticket=([^"]+)""#).unwrap_or_else(|e| unreachable!("{e}")));
static ACCOUNT_LOCKED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"var statuss*=s*"([^"]*)""#).unwrap_or_else(|e| unreachable!("{e}"))
});
static PAGE_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<title>([^<]*)</title>").unwrap_or_else(|e| unreachable!("{e}")));

const USER_AGENT_BROWSER: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/117.0.0.0 Safari/537.36";

fn query(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn signin_query(urls: &Urls) -> String {
    let embed = urls.garmin_sso_embed();
    query(&[
        ("id", "gauth-widget"),
        ("embedWidget", "true"),
        ("clientId", "GarminConnect"),
        ("locale", "en"),
        ("gauthHost", &embed),
        ("service", &embed),
        ("source", &embed),
        ("redirectAfterAccountLoginUrl", &embed),
        ("redirectAfterAccountCreationUrl", &embed),
    ])
}

/// Sign in with email and password and return Garmin's one-time service ticket.
pub async fn login_ticket(
    client: &reqwest::Client,
    urls: &Urls,
    username: &str,
    password: &str,
) -> Result<String> {
    match sign_in(client, urls, username, password).await? {
        SignIn::Ticket(ticket) => Ok(ticket),
        SignIn::MfaRequired(_) => Err(Error::MfaRequired),
    }
}

/// Outcome of the SSO sign-in POST.
pub enum SignIn {
    Ticket(String),
    MfaRequired(MfaChallenge),
}

impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ticket(_) => f.write_str("Ticket(<redacted>)"),
            Self::MfaRequired(challenge) => f.debug_tuple("MfaRequired").field(challenge).finish(),
        }
    }
}

/// State required to complete an MFA verification step.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MfaChallenge {
    csrf: String,
    cookies: Vec<(String, String)>,
    referer: String,
}

impl std::fmt::Debug for MfaChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MfaChallenge")
            .field("csrf", &"<redacted>")
            .field(
                "cookies",
                &self.cookies.iter().map(|(k, _)| k).collect::<Vec<_>>(),
            )
            .field("referer", &self.referer)
            .finish()
    }
}

fn merge_cookies(jar: &mut Vec<(String, String)>, set: Vec<(String, String)>) {
    for (name, value) in set {
        match jar.iter_mut().find(|(k, _)| *k == name) {
            Some(slot) => slot.1 = value,
            None => jar.push((name, value)),
        }
    }
}

/// Execute the 3-step Garmin SSO embed sign-in flow.
pub async fn sign_in(
    client: &reqwest::Client,
    urls: &Urls,
    username: &str,
    password: &str,
) -> Result<SignIn> {
    let mut jar = Vec::new();
    let embed = urls.garmin_sso_embed();
    let signin = urls.signin_url();

    // Step 1: embed page (primes SSO session cookies).
    let step1 = format!(
        "{embed}?{}",
        query(&[
            ("clientId", "GarminConnect"),
            ("locale", "en"),
            ("service", &urls.gc_modern())
        ])
    );
    let (_, set) = send_text_with_cookies(client.get(step1)).await?;
    merge_cookies(&mut jar, set);

    // Step 2: sign-in form page (extracts _csrf token).
    let step2 = format!(
        "{signin}?{}",
        query(&[
            ("id", "gauth-widget"),
            ("embedWidget", "true"),
            ("locale", "en"),
            ("gauthHost", &embed)
        ])
    );
    let (page, set) = send_text_with_cookies(client.get(step2)).await?;
    merge_cookies(&mut jar, set);
    let csrf = CSRF_RE
        .captures(&page)
        .and_then(|c| c.get(1))
        .ok_or(Error::CsrfNotFound)?
        .as_str()
        .to_owned();

    // Step 3: post credentials.
    let step3 = format!("{signin}?{}", signin_query(urls));
    let form = reqwest::multipart::Form::new()
        .text("username", username.to_owned())
        .text("password", password.to_owned())
        .text("embed", "true")
        .text("_csrf", csrf);
    let (result, set) = send_text_with_cookies(
        client
            .post(&step3)
            .multipart(form)
            .header("Dnt", "1")
            .header("Origin", urls.garmin_sso_origin())
            .header("Referer", &signin)
            .header(reqwest::header::USER_AGENT, USER_AGENT_BROWSER),
    )
    .await?;
    merge_cookies(&mut jar, set);

    if ACCOUNT_LOCKED_RE.is_match(&result) {
        return Err(Error::AccountLocked);
    }
    let title = PAGE_TITLE_RE
        .captures(&result)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str());
    if title.is_some_and(|t| t.contains("Update Phone Number")) {
        return Err(Error::UpdatePhoneNumber);
    }
    if title.is_some_and(|t| t.contains("MFA")) {
        let csrf = CSRF_RE
            .captures(&result)
            .and_then(|c| c.get(1))
            .ok_or(Error::CsrfNotFound)?
            .as_str()
            .to_owned();
        return Ok(SignIn::MfaRequired(MfaChallenge {
            csrf,
            cookies: jar,
            referer: step3,
        }));
    }
    TICKET_RE
        .captures(&result)
        .and_then(|c| c.get(1))
        .map(|m| SignIn::Ticket(m.as_str().to_owned()))
        .ok_or(Error::TicketNotFound)
}

/// Submit an MFA verification code against a pending challenge.
#[allow(dead_code)]
pub async fn verify_mfa(
    client: &reqwest::Client,
    urls: &Urls,
    challenge: &mut MfaChallenge,
    code: &str,
) -> Result<String> {
    let url = format!(
        "{}/verifyMFA/loginEnterMfaCode?{}",
        urls.garmin_sso(),
        signin_query(urls)
    );
    let cookie = challenge
        .cookies
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let form_body = query(&[
        ("mfa-code", code),
        ("embed", "true"),
        ("_csrf", &challenge.csrf),
        ("fromPage", "setupEnterMfaCode"),
    ]);
    let mut request = client
        .post(url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(form_body)
        .header("Dnt", "1")
        .header("Origin", urls.garmin_sso_origin())
        .header("Referer", &challenge.referer)
        .header(reqwest::header::USER_AGENT, USER_AGENT_BROWSER);
    if !cookie.is_empty() {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    let (result, set) = send_text_with_cookies(request).await?;

    if ACCOUNT_LOCKED_RE.is_match(&result) {
        return Err(Error::AccountLocked);
    }
    let title = PAGE_TITLE_RE
        .captures(&result)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str());
    if title.is_some_and(|t| t.contains("Update Phone Number")) {
        return Err(Error::UpdatePhoneNumber);
    }
    if let Some(ticket) = TICKET_RE.captures(&result).and_then(|c| c.get(1)) {
        return Ok(ticket.as_str().to_owned());
    }
    if title.is_some_and(|t| t.contains("MFA")) {
        merge_cookies(&mut challenge.cookies, set);
        if let Some(csrf) = CSRF_RE.captures(&result).and_then(|c| c.get(1)) {
            csrf.as_str().clone_into(&mut challenge.csrf);
        }
        return Err(Error::MfaCodeRejected);
    }
    Err(Error::TicketNotFound)
}
