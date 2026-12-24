use jiff::tz::TimeZone;
use jiff::{SignedDuration, ToSpan};
use vitals_core::alerts_service::{self, AlertBook};
use vitals_core::db::{Conn, Db, DbRow, DbRowHelpers, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::params;
use vitals_core::timeutils::{now_local, today_local};

const KEY: &str = "weight.noisy_period_active";

async fn fresh() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    (db, conn)
}

async fn raise_key(
    conn: &mut Conn,
    key: &str,
    entity: &str,
    severity: &str,
    message: &str,
    domain: &str,
    overridden: bool,
) -> DbRow {
    alerts_service::raise_alert(conn, domain, severity, message, key, entity, overridden)
        .await
        .expect("raise")
}

async fn raise(conn: &mut Conn, entity: &str) -> DbRow {
    raise_key(conn, KEY, entity, "info", "шумный период", "weight", false).await
}

async fn all_rows(conn: &mut Conn) -> Vec<DbRow> {
    conn.query_all("SELECT * FROM system_alerts", vec![])
        .await
        .unwrap()
}

async fn get_row(conn: &mut Conn, id: i64) -> DbRow {
    conn.query_one("SELECT * FROM system_alerts WHERE id = ?", params![id])
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn raise_twice_refreshes_the_same_row() {
    let (_db, mut conn) = fresh().await;
    let first = raise_key(&mut conn, KEY, "", "info", "старое", "weight", false).await;
    let second = raise_key(&mut conn, KEY, "", "warn", "новое", "weight", false).await;
    assert_eq!(second.int("id"), first.int("id"));
    assert_eq!(all_rows(&mut conn).await.len(), 1);
    assert_eq!(second.str("severity").as_deref(), Some("warn"));
    assert_eq!(second.str("message").as_deref(), Some("новое"));
}

#[tokio::test]
async fn different_entity_ref_is_a_different_alert() {
    let (_db, mut conn) = fresh().await;
    let a = raise(&mut conn, "glucose:1").await;
    let b = raise(&mut conn, "glucose:2").await;
    assert_ne!(a.int("id"), b.int("id"));
    assert_eq!(
        alerts_service::list_active(&mut conn, None)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn raise_overridden_stamps_override_once() {
    let (_db, mut conn) = fresh().await;
    let a = raise_key(&mut conn, KEY, "", "info", "шумный период", "weight", true).await;
    assert!(a.datetime("override_at").is_some());
    let id = a.int("id").unwrap();
    // Move the stamp to a known past instant: re-raising must not move it.
    let old = now_local()
        .checked_sub(SignedDuration::from_hours(72))
        .unwrap();
    conn.execute(
        "UPDATE system_alerts SET override_at = ? WHERE id = ?",
        params![old, id],
    )
    .await
    .unwrap();
    let again = raise_key(&mut conn, KEY, "", "info", "шумный период", "weight", true).await;
    assert_eq!(again.datetime("override_at"), Some(old));
}

#[tokio::test]
async fn resolve_by_key_frees_the_slot() {
    let (_db, mut conn) = fresh().await;
    let first = raise(&mut conn, "").await;
    let resolved = alerts_service::resolve_by_key(&mut conn, KEY, "")
        .await
        .unwrap()
        .expect("resolved row");
    let first_id = first.int("id").unwrap();
    assert_eq!(resolved.int("id").unwrap(), first_id);
    assert!(resolved.datetime("resolved_at").is_some());

    let second = raise(&mut conn, "").await;
    assert_ne!(second.int("id"), first.int("id"));
    let rows = all_rows(&mut conn).await;
    assert_eq!(rows.len(), 2);
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].int("id"), second.int("id"));
}

#[tokio::test]
async fn resolve_by_key_is_a_noop_when_nothing_active() {
    let (_db, mut conn) = fresh().await;
    assert!(alerts_service::resolve_by_key(&mut conn, KEY, "")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn resolve_alert_touches_only_its_own_row() {
    let (_db, mut conn) = fresh().await;
    let a = raise_key(
        &mut conn,
        KEY,
        "glucose:1",
        "info",
        "одинаковый текст",
        "weight",
        false,
    )
    .await;
    let b = raise_key(
        &mut conn,
        KEY,
        "glucose:2",
        "info",
        "одинаковый текст",
        "weight",
        false,
    )
    .await;
    let a_id = a.int("id").unwrap();
    alerts_service::resolve_alert(&mut conn, a_id)
        .await
        .unwrap();
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].int("id"), b.int("id"));
}

#[tokio::test]
async fn resolve_superseded_keeps_current_row_only() {
    let (_db, mut conn) = fresh().await;
    let old = raise(&mut conn, "scan:1").await;
    let current = raise(&mut conn, "scan:2").await;
    alerts_service::resolve_superseded(&mut conn, KEY, Some("scan:2"), None)
        .await
        .unwrap();
    let old_row = get_row(&mut conn, old.int("id").unwrap()).await;
    let current_row = get_row(&mut conn, current.int("id").unwrap()).await;
    assert!(old_row.datetime("resolved_at").is_some());
    assert!(current_row.datetime("resolved_at").is_none());
}

#[tokio::test]
async fn resolve_superseded_scoped_to_one_marker() {
    let (_db, mut conn) = fresh().await;
    let stale = raise(&mut conn, "glucose:1").await;
    let legacy = raise(&mut conn, "glucose").await;
    let current = raise(&mut conn, "glucose:2").await;
    let other_marker = raise(&mut conn, "ferritin:9").await;
    alerts_service::resolve_superseded(&mut conn, KEY, Some("glucose:2"), Some("glucose"))
        .await
        .unwrap();
    assert!(get_row(&mut conn, stale.int("id").unwrap())
        .await
        .datetime("resolved_at")
        .is_some());
    assert!(get_row(&mut conn, legacy.int("id").unwrap())
        .await
        .datetime("resolved_at")
        .is_some());
    assert!(get_row(&mut conn, current.int("id").unwrap())
        .await
        .datetime("resolved_at")
        .is_none());
    assert!(get_row(&mut conn, other_marker.int("id").unwrap())
        .await
        .datetime("resolved_at")
        .is_none());
}

#[tokio::test]
async fn resolve_superseded_with_no_keep_resolves_everything() {
    let (_db, mut conn) = fresh().await;
    let a = raise(&mut conn, "scan:1").await;
    let b = raise(&mut conn, "scan:2").await;
    alerts_service::resolve_superseded(&mut conn, KEY, None, None)
        .await
        .unwrap();
    assert!(get_row(&mut conn, a.int("id").unwrap())
        .await
        .datetime("resolved_at")
        .is_some());
    assert!(get_row(&mut conn, b.int("id").unwrap())
        .await
        .datetime("resolved_at")
        .is_some());
}

#[tokio::test]
async fn dismissed_today_vs_ever_dismissed() {
    let (_db, mut conn) = fresh().await;
    let alert = raise(&mut conn, "glucose:1").await;
    let id = alert.int("id").unwrap();
    let noon = today_local().at(12, 0, 0, 0);
    let yesterday = TimeZone::UTC.to_datetime(vitals_core::timeutils::local_naive_to_utc(
        noon.checked_sub(SignedDuration::from_hours(24)).unwrap(),
    ));
    conn.execute(
        "UPDATE system_alerts SET resolved_at = ? WHERE id = ?",
        vec![SqlVal::DateTime(yesterday), id.into()],
    )
    .await
    .unwrap();
    assert!(
        !alerts_service::was_dismissed_today(&mut conn, KEY, "glucose:1", None)
            .await
            .unwrap()
    );
    assert!(
        alerts_service::was_ever_dismissed(&mut conn, KEY, "glucose:1")
            .await
            .unwrap()
    );

    conn.execute(
        "UPDATE system_alerts SET resolved_at = ? WHERE id = ?",
        params![
            TimeZone::UTC.to_datetime(vitals_core::timeutils::local_naive_to_utc(noon)),
            id
        ],
    )
    .await
    .unwrap();
    assert!(
        alerts_service::was_dismissed_today(&mut conn, KEY, "glucose:1", None)
            .await
            .unwrap()
    );
    assert!(
        alerts_service::was_ever_dismissed(&mut conn, KEY, "glucose:1")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn dismissed_today_is_per_entity() {
    let (_db, mut conn) = fresh().await;
    let a = raise(&mut conn, "glucose:1").await;
    alerts_service::resolve_alert(&mut conn, a.int("id").unwrap())
        .await
        .unwrap();
    assert!(
        alerts_service::was_dismissed_today(&mut conn, KEY, "glucose:1", None)
            .await
            .unwrap()
    );
    assert!(
        !alerts_service::was_dismissed_today(&mut conn, KEY, "glucose:2", None)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn dismissed_today_accepts_an_explicit_date() {
    let (_db, mut conn) = fresh().await;
    let a = raise(&mut conn, "").await;
    alerts_service::resolve_alert(&mut conn, a.int("id").unwrap())
        .await
        .unwrap();
    let tomorrow = today_local().checked_add(1.day()).unwrap();
    assert!(
        !alerts_service::was_dismissed_today(&mut conn, KEY, "", Some(tomorrow))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn resolve_all_can_be_scoped_to_a_domain() {
    let (_db, mut conn) = fresh().await;
    let w = raise_key(&mut conn, KEY, "w", "info", "w", "weight", false).await;
    let l = raise_key(&mut conn, KEY, "l", "info", "l", "labs", false).await;
    alerts_service::resolve_all(&mut conn, Some("weight"))
        .await
        .unwrap();
    assert!(get_row(&mut conn, w.int("id").unwrap())
        .await
        .datetime("resolved_at")
        .is_some());
    assert!(get_row(&mut conn, l.int("id").unwrap())
        .await
        .datetime("resolved_at")
        .is_none());
}

#[test]
fn is_blocking_only_for_block() {
    assert!(alerts_service::is_blocking("block"));
    assert!(!alerts_service::is_blocking("warn"));
    assert!(!alerts_service::is_blocking("info"));
    assert!(!alerts_service::is_blocking("note"));
}

#[tokio::test]
async fn note_tone_dedupes_like_every_other_severity() {
    let (_db, mut conn) = fresh().await;
    let first = raise_key(&mut conn, KEY, "", "note", "плато", "weight", false).await;
    let second = raise_key(
        &mut conn,
        KEY,
        "",
        "note",
        "плато, 18 дней",
        "weight",
        false,
    )
    .await;
    assert_eq!(first.int("id"), second.int("id"));
    assert_eq!(second.str("severity").as_deref(), Some("note"));
    assert_eq!(all_rows(&mut conn).await.len(), 1);
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].int("id"), first.int("id"));
}

#[tokio::test]
async fn override_alert_stamps_once() {
    let (_db, mut conn) = fresh().await;
    let a = raise(&mut conn, "").await;
    let id = a.int("id").unwrap();
    let updated = alerts_service::override_alert(&mut conn, id)
        .await
        .unwrap()
        .unwrap();
    assert!(updated.datetime("override_at").is_some());
    let stamp = updated.datetime("override_at");
    let again = alerts_service::override_alert(&mut conn, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.datetime("override_at"), stamp);
    assert!(alerts_service::override_alert(&mut conn, 999_999)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn partial_unique_index_blocks_a_second_active_row() {
    let (_db, mut conn) = fresh().await;
    let _ = raise(&mut conn, "").await;
    let dup = conn
        .execute(
            "INSERT INTO system_alerts (created_at, domain, severity, message, alert_key, entity_ref) \
             VALUES (?, ?, ?, ?, ?, ?)",
            vec![
                SqlVal::DateTime(now_local()),
                "weight".into(),
                "info".into(),
                "дубликат".into(),
                KEY.into(),
                "".into(),
            ],
        )
        .await;
    assert!(dup.is_err());
}

#[tokio::test]
async fn alert_json_formats_timestamps_naive_iso() {
    let (_db, mut conn) = fresh().await;
    let row = raise(&mut conn, "x").await;
    let value = alerts_service::alert_to_json(&row);
    let created = value.get("created_at").and_then(|v| v.as_str()).unwrap();
    assert!(created.contains('T'));
    assert!(!created.ends_with('Z'));
    assert_eq!(value.get("overridden"), Some(&serde_json::json!(false)));
    assert_eq!(value.get("alert_key"), Some(&serde_json::json!(KEY)));
}

#[tokio::test]
async fn alert_book_matches_direct_functions() {
    let (_db, mut conn) = fresh().await;
    let key_a = "key.a";
    let key_b = "key.b";
    let mut book = AlertBook::load(&mut conn, &[key_a, key_b]).await.unwrap();
    let row = book
        .raise_alert(&mut conn, "weight", "info", "первое", key_a, "e1")
        .await
        .unwrap();
    let id = row.int("id").unwrap();
    // Raising again refreshes instead of duplicating.
    let again = book
        .raise_alert(&mut conn, "weight", "warn", "второе", key_a, "e1")
        .await
        .unwrap();
    assert_eq!(again.int("id"), Some(id));
    assert_eq!(again.str("severity").as_deref(), Some("warn"));
    assert_eq!(again.str("message").as_deref(), Some("второе"));

    assert!(!book.was_ever_dismissed(key_a, "e1").unwrap());
    let resolved = book
        .resolve_by_key(&mut conn, key_a, "e1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.int("id"), Some(id));
    assert!(resolved.datetime("resolved_at").is_some());
    assert!(book.was_ever_dismissed(key_a, "e1").unwrap());

    // Superseded behavior inside the book.
    book.raise_alert(&mut conn, "weight", "info", "a", key_a, "old")
        .await
        .unwrap();
    book.raise_alert(&mut conn, "weight", "info", "b", key_a, "new")
        .await
        .unwrap();
    book.resolve_superseded(&mut conn, key_a, Some("new"), None)
        .await
        .unwrap();
    assert!(book.was_ever_dismissed(key_a, "old").unwrap());
    assert!(!book.was_ever_dismissed(key_a, "new").unwrap());
    // Unknown key is rejected like Python's KeyError.
    assert!(book.was_ever_dismissed("not.loaded", "x").is_err());
    // DB state agrees with the book.
    let active = alerts_service::list_active(&mut conn, None).await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].str("entity_ref").as_deref(), Some("new"));
}
