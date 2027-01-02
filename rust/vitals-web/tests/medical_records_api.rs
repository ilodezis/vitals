//! Integration tests for `/api/v1/medical/*` and `/api/v1/records*`.

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use vitals_care::supplements_service::{self, SupplementInput};
use vitals_core::config::CoreConfig;
use vitals_core::db::{Db, DbRowHelpers, SqlVal};
use vitals_core::enums::{Domain, Source};
use vitals_core::migrate::migrate;
use vitals_core::raw_payload_service;
use vitals_core::timeutils::{now_local, today_local};
use vitals_runtime::{AppState, RedisHandle};
use vitals_web::build_app;
use vitals_web::test_support::{
    get_authed, post_json_authed, send, session_cookie, test_state, test_web_config,
};

fn upload_dir_lock() -> &'static tokio::sync::RwLock<()> {
    static LOCK: OnceLock<tokio::sync::RwLock<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::RwLock::new(()))
}

/// Shared per-test-binary static directory so uploads never pollute the repo's
/// `web/static/uploads` tree and parallel tests stay isolated via UUID filenames.
fn test_uploads_root() -> PathBuf {
    static DIR: OnceLock<TempDir> = OnceLock::new();
    let tmp = DIR.get_or_init(|| {
        let dir = tempfile::tempdir().expect("temp static dir");
        std::fs::create_dir_all(dir.path().join("app")).expect("app dir");
        std::fs::write(
            dir.path().join("app/index.html"),
            "<!doctype html><html><body><div id=\"root\"></div></body></html>",
        )
        .expect("spa fixture");
        std::env::set_var("VITALS_WEB_STATIC_DIR", dir.path());
        dir
    });
    tmp.path().join("uploads")
}

fn tiny_png_bytes() -> Vec<u8> {
    let img = image::RgbImage::from_pixel(24, 18, image::Rgb([30, 140, 200]));
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, image::ImageFormat::Png)
        .expect("encode png");
    buf.into_inner()
}

type MultipartPart<'a> = (&'a str, Option<&'a str>, Option<&'a str>, &'a [u8]);

fn build_multipart(parts: &[MultipartPart<'_>]) -> (String, Vec<u8>) {
    let boundary = "----VitalsRecordsBoundary";
    let mut body = Vec::new();
    for (field_name, filename, content_type, data) in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match filename {
            Some(name) => body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{field_name}\"; filename=\"{name}\"\r\n"
                )
                .as_bytes(),
            ),
            None => body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{field_name}\"\r\n").as_bytes(),
            ),
        }
        if let Some(ct) = content_type {
            body.extend_from_slice(format!("Content-Type: {ct}\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn post_multipart(
    app: &Router,
    state: &AppState,
    path: &str,
    parts: &[MultipartPart<'_>],
) -> (StatusCode, Value) {
    let cookie = session_cookie(state);
    let (ct, body) = build_multipart(parts);
    let (status, _, resp) = send(
        app,
        Method::POST,
        path,
        Some(Body::from(body)),
        &[("cookie", cookie.as_str()), ("content-type", ct.as_str())],
    )
    .await;
    (status, serde_json::from_slice(&resp).unwrap_or(Value::Null))
}

async fn delete_authed(app: &Router, state: &AppState, path: &str) -> (StatusCode, Value) {
    let cookie = session_cookie(state);
    let (status, _, resp) = send(
        app,
        Method::DELETE,
        path,
        None,
        &[("cookie", cookie.as_str())],
    )
    .await;
    (status, serde_json::from_slice(&resp).unwrap_or(Value::Null))
}

fn derived_paths(uploads_root: &Path, file_key: &str) -> (PathBuf, PathBuf) {
    let thumb = uploads_root.join(vitals_media::derived_key(file_key, vitals_media::THUMB));
    let screen = uploads_root.join(vitals_media::derived_key(file_key, vitals_media::SCREEN));
    (thumb, screen)
}

async fn seed_potassium_conflict_rule(state: &AppState) {
    let mut conn = state.db.acquire().await.expect("conn");
    conn.begin().await.expect("begin");
    let mut sup = SupplementInput::new("Potassium");
    sup.key = Some("potassium".to_string());
    sup.active = true;
    supplements_service::add_supplement(&mut conn, &sup)
        .await
        .expect("add potassium supplement");

    let now = now_local();
    conn.insert(
        "INSERT INTO conflict_rules \
         (rule_type, domain_a, condition_a, domain_b, condition_b, severity, message, active, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        vec![
            "hard_block".into(),
            "supplements".into(),
            SqlVal::Json(json!({"key": "potassium", "active": true})),
            "labs".into(),
            SqlVal::Json(json!({
                "marker": vitals_labs::normalize_marker("Potassium"),
                "value": {"$gt": 5.0}
            })),
            "block".into(),
            "High serum potassium while taking potassium supplement".into(),
            true.into(),
            now.into(),
            now.into(),
        ],
    )
    .await
    .expect("seed conflict rule");
    conn.commit().await.expect("commit");
}

#[tokio::test]
async fn anonymous_requests_return_401_on_all_medical_record_routes() {
    let _ = test_uploads_root();
    let state = test_state().await;
    let app = build_app(state);

    let routes = [
        (Method::POST, "/api/v1/medical/upload"),
        (Method::POST, "/api/v1/medical/reparse"),
        (Method::POST, "/api/v1/medical/discard"),
        (Method::GET, "/api/v1/records"),
        (Method::POST, "/api/v1/records"),
        (Method::GET, "/api/v1/records/1"),
        (Method::PATCH, "/api/v1/records/1"),
        (Method::DELETE, "/api/v1/records/1"),
        (Method::POST, "/api/v1/records/1/files"),
        (Method::DELETE, "/api/v1/records/1/files/1"),
    ];

    for (method, path) in routes {
        let (status, _, bytes) = send(
            &app,
            method.clone(),
            path,
            Some(Body::from("{}")),
            &[("content-type", "application/json")],
        )
        .await;
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path} -> {status} {body}"
        );
        assert_eq!(body, json!({"error": "unauthenticated"}));
    }
}

async fn state_with_mock_llm(base_url: String) -> Arc<AppState> {
    let db = Db::connect_memory().await.expect("db");
    migrate(&db).await.expect("migrate");
    let mut core = CoreConfig::defaults();
    core.database_url = "sqlite::memory:".to_string();
    core.openrouter_api_key = "test-openrouter-key".to_string();
    core.openrouter_base_url = base_url;
    AppState::new(db, RedisHandle::memory(), core, test_web_config())
}

async fn spawn_mock_llm_server(responses: Vec<Value>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock llm");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        for payload in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_len = 0usize;
            let mut header_end = None;
            loop {
                let n = socket.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if buf.len() >= end + content_len {
                        break;
                    }
                }
            }
            let body = json!({
                "choices": [{
                    "message": {
                        "content": payload.to_string()
                    }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn smart_upload_and_reparse_end_to_end_with_mock_llm() {
    let _guard = upload_dir_lock().read().await;
    let uploads_root = test_uploads_root();
    let mock_url = spawn_mock_llm_server(vec![
        json!({
            "doc_type": "record",
            "lab": null,
            "record": {
                "date": "2026-04-12",
                "kind": "consultation",
                "title": "Endocrinology visit",
                "specialty": "Endocrinology",
                "doctor": "Dr. Petrova",
                "clinic": "MedCenter",
                "summary": "Thyroid check normal",
                "findings": "No nodules",
                "recommendations": "Recheck TSH in 6 months",
                "body": "Full visit text",
                "follow_up_date": "2026-10-12",
                "follow_ups": [
                    {"title": "Recheck TSH", "date": "2026-10-12", "domain": "labs"}
                ]
            }
        }),
        json!({
            "doc_type": "labs",
            "lab": {
                "date": "2026-04-12",
                "lab_name": "Invitro",
                "results": [
                    {"marker": "TSH", "value": 2.4, "unit": "mIU/L", "ref_low": 0.4, "ref_high": 4.0}
                ]
            },
            "record": null
        }),
    ])
    .await;

    let state = state_with_mock_llm(mock_url).await;
    let app = build_app(state.clone());
    let png = tiny_png_bytes();

    // 1. Smart upload stages PNG, writes WebP derivatives, and extracts record preview.
    let (status, preview) = post_multipart(
        &app,
        &state,
        "/api/v1/medical/upload",
        &[
            ("hint", None, None, b"auto"),
            ("file", Some("visit_note.png"), Some("image/png"), &png),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["ok"], true);
    assert_eq!(preview["docType"], "record");
    let raw_id = preview["rawPayloadId"].as_i64().expect("rawPayloadId");
    assert_eq!(preview["record"]["title"], "Endocrinology visit");
    assert_eq!(preview["record"]["followUpDate"], "2026-10-12");
    assert_eq!(preview["record"]["followUps"].as_array().unwrap().len(), 1);
    let staged = preview["stagedFiles"].as_array().unwrap();
    assert_eq!(staged.len(), 1);
    let file_key = staged[0]["fileKey"].as_str().unwrap().to_string();
    assert!(uploads_root.join(&file_key).is_file());
    let (thumb, screen) = derived_paths(&uploads_root, &file_key);
    assert!(thumb.is_file());
    assert!(screen.is_file());

    // 2. Reparse the same staged file in `labs` mode updates the same raw_payload row.
    let (status, reparsed) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/medical/reparse",
        &json!({
            "rawPayloadId": raw_id,
            "mode": "labs",
            "stagedFiles": [{
                "fileKey": file_key,
                "mimeType": "image/png",
                "originalName": "visit_note.png"
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reparsed}");
    assert_eq!(reparsed["ok"], true);
    assert_eq!(reparsed["rawPayloadId"], raw_id);
    assert_eq!(reparsed["docType"], "labs");
    assert_eq!(reparsed["lab"]["labName"], "Invitro");
    let markers = reparsed["lab"]["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0]["value"], 2.4);
    assert_eq!(markers[0]["duplicate"], false);

    // Cleanup staged file via /discard.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/medical/discard",
        &json!({"rawPayloadId": raw_id, "stagedFiles": [{"fileKey": file_key}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!uploads_root.join(&file_key).exists());
}

#[tokio::test]
async fn manual_record_crud_filtering_nearby_labs_and_null_clearing() {
    let _ = test_uploads_root();
    let state = test_state().await;
    let app = build_app(state.clone());

    // Seed lab results: two within ±3 days of 2026-04-10, one outside.
    for (date, marker, value) in [
        ("2026-04-08", "TSH", 2.1),
        ("2026-04-12", "Ferritin", 95.0),
        ("2026-04-20", "Vitamin D", 48.0),
    ] {
        let (st, _) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/labs/results",
            &json!({"date": date, "marker": marker, "value": value}),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
    }

    // Create first record manually (camelCase input).
    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/records",
        &json!({
            "date": "2026-04-10",
            "kind": "consultation",
            "title": "Cardiology checkup",
            "specialty": "Cardiology",
            "doctor": "Dr. Ivanov",
            "clinic": "Heart Center",
            "summary": "Stable blood pressure",
            "findings": "Normal sinus rhythm",
            "recommendations": "Repeat ECG in 6 months",
            "body": "Detailed clinical notes here",
            "followUpDate": "2026-10-10"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["createdLabCount"], 0);
    assert_eq!(created["createdPlanSteps"], json!([]));
    let rec = &created["record"];
    let rec_id = rec["id"].as_i64().expect("record id");
    assert_eq!(rec["date"], "2026-04-10");
    assert_eq!(rec["kind"], "consultation");
    assert_eq!(rec["title"], "Cardiology checkup");
    assert_eq!(rec["specialty"], "Cardiology");
    assert_eq!(rec["doctor"], "Dr. Ivanov");
    assert_eq!(rec["followUpDate"], "2026-10-10");
    assert_eq!(rec["domain"], "medical");
    assert_eq!(rec["source"], "manual");
    assert_eq!(rec["files"], json!([]));
    assert_eq!(rec["nearbyLabsCount"], 2);

    // Create second record for filtering tests (imaging + different specialty + Cyrillic).
    let (status, created2) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/records",
        &json!({
            "date": "2026-03-01",
            "kind": "imaging",
            "title": "УЗИ щитовидной железы",
            "specialty": "Endocrinology",
            "summary": "Узлов не выявлено",
            "body": "Подробное описание УЗИ"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created2}");
    let rec2_id = created2["record"]["id"].as_i64().expect("rec2 id");

    // List all: sorted date DESC, omits `body`, includes archive-wide facets.
    let (status, list) = get_authed(&app, &state, "/api/v1/records").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["total"], 2);
    assert_eq!(list["specialties"], json!(["Cardiology", "Endocrinology"]));
    assert_eq!(list["kindCounts"], json!({"consultation": 1, "imaging": 1}));
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], rec_id);
    assert_eq!(items[0]["filesCount"], 0);
    assert!(items[0].get("body").is_none());

    // Filter by kind, specialty, and Unicode case-insensitive search query `q`.
    let (status, by_kind) = get_authed(&app, &state, "/api/v1/records?kind=imaging").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_kind["total"], 1);
    assert_eq!(by_kind["items"][0]["id"], rec2_id);
    // Facets remain archive-wide while filtered.
    assert_eq!(by_kind["kindCounts"]["consultation"], 1);

    let (status, by_spec) = get_authed(&app, &state, "/api/v1/records?specialty=cardiology").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_spec["total"], 1);
    assert_eq!(by_spec["items"][0]["id"], rec_id);

    let (status, by_q) = get_authed(
        &app,
        &state,
        "/api/v1/records?q=%D1%89%D0%B8%D1%82%D0%BE%D0%B2%D0%B8%D0%B4",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_q["total"], 1);
    assert_eq!(by_q["items"][0]["id"], rec2_id);

    // GET detail includes `body` and `nearbyLabsCount`.
    let (status, detail) = get_authed(&app, &state, &format!("/api/v1/records/{rec_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["body"], "Detailed clinical notes here");
    assert_eq!(detail["nearbyLabsCount"], 2);

    // PATCH: partial update + explicit null clearing of nullable fields.
    let (status, patched) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/records/{rec_id}"),
        &json!({
            "title": "Cardiology follow-up",
            "doctor": null,
            "clinic": null,
            "followUpDate": null,
            "body": null
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["title"], "Cardiology follow-up");
    assert_eq!(patched["specialty"], "Cardiology"); // untouched
    assert_eq!(patched["summary"], "Stable blood pressure"); // untouched
    assert!(patched["doctor"].is_null());
    assert!(patched["clinic"].is_null());
    assert!(patched["followUpDate"].is_null());
    assert!(patched["body"].is_null());

    // PATCH rejects null for non-nullable fields.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::PATCH,
        &format!("/api/v1/records/{rec_id}"),
        &json!({"title": null}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // DELETE removes record; subsequent GET/DELETE return 404.
    let (status, _) = delete_authed(&app, &state, &format!("/api/v1/records/{rec_id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = get_authed(&app, &state, &format!("/api/v1/records/{rec_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = delete_authed(&app, &state, &format!("/api/v1/records/{rec_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn record_file_attach_magic_byte_validation_and_disk_cleanup() {
    let _guard = upload_dir_lock().read().await;
    let uploads_root = test_uploads_root();
    let state = test_state().await;
    let app = build_app(state.clone());

    let (status, created) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/records",
        &json!({
            "date": "2026-04-15",
            "kind": "imaging",
            "title": "Knee MRI"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let rec_id = created["record"]["id"].as_i64().unwrap();

    // Fake .pdf containing non-PDF bytes must be rejected with 400.
    let (status, body) = post_multipart(
        &app,
        &state,
        &format!("/api/v1/records/{rec_id}/files"),
        &[(
            "file",
            Some("spoofed.pdf"),
            Some("application/pdf"),
            b"<html><script>alert(1)</script></html>",
        )],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Fake .png containing plain text must be rejected with 400.
    let (status, body) = post_multipart(
        &app,
        &state,
        &format!("/api/v1/records/{rec_id}/files"),
        &[("file", Some("fake.png"), Some("image/png"), b"not a png")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Unsupported extension must be rejected with 400.
    let (status, body) = post_multipart(
        &app,
        &state,
        &format!("/api/v1/records/{rec_id}/files"),
        &[(
            "file",
            Some("notes.html"),
            Some("text/html"),
            b"<b>hello</b>",
        )],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Valid PNG upload attaches file, generates WebP derivatives, and returns enriched URLs.
    let png = tiny_png_bytes();
    let (status, added) = post_multipart(
        &app,
        &state,
        &format!("/api/v1/records/{rec_id}/files"),
        &[("files", Some("scan_1.png"), Some("image/png"), &png)],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    let files = added["files"].as_array().expect("files array");
    assert_eq!(files.len(), 1);
    let f1 = &files[0];
    let f1_id = f1["id"].as_i64().unwrap();
    let f1_key = f1["fileKey"].as_str().unwrap().to_string();
    assert!(f1_key.starts_with("records/") && f1_key.ends_with(".png"));
    assert_eq!(f1["originalName"], "scan_1.png");
    assert_eq!(f1["mimeType"], "image/png");
    assert_eq!(f1["pageCount"], 1);
    assert_eq!(f1["downloadUrl"], format!("/static/uploads/{f1_key}"));
    assert!(f1["thumbUrl"]
        .as_str()
        .unwrap()
        .ends_with(".png.thumb.webp"));
    assert_eq!(f1["previewUrls"].as_array().unwrap().len(), 1);

    let f1_path = uploads_root.join(&f1_key);
    let (f1_thumb, f1_screen) = derived_paths(&uploads_root, &f1_key);
    assert!(f1_path.is_file(), "raw file should exist on disk");
    assert!(f1_thumb.is_file(), "thumb derivative should exist on disk");
    assert!(
        f1_screen.is_file(),
        "screen derivative should exist on disk"
    );

    // Detach file deletes both DB row and files/derivatives on disk.
    let (status, _) = delete_authed(
        &app,
        &state,
        &format!("/api/v1/records/{rec_id}/files/{f1_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!f1_path.exists(), "detached raw file should be deleted");
    assert!(!f1_thumb.exists(), "detached thumb should be deleted");
    assert!(!f1_screen.exists(), "detached screen should be deleted");

    // Deleting the whole record cleans up any remaining attached files on disk.
    let (status, added2) = post_multipart(
        &app,
        &state,
        &format!("/api/v1/records/{rec_id}/files"),
        &[("file", Some("scan_2.png"), Some("image/png"), &png)],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let f2_key = added2["files"][0]["fileKey"].as_str().unwrap().to_string();
    let f2_path = uploads_root.join(&f2_key);
    let (f2_thumb, f2_screen) = derived_paths(&uploads_root, &f2_key);
    assert!(f2_path.is_file());
    assert!(f2_thumb.is_file());

    let (status, _) = delete_authed(&app, &state, &format!("/api/v1/records/{rec_id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!f2_path.exists(), "record delete must remove raw file");
    assert!(!f2_thumb.exists(), "record delete must remove thumb");
    assert!(!f2_screen.exists(), "record delete must remove screen");
}

#[tokio::test]
async fn confirm_mixed_record_with_plan_steps_lab_conflict_and_discard_guard() {
    let _guard = upload_dir_lock().read().await;
    vitals_core::conflict_registrations::register_all_resolvers();
    let uploads_root = test_uploads_root();
    std::fs::create_dir_all(uploads_root.join("records")).expect("records dir");

    let state = test_state().await;
    seed_potassium_conflict_rule(&state).await;

    // Stage one real PNG file that will be linked to the confirmed record,
    // plus one unlinked staged file to test /discard cleanup.
    let png = tiny_png_bytes();
    let linked_key = format!("records/linked-{}.png", uuid::Uuid::new_v4().simple());
    std::fs::write(uploads_root.join(&linked_key), &png).expect("write linked png");
    assert!(vitals_media::derive(&linked_key, &uploads_root));

    let unlinked_key = format!("records/unlinked-{}.png", uuid::Uuid::new_v4().simple());
    std::fs::write(uploads_root.join(&unlinked_key), &png).expect("write unlinked png");
    assert!(vitals_media::derive(&unlinked_key, &uploads_root));

    // Seed two pending medical raw payloads: one for confirm, one for discard.
    let (confirm_raw_id, discard_raw_id) = {
        let mut conn = state.db.acquire().await.expect("conn");
        conn.begin().await.expect("begin");
        let r1 = raw_payload_service::upsert_raw_payload(
            &mut conn,
            Domain::Medical.as_str(),
            Source::DocParser.as_str(),
            &format!("medical:{linked_key}"),
            json!({"doc_type": "mixed"}),
        )
        .await
        .expect("raw1");
        let r2 = raw_payload_service::upsert_raw_payload(
            &mut conn,
            Domain::Medical.as_str(),
            Source::DocParser.as_str(),
            &format!("medical:{unlinked_key}"),
            json!({"doc_type": "record"}),
        )
        .await
        .expect("raw2");
        conn.commit().await.expect("commit");
        (r1.int("id").unwrap(), r2.int("id").unwrap())
    };

    let app = build_app(state.clone());
    let today = today_local().strftime("%Y-%m-%d").to_string();

    // Path traversal or non-records keys are rejected by POST /api/v1/records.
    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/records",
        &json!({
            "date": today,
            "kind": "consultation",
            "title": "Traversal attempt",
            "files": [{
                "fileKey": "../app/index.html",
                "mimeType": "text/html",
                "sizeBytes": 10
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Mixed confirm hitting hard conflict without override must return 409 and roll back everything.
    let mixed_payload = |override_conflict: bool| {
        json!({
            "date": today,
            "kind": "discharge",
            "title": "Nephrology discharge + electrolytes",
            "specialty": "Nephrology",
            "rawPayloadId": confirm_raw_id,
            "files": [{
                "fileKey": linked_key,
                "originalName": "discharge.png",
                "mimeType": "image/png",
                "sizeBytes": png.len(),
                "pageCount": 1
            }],
            "createPlanSteps": [
                {
                    "title": "Repeat potassium panel",
                    "date": today
                },
                {
                    "title": "Book lab draw",
                    "date": today,
                    "domain": "labs",
                    "remindAt": "09:00",
                    "note": "Fasting"
                }
            ],
            "labConfirm": {
                "date": today,
                "labName": "City Lab",
                "override": override_conflict,
                "markers": [
                    {
                        "marker": "Potassium",
                        "value": 6.0,
                        "unit": "mmol/L",
                        "refLow": 3.5,
                        "refHigh": 5.1
                    },
                    {
                        "marker": "Sodium",
                        "value": 140.0,
                        "unit": "mmol/L",
                        "refLow": 136.0,
                        "refHigh": 145.0
                    }
                ]
            }
        })
    };

    let (status, conflict_body) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/records",
        &mixed_payload(false),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict_body}");
    assert_eq!(conflict_body["error"], "conflict");
    assert!(!conflict_body["violations"].as_array().unwrap().is_empty());

    // Transaction rollback: zero records and zero plan steps persisted.
    let (_, list_after_409) = get_authed(&app, &state, "/api/v1/records").await;
    assert_eq!(list_after_409["total"], 0);
    let (_, steps_after_409) = get_authed(&app, &state, "/api/v1/steps").await;
    assert_eq!(steps_after_409["steps"].as_array().unwrap().len(), 0);

    // Retry with override=true commits record, attached file, plan steps, and labs atomically.
    let (status, confirmed) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/records",
        &mixed_payload(true),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{confirmed}");
    assert_eq!(confirmed["createdLabCount"], 2);
    assert_eq!(confirmed["record"]["source"], "doc_parser");
    assert_eq!(confirmed["record"]["nearbyLabsCount"], 2);
    assert_eq!(confirmed["record"]["files"].as_array().unwrap().len(), 1);
    assert_eq!(confirmed["record"]["files"][0]["fileKey"], linked_key);

    let created_steps = confirmed["createdPlanSteps"].as_array().unwrap();
    assert_eq!(created_steps.len(), 2);
    assert_eq!(created_steps[0]["domain"], "medical");
    assert_eq!(created_steps[1]["domain"], "labs");
    assert_eq!(created_steps[1]["remind_at"], "09:00");

    // Calling /api/v1/medical/discard with BOTH the unlinked staged file and the
    // already-committed linked file must delete ONLY the unlinked file!
    let (status, discard_resp) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/medical/discard",
        &json!({
            "rawPayloadId": discard_raw_id,
            "stagedFiles": [
                { "fileKey": unlinked_key, "pageCount": 1 },
                { "fileKey": linked_key, "pageCount": 1 }
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{discard_resp}");
    assert_eq!(discard_resp, json!({"ok": true}));

    let (unlinked_thumb, unlinked_screen) = derived_paths(&uploads_root, &unlinked_key);
    assert!(!uploads_root.join(&unlinked_key).exists());
    assert!(!unlinked_thumb.exists());
    assert!(!unlinked_screen.exists());

    let (linked_thumb, linked_screen) = derived_paths(&uploads_root, &linked_key);
    assert!(
        uploads_root.join(&linked_key).is_file(),
        "/discard must NEVER delete a file linked to a saved medical record"
    );
    assert!(linked_thumb.is_file());
    assert!(linked_screen.is_file());

    // Confirm raw_payload was marked processed, discard raw_payload was marked rejected.
    {
        let mut conn = state.db.acquire().await.expect("conn");
        let row1 = conn
            .query_one(
                "SELECT processed_at FROM raw_payloads WHERE id = ?",
                vitals_core::params![confirm_raw_id],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(row1.opt_datetime("processed_at").is_some());

        let row2 = conn
            .query_one(
                "SELECT payload, processed_at FROM raw_payloads WHERE id = ?",
                vitals_core::params![discard_raw_id],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(row2.opt_datetime("processed_at").is_some());
        assert!(row2
            .json("payload")
            .unwrap()
            .get(raw_payload_service::REJECTED_KEY)
            .is_some());
    }

    // /discard rejects path traversal and derived keys with 400.
    for bad_key in [
        "../app/index.html",
        "records/derived/foo.png.thumb.webp",
        "other/file.png",
    ] {
        let (status, _) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/medical/discard",
            &json!({"stagedFiles": [{"fileKey": bad_key}]}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "bad key: {bad_key}");
    }
}

#[tokio::test]
async fn medical_upload_and_reparse_validation_and_unconfigured_llm() {
    let _guard = upload_dir_lock().write().await;
    let uploads_root = test_uploads_root();
    let records_dir = uploads_root.join("records");
    std::fs::create_dir_all(&records_dir).expect("records dir");

    let state = test_state().await;
    let app = build_app(state.clone());

    // Fake PDF magic bytes rejected with 400 on /api/v1/medical/upload.
    let (status, body) = post_multipart(
        &app,
        &state,
        "/api/v1/medical/upload",
        &[("file", Some("fake.pdf"), Some("application/pdf"), b"NOTPDF")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Invalid hint rejected with 400.
    let png = tiny_png_bytes();
    let (status, body) = post_multipart(
        &app,
        &state,
        "/api/v1/medical/upload",
        &[
            ("hint", None, None, b"invalid_hint"),
            ("file", Some("ok.png"), Some("image/png"), &png),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Valid PNG with unconfigured LLM returns ok=false, reason=not_configured, and leaks zero files.
    let before_count = std::fs::read_dir(&records_dir).unwrap().count();
    let (status, resp) = post_multipart(
        &app,
        &state,
        "/api/v1/medical/upload",
        &[
            ("hint", None, None, b"auto"),
            ("file", Some("report.png"), Some("image/png"), &png),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["reason"], "not_configured");
    assert_eq!(resp["stagedFiles"], json!([]));
    let after_count = std::fs::read_dir(&records_dir).unwrap().count();
    assert_eq!(
        before_count, after_count,
        "unconfigured LLM must not leak staged files on disk"
    );

    // /api/v1/medical/reparse rejects invalid mode and traversal paths.
    let staged_key = format!("records/reparse-{}.png", uuid::Uuid::new_v4().simple());
    std::fs::write(uploads_root.join(&staged_key), &png).expect("write staged png");

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/medical/reparse",
        &json!({
            "mode": "auto",
            "stagedFiles": [{"fileKey": staged_key, "mimeType": "image/png"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/medical/reparse",
        &json!({
            "mode": "labs",
            "stagedFiles": [{"fileKey": "../app/index.html", "mimeType": "image/png"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Valid reparse request with unconfigured LLM returns structured not_configured and keeps staged file.
    let (status, resp) = post_json_authed(
        &app,
        &state,
        Method::POST,
        "/api/v1/medical/reparse",
        &json!({
            "mode": "record",
            "stagedFiles": [{
                "fileKey": staged_key,
                "mimeType": "image/png",
                "originalName": "reparse.png"
            }]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["reason"], "not_configured");
    assert_eq!(resp["stagedFiles"].as_array().unwrap().len(), 1);
    assert_eq!(resp["stagedFiles"][0]["fileKey"], staged_key);
    assert!(uploads_root.join(&staged_key).is_file());
}

#[tokio::test]
async fn the_same_file_in_a_second_record_needs_an_override() {
    let _guard = upload_dir_lock().read().await;
    let state = test_state().await;
    let app = build_app(state.clone());
    let uploads_root = test_uploads_root();
    let dir = uploads_root.join("records");
    std::fs::create_dir_all(&dir).expect("records dir");
    let tag = format!("dup-{}", std::process::id());
    let png = tiny_png_bytes();
    let mut other = png.clone();
    *other.last_mut().unwrap() ^= 1;
    let keys: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|n| format!("records/{tag}-{n}.png"))
        .collect();
    for (key, bytes) in keys.iter().zip([&png, &png, &other]) {
        std::fs::write(uploads_root.join(key), bytes).expect("write");
    }
    let body = |key: &str, force: bool| {
        json!({
            "date": "2026-12-27", "kind": "other", "title": "ECG", "override": force,
            "files": [{"fileKey": key, "mimeType": "image/png", "originalName": "ecg.png"}],
        })
    };
    let mut seen = Vec::new();
    for (key, force) in [
        (&keys[0], false),
        (&keys[1], false),
        (&keys[2], false),
        (&keys[1], true),
    ] {
        let (status, reply) = post_json_authed(
            &app,
            &state,
            Method::POST,
            "/api/v1/records",
            &body(key, force),
        )
        .await;
        seen.push((status, reply));
    }
    for key in &keys {
        let _ = std::fs::remove_file(uploads_root.join(key));
    }
    assert_eq!(seen[0].0, StatusCode::CREATED, "{}", seen[0].1);
    assert_eq!(seen[1].0, StatusCode::CONFLICT, "{}", seen[1].1);
    assert!(seen[1].1.to_string().contains("ECG"), "{}", seen[1].1);
    assert_eq!(seen[2].0, StatusCode::CREATED, "{}", seen[2].1);
    assert_eq!(seen[3].0, StatusCode::CREATED, "{}", seen[3].1);
}
