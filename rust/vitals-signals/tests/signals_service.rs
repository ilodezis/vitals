use jiff::civil::{Date, DateTime};
use jiff::ToSpan;

use serde_json::{json, Value};
use vitals_core::db::{Conn, Db, DbRowHelpers, SqlVal};
use vitals_core::migrate::migrate;
use vitals_core::params;
use vitals_core::timeutils::now_local;
use vitals_signals::alerts_service;
use vitals_signals::raw_payload_service::upsert_raw_payload;
use vitals_signals::signals_service as svc;

fn date(y: i16, m: i8, d: i8) -> Date {
    jiff::civil::date(y, m, d)
}

async fn db() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let conn = db.acquire().await.expect("acquire");
    (db, conn)
}

struct FixedParser {
    items: Vec<Value>,
}

impl FixedParser {
    fn new(items: Vec<Value>) -> Self {
        Self { items }
    }
}

impl svc::Parser for FixedParser {
    fn parse<'a>(&'a self, _text: &'a str) -> svc::ParseFuture<'a> {
        let items = self.items.clone();
        Box::pin(async move { Ok(items) })
    }
}

struct FailingParser;

impl svc::Parser for FailingParser {
    fn parse<'a>(&'a self, _text: &'a str) -> svc::ParseFuture<'a> {
        Box::pin(async move { Err("model timed out".to_string()) })
    }
}

fn fixed(items: Value) -> FixedParser {
    FixedParser::new(items.as_array().cloned().unwrap_or_default())
}

#[tokio::test]
async fn three_kinds_persist_with_their_own_fields() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let rows = svc::create_signals(
        &mut conn,
        &[
            json!({"kind": "state", "key": "sleepiness", "value_num": 4, "note": "спать хочу"}),
            json!({"kind": "symptom", "key": "headache", "value_num": 3}),
            json!({"kind": "exposure", "key": "caffeine_late", "value_num": 200, "unit": "mg", "at_time": "22:00"}),
        ],
        Some(d1),
        "telegram",
        None,
        None,
    )
    .await
    .expect("create");

    assert_eq!(rows.len(), 3);
    let by_kind = |kind: &str| rows.iter().find(|r| r.kind == kind).expect("kind");
    assert_eq!(by_kind("state").value_num, Some(4.0));
    assert_eq!(by_kind("state").note.as_deref(), Some("спать хочу"));
    assert_eq!(by_kind("exposure").unit.as_deref(), Some("mg"));
    assert_eq!(
        by_kind("exposure").at_time,
        Some(jiff::civil::time(22, 0, 0, 0))
    );
    assert!(rows
        .iter()
        .all(|r| r.domain == "signals" && r.date == d1 && !r.misparse));
}

#[tokio::test]
async fn one_phrase_becomes_several_rows_sharing_a_batch() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let parser = fixed(json!([
        {"kind": "symptom", "key": "headache", "value_num": 4},
        {"kind": "state", "key": "sleepiness", "value_num": 5},
        {"kind": "exposure", "key": "caffeine_late", "at_time": "22:00"}
    ]));
    let rows = svc::ingest_text(
        &mut conn,
        "Голова раскалывается, спал 4 часа, кофе в 22",
        &parser,
        None,
        Some(d1),
        "telegram",
    )
    .await
    .expect("ingest");

    assert_eq!(rows.len(), 3);
    let batch = &rows[0].batch_id;
    assert!(rows.iter().all(|r| &r.batch_id == batch));
}

#[tokio::test]
async fn bad_kind_or_missing_key_is_dropped_not_guessed() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let rows = svc::create_signals(
        &mut conn,
        &[
            json!({"kind": "mood", "key": "whatever"}),
            json!({"kind": "state", "key": "   "}),
            json!({"kind": "state", "key": "Energy Level", "value_num": "nonsense"}),
        ],
        Some(d1),
        "telegram",
        None,
        None,
    )
    .await
    .expect("create");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, "energy_level");
    assert_eq!(rows[0].value_num, None);
}

#[tokio::test]
async fn raw_is_stored_even_when_the_parser_blows_up() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let rows = svc::ingest_text(
        &mut conn,
        "спать пиздец хочу",
        &FailingParser,
        None,
        Some(d1),
        "telegram",
    )
    .await
    .expect("ingest");
    assert!(rows.is_empty());

    let raws = conn
        .query_all(
            "SELECT * FROM raw_payloads WHERE domain = ?",
            params!["signals"],
        )
        .await
        .expect("raws");
    assert_eq!(raws.len(), 1);
    assert_eq!(
        raws[0]
            .json("payload")
            .and_then(|p| p.get("text").cloned())
            .and_then(|v| v.as_str().map(|s| s.to_string())),
        Some("спать пиздец хочу".to_string())
    );
    assert_eq!(raws[0].str("source").as_deref(), Some("telegram"));

    let active = alerts_service::list_active(&mut conn, Some("signals"))
        .await
        .expect("alerts");
    let alert = active
        .iter()
        .find(|a| a.str("alert_key").as_deref() == Some(svc::PARSER_FAILED_ALERT_KEY))
        .expect("alert raised");
    assert_eq!(
        alert.str("message").as_deref(),
        Some(vitals_core::i18n::t("alert.signal_parser_failed", &[]).as_str())
    );
}

#[tokio::test]
async fn signals_link_back_to_their_raw_row() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let parser = fixed(json!([{"kind": "symptom", "key": "headache", "value_num": 3}]));
    let rows = svc::ingest_text(
        &mut conn,
        "голова болит",
        &parser,
        None,
        Some(d1),
        "telegram",
    )
    .await
    .expect("ingest");
    let raw = conn
        .query_one("SELECT * FROM raw_payloads LIMIT 1", vec![])
        .await
        .expect("query")
        .expect("raw");
    assert_eq!(rows[0].raw_id, raw.int("id"));
}

#[tokio::test]
async fn same_external_id_refreshes_one_raw_row() {
    let (_db, mut conn) = db().await;
    for _ in 0..2 {
        svc::store_raw_text(&mut conn, "кофе в 22", Some("tg:991"), "telegram", false)
            .await
            .expect("store");
    }
    let count = conn
        .query_scalar_i64("SELECT COUNT(*) AS v FROM raw_payloads", vec![])
        .await
        .expect("count");
    assert_eq!(count, Some(1));
}

#[tokio::test]
async fn alias_folds_on_read_without_touching_stored_rows() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    svc::create_signals(
        &mut conn,
        &[
            json!({"kind": "state", "key": "sleepy"}),
            json!({"kind": "state", "key": "sleepiness"}),
        ],
        Some(d1),
        "telegram",
        None,
        None,
    )
    .await
    .expect("create");

    let stored = conn
        .query_all("SELECT key FROM signals", vec![])
        .await
        .expect("stored");
    let keys: Vec<String> = stored.iter().filter_map(|r| r.str("key")).collect();
    assert_eq!(keys.len(), 2);
    assert!(keys.contains(&"sleepy".to_string()));
    assert!(keys.contains(&"sleepiness".to_string()));

    let by_canonical =
        svc::list_signals(&mut conn, Some("sleepiness"), None, None, None, false, 200)
            .await
            .expect("list");
    let by_alias = svc::list_signals(&mut conn, Some("sleepy"), None, None, None, false, 200)
        .await
        .expect("list");
    assert_eq!(by_canonical.len(), 2);
    assert_eq!(by_alias.len(), 2);

    let stats = svc::key_frequency(&mut conn, None, None, true)
        .await
        .expect("freq");
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].key, "sleepiness");
    assert_eq!(stats[0].count, 2);
    assert_eq!(stats[0].variants, vec!["sleepy".to_string()]);
}

#[test]
fn normalize_key_slugs_and_maps() {
    assert_eq!(svc::normalize_key("  Head-Ache "), "headache");
    assert_eq!(svc::normalize_key("unknown key"), "unknown_key");
    for alias in ["computer_day", "desk_day", "inactive", "low_activity"] {
        assert_eq!(svc::normalize_key(alias), "sedentary");
    }
    assert_eq!(svc::normalize_key("on_the_move"), "on_feet");
    assert_eq!(svc::normalize_key("overtime"), "long_work_day");
    assert_eq!(svc::normalize_key("busy_day"), "workload_high");
}

#[tokio::test]
async fn misparse_leaves_charts_but_not_the_table() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let parser = fixed(json!([
        {"kind": "exposure", "key": "caffeine_late"},
        {"kind": "state", "key": "sleepiness", "value_num": 2}
    ]));
    let rows = svc::ingest_text(&mut conn, "кофе в 22", &parser, None, Some(d1), "telegram")
        .await
        .expect("ingest");
    let batch = rows[0].batch_id.clone();

    assert_eq!(
        svc::mark_misparse(&mut conn, &batch).await.expect("mark"),
        2
    );
    assert!(
        svc::list_signals(&mut conn, None, None, None, None, false, 200)
            .await
            .expect("list")
            .is_empty()
    );
    assert!(svc::key_frequency(&mut conn, None, None, false)
        .await
        .expect("freq")
        .is_empty());
    assert_eq!(
        conn.query_scalar_i64("SELECT COUNT(*) AS v FROM signals", vec![])
            .await
            .expect("count"),
        Some(2)
    );
    assert_eq!(
        svc::key_frequency(&mut conn, None, None, true)
            .await
            .expect("freq")
            .len(),
        2
    );
    assert_eq!(
        svc::list_signals(&mut conn, None, None, None, None, true, 200)
            .await
            .expect("list")
            .len(),
        2
    );
}

#[tokio::test]
async fn misparse_cancels_the_whole_batch_only() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let keep = svc::ingest_text(
        &mut conn,
        "a",
        &fixed(json!([{"kind": "state", "key": "energy_level"}])),
        None,
        Some(d1),
        "telegram",
    )
    .await
    .expect("keep");
    let drop = svc::ingest_text(
        &mut conn,
        "b",
        &fixed(json!([{"kind": "state", "key": "sleepiness"}])),
        None,
        Some(d1),
        "telegram",
    )
    .await
    .expect("drop");

    svc::mark_misparse(&mut conn, &drop[0].batch_id)
        .await
        .expect("mark");
    let left = svc::list_signals(&mut conn, None, None, None, None, false, 200)
        .await
        .expect("list");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, keep[0].id);
}

#[tokio::test]
async fn list_signals_filters_by_kind_and_date() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let d2 = date(2026, 7, 21);
    svc::create_signals(
        &mut conn,
        &[json!({"kind": "symptom", "key": "headache"})],
        Some(d1),
        "telegram",
        None,
        None,
    )
    .await
    .expect("create");
    svc::create_signals(
        &mut conn,
        &[json!({"kind": "state", "key": "sleepiness"})],
        Some(d2),
        "telegram",
        None,
        None,
    )
    .await
    .expect("create");

    assert_eq!(
        svc::list_signals(&mut conn, None, Some("symptom"), None, None, false, 200)
            .await
            .expect("list")
            .len(),
        1
    );
    assert_eq!(
        svc::list_signals(&mut conn, None, None, Some(d2), None, false, 200)
            .await
            .expect("list")
            .len(),
        1
    );
    assert_eq!(
        svc::list_signals(&mut conn, None, None, None, Some(d1), false, 200)
            .await
            .expect("list")
            .len(),
        1
    );
    let all = svc::list_signals(&mut conn, None, None, None, None, false, 200)
        .await
        .expect("list");
    assert_eq!(all.iter().map(|r| r.date).collect::<Vec<_>>(), vec![d2, d1]);
}

#[tokio::test]
async fn key_stats_carry_the_phrasings_they_came_from() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    svc::create_signals(
        &mut conn,
        &[
            json!({"kind": "state", "key": "sleepiness", "note": "спать пиздец хочу"}),
            json!({"kind": "state", "key": "sleepy", "note": "вырубает"}),
            json!({"kind": "state", "key": "sleepiness", "note": "вырубает"}),
            json!({"kind": "symptom", "key": "headache", "note": "голова раскалывается"}),
        ],
        Some(d1),
        "telegram",
        None,
        None,
    )
    .await
    .expect("create");

    let stats = svc::key_frequency(&mut conn, None, None, true)
        .await
        .expect("freq");
    assert_eq!(
        stats.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(),
        vec!["sleepiness", "headache"]
    );
    let sleep = stats.iter().find(|s| s.key == "sleepiness").expect("sleep");
    assert_eq!(sleep.examples.len(), 2);
    assert!(sleep.examples.contains(&"спать пиздец хочу".to_string()));
    assert!(sleep.examples.contains(&"вырубает".to_string()));
    let headache = stats
        .iter()
        .find(|s| s.key == "headache")
        .expect("headache");
    assert_eq!(headache.examples, vec!["голова раскалывается".to_string()]);
    assert!(headache.variants.is_empty());
}

#[tokio::test]
async fn key_stats_cap_the_examples_per_key() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let items: Vec<Value> = (0..svc::EXAMPLES_PER_KEY + 3)
        .map(|n| {
            json!({
                "kind": "state",
                "key": "sleepiness",
                "note": format!("фраза {n}")
            })
        })
        .collect();
    svc::create_signals(&mut conn, &items, Some(d1), "telegram", None, None)
        .await
        .expect("create");

    let stats = svc::key_frequency(&mut conn, None, None, true)
        .await
        .expect("freq");
    assert_eq!(stats[0].count, (svc::EXAMPLES_PER_KEY + 3) as i64);
    assert_eq!(stats[0].examples.len(), svc::EXAMPLES_PER_KEY);
}

#[tokio::test]
async fn parsed_message_is_marked_done_a_failed_one_stays_pending() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    svc::ingest_text(
        &mut conn,
        "спать хочу",
        &FailingParser,
        Some("tg:1"),
        Some(d1),
        "telegram",
    )
    .await
    .expect("fail");
    let raw = conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE external_id = ?",
            params!["tg:1"],
        )
        .await
        .expect("query")
        .expect("raw");
    assert!(raw.opt_datetime("processed_at").is_none());

    svc::ingest_text(
        &mut conn,
        "голова болит",
        &fixed(json!([{"kind": "symptom", "key": "headache"}])),
        Some("tg:2"),
        Some(d1),
        "telegram",
    )
    .await
    .expect("ok");
    let done = conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE external_id = ?",
            params!["tg:2"],
        )
        .await
        .expect("query")
        .expect("raw");
    assert!(done.opt_datetime("processed_at").is_some());
}

#[tokio::test]
async fn parser_failure_alert_raises_and_clears_on_recovery() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    svc::ingest_text(
        &mut conn,
        "спать хочу",
        &FailingParser,
        None,
        Some(d1),
        "telegram",
    )
    .await
    .expect("fail");
    let active = alerts_service::list_active(&mut conn, Some("signals"))
        .await
        .expect("alerts");
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(svc::PARSER_FAILED_ALERT_KEY)));

    svc::ingest_text(
        &mut conn,
        "голова болит",
        &fixed(json!([{"kind": "symptom", "key": "headache"}])),
        None,
        Some(d1),
        "telegram",
    )
    .await
    .expect("ok");
    let active = alerts_service::list_active(&mut conn, Some("signals"))
        .await
        .expect("alerts");
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(svc::PARSER_FAILED_ALERT_KEY)));
}

async fn unparsed_message(conn: &mut Conn, text: &str, external_id: &str) -> (i64, DateTime) {
    assert!(svc::ingest_text(
        conn,
        text,
        &FailingParser,
        Some(external_id),
        Some(date(2026, 7, 20)),
        "telegram",
    )
    .await
    .expect("fail")
    .is_empty());
    let raw = conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE external_id = ?",
            params![external_id],
        )
        .await
        .expect("query")
        .expect("raw");
    (
        raw.int("id").expect("id"),
        raw.datetime("fetched_at").expect("fetched_at"),
    )
}

#[tokio::test]
async fn reparse_recovers_a_message_and_clears_the_alert() {
    let (_db, mut conn) = db().await;
    let (raw_id, fetched_at) = unparsed_message(&mut conn, "спать хочу", "tg:1").await;
    let active = alerts_service::list_active(&mut conn, Some("signals"))
        .await
        .expect("alerts");
    assert!(active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(svc::PARSER_FAILED_ALERT_KEY)));

    let rows = svc::reparse_unparsed(
        &mut conn,
        &fixed(json!([{"kind": "state", "key": "sleepiness", "value_num": 4}])),
    )
    .await
    .expect("reparse");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, "sleepiness");
    assert_eq!(rows[0].raw_id, Some(raw_id));
    assert_eq!(rows[0].date, fetched_at.date());
    let raw = conn
        .query_one("SELECT * FROM raw_payloads WHERE id = ?", params![raw_id])
        .await
        .expect("query")
        .expect("raw");
    assert!(raw.opt_datetime("processed_at").is_some());

    let active = alerts_service::list_active(&mut conn, Some("signals"))
        .await
        .expect("alerts");
    assert!(!active
        .iter()
        .any(|a| a.str("alert_key").as_deref() == Some(svc::PARSER_FAILED_ALERT_KEY)));
}

#[tokio::test]
async fn reparse_is_safe_to_run_twice() {
    let (_db, mut conn) = db().await;
    unparsed_message(&mut conn, "спать хочу", "tg:1").await;
    let parser = fixed(json!([{"kind": "state", "key": "sleepiness"}]));

    assert_eq!(
        svc::reparse_unparsed(&mut conn, &parser)
            .await
            .expect("first")
            .len(),
        1
    );
    assert!(svc::reparse_unparsed(&mut conn, &parser)
        .await
        .expect("second")
        .is_empty());
    assert_eq!(
        conn.query_scalar_i64("SELECT COUNT(*) AS v FROM signals", vec![])
            .await
            .expect("count"),
        Some(1)
    );
}

#[tokio::test]
async fn reparse_leaves_the_row_pending_when_the_model_is_still_down() {
    let (_db, mut conn) = db().await;
    let (raw_id, _) = unparsed_message(&mut conn, "спать хочу", "tg:1").await;
    assert!(svc::reparse_unparsed(&mut conn, &FailingParser)
        .await
        .expect("reparse")
        .is_empty());
    let raw = conn
        .query_one("SELECT * FROM raw_payloads WHERE id = ?", params![raw_id])
        .await
        .expect("query")
        .expect("raw");
    assert!(raw.opt_datetime("processed_at").is_none());
}

#[tokio::test]
async fn reparse_ignores_taps_and_anything_older_than_the_window() {
    let (_db, mut conn) = db().await;
    upsert_raw_payload(
        &mut conn,
        "signals",
        "telegram",
        "tg:tap",
        json!({"data": "mis:abc"}),
    )
    .await
    .expect("raw tap");
    let stale = svc::store_raw_text(&mut conn, "кофе в 22", Some("tg:old"), "telegram", false)
        .await
        .expect("stale");
    let stale_at = now_local() - (svc::REPARSE_WINDOW_DAYS + 3).days();
    conn.execute(
        "UPDATE raw_payloads SET fetched_at = ? WHERE id = ?",
        params![stale_at, stale.int("id").expect("stale id")],
    )
    .await
    .expect("stale update");

    assert!(svc::reparse_unparsed(
        &mut conn,
        &fixed(json!([{"kind": "state", "key": "sleepiness"}])),
    )
    .await
    .expect("reparse")
    .is_empty());
}

#[tokio::test]
async fn processed_raw_text_is_skipped_and_limit_bounds_the_sweep() {
    let (_db, mut conn) = db().await;
    let cmd = svc::store_raw_text(&mut conn, "/start", Some("tg:cmd"), "telegram", true)
        .await
        .expect("command");
    assert!(cmd.opt_datetime("processed_at").is_some());

    unparsed_message(&mut conn, "первое", "tg:1").await;
    unparsed_message(&mut conn, "второе", "tg:2").await;
    let parser = fixed(json!([{"kind": "state", "key": "sleepiness"}]));

    let first = svc::reparse_unparsed_limited(&mut conn, &parser, 1, svc::REPARSE_WINDOW_DAYS)
        .await
        .expect("limited");
    assert_eq!(first.len(), 1);
    let raw_source = conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE id = ?",
            params![first[0].raw_id.expect("raw id")],
        )
        .await
        .expect("query")
        .expect("raw");
    assert_eq!(raw_source.str("external_id").as_deref(), Some("tg:1"));

    let second = svc::reparse_unparsed_limited(&mut conn, &parser, 20, svc::REPARSE_WINDOW_DAYS)
        .await
        .expect("rest");
    assert_eq!(second.len(), 1);
    assert!(second[0].raw_id.is_some());

    // The command row was never a reparse candidate.
    let cmd = conn
        .query_one(
            "SELECT * FROM raw_payloads WHERE external_id = ?",
            params!["tg:cmd"],
        )
        .await
        .expect("query")
        .expect("cmd");
    assert!(cmd.opt_datetime("processed_at").is_some());
}

#[tokio::test]
async fn day_context_is_idempotent_and_last_answer_wins() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let first = svc::set_day_context(
        &mut conn,
        d1,
        json!({"remote": false, "gym": true}),
        Some(json!({"remote": true})),
        "template",
    )
    .await
    .expect("first");
    let second = svc::set_day_context(
        &mut conn,
        d1,
        json!({"remote": true, "gym": false}),
        None,
        "manual",
    )
    .await
    .expect("second");
    assert_eq!(second.id, first.id);
    assert_eq!(
        conn.query_scalar_i64("SELECT COUNT(*) AS v FROM day_context", vec![])
            .await
            .expect("count"),
        Some(1)
    );
    assert_eq!(second.answers, json!({"remote": true, "gym": false}));
    assert_eq!(second.source, "manual");
    assert_eq!(second.planned, Some(json!({"remote": true})));
}

#[tokio::test]
async fn get_day_context_missing_day_is_none_and_unique_per_date() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    assert!(svc::get_day_context(&mut conn, d1)
        .await
        .expect("get")
        .is_none());

    conn.execute(
        "INSERT INTO day_context (answers, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        params![
            SqlVal::Json(json!({})),
            d1,
            "signals",
            "manual",
            now_local(),
            now_local()
        ],
    )
    .await
    .expect("first insert");
    let dup = conn
        .execute(
            "INSERT INTO day_context (answers, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            params![
                SqlVal::Json(json!({})),
                d1,
                "signals",
                "manual",
                now_local(),
                now_local()
            ],
        )
        .await;
    assert!(dup.is_err());
}

#[tokio::test]
async fn collect_returns_the_screen_payload_and_delete_removes_one_row() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let rows = svc::create_signals(
        &mut conn,
        &[
            json!({"kind": "symptom", "key": "headache", "value_num": 4, "note": "голова"}),
            json!({"kind": "exposure", "key": "coffee_late", "value_num": 200, "unit": "mg", "at_time": "22:00"}),
        ],
        Some(d1),
        "telegram",
        None,
        Some("batch-123"),
    )
    .await
    .expect("create");

    let view = svc::collect(&mut conn, 200).await.expect("collect");
    assert_eq!(view["total_count"], 2);
    assert_eq!(view["keys_count"], 2);
    assert_eq!(view["misparse_count"], 0);
    assert_eq!(view["kinds"], json!(["state", "symptom", "exposure"]));
    let signals = view["signals"].as_array().expect("signals");
    assert_eq!(signals.len(), 2);
    let coffee = signals
        .iter()
        .find(|s| s["raw_key"] == "coffee_late")
        .expect("coffee");
    assert_eq!(coffee["key"], "caffeine_late");
    assert_eq!(coffee["time"], "22:00:00");
    assert_eq!(coffee["batch_id"], "batch-123");

    assert!(svc::delete_signal(&mut conn, rows[0].id)
        .await
        .expect("delete"));
    assert!(!svc::delete_signal(&mut conn, rows[0].id)
        .await
        .expect("delete again"));
    let view = svc::collect(&mut conn, 200).await.expect("collect");
    assert_eq!(view["total_count"], 1);
}

#[tokio::test]
async fn english_and_russian_parser_outputs_are_coerced_the_same_way() {
    let (_db, mut conn) = db().await;
    let d1 = date(2026, 7, 20);
    let rows = svc::create_signals(
        &mut conn,
        &[
            json!({"kind": "SYMPTOM", "key": "Head-Ache", "value_num": "4", "note": "голова раскалывается"}),
            json!({"kind": "exposure", "key": "alcohol", "value_num": 2, "unit": "glasses", "at_time": "23:30"}),
            json!({"kind": "state", "key": "sleepiness", "value_num": 5, "note": "вырубает"}),
        ],
        Some(d1),
        "telegram",
        None,
        None,
    )
    .await
    .expect("create");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].kind, "symptom");
    assert_eq!(rows[0].key, "head_ache");
    assert_eq!(rows[0].value_num, Some(4.0));
    let folded = svc::list_signals(&mut conn, Some("headache"), None, None, None, false, 200)
        .await
        .expect("folded");
    assert_eq!(folded.len(), 1);
    assert_eq!(folded[0].key, "head_ache");
    assert_eq!(rows[1].unit.as_deref(), Some("glasses"));
    assert_eq!(rows[1].at_time, Some(jiff::civil::time(23, 30, 0, 0)));
}

#[tokio::test]
async fn store_raw_text_does_not_commit_caller_transaction() {
    use uuid::Uuid;

    let name = format!("vitals_signals_tx_test_{}.db", Uuid::new_v4().simple());
    let url = format!("sqlite://{name}");
    let db = Db::connect(&url).await.expect("connect file sqlite");
    migrate(&db).await.expect("migrate");
    let mut writer = db.acquire().await.expect("writer conn");
    writer.begin().await.expect("begin");
    let _raw = svc::store_raw_text(
        &mut writer,
        "test signal",
        Some("tg:tx-check"),
        "telegram",
        false,
    )
    .await
    .expect("store raw");
    assert!(
        writer.is_in_transaction(),
        "store_raw_text must leave transaction ownership with the caller"
    );
    writer.rollback().await.expect("rollback");

    let mut reader = db.acquire().await.expect("reader conn");
    let seen = reader
        .query_one(
            "SELECT * FROM raw_payloads WHERE external_id = ?",
            params!["tg:tx-check"],
        )
        .await
        .expect("query");
    assert!(seen.is_none(), "rolled back row must not be persisted");

    drop(reader);
    drop(writer);
    db.close().await;
    drop(db);
    std::fs::remove_file(&name).expect("remove temp sqlite file");
    let _ = std::fs::remove_file(format!("{name}-wal"));
    let _ = std::fs::remove_file(format!("{name}-shm"));
}

#[tokio::test]
async fn store_raw_text_committed_persists_before_parsing_starts() {
    use uuid::Uuid;

    let name = format!("vitals_signals_test_{}.db", Uuid::new_v4().simple());
    let url = format!("sqlite://{name}");
    let db = Db::connect(&url).await.expect("connect file sqlite");
    migrate(&db).await.expect("migrate");
    let raw =
        svc::store_raw_text_committed(&db, "кофе в 22", Some("tg:commit-check"), "telegram", false)
            .await
            .expect("store raw");

    let mut reader = db.acquire().await.expect("reader conn");
    let seen = reader
        .query_one(
            "SELECT * FROM raw_payloads WHERE external_id = ?",
            params!["tg:commit-check"],
        )
        .await
        .expect("query")
        .expect("raw row must be committed immediately");
    assert_eq!(seen.int("id"), raw.int("id"));
    assert!(seen.opt_datetime("processed_at").is_none());

    drop(reader);
    db.close().await;
    drop(db);
    std::fs::remove_file(&name).expect("remove temp sqlite file");
    let _ = std::fs::remove_file(format!("{name}-wal"));
    let _ = std::fs::remove_file(format!("{name}-shm"));
}

#[tokio::test]
async fn ingest_text_marks_empty_parse_processed() {
    let (_db, mut conn) = db().await;
    let parser = FixedParser::new(vec![]);
    let rows = svc::ingest_text(
        &mut conn,
        "just chatting",
        &parser,
        Some("tg:empty-ok"),
        Some(date(2026, 1, 10)),
        "telegram",
    )
    .await
    .expect("ingest empty");
    assert!(rows.is_empty());

    let raw = conn
        .query_one(
            "SELECT processed_at FROM raw_payloads WHERE external_id = ?",
            params!["tg:empty-ok"],
        )
        .await
        .expect("query")
        .expect("raw row exists");
    assert!(
        raw.opt_datetime("processed_at").is_some(),
        "successful empty parse must mark raw payload processed"
    );
}
