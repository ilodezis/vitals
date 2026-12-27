//! Public doctor report and download contract tests, ported from
//! `tests/test_public_report.py` and `tests/test_share_router.py`.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::json;
use vitals_core::db::{DbRow, DbRowHelpers};
use vitals_platform::share_service::{self, CreateReportRequest};
use vitals_runtime::AppState;
use vitals_settings::language_service;
use vitals_web::build_app;
use vitals_web::test_support::{form_headers, post_json_authed, send, session_cookie, test_state};

const START: (i16, i8, i8) = (2026, 3, 1);
const END: (i16, i8, i8) = (2026, 3, 30);
const SECRET_WEIGHT: f64 = 86.4;

fn header_str<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn body_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

async fn form_post(
    app: &Router,
    path: &str,
    parts: &[(&str, &str)],
    extra: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = axum::http::Request::builder()
        .method(Method::POST)
        .uri(path);
    builder = builder.header("content-type", "application/x-www-form-urlencoded");
    for (k, v) in extra {
        builder = builder.header(*k, *v);
    }
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in parts {
        ser.append_pair(k, v);
    }
    let req = builder.body(Body::from(ser.finish())).expect("request");
    let resp = tower::ServiceExt::oneshot(app.clone(), req)
        .await
        .expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap_or_default()
        .to_vec();
    (status, headers, bytes)
}

async fn seed_fixed(state: &AppState) {
    let start = Date::new(START.0, START.1, START.2).unwrap();
    let end = Date::new(END.0, END.1, END.2).unwrap();
    let mid = start + 9.days();
    let mut conn = state.db.acquire().await.unwrap();
    conn.execute(
        "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params![
            89.0,
            false,
            start,
            "weight",
            "manual",
            vitals_core::timeutils::now_local(),
            vitals_core::timeutils::now_local()
        ],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params![
            SECRET_WEIGHT,
            false,
            end,
            "weight",
            "manual",
            vitals_core::timeutils::now_local(),
            vitals_core::timeutils::now_local()
        ],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO lab_results (marker, value, unit, ref_low, ref_high, flag, date, domain, source, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vitals_core::params![
            "Ферритин",
            18.0,
            "нг/мл",
            30.0,
            400.0,
            "low",
            mid,
            "labs",
            "manual",
            vitals_core::timeutils::now_local(),
            vitals_core::timeutils::now_local()
        ],
    )
    .await
    .unwrap();
    conn.commit().await.unwrap();
}

async fn make_report(state: &AppState, lang: &str, title: &str) -> (DbRow, String) {
    vitals_core::i18n::set_current_lang(lang);
    seed_fixed(state).await;
    let mut conn = state.db.acquire().await.unwrap();
    let enabled = vitals_settings::modules_service::get_enabled_modules(&mut conn, None).await;
    let req = CreateReportRequest {
        title: title.to_string(),
        domains: vec!["weight".to_string(), "labs".to_string()],
        period_start: Date::new(START.0, START.1, START.2).unwrap(),
        period_end: Date::new(END.0, END.1, END.2).unwrap(),
        expires_days: 30,
        note: Some("For follow-up".to_string()),
        labs_flagged_only: false,
        preset: None,
        enabled: Some(enabled),
    };
    let created = share_service::create_report(&mut conn, &req)
        .await
        .expect("create report");
    conn.commit().await.unwrap();
    (created.row, created.password)
}

fn row_id(row: &DbRow) -> i64 {
    row.int("id").unwrap()
}

fn row_token(row: &DbRow) -> String {
    row.str("token").unwrap()
}

#[tokio::test]
async fn locked_page_shows_form_and_leaks_nothing() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let (row, _password) = make_report(&state, "ru", "Endocrinologist").await;

    let (status, headers, bytes) = send(
        &app,
        Method::GET,
        &format!("/r/{}", row_token(&row)),
        None,
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_text(&bytes);
    assert!(body.contains(r#"type="password""#), "{body}");
    assert!(!body.contains(&SECRET_WEIGHT.to_string()));
    assert!(!body.contains("Ферритин"));
    assert!(!body.contains("Endocrinologist"));

    // Hardened headers (public document CSP, no-store, strict-origin referrer).
    let csp = header_str(&headers, "content-security-policy");
    assert!(csp.starts_with("default-src 'none'"), "{csp}");
    assert!(!csp.contains("unsafe-eval"));
    assert!(!csp.contains("script-src"));
    assert!(header_str(&headers, "x-robots-tag").starts_with("noindex"));
    assert!(header_str(&headers, "cache-control").contains("no-store"));
    assert_eq!(header_str(&headers, "referrer-policy"), "strict-origin");
}

#[tokio::test]
async fn correct_password_opens_self_contained_document_and_counts_open() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let (row, password) = make_report(&state, "ru", "Endocrinologist").await;
    let token = row_token(&row);
    let id = row_id(&row);

    // Wrong password grants nothing and renders the error state.
    let (status, _, bytes) = form_post(
        &app,
        &format!("/r/{token}"),
        &[("password", "not-the-password")],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let body = body_text(&bytes);
    assert!(!body.contains("Ферритин"));
    assert!(body.contains("is-error"), "{body}");

    // Still locked.
    let (status, _, bytes) = send(&app, Method::GET, &format!("/r/{token}"), None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_text(&bytes).contains(r#"type="password""#));

    // Correct password redirects and sets the per-report cookie.
    let (status, headers, _) = form_post(
        &app,
        &format!("/r/{token}"),
        &[("password", &password)],
        &[("origin", "http://test"), ("host", "test")],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), format!("/r/{token}"));
    let set_cookie = header_str(&headers, "set-cookie");
    assert!(set_cookie.starts_with("vitals_report="), "{set_cookie}");
    assert!(set_cookie.contains("Path=/r"));
    let cookie = set_cookie.split(';').next().unwrap().to_string();

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        &format!("/r/{token}"),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let doc = body_text(&bytes);
    assert!(doc.contains("Ферритин"), "{doc}");
    assert!(doc.contains("<svg"), "missing weight chart");
    assert!(doc
        .trim_start()
        .to_lowercase()
        .starts_with("<!doctype html>"));
    assert!(doc.contains("<style>"));
    assert!(!doc.to_lowercase().contains("<script"));
    assert!(!doc.contains("/static/"));
    assert!(!doc.contains("x-data"));
    assert!(!doc.contains("hx-"));
    assert!(!doc.contains("<a "));
    assert!(!doc.contains("href="));
    let offline = doc.replace("xmlns=\"http://www.w3.org/2000/svg\"", "");
    assert!(!offline.contains("http://"));
    assert!(!offline.contains("https://"));

    // Open was counted once.
    let mut conn = state.db.acquire().await.unwrap();
    let updated = conn
        .query_one(
            "SELECT opened_count, last_opened_at FROM shared_reports WHERE id = ?",
            vitals_core::params![id],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.int("opened_count"), Some(1));
    assert!(updated.opt_datetime("last_opened_at").is_some());
}

#[tokio::test]
async fn cookie_for_one_report_does_not_open_another() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let (first, first_password) = make_report(&state, "ru", "Endocrinologist").await;
    vitals_core::i18n::set_current_lang("ru");
    let (second, _) = {
        // Second report on the same data; no extra seed needed.
        let mut conn = state.db.acquire().await.unwrap();
        let enabled = vitals_settings::modules_service::get_enabled_modules(&mut conn, None).await;
        let req = CreateReportRequest {
            title: "Dermatologist".to_string(),
            domains: vec!["weight".to_string(), "labs".to_string()],
            period_start: Date::new(START.0, START.1, START.2).unwrap(),
            period_end: Date::new(END.0, END.1, END.2).unwrap(),
            expires_days: 30,
            note: None,
            labs_flagged_only: false,
            preset: None,
            enabled: Some(enabled),
        };
        let created = share_service::create_report(&mut conn, &req).await.unwrap();
        conn.commit().await.unwrap();
        (created.row, created.password)
    };

    let (status, headers, _) = form_post(
        &app,
        &format!("/r/{}", row_token(&first)),
        &[("password", &first_password)],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = header_str(&headers, "set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let (_, _, bytes) = send(
        &app,
        Method::GET,
        &format!("/r/{}", row_token(&first)),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert!(body_text(&bytes).contains("Ферритин"));

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        &format!("/r/{}", row_token(&second)),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_text(&bytes);
    assert!(body.contains(r#"type="password""#));
    assert!(!body.contains("Ферритин"));
}

#[tokio::test]
async fn missing_revoked_and_expired_are_indistinguishable() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let (revoked, _) = make_report(&state, "ru", "Endocrinologist").await;
    vitals_core::i18n::set_current_lang("ru");
    let (expired, _) = {
        let mut conn = state.db.acquire().await.unwrap();
        let enabled = vitals_settings::modules_service::get_enabled_modules(&mut conn, None).await;
        let req = CreateReportRequest {
            title: "Dermatologist".to_string(),
            domains: vec!["weight".to_string()],
            period_start: Date::new(START.0, START.1, START.2).unwrap(),
            period_end: Date::new(END.0, END.1, END.2).unwrap(),
            expires_days: 30,
            note: None,
            labs_flagged_only: false,
            preset: None,
            enabled: Some(enabled),
        };
        let created = share_service::create_report(&mut conn, &req).await.unwrap();
        conn.commit().await.unwrap();
        (created.row, created.password)
    };

    {
        let mut conn = state.db.acquire().await.unwrap();
        assert!(share_service::revoke(&mut conn, row_id(&revoked))
            .await
            .unwrap());
        conn.execute(
            "UPDATE shared_reports SET expires_at = ? WHERE id = ?",
            vitals_core::params![
                vitals_core::timeutils::now_local() - 1.days(),
                row_id(&expired)
            ],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }

    let mut pages = Vec::new();
    for path in [
        "/r/there-is-no-such-token".to_string(),
        format!("/r/{}", row_token(&revoked)),
        format!("/r/{}", row_token(&expired)),
    ] {
        let (status, _, bytes) = send(&app, Method::GET, &path, None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        pages.push(body_text(&bytes));
    }
    assert_eq!(pages[0], pages[1]);
    assert_eq!(pages[1], pages[2]);
}

#[tokio::test]
async fn password_attempts_are_globally_throttled() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let (row, _) = make_report(&state, "ru", "Endocrinologist").await;
    let path = format!("/r/{}", row_token(&row));

    let mut codes = Vec::new();
    for _ in 0..22 {
        let (status, _, _) = form_post(&app, &path, &[("password", "guess")], &[]).await;
        codes.push(status);
    }
    assert!(codes.contains(&StatusCode::TOO_MANY_REQUESTS), "{codes:?}");
}

#[tokio::test]
async fn document_speaks_the_language_frozen_in_the_snapshot() {
    let state = test_state().await;
    let app = build_app(state.clone());
    // App UI language is seeded ru; freeze the report in English.
    let (row, password) = make_report(&state, "en", "Endocrinologist").await;

    // Make sure request language resolution yields ru as the app default.
    {
        let mut conn = state.db.acquire().await.unwrap();
        assert_eq!(
            language_service::get_language(&mut conn, Some(&state.redis)).await,
            "ru"
        );
    }

    let (status, headers, _) = form_post(
        &app,
        &format!("/r/{}", row_token(&row)),
        &[("password", &password)],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = header_str(&headers, "set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let (status, _, bytes) = send(
        &app,
        Method::GET,
        &format!("/r/{}", row_token(&row)),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_text(&bytes);
    let en_heading = vitals_core::i18n::t_lang("en", "doc.heading", &[]);
    let ru_heading = vitals_core::i18n::t_lang("ru", "doc.heading", &[]);
    assert!(body.contains(&en_heading), "missing {en_heading}");
    assert!(!body.contains(&ru_heading), "leaked ru heading");
}

#[tokio::test]
async fn share_api_create_unlock_and_download_produce_same_document() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let cookie = session_cookie(&state);
    let today = vitals_core::timeutils::today_local();

    // Seed data inside a 90-day window relative to today.
    {
        let mut conn = state.db.acquire().await.unwrap();
        conn.execute(
            "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                89.0,
                false,
                today - 40.days(),
                "weight",
                "manual",
                vitals_core::timeutils::now_local(),
                vitals_core::timeutils::now_local()
            ],
        )
        .await
        .unwrap();
        conn.execute(
            "INSERT INTO weight_logs (weight_kg, superseded, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                86.4,
                false,
                today - 5.days(),
                "weight",
                "manual",
                vitals_core::timeutils::now_local(),
                vitals_core::timeutils::now_local()
            ],
        )
        .await
        .unwrap();
        conn.execute(
            "INSERT INTO lab_results (marker, value, unit, ref_low, ref_high, flag, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                "Ферритин",
                18.0,
                "нг/мл",
                30.0,
                400.0,
                "low",
                today - 10.days(),
                "labs",
                "manual",
                vitals_core::timeutils::now_local(),
                vitals_core::timeutils::now_local()
            ],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/share",
        &json!({
            "title": "Endocrinologist, August",
            "preset": "endocrinologist",
            "domains": ["weight", "labs"],
            "period": "90",
            "expiresDays": 30,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();
    let password = created["password"].as_str().unwrap().to_string();
    assert_eq!(created["url"], format!("/r/{token}"));
    assert!(!password.is_empty());

    // Re-reading the list never prints the password again.
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        "/api/v1/share",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body_text(&bytes).contains(&password));

    let report_id = {
        let mut conn = state.db.acquire().await.unwrap();
        conn.query_one(
            "SELECT id FROM shared_reports WHERE token = ?",
            vitals_core::params![token.as_str()],
        )
        .await
        .unwrap()
        .unwrap()
        .int("id")
        .unwrap()
    };

    // Unlock the public link and read the document.
    let (status, headers, _) = form_post(
        &app,
        &format!("/r/{token}"),
        &[("password", &password)],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let report_cookie = header_str(&headers, "set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let (status, _, served_bytes) = send(
        &app,
        Method::GET,
        &format!("/r/{token}"),
        None,
        &[("cookie", report_cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let served = body_text(&served_bytes);
    assert!(served.contains("Ферритин"));
    assert!(served.contains("<svg"));

    // Owner download requires auth; browser navigation redirects to login.
    let (status, headers, _) = send(
        &app,
        Method::GET,
        &format!("/share/{report_id}/download"),
        None,
        &[("accept", "text/html")],
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(header_str(&headers, "location").starts_with("/login"));

    let (status, headers, downloaded_bytes) = send(
        &app,
        Method::GET,
        &format!("/share/{report_id}/download"),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let disposition = header_str(&headers, "content-disposition");
    assert!(disposition.contains("attachment"), "{disposition}");
    assert!(
        disposition.contains(&format!("vitals-report-{report_id}.html")),
        "{disposition}"
    );
    let downloaded = body_text(&downloaded_bytes);
    assert_eq!(downloaded, served);

    // Unknown report download redirects back to /share.
    let (status, headers, _) = send(
        &app,
        Method::GET,
        "/share/999999/download",
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), "/share");

    // Validation guards on create.
    for body in [
        json!({"title": "X", "domains": [], "period": "90"}),
        json!({
            "title": "X",
            "domains": ["weight"],
            "period": "custom",
            "periodStart": today.to_string(),
            "periodEnd": (today - 10.days()).to_string(),
        }),
        json!({
            "title": "X",
            "domains": ["weight"],
            "period": "custom",
            "periodStart": (today - 400.days()).to_string(),
            "periodEnd": (today - 390.days()).to_string(),
        }),
    ] {
        let (status, resp) =
            post_json_authed(&app, &state, Method::POST, "/api/v1/share", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {resp}");
        assert_eq!(resp["error"], "invalid");
    }

    // Revoke kills the link; delete removes the row.
    let (status, resp) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/share/{report_id}/revoke"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let (status, _, _) = form_post(
        &app,
        &format!("/r/{token}"),
        &[("password", &password)],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = send(
        &app,
        Method::DELETE,
        &format!("/api/v1/share/{report_id}"),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let _ = form_headers(None);
}

#[tokio::test]
async fn public_report_keeps_precision_for_close_lab_verdicts() {
    let state = test_state().await;
    let app = build_app(state.clone());
    let today = vitals_core::timeutils::today_local();
    {
        let mut conn = state.db.acquire().await.unwrap();
        let now = vitals_core::timeutils::now_local();
        conn.begin().await.unwrap();
        conn.execute(
            "INSERT INTO lab_results (marker, value, unit, ref_low, ref_high, flag, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                "MarkerClose",
                3.44,
                "u1",
                1.0,
                3.4,
                "high",
                today - 2.days(),
                "labs",
                "manual",
                now,
                now
            ],
        )
        .await
        .unwrap();
        conn.execute(
            "INSERT INTO lab_results (marker, value, unit, ref_low, ref_high, flag, date, domain, source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vitals_core::params![
                "MarkerNarrow",
                1.02,
                "u1",
                1.01,
                1.04,
                "normal",
                today - 2.days(),
                "labs",
                "manual",
                now,
                now
            ],
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/share",
        &json!({
            "title": "Lab precision check",
            "preset": "endocrinologist",
            "domains": ["labs"],
            "period": "90",
            "expiresDays": 30,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_string();
    let password = created["password"].as_str().unwrap().to_string();

    let (status, headers, _) = form_post(
        &app,
        &format!("/r/{token}"),
        &[("password", &password)],
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let report_cookie = header_str(&headers, "set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let (status, _, served_bytes) = send(
        &app,
        Method::GET,
        &format!("/r/{token}"),
        None,
        &[("cookie", report_cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let served = body_text(&served_bytes);
    assert!(served.contains("3,44"), "expected 3,44 in report");
    assert!(served.contains("1,00–3,40"), "expected 1,00–3,40 in report");
    assert!(served.contains("1,02"), "expected 1,02 in report");
    assert!(served.contains("1,01–1,04"), "expected 1,01–1,04 in report");
}

#[tokio::test]
async fn doctors_reports_render_without_the_full_text_or_scans() {
    let state = test_state().await;
    let app = build_app(state.clone());
    vitals_core::i18n::set_current_lang("ru");
    let day = Date::new(START.0, START.1, START.2).unwrap();
    let mut conn = state.db.acquire().await.unwrap();
    let mut input = vitals_labs::NewMedicalRecord::new(day, "imaging", "МРТ <b>колена</b>");
    input.summary = Some("Мениск цел".to_string());
    input.recommendations = Some("Контроль через год".to_string());
    input.doctor = Some("HIDDEN-DOCTOR".to_string());
    input.body = Some("HIDDEN-BODY".to_string());
    input.files = vec![vitals_labs::NewRecordFile::new(
        "records/hidden.pdf",
        "application/pdf",
        10,
    )];
    vitals_labs::create_record(&mut conn, input).await.unwrap();
    let created = share_service::create_report(
        &mut conn,
        &CreateReportRequest {
            title: "Orthopaedist".to_string(),
            domains: vec!["medical".to_string()],
            period_start: day,
            period_end: Date::new(END.0, END.1, END.2).unwrap(),
            expires_days: 30,
            note: None,
            labs_flagged_only: false,
            preset: None,
            enabled: None,
        },
    )
    .await
    .unwrap();
    conn.commit().await.unwrap();
    drop(conn);
    let token = row_token(&created.row);
    let (_, headers, _) = form_post(
        &app,
        &format!("/r/{token}"),
        &[("password", &created.password)],
        &[("origin", "http://test"), ("host", "test")],
    )
    .await;
    let cookie = header_str(&headers, "set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let (status, _, bytes) = send(
        &app,
        Method::GET,
        &format!("/r/{token}"),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let doc = body_text(&bytes);
    for shown in [
        "Заключения врачей",
        "МРТ &lt;b&gt;колена",
        "Мениск цел",
        "Контроль через год",
    ] {
        assert!(doc.contains(shown), "missing {shown}: {doc}");
    }
    assert!(!doc.contains("HIDDEN") && !doc.contains("hidden.pdf"));
}
