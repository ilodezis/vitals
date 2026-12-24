use vitals_core::{migrate::migrate, params, Db};

#[tokio::test]
async fn file_writers_serialize_while_readers_see_committed_data() {
    let path = std::env::temp_dir().join(format!("vitals-wal-{}.db", std::process::id()));
    let db = Db::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    migrate(&db).await.unwrap();
    let mut first = db.acquire().await.unwrap();
    first
        .execute_simple("CREATE TABLE counter(n INTEGER)")
        .await
        .unwrap();
    first
        .execute_simple("INSERT INTO counter VALUES(0)")
        .await
        .unwrap();
    first.commit().await.unwrap();
    first
        .execute_simple("UPDATE counter SET n=1")
        .await
        .unwrap();
    let mut reader = db.acquire().await.unwrap();
    let read = "SELECT n AS v FROM counter";
    assert_eq!(
        reader.query_scalar_i64(read, vec![]).await.unwrap(),
        Some(0)
    );
    let mut tasks = vec![];
    for _ in 0..12 {
        let pool = db.clone();
        tasks.push(tokio::spawn(async move {
            let mut c = pool.acquire().await.unwrap();
            c.begin().await.unwrap();
            let n = c.query_scalar_i64(read, vec![]).await.unwrap().unwrap();
            tokio::task::yield_now().await;
            c.execute("UPDATE counter SET n=?", params![n + 1])
                .await
                .unwrap();
            c.commit().await.unwrap();
        }));
    }
    first.commit().await.unwrap();
    drop(first);
    for task in tasks {
        task.await.unwrap()
    }
    assert_eq!(
        reader.query_scalar_i64(read, vec![]).await.unwrap(),
        Some(13)
    );
    drop(reader);
    db.close().await;
    std::fs::remove_file(path).unwrap();
}
