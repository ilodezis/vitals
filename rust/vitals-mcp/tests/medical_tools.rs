//! The medical record tools: list, detail with a page image, edits, deletion.

use serde_json::{json, Value};
use std::sync::Arc;
use vitals_core::config::{CoreConfig, WebConfig};
use vitals_core::db::Db;
use vitals_core::migrate::migrate;
use vitals_mcp::tools::{dispatch, ToolOutcome};
use vitals_runtime::{AppState, RedisHandle};

async fn test_state() -> Arc<AppState> {
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    let mut core = CoreConfig::defaults();
    core.database_url = "sqlite::memory:".to_string();
    let web = WebConfig {
        session_secret: "test-session-secret".to_string(),
        auth_username: "tester".to_string(),
        auth_password_hash: String::new(),
        session_ttl: 3600,
        cookie_secure: false,
        cookie_samesite: "lax".to_string(),
        mcp_client_id: "vitals-claude-connector".to_string(),
        mcp_client_secret: "test-mcp-secret".to_string(),
        mcp_redirect_hosts: vec![],
        mcp_agent_token: String::new(),
        external_api_token: String::new(),
        public_origin: String::new(),
    };
    AppState::new(db, RedisHandle::memory(), core, web)
}

async fn call(state: &Arc<AppState>, name: &str, args: Value) -> Value {
    match dispatch(name, args, state).await {
        ToolOutcome::Value(value) => value,
        other => panic!("{name}: {other:?}"),
    }
}

#[tokio::test]
async fn records_are_saved_patched_and_listed_without_the_full_text() {
    let state = test_state().await;
    let saved = call(
        &state,
        "save_medical_record",
        json!({
            "title": "Neurologist visit", "on_date": "2026-03-10", "specialty": "Neurology",
            "summary": "All fine", "body": "Full transcript", "follow_up_date": "2026-09-10"
        }),
    )
    .await;
    assert_eq!(saved["kind"], "consultation");
    assert_eq!(saved["source"], "mcp");

    let patched = call(
        &state,
        "save_medical_record",
        json!({
            "record_id": saved["id"], "findings": "No pathology",
            "clear": ["follow_up_date", "specialty"], "specialty": "Neuro"
        }),
    )
    .await;
    assert_eq!(patched["title"], "Neurologist visit");
    assert_eq!(patched["findings"], "No pathology");
    assert_eq!(patched["specialty"], "Neuro", "a new value wins over clear");
    assert!(patched.get("follow_up_date").is_none());

    call(
        &state,
        "save_medical_record",
        json!({"title": "Knee MRI", "on_date": "2026-04-01", "kind": "imaging"}),
    )
    .await;
    let all = call(&state, "get_medical_records", json!({})).await;
    assert_eq!(all["total"], 2);
    assert_eq!(all["records"][0]["title"], "Knee MRI");
    assert!(!all.to_string().contains("Full transcript"));
    let found = call(
        &state,
        "get_medical_records",
        json!({"query": "TRANSCRIPT", "end_date": "2026-03-31"}),
    )
    .await;
    assert_eq!(found["total"], 1);
    let detail = call(
        &state,
        "get_medical_records",
        json!({"record_id": saved["id"]}),
    )
    .await;
    assert_eq!(detail["body"], "Full transcript");
    assert_eq!(detail["files"], json!([]));

    for (tool, bad) in [
        ("save_medical_record", json!({"title": "No date"})),
        ("save_medical_record", json!({"on_date": "2026-03-10"})),
        (
            "save_medical_record",
            json!({"title": "x", "on_date": "2026-03-10", "kind": "nope"}),
        ),
        (
            "save_medical_record",
            json!({"record_id": saved["id"], "clear": ["title"]}),
        ),
        (
            "save_medical_record",
            json!({"record_id": 999, "title": "x"}),
        ),
        ("get_medical_records", json!({"record_id": 999})),
        ("get_medical_records", json!({"kind": "nope"})),
        ("get_medical_records", json!({"page": 1})),
        (
            "get_medical_records",
            json!({"record_id": saved["id"], "page": 1}),
        ),
    ] {
        let refused = call(&state, tool, bad.clone()).await;
        assert!(refused["error"].is_string(), "{tool} {bad} -> {refused}");
    }

    let snap = call(
        &state,
        "get_full_snapshot",
        json!({"on_date": "2026-04-10", "sections": ["medical"]}),
    )
    .await;
    assert_eq!(
        snap["medical"]["medical_records"].as_array().unwrap().len(),
        2
    );
    let snap = call(
        &state,
        "get_full_snapshot",
        json!({"on_date": "2026-04-10"}),
    )
    .await;
    assert!(snap["medical"].is_null(), "off unless asked for");
}

#[tokio::test]
async fn a_page_comes_back_as_an_image_and_deletion_takes_the_files() {
    let root = std::env::temp_dir().join(format!("vitals-mcp-medical-{}", std::process::id()));
    let records = root.join("uploads/records");
    std::fs::create_dir_all(records.join("derived")).unwrap();
    std::env::set_var("VITALS_WEB_STATIC_DIR", &root);

    let page = image::DynamicImage::ImageRgb8(image::RgbImage::new(40, 60));
    page.save_with_format(records.join("photo.png"), image::ImageFormat::Png)
        .unwrap();
    std::fs::write(records.join("scan.pdf"), b"%PDF-1.4").unwrap();
    for n in 1..=2 {
        page.save_with_format(
            records.join(format!("derived/scan.pdf.p{n}.screen.webp")),
            image::ImageFormat::WebP,
        )
        .unwrap();
    }

    let state = test_state().await;
    let mut input = vitals_labs::NewMedicalRecord::new(
        jiff::civil::date(2026, 3, 10),
        "discharge",
        "Discharge summary",
    );
    let mut pdf = vitals_labs::NewRecordFile::new("records/scan.pdf", "application/pdf", 8);
    pdf.page_count = 2;
    input.files = vec![
        pdf,
        vitals_labs::NewRecordFile::new("records/photo.png", "image/png", 8),
    ];
    let mut conn = state.db.acquire().await.unwrap();
    let id = vitals_labs::create_record(&mut conn, input)
        .await
        .unwrap()
        .id;
    conn.commit().await.unwrap();
    drop(conn);

    for n in 1..=3 {
        let args = json!({"record_id": id, "page": n});
        let outcome = dispatch("get_medical_records", args, &state).await;
        let ToolOutcome::Blocks(blocks) = &outcome else {
            panic!("page {n} should be an image: {outcome:?}");
        };
        assert_eq!(blocks[1]["mimeType"], "image/jpeg");
        assert!(blocks[0]["text"]
            .as_str()
            .unwrap()
            .contains("\"pages_total\":3"));
    }
    let beyond = json!({"record_id": id, "page": 4});
    assert!(call(&state, "get_medical_records", beyond).await["error"].is_string());

    let ask = json!({"domain": "medical_record", "record_id": id});
    let preview = call(&state, "delete_record", ask).await;
    assert_eq!(preview["exists"], true);
    assert!(records.join("scan.pdf").exists());
    let confirm = json!({"domain": "medical_record", "record_id": id, "confirm": true});
    assert_eq!(
        call(&state, "delete_record", confirm.clone()).await["deleted"],
        true
    );
    assert!(!records.join("scan.pdf").exists());
    assert!(!records.join("photo.png").exists());
    assert!(!records.join("derived/scan.pdf.p2.screen.webp").exists());
    assert_eq!(
        call(&state, "delete_record", confirm).await["deleted"],
        false
    );
    std::fs::remove_dir_all(root).unwrap();
}
