use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use vitals_core::db::DbRowHelpers;
use vitals_web::telegram::{acquire_update_lock, UpdateLock};

// Keep webhook config in a separate test process. No bot or model calls.
#[tokio::test]
async fn retry_until_telegram_message_is_durable() {
    std::env::set_var("VITALS_DATABASE_URL", "sqlite::memory:");
    std::env::set_var("VITALS_TELEGRAM_WEBHOOK_PATH", "inbox");
    std::env::set_var("VITALS_TELEGRAM_WEBHOOK_SECRET", "test-secret");
    std::env::set_var("VITALS_TELEGRAM_CHAT_ID", "42");
    std::env::set_var("VITALS_TELEGRAM_BOT_TOKEN", "");
    let state = vitals_web::test_support::test_state().await;
    let core = vitals_core::config::CoreConfig::load().expect("core config");
    let state = vitals_runtime::AppState::new(
        state.db.clone(),
        state.redis.clone(),
        core,
        state.web_config.clone(),
    );
    let app = vitals_web::build_app(state.clone());
    let post = || {
        app.clone().oneshot(
            Request::post("/tg/inbox")
                .header("x-telegram-bot-api-secret-token", "test-secret")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"update_id":77,"message":{"chat":{"id":42},"text":"/start"}}"#,
                ))
                .unwrap(),
        )
    };
    {
        let mut conn = state.db.acquire().await.unwrap();
        conn.execute_simple(
            "CREATE TRIGGER reject_raw BEFORE INSERT ON raw_payloads
             BEGIN SELECT RAISE(ABORT, 'write unavailable'); END",
        )
        .await
        .unwrap();
        conn.commit().await.unwrap();
    }
    assert_eq!(
        post().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let UpdateLock::Acquired(lock) = acquire_update_lock(&state.redis, "tg:77", 60).await else {
        panic!("failed write left a lock behind");
    };
    assert_eq!(
        post().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    lock.release().await;
    {
        let mut conn = state.db.acquire().await.unwrap();
        conn.execute_simple("DROP TRIGGER reject_raw")
            .await
            .unwrap();
        conn.commit().await.unwrap();
    }
    assert_eq!(post().await.unwrap().status(), StatusCode::OK);
    assert_eq!(post().await.unwrap().status(), StatusCode::OK);
    let mut conn = state.db.acquire().await.unwrap();
    let row = conn
        .query_one(
            "SELECT COUNT(*) AS n FROM raw_payloads WHERE external_id = 'tg:77'",
            vitals_core::params![],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.int("n"), Some(1));
}
