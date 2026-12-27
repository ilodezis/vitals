//! Integration tests for `/api/v1/{session,more,today,charts,share,reports}`.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use jiff::civil::Date;
use jiff::ToSpan;
use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::timeutils::today_local;
use vitals_runtime::AppState;
use vitals_settings::modules_service;
use vitals_web::build_app;
use vitals_web::test_support::{get_authed, post_json_authed, send, session_cookie, test_state};

async fn request(
    app: &Router,
    state: &AppState,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let cookie = session_cookie(state);
    let payload = body.map(|v| Body::from(v.to_string()));
    let (status, _, bytes) = send(
        app,
        method,
        path,
        payload,
        &[
            ("cookie", cookie.as_str()),
            ("content-type", "application/json"),
        ],
    )
    .await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn set_module(state: &Arc<AppState>, key: &str, enabled: bool) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    modules_service::set_module_enabled(&mut conn, Some(&state.redis), key, enabled)
        .await
        .expect("toggle");
    conn.commit().await.expect("commit");
}

async fn insert_weight(state: &Arc<AppState>, on_date: Date, kg: f64) -> i64 {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let id = conn
        .insert(
            "INSERT INTO weight_logs (weight_kg, date, domain, source, superseded) \
             VALUES (?, ?, ?, ?, ?) RETURNING id",
            vec![
                kg.into(),
                on_date.into(),
                "weight".into(),
                "manual".into(),
                false.into(),
            ],
        )
        .await
        .expect("insert weight");
    conn.commit().await.expect("commit");
    id
}

async fn insert_meal(state: &Arc<AppState>, on_date: Date, name: &str, calories: f64) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    conn.execute(
        "INSERT INTO meal_logs (name, calories, date, domain, source) \
         VALUES (?, ?, ?, ?, ?)",
        vec![
            name.into(),
            calories.into(),
            on_date.into(),
            "nutrition".into(),
            "manual".into(),
        ],
    )
    .await
    .expect("insert meal");
    conn.commit().await.expect("commit");
}

async fn insert_garmin_daily(state: &Arc<AppState>, on_date: Date) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    conn.execute(
        "INSERT INTO garmin_daily (date, domain, source, sleep_seconds, hrv_avg) \
         VALUES (?, ?, ?, ?, ?)",
        vec![
            on_date.into(),
            "garmin".into(),
            "garmin_api".into(),
            27000i64.into(),
            58.0.into(),
        ],
    )
    .await
    .expect("insert garmin");
    conn.commit().await.expect("commit");
}

#[tokio::test]
async fn session_and_more_shape_module_toggle_and_rail() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let (status, body) = request(&app, &state, Method::GET, "/api/v1/session", None).await;
    // Unauthenticated handled separately below; this carries a cookie.
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["username"], "tester");
    assert_eq!(body["lang"], "ru");
    assert_eq!(
        body["today"],
        today_local().strftime("%Y-%m-%d").to_string()
    );
    {
        let mut conn = state.db.acquire().await.unwrap();
        let expected_owner = vitals_core::conflict_registrations::owner_today(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            body["owner_today"],
            expected_owner.strftime("%Y-%m-%d").to_string()
        );
    }
    assert_eq!(body["day_end"], "05:00");
    assert_eq!(
        body.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            "username",
            "lang",
            "today",
            "owner_today",
            "day_end",
            "enabled_modules",
            "nav",
            "rail"
        ]
    );
    assert_eq!(body["enabled_modules"]["glp1"], true);
    let nav = &body["nav"];
    let nav_keys: Vec<&str> = nav
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(nav_keys.len(), 4);
    assert!(nav_keys.contains(&"items"));
    assert!(nav_keys.contains(&"bottom_slots"));
    assert!(nav_keys.contains(&"more_rubrics"));
    assert!(nav_keys.contains(&"more_routes"));
    let keys: Vec<&str> = nav["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["key"].as_str())
        .collect();
    assert_eq!(keys[0], "weight");
    assert!(keys.contains(&"reports"));
    assert!(!keys.contains(&"body_comp"));
    assert_eq!(nav["bottom_slots"][0]["label_key"], "nav.tab.health");
    assert_eq!(nav["more_rubrics"], json!(["markers", "journal"]));
    assert_eq!(nav["more_routes"][0], "/more");
    assert_eq!(body["rail"], json!([]));

    // Unauthenticated request.
    let (status, _, bytes) = send(&app, Method::GET, "/api/v1/session", None, &[]).await;
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json!({"error": "unauthenticated"}));

    // Module switched off leaves the nav.
    set_module(&state, "glp1", false).await;
    let (status, body) = get_authed(&app, &state, "/api/v1/session").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled_modules"]["glp1"], false);
    let keys: Vec<&str> = body["nav"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["key"].as_str())
        .collect();
    assert!(!keys.contains(&"glp1"));

    // Rail and More stats.
    let today = today_local();
    insert_weight(&state, today - 9.days(), 87.0).await;
    insert_weight(&state, today, 86.1).await;
    insert_garmin_daily(&state, today).await;

    let (status, body) = get_authed(&app, &state, "/api/v1/session").await;
    assert_eq!(status, StatusCode::OK);
    let rail = body["rail"].as_array().unwrap();
    assert_eq!(rail[0]["key"], "weight");
    assert_eq!(rail[0]["weight_kg"], json!(86.1));
    assert!((rail[0]["delta_kg"].as_f64().unwrap() + 0.7).abs() < 0.01);
    assert_eq!(rail[0]["tone"], "good");
    assert_eq!(rail[0]["sleep_seconds"], Value::Null);
    assert_eq!(rail[1]["key"], "recovery");
    assert_eq!(rail[1]["sleep_seconds"], json!(27000));

    let (status, body) = get_authed(&app, &state, "/api/v1/more").await;
    assert_eq!(status, StatusCode::OK);
    let stats = &body["stats"];
    assert_eq!(stats["weight"]["weight_kg"], json!(86.1));
    assert_eq!(stats["garmin"]["sleep_seconds"], json!(27000));
    assert_eq!(stats["garmin"]["hrv"], json!(58));
    assert!(stats.get("skincare").is_some());
}

#[tokio::test]
async fn today_shape_data_and_module_gate() {
    let state = test_state().await;
    {
        let mut conn = state.db.acquire().await.expect("conn");
        conn.begin().await.expect("begin");
        conn.execute("DELETE FROM skincare_products", vec![])
            .await
            .expect("clear seed products");
        conn.commit().await.expect("commit");
    }
    let app = build_app(state.clone());
    let today = today_local();

    let (status, body) = request(&app, &state, Method::GET, "/api/v1/today", None).await;
    assert_eq!(status, StatusCode::OK);
    let mut keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "attention",
            "changes",
            "date",
            "feed",
            "figures",
            "goal",
            "latest_weight",
            "narrative",
            "narrative_source",
            "phase",
            "steps",
            "sync",
            "todo"
        ]
    );
    assert_eq!(body["date"], today.strftime("%Y-%m-%d").to_string());
    assert_eq!(body["narrative"], "");
    assert_eq!(body["narrative_source"], "computed");
    let figure_keys: Vec<&str> = body["figures"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["key"].as_str())
        .collect();
    assert_eq!(
        figure_keys,
        vec![
            "weight",
            "sleep_score",
            "hrv_avg",
            "resting_hr",
            "body_battery_high",
            "avg_stress",
            "steps",
            "calories"
        ]
    );
    assert_eq!(body["figures"][0]["value"], Value::Null);
    assert_eq!(body["changes"], json!([]));
    assert_eq!(body["feed"], json!([]));
    assert_eq!(body["goal"], Value::Null);
    assert_eq!(body["latest_weight"], Value::Null);

    insert_weight(&state, today, 92.0).await;
    insert_meal(&state, today, "Обед", 520.0).await;
    insert_garmin_daily(&state, today).await;

    let (status, body) = get_authed(&app, &state, "/api/v1/today").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["latest_weight"],
        json!({"kg": 92.0, "date": today.strftime("%Y-%m-%d").to_string()})
    );
    let figures = body["figures"].as_array().unwrap();
    for figure in figures {
        let mut keys: Vec<&str> = figure
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "baseline",
                "corridor",
                "gained",
                "key",
                "series",
                "sleep_seconds",
                "trend",
                "value"
            ],
            "TodayFigure projection leaked fields: {figure}"
        );
    }
    let weight_fig = figures.iter().find(|f| f["key"] == "weight").unwrap();
    assert_eq!(weight_fig["value"], json!(92.0));
    assert!(
        weight_fig["value"].is_f64(),
        "Pydantic TodayFigure.value is float: {}",
        weight_fig["value"]
    );
    assert!(figures
        .iter()
        .any(|f| f["key"] == "sleep_score" && f["sleep_seconds"] == 27000));
    assert!(body["feed"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["kind"] == "meal"));
    assert!(body["feed"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["kind"] == "weight" && row["value"] == json!(92.0)));
    assert_eq!(body["sync"][0]["source"], "Garmin");

    set_module(&state, "nutrition", false).await;
    let (status, body) = get_authed(&app, &state, "/api/v1/today").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body["figures"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["key"] == "calories"));
    assert!(!body["feed"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["kind"] == "meal"));
}

#[tokio::test]
async fn charts_crud_camel_case() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let (status, body) = request(&app, &state, Method::GET, "/api/v1/charts", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["charts"], json!([]));
    assert!(body["catalog"]["weight"].is_object());
    assert_eq!(body["count"], 0);
    assert_eq!(body["empty"], true);

    let payload = json!({
        "name": "Вес и шаги",
        "normalize": false,
        "series": [{"domain": "weight", "metricKey": "weight.weight_kg"}]
    });
    let (status, created) =
        post_json_authed(&app, &state, Method::POST, "/api/v1/charts", &payload).await;
    assert_eq!(status, StatusCode::CREATED);
    let chart_id = created["id"].as_str().expect("chart id").to_string();
    assert!(!chart_id.is_empty());

    let (status, body) = get_authed(&app, &state, "/api/v1/charts").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["empty"], false);
    assert_eq!(body["count"], 1);
    let found = body["charts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == chart_id)
        .expect("chart present");
    assert_eq!(found["name"], "Вес и шаги");
    assert_eq!(found["normalize"], false);
    assert!(!found["series"][0]["label"].as_str().unwrap().is_empty());
    assert!(found["series"][0].get("colorSlot").is_some());
    assert!(found["overlays"].is_array());

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({"name": " ", "series": []}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
    assert_eq!(body["message"], "name is required");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/charts",
        &json!({"name": "x", "series": []}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "at least one series is required");

    let (status, _) = request(
        &app,
        &state,
        Method::DELETE,
        &format!("/api/v1/charts/{chart_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, body) = request(
        &app,
        &state,
        Method::DELETE,
        &format!("/api/v1/charts/{chart_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"error": "not_found"}));

    let (status, body) = get_authed(&app, &state, "/api/v1/charts").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["charts"], json!([]));
}

#[tokio::test]
async fn share_create_collect_revoke_delete() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let (status, body) = request(&app, &state, Method::GET, "/api/v1/share", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["reports"], json!([]));
    assert!(body["presets"]["full"].is_object());
    assert!(
        body["presets"]["labs_meds"].is_object(),
        "preset map keys must not be camelized: {}",
        body["presets"]
    );
    assert!(body["presets"].get("labsMeds").is_none());
    assert_eq!(body["periodChoices"], json!([30, 90, 180]));
    assert_eq!(body["expiryChoices"], json!([7, 30, 90]));
    assert_eq!(body["defaultExpiry"], 30);
    assert!(body["today"].is_string());

    // A report with nothing in its window is refused.
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/share",
        &json!({"title": "Empty", "domains": ["weight"], "period": "30"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");

    insert_weight(&state, today_local() - 5.days(), 86.4).await;

    // An unreadable expiry must not turn into a public link with a default one.
    for expires in [json!("abc"), json!(null), json!(1.5)] {
        let (status, _) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/share",
            &json!({"title": "Bad", "domains": ["weight"], "period": "90", "expiresDays": expires}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{expires}");
    }

    let payload = json!({
        "title": "Отчёт для эндокринолога",
        "domains": ["weight", "labs"],
        "period": "90",
        "expiresDays": 14,
        "note": "Показатели за 3 месяца",
        "labsFlaggedOnly": false
    });
    let (status, created) =
        post_json_authed(&app, &state, Method::POST, "/api/v1/share", &payload).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_i64().expect("id");
    let token = created["token"].as_str().expect("token");
    let password = created["password"].as_str().expect("password");
    assert!(password.len() >= 8);
    assert_eq!(created["url"], format!("/r/{token}"));
    assert!(created["expiresAt"].is_string());

    let (status, body) = get_authed(&app, &state, "/api/v1/share").await;
    assert_eq!(status, StatusCode::OK);
    let report = body["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == json!(id))
        .expect("report listed");
    assert_eq!(report["title"], "Отчёт для эндокринолога");
    assert_eq!(report["state"], "live");
    assert_eq!(report["hasSnapshot"], true);
    assert_eq!(report["url"], format!("/r/{token}"));
    assert_eq!(report["openedCount"], 0);

    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        &format!("/api/v1/share/{id}/revoke"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"ok": true, "id": id}));

    let (_, body) = get_authed(&app, &state, "/api/v1/share").await;
    let report = body["reports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == json!(id))
        .unwrap();
    assert_eq!(report["state"], "revoked");
    assert_eq!(report["hasSnapshot"], false);

    let (status, _) = request(
        &app,
        &state,
        Method::DELETE,
        &format!("/api/v1/share/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, body) = get_authed(&app, &state, "/api/v1/share").await;
    assert!(body["reports"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["id"] != json!(id)));

    // Validation errors.
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/share",
        &json!({"title": "x", "domains": [], "period": "30"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["message"],
        "at least one valid domain must be selected"
    );
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/share",
        &json!({"title": " ", "domains": ["weight"]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "title is required");
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/share",
        &json!({"title": "x", "domains": ["weight"], "period": "custom", "periodStart": "2026-03-01", "periodEnd": "2026-02-01"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "period_end cannot be before period_start");
}

#[tokio::test]
async fn reports_milestones_crud_and_digest_brief_unconfigured() {
    let state = test_state().await;
    let app = build_app(state.clone());
    vitals_core::runtime_settings::set_env("VITALS_OPENROUTER_API_KEY", "");
    vitals_core::runtime_settings::set_env("VITALS_TELEGRAM_BOT_TOKEN", "");
    vitals_core::runtime_settings::set_env("VITALS_TELEGRAM_CHAT_ID", "");

    let (status, body) = request(&app, &state, Method::GET, "/api/v1/reports", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("activeGoals").is_some());
    assert!(body.get("closedGoals").is_some());
    assert!(body.get("goalDomains").is_some());
    assert!(body["today"].is_string());
    assert_eq!(body["llmConfigured"], false);

    let payload = json!({
        "name": "Дойти до 82 кг",
        "domain": "weight",
        "targetValue": 82.0,
        "targetUnit": "кг",
        "deadline": "2026-12-31",
        "note": "К концу года"
    });
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/reports/milestones",
        &payload,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let m_id = created["id"].as_i64().expect("id");
    insert_weight(&state, today_local() - 2.days(), 92.0).await;

    let (status, body) = get_authed(&app, &state, "/api/v1/reports").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["activeGoalsCount"].as_i64().unwrap() >= 1);
    let found = body["activeGoals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == json!(m_id))
        .expect("active goal");
    assert_eq!(found["name"], "Дойти до 82 кг");
    assert_eq!(found["status"], "active");
    assert_eq!(found["targetValue"], json!(82.0));
    assert!(
        found["pct"].is_f64(),
        "MilestoneItem.pct is float in Pydantic: {}",
        found["pct"]
    );
    // Exact MilestoneItem projection: all nullable fields present, no service-only method.
    let mut milestone_keys: Vec<&str> = found
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    milestone_keys.sort();
    assert_eq!(
        milestone_keys,
        vec![
            "asOf",
            "closedOn",
            "current",
            "daysLeft",
            "deadline",
            "deadlineMarginDays",
            "domain",
            "id",
            "name",
            "paused",
            "pct",
            "remaining",
            "source",
            "status",
            "targetUnit",
            "targetValue",
        ],
        "unexpected milestone shape: {found}"
    );
    assert!(found.get("method").is_none());

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/reports/milestones/{m_id}/status"),
        &json!({"status": "achieved"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"ok": true, "id": m_id, "status": "achieved"}));

    let (_, body) = get_authed(&app, &state, "/api/v1/reports").await;
    assert!(body["closedGoals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["id"] == json!(m_id)));

    let (status, _) = request(
        &app,
        &state,
        Method::DELETE,
        &format!("/api/v1/reports/milestones/{m_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, body) = get_authed(&app, &state, "/api/v1/reports").await;
    assert!(!body["closedGoals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["id"] == json!(m_id)));

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/reports/digests",
        &json!({"periodDays": 7}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("VITALS_OPENROUTER_API_KEY"));

    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/reports/briefs/test",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
    assert_eq!(body["message"], "telegram_bot_not_configured");

    // A fresh measurement makes today a non-empty brief day; without a model
    // the brief is the numbers alone.
    insert_weight(&state, today_local(), 86.0).await;
    let (status, body) = request(
        &app,
        &state,
        Method::POST,
        "/api/v1/reports/briefs/build",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["kind"], "daily_brief");
    assert!(body["content"].as_str().unwrap().contains("86"), "{body}");

    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/reports/milestones",
        &json!({"name": " ", "domain": "weight"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "name is required");
    let (status, body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/reports/milestones",
        &json!({"name": "Goal", "deadline": "not-a-date"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid");
}

#[tokio::test]
async fn generate_digest_validates_period_days_like_pydantic_int() {
    let state = test_state().await;
    let app = build_app(state.clone());

    let u64_overflow: Value =
        serde_json::from_str(r#"{"periodDays": 9223372036854775808}"#).unwrap();
    for bad in [
        json!({"periodDays": "30d"}),
        json!({"periodDays": ""}),
        json!({"periodDays": 14.5}),
        json!({"periodDays": null}),
        json!({"periodDays": "9223372036854775808"}),
        u64_overflow,
        json!({"periodDays": 1e30}),
    ] {
        let (status, body) =
            post_json_authed(&app, &state, Method::POST, "/api/v1/reports/digests", &bad).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected 422 for {bad}, got {status}: {body}"
        );
    }

    // Valid Pydantic int coercions reach the service (failing only on missing LLM key).
    for good in [json!({"periodDays": "30"}), json!({"periodDays": 14.0})] {
        let (status, body) =
            post_json_authed(&app, &state, Method::POST, "/api/v1/reports/digests", &good).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected coerced value {good} to pass validation, got {status}: {body}"
        );
        assert!(body["message"]
            .as_str()
            .unwrap_or("")
            .contains("VITALS_OPENROUTER_API_KEY"));
    }
}
