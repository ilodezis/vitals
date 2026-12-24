//! REST `/api/v1/{glp1,hrt}` and MCP therapy writes must share the same
//! domain operations: identical validation, recomputation and persisted rows.

use axum::http::{Method, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::db::DbRowHelpers;
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::AppState;
use vitals_therapy::{glp1_service, hrt_service};
use vitals_web::api::{glp1, hrt};
use vitals_web::test_support::{get_authed, post_json_authed, send, session_cookie, test_state};

fn app(state: Arc<AppState>) -> Router {
    Router::<Arc<AppState>>::new()
        .nest("/api/v1", glp1::router().merge(hrt::router()))
        .with_state(state)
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

async fn mcp(state: &Arc<AppState>, name: &str, args: Value) -> Value {
    match dispatch(name, args, state).await {
        ToolOutcome::Value(v) => v,
        other => panic!("unexpected MCP outcome for {name}: {other:?}"),
    }
}

async fn phase_row(state: &AppState, id: i64) -> Value {
    let mut conn = state.db.acquire().await.expect("conn");
    let phases = glp1_service::list_dose_phases(&mut conn).await.unwrap();
    let phase = phases.into_iter().find(|p| p.id == id).expect("phase");
    json!({
        "id": phase.id,
        "start_date": phase.start_date.strftime("%Y-%m-%d").to_string(),
        "end_date": phase.end_date.map(|d| d.strftime("%Y-%m-%d").to_string()),
        "drug": phase.drug,
        "dose_mg": phase.dose_mg,
        "note": phase.note,
    })
}

async fn hrt_dose_row(state: &AppState, id: i64) -> Value {
    let mut conn = state.db.acquire().await.expect("conn");
    let row = conn
        .query_one(
            "SELECT * FROM hrt_doses WHERE id = ?",
            vitals_core::params![id],
        )
        .await
        .unwrap()
        .expect("dose row");
    json!({
        "id": row.int("id"),
        "date": row.opt_date("date").map(|d| d.strftime("%Y-%m-%d").to_string()),
        "compound_key": row.str("compound_key"),
        "dose": row.float("dose"),
        "unit": row.str("unit"),
        "volume_ml": row.opt_float("volume_ml"),
        "concentration_mg_ml": row.opt_float("concentration_mg_ml"),
        "note": row.opt_str("note"),
    })
}

#[tokio::test]
async fn glp1_start_and_close_validate_and_persist_the_same_on_rest_and_mcp() {
    let state = test_state().await;
    let router = app(state.clone());

    // Invalid REST close: end_date before the phase start is rejected (400),
    // with the same domain message MCP returns.
    let (status, created) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({
            "startDate": "2026-08-01",
            "drug": "Семаглутид",
            "doseMg": 0.5,
            "note": "phase one",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let rest_phase_id = created["id"].as_i64().unwrap();

    let (status, bad_close) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({"action": "close", "cycleId": rest_phase_id, "endDate": "2026-07-15"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_close["error"], json!("invalid"));
    let expected = "end_date is before the phase's start (2026-08-01)";
    assert_eq!(bad_close["message"], json!(expected));
    let mcp_bad_close = mcp(
        &state,
        "save_glp1",
        json!({
            "entry": "close_phase",
            "record_id": rest_phase_id,
            "end_date": "2026-07-15",
        }),
    )
    .await;
    assert_eq!(mcp_bad_close, json!({"error": expected}));

    // Invalid REST start (end before start) must be rejected just like MCP.
    let (status, bad_start) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({
            "startDate": "2026-09-01",
            "endDate": "2026-08-15",
            "drug": "Семаглутид",
            "doseMg": 0.5,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_start["error"], json!("invalid"));
    assert_eq!(
        bad_start["message"],
        json!("end_date is before the phase's start (2026-09-01)")
    );
    let mcp_bad_start = mcp(
        &state,
        "save_glp1",
        json!({
            "entry": "dose_phase",
            "start_date": "2026-09-01",
            "end_date": "2026-08-15",
            "drug": "Семаглутид",
            "dose_mg": 0.5,
        }),
    )
    .await;
    assert_eq!(
        mcp_bad_start,
        json!({"error": "end_date is before the phase's start (2026-09-01)"})
    );

    // Scalar validation errors match too (REST 400 message == MCP error text).
    let (status, bad_drug) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({"startDate": "2026-09-01", "drug": "  ", "doseMg": 0.5}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_drug["message"], json!("drug is required"));
    let mcp_bad_drug = mcp(
        &state,
        "save_glp1",
        json!({
            "entry": "dose_phase",
            "start_date": "2026-09-01",
            "drug": "  ",
            "dose_mg": 0.5,
        }),
    )
    .await;
    assert_eq!(mcp_bad_drug, json!({"error": "drug is required"}));

    // Valid REST close uses cycleId; persisted end_date matches.
    let (status, closed) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({"action": "close", "cycleId": rest_phase_id, "endDate": "2026-08-15"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(closed, json!({"id": rest_phase_id, "ok": true}));
    assert_eq!(
        phase_row(&state, rest_phase_id).await,
        json!({
            "id": rest_phase_id,
            "start_date": "2026-08-01",
            "end_date": "2026-08-15",
            "drug": "Семаглутид",
            "dose_mg": 0.5,
            "note": "phase one",
        })
    );

    // Same payload through MCP produces the same stored phase fields.
    let mcp_phase = mcp(
        &state,
        "save_glp1",
        json!({
            "entry": "dose_phase",
            "start_date": "2026-08-01",
            "drug": "Семаглутид",
            "dose_mg": 0.5,
            "note": "phase one",
        }),
    )
    .await;
    let mcp_phase_id = mcp_phase["id"].as_i64().unwrap();
    assert_eq!(
        phase_row(&state, mcp_phase_id).await["drug"],
        json!("Семаглутид")
    );
    assert_eq!(
        phase_row(&state, mcp_phase_id).await["note"],
        json!("phase one")
    );
    assert_eq!(mcp_phase["start_date"], json!("2026-08-01"));

    // Valid MCP close; REST can accept the compatibility `phaseId` alias too.
    let mcp_closed = mcp(
        &state,
        "save_glp1",
        json!({
            "entry": "close_phase",
            "record_id": mcp_phase_id,
            "end_date": "2026-08-20",
        }),
    )
    .await;
    assert_eq!(mcp_closed["id"], json!(mcp_phase_id));
    assert_eq!(mcp_closed["end_date"], json!("2026-08-20"));
    assert_eq!(
        phase_row(&state, mcp_phase_id).await["end_date"],
        json!("2026-08-20")
    );

    let (status, alias_created) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({
            "startDate": "2026-10-01",
            "drug": "Тирзепатид",
            "doseMg": 2.5,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let alias_id = alias_created["id"].as_i64().unwrap();
    let (status, alias_closed) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/glp1/cycles",
        &json!({"action": "close", "phaseId": alias_id, "endDate": "2026-10-10"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(alias_closed, json!({"id": alias_id, "ok": true}));

    // Cleanup works for both surfaces' rows.
    assert_eq!(
        delete_authed(
            &router,
            &state,
            &format!("/api/v1/glp1/cycles/{rest_phase_id}")
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        delete_authed(&router, &state, &format!("/api/v1/glp1/cycles/{alias_id}")).await,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn hrt_volume_or_concentration_patch_recomputes_mg_on_rest_and_mcp() {
    let state = test_state().await;
    sync_hrt_catalog(&state).await;
    let router = app(state.clone());

    // REST create 250 mg in 1 ml, then patch volume to 0.5 ml at 250 mg/ml
    // without a dose: mg must become 125 in both surfaces.
    let (status, created) = post_json_authed(
        &router,
        &state,
        Method::POST,
        "/api/v1/hrt/doses",
        &json!({
            "date": "2026-06-01",
            "compoundKey": "testosterone_enanthate",
            "dose": 250.0,
            "unit": "mg",
            "volumeMl": 1.0,
            "note": "rest dose",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let rest_id = created["id"].as_i64().unwrap();

    let (status, patched) = post_json_authed(
        &router,
        &state,
        Method::PATCH,
        &format!("/api/v1/hrt/doses/{rest_id}"),
        &json!({"volumeMl": 0.5, "concentrationMgMl": 250.0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched, json!({"id": rest_id}));
    let rest_row = hrt_dose_row(&state, rest_id).await;
    assert_eq!(rest_row["dose"], json!(125.0));
    assert_eq!(rest_row["volume_ml"], json!(0.5));
    assert_eq!(rest_row["concentration_mg_ml"], json!(250.0));
    assert_eq!(rest_row["note"], json!("rest dose"));

    // The same create + patch payload through MCP yields the same stored row.
    let mcp_created = mcp(
        &state,
        "save_hrt",
        json!({
            "entry": "dose",
            "compound_key": "testosterone_enanthate",
            "dose": 250.0,
            "unit": "mg",
            "volume_ml": 1.0,
            "on_date": "2026-06-02",
            "note": "mcp dose",
        }),
    )
    .await;
    let mcp_id = mcp_created["id"].as_i64().unwrap();
    let mcp_updated = mcp(
        &state,
        "save_hrt",
        json!({
            "entry": "dose",
            "record_id": mcp_id,
            "volume_ml": 0.5,
            "concentration_mg_ml": 250.0,
        }),
    )
    .await;
    assert_eq!(mcp_updated["dose"], json!(125.0));
    assert_eq!(mcp_updated["volume_ml"], json!(0.5));
    assert_eq!(mcp_updated["concentration_mg_ml"], json!(250.0));
    let mcp_row = hrt_dose_row(&state, mcp_id).await;
    for field in ["dose", "unit", "volume_ml", "concentration_mg_ml"] {
        assert_eq!(mcp_row[field], rest_row[field], "field {field}");
    }

    // REST read shows the recomputed value and still keeps the rest of the row.
    let (status, data) = get_authed(&router, &state, "/api/v1/hrt").await;
    assert_eq!(status, StatusCode::OK);
    let listed = data["doses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == json!(rest_id))
        .unwrap();
    assert_eq!(listed["doseVal"], json!(125.0));
    assert_eq!(listed["ml"], json!(0.5));
    assert_eq!(listed["concMgMl"], json!(250.0));

    // Explicit dose still wins over an accompanying volume change.
    let (status, _) = post_json_authed(
        &router,
        &state,
        Method::PATCH,
        &format!("/api/v1/hrt/doses/{rest_id}"),
        &json!({"dose": 200.0, "volumeMl": 0.8}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rest_row = hrt_dose_row(&state, rest_id).await;
    assert_eq!(rest_row["dose"], json!(200.0));
    assert_eq!(rest_row["volume_ml"], json!(0.8));

    // Sanity: MCP listing still exposes both rows via the shared service.
    let logs = mcp(&state, "get_hrt", json!({})).await;
    assert_eq!(logs["doses"].as_array().unwrap().len(), 2);
    assert!(logs["doses"]
        .as_array()
        .unwrap()
        .iter()
        .all(|d| d["dose"].is_number()));
    let mut conn = state.db.acquire().await.expect("conn");
    let _ = hrt_service::list_doses(&mut conn, None, None, None)
        .await
        .unwrap();
}
