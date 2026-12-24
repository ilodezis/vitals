//! Every `/api/v1` endpoint from the generated Python OpenAPI inventory
//! (`rust/research/api_endpoints.json`, 144 routes) must exist on the Rust
//! router with the same HTTP method. An unknown route falls through to
//! `{"error":"not_found"}` (or 405), while a known route rejects the anonymous
//! request at the `Authed` extractor before running its handler.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use tower::ServiceExt;

use vitals_web::build_app;
use vitals_web::test_support::test_state;

fn concrete_path(template: &str) -> String {
    let mut out = String::new();
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '{' {
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
            }
            out.push('1');
        } else {
            out.push(ch);
        }
    }
    out
}

#[tokio::test]
async fn all_144_python_api_routes_exist_with_their_methods() {
    let inventory: Value = serde_json::from_str(include_str!("../../research/api_endpoints.json"))
        .expect("api_endpoints.json");
    let endpoints = inventory["endpoints"].as_array().expect("endpoints array");
    assert_eq!(inventory["api_v1_count"], 144);
    assert_eq!(endpoints.len(), 144);

    let state = test_state().await;
    let app = build_app(state);

    let mut missing = Vec::new();
    for ep in endpoints {
        let method = ep["method"].as_str().expect("method");
        let path = concrete_path(ep["path"].as_str().expect("path"));
        let req = Request::builder()
            .method(Method::from_bytes(method.as_bytes()).expect("method bytes"))
            .uri(&path)
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .header("host", "test")
            .body(Body::from("{}"))
            .expect("request");
        let resp = app.clone().oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status == StatusCode::METHOD_NOT_ALLOWED {
            missing.push(format!("{method} {path} (405 Method Not Allowed)"));
            continue;
        }
        if status == StatusCode::NOT_FOUND
            && body.get("error").and_then(Value::as_str) == Some("not_found")
        {
            missing.push(format!("{method} {path} (404 not_found fallback)"));
            continue;
        }
        // Every API route sits behind the session guard; an anonymous request
        // must be rejected as unauthenticated before any handler or body query
        // logic runs.
        if status != StatusCode::UNAUTHORIZED
            || body.get("error").and_then(Value::as_str) != Some("unauthenticated")
        {
            missing.push(format!(
                "{method} {path} (anonymous request -> {status}: {body})"
            ));
        }
    }
    assert!(
        missing.is_empty(),
        "missing API routes ({}):\n{}",
        missing.len(),
        missing.join("\n")
    );
}

/// The committed OpenAPI schema used by the frontend must describe the same 144
/// `/api/v1` operations as the research inventory, and its generated TypeScript
/// types must carry the matching sha256 stamp (so a regenerated `openapi.json`
/// without regenerated `schema.d.ts` is caught without Node in the Rust suite).
#[test]
fn committed_openapi_matches_inventory_and_types_stamp() {
    let inventory: Value = serde_json::from_str(include_str!("../../research/api_endpoints.json"))
        .expect("api_endpoints.json");
    let inventory_ops: BTreeSet<(String, String)> = inventory["endpoints"]
        .as_array()
        .expect("endpoints array")
        .iter()
        .map(|ep| {
            (
                ep["method"].as_str().expect("method").to_string(),
                ep["path"].as_str().expect("path").to_string(),
            )
        })
        .collect();
    assert_eq!(inventory_ops.len(), 144);

    let openapi_text = include_str!("../../../frontend/src/api/openapi.json");
    let openapi: Value = serde_json::from_str(openapi_text).expect("openapi.json");
    assert_eq!(openapi["openapi"], "3.1.0");
    let paths = openapi["paths"].as_object().expect("paths object");
    let methods = ["get", "post", "put", "delete", "patch", "head", "options"];
    let mut openapi_ops = BTreeSet::new();
    for (path, item) in paths {
        assert!(
            path.starts_with("/api/v1/"),
            "non-API path in committed schema: {path}"
        );
        let item = item.as_object().expect("path item object");
        for method in methods {
            if item.contains_key(method) {
                openapi_ops.insert((method.to_ascii_uppercase(), path.clone()));
            }
        }
    }
    assert_eq!(
        openapi_ops, inventory_ops,
        "frontend/src/api/openapi.json is out of sync with rust/research/api_endpoints.json"
    );

    let normalized = openapi_text.replace("\r\n", "\n");
    let digest = Sha256::digest(normalized.as_bytes());
    let expected_hash: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let schema_dts = include_str!("../../../frontend/src/api/schema.d.ts");
    let stamp = schema_dts
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("// openapi.json sha256:"))
        .map(str::trim)
        .expect("schema.d.ts sha256 stamp");
    assert_eq!(
        stamp, expected_hash,
        "frontend/src/api/schema.d.ts is stale — regenerate it from openapi.json"
    );
}
