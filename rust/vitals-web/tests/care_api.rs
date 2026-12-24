//! Integration tests for `/api/v1/supplements`, `/api/v1/skincare` and
//! `/api/v1/interactions`.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use jiff::civil::{date, Date};
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::db::SqlVal;
use vitals_core::timeutils::now_local;
use vitals_runtime::AppState;
use vitals_settings::modules_service;
use vitals_web::build_app;
use vitals_web::test_support::{get_authed, post_json_authed, send, session_cookie, test_state};

async fn fresh_app() -> (Arc<AppState>, Router) {
    let state = test_state().await;
    {
        let mut conn = state.db.acquire().await.expect("conn");
        // The fresh schema seeds the catalog; API tests start from an empty one.
        conn.execute("DELETE FROM skincare_products", vec![])
            .await
            .expect("clear seeded skincare products");
        conn.commit().await.expect("commit setup");
        vitals_core::conflict_registrations::register_all_resolvers();
    }
    let app = build_app(state.clone());
    (state, app)
}

async fn set_module(state: &AppState, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("set module");
    conn.commit().await.expect("commit module");
}

#[allow(clippy::too_many_arguments)]
async fn seed_rule(
    state: &AppState,
    rule_type: &str,
    domain_a: &str,
    condition_a: Value,
    domain_b: &str,
    condition_b: Value,
    severity: &str,
    message: &str,
    category: Option<&str>,
    params: Option<Value>,
) -> i64 {
    let mut conn = state.db.acquire().await.expect("conn");
    let now = now_local();
    let id = conn
        .insert(
            "INSERT INTO conflict_rules \
             (code, rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, \
              params, category, active, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            vec![
                SqlVal::text_opt(None::<String>),
                rule_type.into(),
                domain_a.into(),
                SqlVal::Json(condition_a),
                domain_b.into(),
                SqlVal::Json(condition_b),
                severity.into(),
                message.into(),
                params.map(SqlVal::Json).unwrap_or(SqlVal::NullText),
                category.map(|s| s.to_string()).into(),
                true.into(),
                now.into(),
                now.into(),
            ],
        )
        .await
        .expect("seed conflict rule");
    conn.commit().await.expect("commit rule");
    id
}

async fn routine_today(state: &AppState) -> Date {
    let mut conn = state.db.acquire().await.expect("conn");
    vitals_care::skincare_service::today(&mut conn)
        .await
        .expect("today")
}

// ── Auth & module gates ──────────────────────────────────────────────────────

#[tokio::test]
async fn care_routes_require_auth() {
    let (_state, app) = fresh_app().await;
    for path in [
        "/api/v1/supplements",
        "/api/v1/skincare",
        "/api/v1/interactions",
    ] {
        let (status, _, bytes) = send(&app, Method::GET, path, None, &[]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(body, json!({"error": "unauthenticated"}), "{path}");
    }
}

#[tokio::test]
async fn care_routes_are_module_gated() {
    let (state, app) = fresh_app().await;
    for (module, path) in [
        ("supplements", "/api/v1/supplements"),
        ("skincare", "/api/v1/skincare"),
        ("interactions", "/api/v1/interactions"),
    ] {
        set_module(&state, module, false).await;
        let (status, body) = get_authed(&app, &state, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{module}");
        assert_eq!(
            body.get("error").and_then(Value::as_str),
            Some("module_disabled")
        );

        set_module(&state, module, true).await;
        let (status, _) = get_authed(&app, &state, path).await;
        assert_eq!(status, StatusCode::OK, "{module}");
    }
}

// ── Supplements ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn supplements_crud_toggle_and_delete() {
    let (state, app) = fresh_app().await;
    let url = "/api/v1/supplements";

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        url,
        &json!({
            "name": "Креатин",
            "dose": "5 г",
            "timing": "утро",
            "evidence": "A",
            "active": true,
            "note": "с едой",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let supp_id = created["id"].as_i64().expect("id");

    let (status, data) = get_authed(&app, &state, url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["activeCount"], 1);
    assert_eq!(data["totalCount"], 1);
    let morning = data["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .find(|g| g["key"] == "morning")
        .expect("morning group");
    assert_eq!(morning["items"][0]["name"], "Креатин");
    assert_eq!(morning["items"][0]["evidence"], "A");
    assert_eq!(morning["items"][0]["timingSlot"], "AM");
    assert_eq!(morning["items"][0]["timingBucket"], "утро");

    let (status, updated) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{url}/{supp_id}"),
        &json!({"dose": "10 г", "timing": "вечер"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["dose"], "10 г");
    assert_eq!(updated["timing"], "вечер");
    assert_eq!(updated["timingSlot"], "PM");
    assert_eq!(updated["note"], "с едой");
    assert_eq!(updated["active"], true);

    let (status, toggled) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/{supp_id}/toggle"),
        &json!({"active": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(toggled["active"], false);

    let (_status, data) = get_authed(&app, &state, url).await;
    assert_eq!(data["activeCount"], 0);
    assert_eq!(data["archived"][0]["id"], supp_id);

    let (status, removed) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        &format!("{url}/{supp_id}"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed, json!({"result": "archived"}));
    let (_status, data) = get_authed(&app, &state, url).await;
    assert_eq!(data["totalCount"], 1);
    assert_eq!(data["archived"].as_array().map(Vec::len), Some(1));

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        url,
        &json!({"name": "Магний", "active": false}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let never_taken = created["id"].as_i64().expect("id");
    let (status, removed) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        &format!("{url}/{never_taken}"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed, json!({"result": "deleted"}));
    let (_status, data) = get_authed(&app, &state, url).await;
    assert_eq!(data["totalCount"], 1);

    let (status, body) =
        post_json_authed(&app, &state, Method::POST, url, &json!({"name": "  "})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        url,
        &json!({"name": "Цинк", "evidence": "D"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{url}/9999"),
        &json!({"dose": "1 г"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));
}

#[tokio::test]
async fn supplements_conflict_returns_409_and_override_saves() {
    let (state, app) = fresh_app().await;
    let url = "/api/v1/supplements";

    let mut conn = state.db.acquire().await.expect("conn");
    let now = now_local();
    conn.execute(
        "INSERT INTO genetic_variants \
         (domain, source, gene, rsid, genotype, marker, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            "genetics".into(),
            "manual".into(),
            "HFE".into(),
            "rs1800562".into(),
            "GG".into(),
            "hemochromatosis_carrier".into(),
            now.into(),
            now.into(),
        ],
    )
    .await
    .expect("seed variant");
    conn.commit().await.expect("commit variant");
    drop(conn);
    seed_rule(
        &state,
        "hard_block",
        "genetics",
        json!({"marker": "hemochromatosis_carrier"}),
        "supplements",
        json!({"key": "iron", "active": true}),
        "block",
        "Наследственный гемохроматоз — железо противопоказано.",
        None,
        None,
    )
    .await;

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        url,
        &json!({"name": "Железо", "key": "iron", "active": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "conflict");
    assert!(!body["violations"]
        .as_array()
        .expect("violations")
        .is_empty());

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        url,
        &json!({"name": "Железо", "key": "iron", "active": false}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let sid = created["id"].as_i64().expect("id");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/{sid}/toggle"),
        &json!({"active": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "conflict");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/{sid}/toggle"),
        &json!({"active": true, "override": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["active"], true);
}

// ── Skincare ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn skincare_products_crud_and_partial_updates() {
    let (state, app) = fresh_app().await;
    let url = "/api/v1/skincare";

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/products"),
        &json!({
            "name": "Дифферин",
            "type": "Ретиноид",
            "activeIngredient": "Адапален 0.1%",
            "defaultTime": "evening",
            "scheduleDays": [1, 3, 5],
            "active": true,
            "description": "Вечерний ретиноид",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let prod_id = created["id"].as_i64().expect("id");

    let (status, data) = get_authed(&app, &state, url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["activeCount"], 1);
    assert_eq!(data["totalCount"], 1);
    assert_eq!(data["products"][0]["name"], "Дифферин");
    assert_eq!(data["products"][0]["activeIngredient"], "Адапален 0.1%");
    assert_eq!(data["products"][0]["scheduleDays"], json!([1, 3, 5]));
    assert_eq!(data["products"][0]["defaultTime"], "evening");

    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{url}/products/{prod_id}"),
        &json!({
            "name": "Дифферин 0.1",
            "scheduleDays": [1, 2, 4],
            "activeFlag": "retinoid",
            "usageEvening": "На сухую кожу",
            "step": 3,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["name"], "Дифферин 0.1");
    assert_eq!(patched["scheduleDays"], json!([1, 2, 4]));
    assert_eq!(patched["activeFlag"], "retinoid");
    assert_eq!(patched["usageEvening"], "На сухую кожу");
    assert_eq!(patched["step"], 3);

    // Omitted fields are preserved.
    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{url}/products/{prod_id}"),
        &json!({"name": "Дифферин 0.1%"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["activeFlag"], "retinoid");
    assert_eq!(patched["step"], 3);

    // Explicit null clears the sent-only fields.
    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{url}/products/{prod_id}"),
        &json!({"usageEvening": null}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(patched["usageEvening"].is_null());
    assert_eq!(patched["step"], 3);

    // Unknown flags are stored as none.
    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{url}/products/{prod_id}"),
        &json!({"activeFlag": "glitter"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(patched["activeFlag"].is_null());

    // Out-of-range step is a pydantic 422.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("{url}/products/{prod_id}"),
        &json!({"step": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        &format!("{url}/products/{prod_id}"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_status, data) = get_authed(&app, &state, url).await;
    assert_eq!(data["totalCount"], 0);
}

#[tokio::test]
async fn skincare_logs_and_observations() {
    let (state, app) = fresh_app().await;
    let url = "/api/v1/skincare";

    let (status, log) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/logs"),
        &json!({
            "date": "2026-09-29",
            "retinoid": true,
            "moisturizer": true,
            "note": "Всё спокойно",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(log["retinoid"], true);
    assert_eq!(log["moisturizer"], true);
    assert_eq!(log["benzoylPeroxide"], false);
    let log_id = log["id"].as_i64().expect("log id");

    let (status, obs) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/observations"),
        &json!({
            "date": "2026-09-29",
            "inflammation": 2,
            "pih": 3,
            "zone": "Щёки",
            "note": "Лёгкое покраснение",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let obs_id = obs["id"].as_i64().expect("obs id");

    let (status, data) = get_authed(&app, &state, url).await;
    assert_eq!(status, StatusCode::OK);
    assert!(data["logs"].as_array().map(Vec::len).unwrap_or(0) >= 1);
    assert!(data["observations"].as_array().map(Vec::len).unwrap_or(0) >= 1);
    assert_eq!(data["observations"][0]["inf"], 2);
    assert_eq!(data["observations"][0]["pih"], 3);

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        &format!("{url}/logs/{log_id}"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        &format!("{url}/observations/{obs_id}"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        &format!("{url}/observations/{obs_id}"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));
}

#[tokio::test]
async fn skincare_checks_conflict_and_notes() {
    let (state, app) = fresh_app().await;
    let url = "/api/v1/skincare";
    let today = routine_today(&state).await;
    let today_iso = today.strftime("%Y-%m-%d").to_string();
    let dow = ((today.weekday().to_monday_zero_offset() as i64) + 1) % 7;

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/products"),
        &json!({
            "name": "Ретиноид",
            "type": "test",
            "defaultTime": "evening",
            "scheduleDays": [dow],
            "active": true,
            "activeFlag": "retinoid",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let ret = created["id"].as_i64().expect("prod id");

    let (status, view) = get_authed(&app, &state, url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        view["plan"]["evening"],
        json!([{
            "productId": ret,
            "name": "Ретиноид",
            "flag": "retinoid",
            "how": null,
            "planned": true,
            "done": false,
            "doneAt": null,
        }])
    );
    assert_eq!(view["plan"]["morning"], json!([]));
    assert!(view["flags"]
        .as_array()
        .expect("flags")
        .iter()
        .any(|f| f == "retinoid"));
    assert_eq!(view["history"], json!([]));
    assert_eq!(view["photos"], json!([]));

    let (status, plan) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/checks"),
        &json!({"date": today_iso, "slot": "evening", "productId": ret, "done": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(plan["evening"][0]["done"], true);
    let (_status, view) = get_authed(&app, &state, url).await;
    assert_eq!(view["todayLog"]["retinoid"], true);

    let (status, plan) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/checks"),
        &json!({"date": today_iso, "slot": "evening", "productId": ret, "done": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(plan["evening"][0]["done"], false);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/checks"),
        &json!({"date": today_iso, "slot": "noon", "productId": ret}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/checks"),
        &json!({"date": today_iso, "slot": "evening", "productId": 999}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));

    // Whole-slot tick.
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/products"),
        &json!({"name": "Крем", "type": "test", "defaultTime": "evening", "scheduleDays": [dow]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let _cream = created["id"].as_i64().expect("cream id");
    let (status, plan) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/checks"),
        &json!({"date": today_iso, "slot": "evening"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(plan["evening"]
        .as_array()
        .expect("evening")
        .iter()
        .all(|i| i["done"] == true));

    // Conflict block -> 409; override saves.
    seed_rule(
        &state,
        "hard_block",
        "skincare",
        json!({"retinoid": true}),
        "skincare",
        json!({"peel": true}),
        "block",
        "Ретиноид и пилинг в один вечер.",
        Some("dermatology"),
        None,
    )
    .await;
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/products"),
        &json!({
            "name": "Пилинг",
            "type": "test",
            "defaultTime": "evening",
            "scheduleDays": [dow],
            "activeFlag": "peel",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let peel = created["id"].as_i64().expect("peel id");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/checks"),
        &json!({"date": today_iso, "slot": "evening", "productId": peel, "done": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "conflict");

    let (status, plan) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/checks"),
        &json!({"date": today_iso, "slot": "evening", "productId": peel, "done": true, "override": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(plan["evening"]
        .as_array()
        .expect("evening")
        .iter()
        .all(|i| i["done"] == true));

    // Notes.
    let (status, plan) = post_json_authed(
        &app,
        &state,
        Method::PUT,
        &format!("{url}/notes"),
        &json!({"date": today_iso, "slot": "evening", "text": "Без кислот"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(plan["notes"], json!({"evening": "Без кислот"}));
    let (_status, view) = get_authed(&app, &state, url).await;
    assert_eq!(view["plan"]["notes"], json!({"evening": "Без кислот"}));

    let (status, plan) = post_json_authed(
        &app,
        &state,
        Method::PUT,
        &format!("{url}/notes"),
        &json!({"date": today_iso, "slot": "evening", "text": ""}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(plan["notes"], json!({}));

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PUT,
        &format!("{url}/notes"),
        &json!({"date": today_iso, "slot": "noon", "text": "x"}),
    )
    .await;
    assert!(status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY);
}

fn push_text_field(body: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(value.as_bytes());
    body.extend_from_slice(b"\r\n");
}

fn multipart_body(boundary: &str, date: &str, note: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body: Vec<u8> = Vec::new();
    push_text_field(&mut body, boundary, "date", date);
    if !note.is_empty() {
        push_text_field(&mut body, boundary, "note", note);
    }
    for (filename, data) in files {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"files\"; filename=\"{filename}\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

#[tokio::test]
async fn skincare_photos_upload_list_delete_and_rejections() {
    const FAKE_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15c4";
    let (state, app) = fresh_app().await;
    let url = "/api/v1/skincare";
    let today = routine_today(&state).await.strftime("%Y-%m-%d").to_string();

    let temp_root = std::env::temp_dir().join(format!(
        "vitals-care-api-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let previous = std::env::var("VITALS_WEB_STATIC_DIR").ok();
    std::env::set_var("VITALS_WEB_STATIC_DIR", &temp_root);
    let cookie = session_cookie(&state);

    let boundary = "----vitalsboundary";
    let body = multipart_body(
        boundary,
        &today,
        "  утро  ",
        &[("a.png", FAKE_PNG), ("b.jpg", FAKE_PNG)],
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        &format!("{url}/photos"),
        Some(Body::from(body)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{:?}",
        String::from_utf8_lossy(&bytes)
    );
    let items: Value = serde_json::from_slice(&bytes).expect("photo json");
    let items_arr = items.as_array().expect("array");
    assert_eq!(items_arr.len(), 2);
    assert_eq!(items_arr[0]["note"], "утро");
    let first_url = items_arr[0]["url"].as_str().expect("url");
    assert!(first_url.starts_with("/static/uploads/"));
    let stored = temp_root.join(first_url.trim_start_matches("/static/"));
    assert!(stored.exists());
    // Wait briefly for the background derivative generation spawned after commit.
    let thumb_url = items_arr[0]["thumbUrl"].as_str().unwrap_or("");
    assert!(thumb_url.contains("/static/uploads/derived/"));
    let thumb_path = temp_root.join(thumb_url.trim_start_matches("/static/"));
    for _ in 0..50 {
        if thumb_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let (_status, view) = get_authed(&app, &state, url).await;
    let photo_ids: Vec<i64> = view["photos"]
        .as_array()
        .expect("photos")
        .iter()
        .filter_map(|p| p["id"].as_i64())
        .collect();
    assert_eq!(photo_ids.len(), 2);

    let first_id = items_arr[0]["id"].as_i64().expect("id");
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        &format!("{url}/photos/{first_id}"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!stored.exists());
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::DELETE,
        &format!("{url}/photos/{first_id}"),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));

    // Non-image extension -> 415.
    let body = multipart_body(boundary, &today, "", &[("x.html", b"<script>")]);
    let (status, _, _) = send(
        &app,
        Method::POST,
        &format!("{url}/photos"),
        Some(Body::from(body)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // More than five files -> 400.
    let files: Vec<(&str, &[u8])> = (0..6).map(|_| ("x.png", FAKE_PNG)).collect::<Vec<_>>();
    let body = multipart_body(boundary, &today, "", &files);
    let (status, _, _) = send(
        &app,
        Method::POST,
        &format!("{url}/photos"),
        Some(Body::from(body)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // No files -> 400.
    let body = multipart_body(boundary, &today, "", &[]);
    let (status, _, _) = send(
        &app,
        Method::POST,
        &format!("{url}/photos"),
        Some(Body::from(body)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The 126 MB body limit is scoped to the photo upload route only: other
    // skincare JSON routes keep axum's 2 MB default.
    let oversized_json = format!("{{\"text\":\"{}\"}}", "x".repeat(2 * 1024 * 1024 + 100));
    let (status, _, _) = send(
        &app,
        Method::PUT,
        &format!("{url}/notes"),
        Some(Body::from(oversized_json)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // Photo upload above 2 MB still works through the streaming path.
    let big = vec![0xABu8; 2 * 1024 * 1024 + 128];
    let body = multipart_body(boundary, &today, "", &[("big.png", big.as_slice())]);
    let (status, _, bytes) = send(
        &app,
        Method::POST,
        &format!("{url}/photos"),
        Some(Body::from(body)),
        &[
            ("cookie", cookie.as_str()),
            ("content-type", content_type.as_str()),
        ],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{:?}",
        String::from_utf8_lossy(&bytes)
    );

    match previous {
        Some(v) => std::env::set_var("VITALS_WEB_STATIC_DIR", v),
        None => std::env::remove_var("VITALS_WEB_STATIC_DIR"),
    }
    let _ = tokio::fs::remove_dir_all(&temp_root).await;
}

// ── Interactions ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn interactions_list_filter_firing_and_toggle() {
    let (state, app) = fresh_app().await;
    let url = "/api/v1/interactions";

    let rule_id = seed_rule(
        &state,
        "timing_separation",
        "supplements",
        json!({"key": "iron"}),
        "supplements",
        json!({"key": "zinc"}),
        "warn",
        "Железо и цинк — разнести по времени.",
        Some("absorption"),
        Some(json!({"hours": 2})),
    )
    .await;
    let block_id = seed_rule(
        &state,
        "hard_block",
        "skincare",
        json!({"retinoid": true}),
        "skincare",
        json!({"peel": true}),
        "block",
        "Ретиноид и пилинг вместе нельзя.",
        Some("dermatology"),
        None,
    )
    .await;

    {
        let mut conn = state.db.acquire().await.expect("conn");
        conn.execute(
            "INSERT INTO system_alerts (domain, severity, message, alert_key) VALUES (?, ?, ?, ?)",
            vec![
                "supplements".into(),
                "warn".into(),
                "firing".into(),
                format!("conflict:{rule_id}").into(),
            ],
        )
        .await
        .expect("seed alert");
        conn.commit().await.expect("commit alert");
    }

    let (status, data) = get_authed(&app, &state, url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["totalCount"], 2);
    assert_eq!(data["firingCount"], 1);
    assert_eq!(data["firingIds"], json!([rule_id]));
    assert!(data.get("byCategory").is_none());
    assert!(data.get("by_category").is_none());
    assert!(data["allDomains"]
        .as_array()
        .expect("domains")
        .contains(&json!("supplements")));
    assert!(data["allDomains"]
        .as_array()
        .expect("domains")
        .contains(&json!("skincare")));
    let ordered = data["orderedCategories"].as_array().expect("categories");
    assert!(ordered.contains(&json!("absorption")));
    assert!(ordered.contains(&json!("dermatology")));

    let found = data["rules"]
        .as_array()
        .expect("rules")
        .iter()
        .find(|r| r["id"] == rule_id)
        .expect("rule");
    assert_eq!(found["code"], Value::Null);
    assert_eq!(found["ruleType"], "timing_separation");
    assert_eq!(found["domainA"], "supplements");
    assert_eq!(found["domainB"], "supplements");
    assert_eq!(found["hours"], 2);
    assert_eq!(found["active"], true);
    assert_eq!(found["firing"], true);
    assert_eq!(found["category"], "absorption");

    let (_status, filtered) = get_authed(&app, &state, &format!("{url}?domain=supplements")).await;
    assert_eq!(filtered["totalCount"], 1);
    assert_eq!(filtered["rules"][0]["id"], rule_id);

    let (_status, filtered) = get_authed(&app, &state, &format!("{url}?severity=block")).await;
    assert_eq!(filtered["totalCount"], 1);
    assert_eq!(filtered["rules"][0]["id"], block_id);

    let (status, toggled) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/{rule_id}/toggle"),
        &json!({"active": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(toggled, json!({"ok": true, "id": rule_id, "active": false}));
    let (_status, data) = get_authed(&app, &state, url).await;
    let updated = data["rules"]
        .as_array()
        .expect("rules")
        .iter()
        .find(|r| r["id"] == rule_id)
        .expect("rule");
    assert_eq!(updated["active"], false);

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("{url}/99999/toggle"),
        &json!({"active": false}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));
}

#[tokio::test]
async fn skincare_photo_delete_refuses_absolute_file_key_outside_uploads() {
    let (state, app) = fresh_app().await;
    let secret = std::env::temp_dir().join(format!(
        "vitals-skincare-outside-{}-{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&secret, b"keep").expect("write outside secret");
    let absolute_key = secret.to_string_lossy().to_string();
    let photo_id = {
        let mut conn = state.db.acquire().await.expect("conn");
        let photo = vitals_care::skincare_service::add_photo(
            &mut conn,
            date(2026, 5, 5),
            &absolute_key,
            None,
        )
        .await
        .expect("seed photo");
        conn.commit().await.expect("commit photo");
        photo.id
    };
    let cookie = session_cookie(&state);
    let (status, _, _) = send(
        &app,
        Method::DELETE,
        &format!("/api/v1/skincare/photos/{photo_id}"),
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(secret.is_file(), "absolute file_key deleted outside file");
    let _ = std::fs::remove_file(&secret);
}
