//! `/api/v1/steps` and the weight phase setting, end to end over the router.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;
use vitals_core::timeutils::today_local;
use vitals_web::build_app;
use vitals_web::test_support::{session_cookie, test_state};

async fn call(
    (app, cookie): &(Router, String),
    method: Method,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("host", "test")
        .header("origin", "http://test")
        .header("cookie", cookie)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn app() -> (Router, String) {
    let state = test_state().await;
    let cookie = session_cookie(&state);
    (build_app(state), cookie)
}

#[tokio::test]
async fn a_step_lives_through_the_api() {
    let app = app().await;
    let today = today_local().strftime("%Y-%m-%d").to_string();
    let url = "/api/v1/steps";

    let (status, first) = call(
        &app,
        Method::POST,
        url,
        json!({"title": "Check-up", "date": today, "domain": "labs"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["due"], true);
    let (_, second) = call(
        &app,
        Method::POST,
        url,
        json!({"title": "Follow-up", "date": today, "remind_at": "20:00", "after_step_id": first["id"]}),
    )
    .await;
    assert_eq!(second["waiting_for"], "Check-up");
    assert_eq!(second["due"], false);

    for bad in [
        json!({"title": "No date"}),
        json!({"title": " ", "date": today}),
        json!({"title": "x", "date": "tomorrow"}),
        json!({"title": "x", "date": today, "remind_at": "25:00"}),
        json!({"title": "x", "date": today, "after_step_id": "1"}),
    ] {
        let (status, body) = call(&app, Method::POST, url, bad.clone()).await;
        assert!(status.is_client_error(), "{bad} -> {status} {body}");
    }

    let path = format!("{url}/{}", first["id"]);
    let (status, moved) = call(&app, Method::PATCH, &path, json!({"postpone_days": 1})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(moved["days_left"], 1);
    let (_, done) = call(&app, Method::PATCH, &path, json!({"status": "done"})).await;
    assert_eq!(done["status"], "done");
    let (status, _) = call(&app, Method::PATCH, &path, json!({"postpone_days": 1})).await;
    assert!(status.is_client_error(), "a closed step stays put");

    let (_, open) = call(&app, Method::GET, "/api/v1/steps?status=open", json!({})).await;
    let open = open["steps"].as_array().unwrap().clone();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0]["due"], true);
    let second_path = format!("{url}/{}", second["id"]);
    let (_, edited) = call(
        &app,
        Method::PATCH,
        &second_path,
        json!({"remind_at": null}),
    )
    .await;
    assert!(edited["remind_at"].is_null());
    assert_eq!(edited["title"], "Follow-up");

    let (status, _) = call(&app, Method::DELETE, &path, json!({})).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(&app, Method::DELETE, &path, json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, Method::GET, "/api/v1/steps?status=maybe", json!({})).await;
    assert!(status.is_client_error());
}

#[tokio::test]
async fn the_phase_is_saved_and_reaches_today() {
    let app = app().await;
    let url = "/api/v1/settings/weight-phase";
    let (status, _) = call(&app, Method::POST, url, json!({"mode": "maintain"})).await;
    assert!(status.is_client_error());

    let hold = json!({"mode": "maintain", "min_kg": 70, "max_kg": 71});
    let (status, body) = call(&app, Method::POST, url, hold).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, today) = call(&app, Method::GET, "/api/v1/today", json!({})).await;
    assert_eq!(today["phase"]["min_kg"], 70.0);
    assert!(today["steps"].is_array());
    let (_, settings) = call(&app, Method::GET, "/api/v1/settings", json!({})).await;
    assert_eq!(settings["weight_phase"]["mode"], "maintain");

    let (status, _) = call(&app, Method::POST, url, json!({"mode": "goal"})).await;
    assert_eq!(status, StatusCode::OK);
    let (_, today) = call(&app, Method::GET, "/api/v1/today", json!({})).await;
    assert!(today["phase"].is_null());
}
