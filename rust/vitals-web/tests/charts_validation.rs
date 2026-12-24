//! Pydantic validation order for POST /api/v1/charts: every series field is
//! validated before the handler drops entries with an empty metric_key.

use axum::http::{Method, StatusCode};
use axum::Router;
use serde_json::json;
use std::sync::Arc;
use vitals_runtime::AppState;
use vitals_web::api::charts;
use vitals_web::test_support::{post_json_authed, test_state};

fn app(state: Arc<AppState>) -> Router {
    Router::<Arc<AppState>>::new()
        .nest("/api/v1", charts::router())
        .with_state(state)
}

#[tokio::test]
async fn series_validation_matches_pydantic_order_before_empty_metric_key_filter() {
    let state = test_state().await;
    let router = app(state.clone());

    // Empty metric_key does NOT skip validating domain (domain is declared
    // first in ChartSeriesInput).
    let (status, body) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({"name": "x", "series": [{"metric_key": "", "param": 123}]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], json!("missing"));
    assert_eq!(
        body["detail"][0]["loc"],
        json!(["body", "series", 0, "domain"])
    );
    assert_eq!(body["detail"][0]["msg"], json!("Field required"));

    // Valid domain + empty metric_key still validates label's type, matching
    // Pydantic's whole-model validation before the handler's `if s.metric_key`.
    let (status, body) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({
            "name": "x",
            "series": [{"domain": "weight", "metric_key": "", "label": 123}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], json!("string_type"));
    assert_eq!(
        body["detail"][0]["loc"],
        json!(["body", "series", 0, "label"])
    );
    assert_eq!(
        body["detail"][0]["msg"],
        json!("Input should be a valid string")
    );

    // Fully valid empty-metric_key series passes Pydantic, is filtered by the
    // handler, and the service rejects the resulting empty series list.
    let (status, body) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({
            "name": "x",
            "series": [{"domain": "weight", "metric_key": "", "param": "p", "label": "l"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], json!("invalid"));
    assert!(body["message"]
        .as_str()
        .unwrap_or("")
        .contains("at least one series"));

    // Pydantic bool/list types reject null instead of defaulting.
    let (status, body) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({
            "name": "x",
            "series": [{"domain": "weight", "metric_key": "weight.weight_kg"}],
            "normalize": null
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], json!("bool_type"));
    assert_eq!(body["detail"][0]["loc"], json!(["body", "normalize"]));

    let (status, body) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({"name": "x", "series": null}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], json!("list_type"));
    assert_eq!(body["detail"][0]["loc"], json!(["body", "series"]));

    // Sanity: the normal payload still creates a chart.
    let (status, created) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({
            "name": "Weight",
            "series": [{"domain": "weight", "metric_key": "weight.weight_kg"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(created["id"].as_str().is_some());
}

#[tokio::test]
async fn create_chart_db_failure_returns_500_not_400() {
    let state = test_state().await;
    let router = app(state.clone());
    {
        let mut conn = state.db.acquire().await.expect("conn");
        conn.execute("DROP TABLE app_settings", vec![])
            .await
            .expect("drop app_settings");
        conn.commit().await.expect("commit drop");
    }

    let (status, _) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({
            "name": "Weight",
            "series": [{"domain": "weight", "metric_key": "weight.weight_kg"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}
