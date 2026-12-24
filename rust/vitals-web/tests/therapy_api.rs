use axum::http::{Method, StatusCode};
use axum::Router;
use jiff::ToSpan;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::db::SqlVal;
use vitals_core::timeutils::{now_local, today_local};
use vitals_runtime::AppState;
use vitals_web::api::{glp1, hrt};
use vitals_web::test_support::{get_authed, post_json_authed, send, session_cookie, test_state};

fn app(state: Arc<AppState>) -> Router {
    Router::<Arc<AppState>>::new()
        .nest("/api/v1", glp1::router().merge(hrt::router()))
        .with_state(state)
}

async fn set_module(state: &AppState, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    vitals_settings::modules_service::set_module_enabled(
        &mut conn,
        Some(&state.redis),
        key,
        enabled,
    )
    .await
    .expect("module");
    let _ = conn.commit().await;
}

async fn sync_hrt_catalog(state: &AppState) {
    let mut conn = state.db.acquire().await.expect("conn");
    vitals_therapy::hrt_catalog::sync_catalog(&mut conn)
        .await
        .expect("catalog");
    let _ = conn.commit().await;
}

async fn delete_authed(app: &Router, state: &AppState, path: &str) -> StatusCode {
    let cookie = session_cookie(state);
    let (status, _, _) = send(
        app,
        Method::DELETE,
        path,
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    status
}

async fn add_block_rule(state: &AppState, domain: &str, message: &str) {
    let mut conn = state.db.acquire().await.expect("conn");
    let now = now_local();
    conn.insert(
        "INSERT INTO conflict_rules (rule_type, domain_a, condition_a, domain_b, \
         condition_b, severity, message, active, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            SqlVal::from("hard_block"),
            SqlVal::from(domain),
            SqlVal::Json(json!({})),
            SqlVal::from(domain),
            SqlVal::Json(json!({})),
            SqlVal::from("block"),
            SqlVal::from(message),
            SqlVal::Bool(true),
            SqlVal::DateTime(now),
            SqlVal::DateTime(now),
        ],
    )
    .await
    .expect("rule");
    let _ = conn.commit().await;
}

#[tokio::test]
async fn glp1_auth_and_module_gate() {
    let state = test_state().await;
    let app = app(state.clone());
    let (status, _, bytes) = send(&app, Method::GET, "/api/v1/glp1", None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"error": "unauthenticated"})
    );

    set_module(&state, "glp1", false).await;
    let (status, value) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(value, json!({"error": "module_disabled"}));
}

#[tokio::test]
async fn glp1_empty_screen_and_injection_crud() {
    let state = test_state().await;
    let app = app(state.clone());
    let (status, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(data.get("drug").is_some());
    assert!(data.get("doseMg").is_some());
    assert_eq!(data["cycle"]["unscheduled"], true);
    assert_eq!(data["injections"], json!([]));
    assert_eq!(data["dosePhases"], json!([]));
    assert_eq!(data["trend"], json!([]));
    assert_eq!(data["sideEffects"], json!([]));
    assert!(data["siteLabels"]["abdomen_left"].is_string());

    let today = today_local();
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/glp1/injections",
        &json!({
            "date": today.strftime("%Y-%m-%d").to_string(),
            "doseMg": 0.5,
            "drug": "Семаглутид",
            "site": "abdomen_left",
            "note": "First shot",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let inj_id = created["id"].as_i64().unwrap();

    let (status, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["injections"].as_array().unwrap().len(), 1);
    let inj = &data["injections"][0];
    assert_eq!(inj["id"], json!(inj_id));
    assert_eq!(inj["doseMg"], json!(0.5));
    assert_eq!(inj["site"], json!("abdomen_left"));
    assert!(inj["siteX"].is_null());
    assert!(inj["siteY"].is_null());
    assert_eq!(inj["note"], json!("First shot"));
    assert_eq!(data["cycle"]["unscheduled"], false);
    assert_eq!(
        data["cycle"]["lastIso"],
        json!(today.strftime("%Y-%m-%d").to_string())
    );

    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/glp1/injections/{inj_id}")).await,
        StatusCode::NO_CONTENT
    );
    let (_, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(data["injections"], json!([]));
    assert_eq!(
        delete_authed(&app, &state, "/api/v1/glp1/injections/99999").await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn glp1_cycles_and_side_effects() {
    let state = test_state().await;
    let app = app(state.clone());
    let today = today_local();
    let start = today.strftime("%Y-%m-%d").to_string();

    let (status, cycle) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({"startDate": start, "drug": "Семаглутид", "doseMg": 0.25, "note": "Phase 1"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(cycle["ok"], true);
    let cycle_id = cycle["id"].as_i64().unwrap();

    let (_, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(data["drug"], json!("Семаглутид"));
    assert_eq!(data["doseMg"], json!(0.25));
    assert_eq!(data["dosePhases"].as_array().unwrap().len(), 1);
    assert_eq!(data["dosePhases"][0]["open"], true);

    let (status, closed) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({"action": "close", "cycleId": cycle_id, "endDate": start}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(closed, json!({"id": cycle_id, "ok": true}));
    let (_, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(data["dosePhases"][0]["open"], false);

    let (status, se) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/glp1/side-effects",
        &json!({"date": start, "effectType": "Тошнота", "severity": 2, "note": "Mild"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let se_id = se["id"].as_i64().unwrap();
    let (_, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(data["sideEffects"][0]["name"], json!("Тошнота"));
    assert_eq!(data["sideEffects"][0]["severity"], json!(2));
    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/glp1/side-effects/{se_id}")).await,
        StatusCode::NO_CONTENT
    );

    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/glp1/cycles/{cycle_id}")).await,
        StatusCode::NO_CONTENT
    );
    let (_, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(data["dosePhases"], json!([]));
    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/glp1/cycles/{cycle_id}")).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn glp1_injection_validation_patch_and_conflict() {
    let state = test_state().await;
    let app = app(state.clone());
    let today = today_local();
    let start = today.strftime("%Y-%m-%d").to_string();

    let (status, bad) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/glp1/injections",
        &json!({"date": start, "doseMg": -1.0, "drug": "Семаглутид"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["error"], json!("invalid"));
    let (status, bad) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/glp1/injections",
        &json!({"date": start, "doseMg": 0.5, "drug": "Семаглутид", "site": "forehead"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["error"], json!("invalid"));
    let (status, bad) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/glp1/injections",
        &json!({
            "date": start, "doseMg": 12.5, "drug": "tirzepatide",
            "site": "abdomen_left", "siteX": 1.5, "siteY": 0.4,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["error"], json!("invalid"));

    let (_, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/glp1/injections",
        &json!({
            "date": start, "doseMg": 0.5, "drug": "semaglutide",
            "site": "abdomen_left", "note": "First shot",
        }),
    )
    .await;
    let inj_id = created["id"].as_i64().unwrap();
    let yesterday = (today - 1.days()).strftime("%Y-%m-%d").to_string();
    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/glp1/injections/{inj_id}"),
        &json!({
            "date": yesterday, "doseMg": 1.0, "drug": "tirzepatide",
            "site": "thigh_right", "note": "Corrected",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched, json!({"id": inj_id}));
    let (_, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(
        data["injections"][0],
        json!({
            "id": inj_id, "dateIso": yesterday, "site": "thigh_right",
            "siteX": null, "siteY": null, "doseMg": 1.0,
            "drug": "tirzepatide", "note": "Corrected",
        })
    );

    let (status, nf) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        "/api/v1/glp1/injections/9999",
        &json!({"date": start, "doseMg": 0.5, "drug": "semaglutide"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(nf, json!({"error": "not_found"}));

    add_block_rule(&state, "glp1", "Simulated block").await;
    let body = json!({"date": start, "doseMg": 1.5, "drug": "semaglutide"});
    let (status, blocked) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/glp1/injections/{inj_id}"),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(blocked["error"], json!("conflict"));
    assert_eq!(
        blocked["violations"][0]["message"],
        json!("Simulated block")
    );
    let (_, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(data["injections"][0]["doseMg"], json!(1.0));
    let mut override_body = body;
    override_body["override"] = json!(true);
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/glp1/injections/{inj_id}"),
        &override_body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, data) = get_authed(&app, &state, "/api/v1/glp1").await;
    assert_eq!(data["injections"][0]["doseMg"], json!(1.5));
}

#[tokio::test]
async fn hrt_auth_module_and_empty_screen() {
    let state = test_state().await;
    let app = app(state.clone());
    let (status, _, bytes) = send(&app, Method::GET, "/api/v1/hrt", None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"error": "unauthenticated"})
    );
    set_module(&state, "hrt", false).await;
    let (status, value) = get_authed(&app, &state, "/api/v1/hrt").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(value, json!({"error": "module_disabled"}));
}

#[tokio::test]
async fn hrt_empty_screen_and_dose_crud() {
    let state = test_state().await;
    sync_hrt_catalog(&state).await;
    let app = app(state.clone());
    let (status, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    assert_eq!(status, StatusCode::OK);
    assert!(data["cycle"].is_null());
    assert!(data["doses"].as_array().unwrap().is_empty());
    assert!(!data["compounds"].as_array().unwrap().is_empty());
    assert_eq!(data["units"], json!(["mg", "iu", "mcg"]));
    assert_eq!(data["cycleKinds"], json!(["course", "pct"]));

    let today = today_local();
    let start = today.strftime("%Y-%m-%d").to_string();
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/doses",
        &json!({
            "date": start,
            "compoundKey": "testosterone_enanthate",
            "dose": 250.0,
            "unit": "mg",
            "volumeMl": 1.0,
            "site": "glute_left",
            "brand": "Galenika",
            "note": "Smooth shot",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let dose_id = created["id"].as_i64().unwrap();
    let (_, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    assert_eq!(data["doses"].as_array().unwrap().len(), 1);
    assert_eq!(data["doses"][0]["id"], json!(dose_id));
    assert_eq!(
        data["doses"][0]["compoundKey"],
        json!("testosterone_enanthate")
    );
    assert_eq!(data["doses"][0]["site"], json!("glute_left"));
    assert_eq!(data["siteCounts"]["glute_left"], json!(1));
    assert_eq!(data["last"]["date"], json!(start));

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/hrt/doses/{dose_id}"),
        &json!({"dose": 200.0, "note": "Adjusted"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    assert_eq!(data["doses"][0]["doseVal"], json!(200.0));
    assert_eq!(data["doses"][0]["note"], json!("Adjusted"));
    assert_eq!(data["doses"][0]["site"], json!("glute_left"));
    assert_eq!(data["doses"][0]["ml"], json!(1.0));

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/hrt/doses/{dose_id}"),
        &json!({"note": null}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    assert!(data["doses"][0]["note"].is_null());
    assert_eq!(data["doses"][0]["doseVal"], json!(200.0));

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/doses",
        &json!({
            "date": start,
            "compoundKey": "testosterone_enanthate",
            "volumeMl": 0.5,
            "concentrationMgMl": 250.0,
            "lab": "Pharmacy",
            "batch": "B-12",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    let computed = data["doses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["lab"] == json!("Pharmacy"))
        .unwrap();
    assert_eq!(computed["doseVal"], json!(125.0));
    assert_eq!(computed["ml"], json!(0.5));
    assert_eq!(computed["concMgMl"], json!(250.0));

    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/hrt/doses/{dose_id}")).await,
        StatusCode::NO_CONTENT
    );
    let (_, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    assert_eq!(data["doses"].as_array().unwrap().len(), 1);
    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/hrt/doses/{dose_id}")).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn hrt_cycle_items_templates_and_side_effects() {
    let state = test_state().await;
    sync_hrt_catalog(&state).await;
    let app = app(state.clone());
    let today = today_local();
    let start = today.strftime("%Y-%m-%d").to_string();

    let (status, cycle) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/cycles",
        &json!({"kind": "course", "startDate": start, "name": "TRT 2026", "note": "12-week test"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let cycle_id = cycle["id"].as_i64().unwrap();

    let (status, invalid_week) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/hrt/cycles/{cycle_id}/items"),
        &json!({
            "compoundKey": "testosterone_cypionate", "dose": 125.0,
            "intervalDays": 3.5, "startWeek": 1.5,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid_week["error"], json!("invalid"));

    let (status, item) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/hrt/cycles/{cycle_id}/items"),
        &json!({
            "compoundKey": "testosterone_cypionate", "dose": 125.0,
            "intervalDays": 3.5, "startWeek": 1, "unit": "mg",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let item_id = item["id"].as_i64().unwrap();

    let (status, second) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/hrt/cycles/{cycle_id}/items"),
        &json!({
            "compoundKey": "testosterone_enanthate", "dose": 250.0,
            "intervalDays": 7.0, "startWeek": 3,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let second_id = second["id"].as_i64().unwrap();

    let (_, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    assert_eq!(data["cycle"]["id"], json!(cycle_id));
    assert_eq!(data["cycle"]["name"], json!("TRT 2026"));
    let items = data["cycle"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let first = items.iter().find(|i| i["id"] == json!(item_id)).unwrap();
    assert_eq!(first["flat"], true);
    let staggered = items.iter().find(|i| i["id"] == json!(second_id)).unwrap();
    assert_eq!(staggered["from"], 3);

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/hrt/cycle-items/{item_id}"),
        &json!({"dose": 150.0, "intervalDays": 3.5}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/hrt/cycles/{cycle_id}/save-template"),
        &json!({"name": "My Standard TRT"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    let templates = data["templates"].as_array().unwrap();
    assert_eq!(templates.len(), 1);
    let tpl = templates[0].clone();
    let tpl_id = tpl["id"].as_i64().unwrap();
    assert_eq!(tpl["name"], json!("My Standard TRT"));
    assert_eq!(tpl["items"].as_array().unwrap().len(), 2);

    let (status, export) = get_authed(
        &app,
        &state,
        &format!("/api/v1/hrt/templates/{tpl_id}/export"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(export["name"], json!("My Standard TRT"));
    let export_json: Value = serde_json::from_str(tpl["exportJson"].as_str().unwrap()).unwrap();
    assert_eq!(export_json, export);

    let mut shared = export.clone();
    shared["name"] = json!("From a friend");
    let (status, imported) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/templates/import",
        &json!({"payload": shared.to_string()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(imported["id"].as_i64().unwrap() > 0);
    let (status, dup) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/templates/import",
        &json!({"payload": tpl["exportJson"]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(dup["error"], json!("invalid"));
    let (status, invalid) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/templates/import",
        &json!({"payload": "not json"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid["error"], json!("invalid"));

    let (status, from_tpl) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/hrt/templates/{tpl_id}/create-cycle"),
        &json!({"startDate": (today + 7.days()).strftime("%Y-%m-%d").to_string()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(from_tpl["id"].as_i64().unwrap() > 0);

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/hrt/cycles/{cycle_id}/close"),
        &json!({"endDate": start}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, se) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/side-effects",
        &json!({"date": start, "effectType": "акне", "severity": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let se_id = se["id"].as_i64().unwrap();
    let (status, bad) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/side-effects",
        &json!({"date": start, "effectType": "акне", "severity": 9}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["error"], json!("invalid"));
    let (_, data) = get_authed(&app, &state, "/api/v1/hrt").await;
    assert_eq!(data["sideEffects"][0]["name"], json!("акне"));
    assert_eq!(data["sideEffects"][0]["sev"], json!(2));
    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/hrt/side-effects/{se_id}")).await,
        StatusCode::NO_CONTENT
    );

    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/hrt/cycle-items/{item_id}")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/hrt/templates/{tpl_id}")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/hrt/cycles/{cycle_id}")).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        delete_authed(&app, &state, &format!("/api/v1/hrt/cycles/{cycle_id}")).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn hrt_release_curve_and_not_found_paths() {
    let state = test_state().await;
    sync_hrt_catalog(&state).await;
    let app = app(state.clone());
    let (status, data) = get_authed(
        &app,
        &state,
        "/api/v1/hrt/release?days_back=10&days_forward=20",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["series"].as_array().unwrap().len(), 31);
    assert_eq!(
        data["today"],
        json!(today_local().strftime("%Y-%m-%d").to_string())
    );

    let (status, nf) = get_authed(&app, &state, "/api/v1/hrt/templates/9999/export").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(nf, json!({"error": "not_found"}));
    let (status, nf) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        "/api/v1/hrt/doses/9999",
        &json!({"dose": 1.0}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(nf, json!({"error": "not_found"}));
    let today = today_local();
    let start = today.strftime("%Y-%m-%d").to_string();
    let (_, cycle) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/hrt/cycles",
        &json!({"kind": "course", "startDate": start}),
    )
    .await;
    let cycle_id = cycle["id"].as_i64().unwrap();
    let before = (today - 1.days()).strftime("%Y-%m-%d").to_string();
    let (status, bad) = post_json_authed(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/hrt/cycles/{cycle_id}/close"),
        &json!({"endDate": before}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["error"], json!("invalid"));
}
