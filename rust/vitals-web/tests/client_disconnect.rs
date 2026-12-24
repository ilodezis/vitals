//! A write outlives the connection that asked for it, as it does in Python.

use axum::routing::post;
use axum::Router;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use vitals_web::middleware::finish_writes;

/// Drop the connection while the handler works; report whether it finished.
async fn finishes_after_disconnect(protected: bool) -> bool {
    let started = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let (on_start, on_finish) = (started.clone(), finished.clone());
    let mut app = Router::new().route(
        "/",
        post(move |_body: String| async move {
            on_start.notify_one();
            tokio::time::sleep(Duration::from_millis(300)).await;
            on_finish.notify_one();
        }),
    );
    if protected {
        app = app.layer(axum::middleware::from_fn(finish_writes));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let mut client = TcpStream::connect(addr).await.unwrap();
    client
        .write_all(b"POST / HTTP/1.1\r\nHost: test\r\nContent-Length: 2\r\n\r\nhi")
        .await
        .unwrap();
    started.notified().await;
    drop(client);
    tokio::time::timeout(Duration::from_secs(3), finished.notified())
        .await
        .is_ok()
}

#[tokio::test]
async fn a_write_is_finished_after_the_client_disconnects() {
    assert!(finishes_after_disconnect(true).await);
    // Without the layer the server abandons it, which is what the layer is for.
    assert!(!finishes_after_disconnect(false).await);
}
