use jiff::civil::{Date, DateTime};
use serde_json::json;
use vitals_core::db::{Conn, Db};
use vitals_core::errors::CoreError;
use vitals_core::migrate::migrate;
use vitals_core::params;
use vitals_core::timeutils::{now_local, today_local};
use vitals_signals::timeline_service as svc;

fn date(y: i16, m: i8, d: i8) -> Date {
    jiff::civil::date(y, m, d)
}

fn datetime(y: i16, m: i8, d: i8) -> DateTime {
    date(y, m, d).at(12, 0, 0, 0)
}

async fn db() -> (Db, Conn) {
    let db = Db::connect_memory().await.expect("connect");
    migrate(&db).await.expect("migrate");
    let mut conn = db.acquire().await.expect("acquire");
    // The fresh schema seeds the five demo skincare products with today's
    // timestamps; remove them so each test owns the full derived feed.
    conn.execute("DELETE FROM skincare_products", vec![])
        .await
        .expect("clear seed");
    (db, conn)
}

async fn insert_lab(conn: &mut Conn, day: Date, marker: &str, flag: &str) {
    conn.execute(
        "INSERT INTO lab_results (marker, value, flag, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![marker, 1.0, flag, day, "labs", "manual", now_local(), now_local()],
    )
    .await
    .expect("insert lab");
}

#[tokio::test]
async fn list_events_rejects_negative_limit() {
    let (_db, mut conn) = db().await;
    insert_lab(&mut conn, date(2026, 1, 1), "marker-a", "normal").await;
    let err = svc::list_events(
        &mut conn,
        None,
        Some(date(2026, 1, 1)),
        Some(date(2026, 1, 3)),
        -1,
    )
    .await
    .expect_err("negative limit must be rejected");
    assert!(matches!(err, vitals_core::CoreError::Validation(_)));
    let zero = svc::list_events(
        &mut conn,
        None,
        Some(date(2026, 1, 1)),
        Some(date(2026, 1, 3)),
        0,
    )
    .await
    .unwrap();
    assert!(zero.is_empty());
}

#[tokio::test]
async fn create_update_delete_annotation() {
    let (_db, mut conn) = db().await;
    let row = svc::create_annotation(
        &mut conn,
        "Поездка в Грузию",
        date(2026, 6, 1),
        Some(date(2026, 6, 10)),
        "travel",
        "timeline",
        Some("отпуск"),
    )
    .await
    .expect("create");
    assert!(row.id > 0);
    assert_eq!(row.kind, "travel");
    assert_eq!(row.source, "manual");

    let fetched = svc::get_annotation(&mut conn, row.id)
        .await
        .expect("get")
        .expect("found");
    assert_eq!(fetched.title, "Поездка в Грузию");

    let updated = svc::update_annotation(
        &mut conn,
        row.id,
        "Поездка (изменено)",
        date(2026, 6, 2),
        None,
        "life_event",
        "weight",
        None,
    )
    .await
    .expect("update")
    .expect("found");
    assert_eq!(updated.title, "Поездка (изменено)");
    assert_eq!(updated.end_date, None);
    assert_eq!(updated.domain, "weight");
    assert_eq!(updated.note, None);

    assert!(svc::delete_annotation(&mut conn, row.id)
        .await
        .expect("delete"));
    assert!(svc::get_annotation(&mut conn, row.id)
        .await
        .expect("get")
        .is_none());
    assert!(!svc::delete_annotation(&mut conn, row.id)
        .await
        .expect("delete again"));
}

#[tokio::test]
async fn annotation_validation_rejects_bad_kind_title_and_range() {
    let (_db, mut conn) = db().await;
    let err = svc::create_annotation(
        &mut conn,
        "x",
        date(2026, 6, 1),
        None,
        "mood",
        "timeline",
        None,
    )
    .await
    .expect_err("bad kind");
    assert!(matches!(err, CoreError::Validation(_)));

    let err = svc::create_annotation(
        &mut conn,
        "x",
        date(2026, 6, 10),
        Some(date(2026, 6, 1)),
        "travel",
        "timeline",
        None,
    )
    .await
    .expect_err("bad range");
    assert!(matches!(err, CoreError::Validation(_)));

    let err = svc::create_annotation(
        &mut conn,
        "  ",
        date(2026, 6, 1),
        None,
        "note",
        "timeline",
        None,
    )
    .await
    .expect_err("empty title");
    assert!(matches!(err, CoreError::Validation(_)));

    assert!(svc::update_annotation(
        &mut conn,
        9999,
        "x",
        date(2026, 6, 1),
        None,
        "note",
        "timeline",
        None,
    )
    .await
    .expect("missing")
    .is_none());
}

#[tokio::test]
async fn list_annotations_filters_by_domain_and_range() {
    let (_db, mut conn) = db().await;
    svc::create_annotation(
        &mut conn,
        "Global",
        date(2026, 5, 1),
        None,
        "note",
        "timeline",
        None,
    )
    .await
    .expect("create");
    svc::create_annotation(
        &mut conn,
        "Weight-only",
        date(2026, 5, 5),
        None,
        "note",
        "weight",
        None,
    )
    .await
    .expect("create");
    svc::create_annotation(
        &mut conn,
        "Ranged trip",
        date(2026, 5, 10),
        Some(date(2026, 5, 20)),
        "travel",
        "weight",
        None,
    )
    .await
    .expect("create");

    let weight = svc::list_annotations(&mut conn, Some("weight"), None, None)
        .await
        .expect("list");
    assert_eq!(
        weight.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
        vec!["Ranged trip", "Weight-only"]
    );

    let in_range = svc::list_annotations(
        &mut conn,
        None,
        Some(date(2026, 5, 15)),
        Some(date(2026, 5, 16)),
    )
    .await
    .expect("list");
    assert_eq!(
        in_range
            .iter()
            .map(|a| a.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Ranged trip"]
    );

    let all = svc::list_annotations(&mut conn, None, None, None)
        .await
        .expect("list");
    assert_eq!(
        all.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
        vec!["Ranged trip", "Weight-only", "Global"]
    );
}

#[tokio::test]
async fn list_events_merges_manual_and_derived() {
    let (_db, mut conn) = db().await;
    svc::create_annotation(
        &mut conn,
        "Болел",
        date(2026, 6, 5),
        None,
        "illness",
        "timeline",
        None,
    )
    .await
    .expect("annotation");

    conn.execute(
        "INSERT INTO glp1_dose_phases (domain, source, start_date, drug, dose_mg, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params!["glp1", "manual", date(2026, 6, 1), "semaglutide", 0.5, now_local(), now_local()],
    )
    .await
    .expect("phase");
    insert_lab(&mut conn, date(2026, 6, 3), "TSH", "normal").await;
    insert_lab(&mut conn, date(2026, 6, 3), "Ferritin", "normal").await;
    conn.execute(
        "INSERT INTO body_scans (date, domain, source, device, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        params![date(2026, 6, 4), "body_comp", "manual", "InBody 770", now_local(), now_local()],
    )
    .await
    .expect("body scan");
    conn.execute(
        "INSERT INTO milestones (domain, name, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
        params!["weight", "Дойти до 85 кг", "achieved", datetime(2026, 1, 1), datetime(2026, 3, 1)],
    )
    .await
    .expect("milestone");
    conn.execute(
        "INSERT INTO noise_markers (domain, source, start_date, end_date, reason, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params!["weight", "manual", date(2026, 6, 2), date(2026, 6, 4), "загрузка креатином", now_local(), now_local()],
    )
    .await
    .expect("noise");

    let events = svc::list_events(&mut conn, None, None, None, 200)
        .await
        .expect("events");
    let refs: Vec<&str> = events.iter().map(|e| e.ref_.as_str()).collect();
    assert!(events
        .iter()
        .any(|e| e.title == "Болел" && e.source == "manual"));
    assert!(events
        .iter()
        .any(|e| e.domain == "glp1" && e.ref_.contains("dose_phase") && e.title.contains("0.5")));
    let labs: Vec<_> = events.iter().filter(|e| e.domain == "labs").collect();
    assert_eq!(labs.len(), 1);
    assert!(labs[0].title.contains('2'));
    assert!(events.iter().any(|e| e.domain == "body_comp"));
    assert!(events.iter().any(|e| e.title.contains("Дойти до 85 кг")));
    assert!(events
        .iter()
        .any(|e| e.domain == "weight" && e.ref_.contains("noise_marker")));
    let unique: std::collections::HashSet<_> = refs.iter().copied().collect();
    assert_eq!(unique.len(), events.len());

    let dates: Vec<Date> = events.iter().map(|e| e.date).collect();
    let mut sorted = dates.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(dates, sorted);
}

#[tokio::test]
async fn list_events_domain_filter_always_includes_global() {
    let (_db, mut conn) = db().await;
    svc::create_annotation(
        &mut conn,
        "Global note",
        date(2026, 6, 1),
        None,
        "note",
        "timeline",
        None,
    )
    .await
    .expect("global");
    svc::create_annotation(
        &mut conn,
        "Glp1 note",
        date(2026, 6, 1),
        None,
        "note",
        "glp1",
        None,
    )
    .await
    .expect("glp1");

    let domains = vec!["weight".to_string()];
    let events = svc::list_events(&mut conn, Some(&domains), None, None, 200)
        .await
        .expect("events");
    let titles: Vec<&str> = events.iter().map(|e| e.title.as_str()).collect();
    assert!(titles.contains(&"Global note"));
    assert!(!titles.contains(&"Glp1 note"));
}

#[tokio::test]
async fn overlays_for_domain_includes_own_and_global_only() {
    let (_db, mut conn) = db().await;
    svc::create_annotation(
        &mut conn,
        "Global flag",
        date(2026, 6, 1),
        None,
        "note",
        "timeline",
        None,
    )
    .await
    .expect("global");
    svc::create_annotation(
        &mut conn,
        "Weight flag",
        date(2026, 6, 5),
        Some(date(2026, 6, 8)),
        "note",
        "weight",
        None,
    )
    .await
    .expect("weight");
    svc::create_annotation(
        &mut conn,
        "GLP-1 only flag",
        date(2026, 6, 1),
        None,
        "note",
        "glp1",
        None,
    )
    .await
    .expect("glp1");

    let overlays = svc::overlays_for(&mut conn, "weight", None, None, false)
        .await
        .expect("overlays");
    let labels: Vec<&str> = overlays
        .iter()
        .filter_map(|o| o["label"].as_str())
        .collect();
    assert_eq!(labels.len(), 2);
    assert!(labels.contains(&"Global flag"));
    assert!(labels.contains(&"Weight flag"));

    let ranged = overlays
        .iter()
        .find(|o| o["label"] == "Weight flag")
        .expect("weight");
    assert_eq!(ranged["start"], "2026-06-05");
    assert_eq!(ranged["end"], "2026-06-08");

    let point = overlays
        .iter()
        .find(|o| o["label"] == "Global flag")
        .expect("global");
    assert!(point["end"].is_null());
}

#[tokio::test]
async fn derived_events_supplements_started_and_stopped() {
    let (_db, mut conn) = db().await;
    let creatine_id = conn
        .insert(
            "INSERT INTO supplements (domain, source, name, key, active, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params!["supplements", "manual", "Creatine", "creatine", true, now_local(), now_local()],
        )
        .await
        .expect("creatine");
    let iron_id = conn
        .insert(
            "INSERT INTO supplements (domain, source, name, key, active, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params!["supplements", "manual", "Iron", "iron", false, now_local(), now_local()],
        )
        .await
        .expect("iron");
    conn.execute(
        "INSERT INTO supplement_periods (supplement_id, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        params![creatine_id, date(2026, 5, 1), "supplements", "manual", now_local(), now_local()],
    )
    .await
    .expect("creatine period");
    conn.execute(
        "INSERT INTO supplement_periods (supplement_id, date, end_date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![iron_id, date(2026, 4, 1), date(2026, 6, 1), "supplements", "manual", now_local(), now_local()],
    )
    .await
    .expect("iron period");

    let events = svc::list_events(&mut conn, None, None, None, 200)
        .await
        .expect("events");
    let started: Vec<_> = events
        .iter()
        .filter(|e| e.ref_.starts_with("supplement_started:"))
        .collect();
    let stopped: Vec<_> = events
        .iter()
        .filter(|e| e.ref_.starts_with("supplement_stopped:"))
        .collect();
    assert!(started.iter().any(|e| e.title.contains("Creatine")));
    assert!(started.iter().any(|e| e.title.contains("Iron")));
    assert_eq!(stopped.len(), 1);
    assert!(stopped[0].title.contains("Iron"));
    assert_eq!(stopped[0].date, date(2026, 6, 1));
    assert!(started
        .iter()
        .chain(stopped.iter())
        .all(|e| e.kind == "protocol_change"));
}

#[tokio::test]
async fn derived_events_skincare_added_and_removed() {
    let (_db, mut conn) = db().await;
    conn.execute(
        "INSERT INTO skincare_products (name, type, active, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
        params!["Adapalene", "retinoid", true, datetime(2026, 3, 1), datetime(2026, 3, 1)],
    )
    .await
    .expect("adapalene");
    conn.execute(
        "INSERT INTO skincare_products (name, type, active, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
        params!["Benzoyl Peroxide", "bpo", false, datetime(2026, 2, 1), datetime(2026, 5, 1)],
    )
    .await
    .expect("bpo");

    let events = svc::list_events(&mut conn, None, None, None, 200)
        .await
        .expect("events");
    let added: Vec<_> = events
        .iter()
        .filter(|e| e.ref_.starts_with("skincare_added:"))
        .collect();
    let removed: Vec<_> = events
        .iter()
        .filter(|e| e.ref_.starts_with("skincare_removed:"))
        .collect();
    assert!(added.iter().any(|e| e.title.contains("Adapalene")));
    assert!(added.iter().any(|e| e.title.contains("Benzoyl Peroxide")));
    assert_eq!(removed.len(), 1);
    assert!(removed[0].title.contains("Benzoyl Peroxide"));
    assert_eq!(removed[0].date, date(2026, 5, 1));
    assert!(added
        .iter()
        .chain(removed.iter())
        .all(|e| e.domain == "skincare"));
}

#[tokio::test]
async fn derived_events_glp1_side_effect_severity_threshold() {
    let (_db, mut conn) = db().await;
    for (day, effect, severity) in [
        (date(2026, 6, 1), "nausea", 2),
        (date(2026, 6, 2), "fatigue", 3),
        (date(2026, 6, 3), "injection site reaction", 5),
    ] {
        conn.execute(
            "INSERT INTO glp1_side_effects (effect_type, severity, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![effect, severity, day, "glp1", "manual", now_local(), now_local()],
        )
        .await
        .expect("side effect");
    }

    let events = svc::list_events(&mut conn, None, None, None, 200)
        .await
        .expect("events");
    let side_effects: Vec<_> = events.iter().filter(|e| e.kind == "side_effect").collect();
    assert_eq!(side_effects.len(), 2);
    let by_type = |name: &str| {
        side_effects
            .iter()
            .find(|e| e.title.starts_with(name))
            .expect("effect")
    };
    assert_eq!(by_type("fatigue").tone, "warn");
    assert_eq!(by_type("injection site reaction").tone, "bad");
}

#[tokio::test]
async fn derived_events_milestone_created_achieved_missed() {
    let (_db, mut conn) = db().await;
    conn.execute(
        "INSERT INTO milestones (domain, name, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
        params!["weight", "Reach 85 kg", "achieved", datetime(2026, 1, 1), datetime(2026, 3, 1)],
    )
    .await
    .expect("achieved");
    conn.execute(
        "INSERT INTO milestones (domain, name, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
        params!["weight", "Bench 100 kg", "missed", datetime(2026, 1, 15), datetime(2026, 4, 1)],
    )
    .await
    .expect("missed");

    let events = svc::list_events(&mut conn, None, None, None, 200)
        .await
        .expect("events");
    let created: Vec<_> = events
        .iter()
        .filter(|e| e.ref_.starts_with("milestone_created:"))
        .collect();
    let achieved: Vec<_> = events
        .iter()
        .filter(|e| e.ref_.starts_with("milestone_achieved:"))
        .collect();
    let missed: Vec<_> = events
        .iter()
        .filter(|e| e.ref_.starts_with("milestone_missed:"))
        .collect();
    assert_eq!(created.len(), 2);
    assert_eq!(achieved.len(), 1);
    assert_eq!(achieved[0].date, date(2026, 3, 1));
    assert_eq!(achieved[0].tone, "good");
    assert_eq!(missed.len(), 1);
    assert_eq!(missed[0].date, date(2026, 4, 1));
    assert_eq!(missed[0].tone, "bad");
    assert!(created
        .iter()
        .chain(achieved.iter())
        .chain(missed.iter())
        .all(|e| e.kind == "milestone"));
}

#[tokio::test]
async fn derived_events_genetics_import_grouped_by_day() {
    let (_db, mut conn) = db().await;
    for (gene, stamp) in [
        ("MTHFR", datetime(2026, 2, 10)),
        ("APOE", datetime(2026, 2, 10)),
        ("FTO", datetime(2026, 2, 10)),
        ("CYP1A2", datetime(2026, 5, 1)),
    ] {
        conn.execute(
            "INSERT INTO genetic_variants (gene, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
            params![gene, "genetics", "vcf_import", stamp, stamp],
        )
        .await
        .expect("variant");
    }

    let events = svc::list_events(&mut conn, None, None, None, 200)
        .await
        .expect("events");
    let imports: Vec<_> = events
        .iter()
        .filter(|e| e.ref_.starts_with("genetics_import:"))
        .collect();
    assert_eq!(imports.len(), 2);
    let feb = imports
        .iter()
        .find(|e| e.date == date(2026, 2, 10))
        .expect("feb");
    assert!(feb.title.contains('3'));
    let may = imports
        .iter()
        .find(|e| e.date == date(2026, 5, 1))
        .expect("may");
    assert!(may.title.contains('1'));
}

#[tokio::test]
async fn derived_events_photos_are_markers_only() {
    let (_db, mut conn) = db().await;
    conn.execute(
        "INSERT INTO progress_photos (file_key, note, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params!["uploads/abc123.jpg", "checkpoint", date(2026, 6, 15), "weight", "manual", now_local(), now_local()],
    )
    .await
    .expect("progress photo");
    conn.execute(
        "INSERT INTO skincare_photos (file_key, note, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params!["uploads/face.jpg", "после пилинга", date(2026, 6, 16), "skincare", "manual", now_local(), now_local()],
    )
    .await
    .expect("face photo");

    let events = svc::list_events(&mut conn, None, None, None, 200)
        .await
        .expect("events");
    let photos: Vec<_> = events.iter().filter(|e| e.kind == "photo").collect();
    assert_eq!(photos.len(), 2);
    assert!(photos
        .iter()
        .all(|e| !e.to_dict().to_string().contains("image")));
    assert!(photos.iter().any(|e| e.ref_.starts_with("progress_photo:")));
    assert!(photos
        .iter()
        .any(|e| e.ref_.starts_with("skincare_photo:") && e.domain == "skincare"));
}

#[tokio::test]
async fn derived_events_labs_tone_reflects_worst_flag() {
    let (_db, mut conn) = db().await;
    insert_lab(&mut conn, date(2026, 6, 1), "TSH", "normal").await;
    insert_lab(&mut conn, date(2026, 6, 1), "Ferritin", "critical_high").await;
    insert_lab(&mut conn, date(2026, 6, 5), "Vitamin D", "low").await;

    let events = svc::list_events(&mut conn, None, None, None, 200)
        .await
        .expect("events");
    let labs: Vec<_> = events.iter().filter(|e| e.domain == "labs").collect();
    let by_day = |day: Date| labs.iter().find(|e| e.date == day).expect("lab day");
    let critical = by_day(date(2026, 6, 1));
    assert_eq!(critical.tone, "bad");
    assert!(critical
        .detail
        .as_deref()
        .is_some_and(|d| d.contains("Ferritin")));
    let warn = by_day(date(2026, 6, 5));
    assert_eq!(warn.tone, "warn");
    assert!(warn
        .detail
        .as_deref()
        .is_some_and(|d| d.contains("Vitamin D")));
}

#[tokio::test]
async fn overlays_include_supplements_but_skip_inferred_starts() {
    let (_db, mut conn) = db().await;
    let supp_id = conn
        .insert(
            "INSERT INTO supplements (domain, source, name, key, active, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params!["supplements", "manual", "Iron", "iron", true, now_local(), now_local()],
        )
        .await
        .expect("supplement");
    conn.execute(
        "INSERT INTO supplement_periods (supplement_id, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        params![supp_id, date(2026, 5, 1), "supplements", "inferred", now_local(), now_local()],
    )
    .await
    .expect("inferred period");

    let overlays = svc::overlays_for(&mut conn, "weight", None, None, true)
        .await
        .expect("overlays");
    assert!(overlays.is_empty());

    conn.execute(
        "INSERT INTO supplement_periods (supplement_id, date, domain, source, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        params![supp_id, date(2026, 5, 2), "supplements", "manual", now_local(), now_local()],
    )
    .await
    .expect("manual period");
    let overlays = svc::overlays_for(&mut conn, "weight", None, None, true)
        .await
        .expect("overlays");
    assert_eq!(overlays.len(), 1);
    assert_eq!(overlays[0]["kind"], "protocol_change");
    assert!(overlays[0]["label"]
        .as_str()
        .expect("label")
        .contains("Iron"));
}

#[tokio::test]
async fn collect_returns_the_feed_payload_and_filters_by_domain() {
    let (_db, mut conn) = db().await;
    let row = svc::create_annotation(
        &mut conn,
        "Поездка",
        date(2026, 6, 1),
        Some(date(2026, 6, 3)),
        "travel",
        "timeline",
        Some("отпуск"),
    )
    .await
    .expect("annotation");

    let view = svc::collect(&mut conn, None, 200).await.expect("collect");
    assert!(view["manual_count"].as_u64().expect("manual") >= 1);
    assert_eq!(
        view["total_count"],
        view["events"].as_array().expect("events").len()
    );
    assert_eq!(view["today"], today_local().to_string());
    assert!(view["domains"]
        .as_array()
        .expect("domains")
        .iter()
        .any(|d| d == "timeline"));
    assert_eq!(
        view["kinds"],
        json!(["life_event", "illness", "travel", "protocol_change", "note"])
    );
    let events = view["events"].as_array().expect("events");
    let found = events
        .iter()
        .find(|e| e["id"] == row.id)
        .expect("annotation event");
    assert_eq!(found["manual"], true);
    assert_eq!(found["dom"], "timeline");
    assert_eq!(found["detail"], "отпуск");

    let timeline_only = svc::collect(&mut conn, Some("timeline"), 200)
        .await
        .expect("collect timeline");
    let events = timeline_only["events"].as_array().expect("events");
    assert!(events.iter().all(|e| e["manual"] == true));
}

#[tokio::test]
async fn list_events_applies_date_range_to_manual_and_derived() {
    let (_db, mut conn) = db().await;
    svc::create_annotation(
        &mut conn,
        "Inside",
        date(2026, 6, 2),
        None,
        "note",
        "timeline",
        None,
    )
    .await
    .expect("inside");
    svc::create_annotation(
        &mut conn,
        "Outside",
        date(2026, 7, 2),
        None,
        "note",
        "timeline",
        None,
    )
    .await
    .expect("outside");
    insert_lab(&mut conn, date(2026, 6, 3), "TSH", "normal").await;
    insert_lab(&mut conn, date(2026, 7, 3), "TSH", "normal").await;

    let events = svc::list_events(
        &mut conn,
        None,
        Some(date(2026, 6, 1)),
        Some(date(2026, 6, 30)),
        200,
    )
    .await
    .expect("events");
    assert!(events.iter().any(|e| e.title == "Inside"));
    assert!(!events.iter().any(|e| e.title == "Outside"));
    assert!(events
        .iter()
        .all(|e| { e.date >= date(2026, 6, 1) && e.date <= date(2026, 6, 30) }));
}

#[tokio::test]
async fn medical_records_appear_as_derived_events() {
    let (_db, mut conn) = db().await;
    for (day, title) in [
        (date(2026, 3, 10), "Осмотр невролога"),
        (date(2026, 5, 1), "МРТ"),
    ] {
        conn.execute(
            "INSERT INTO medical_records (date, kind, title, summary, body, domain, source) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![day, "consultation", title, "Без патологии", "Полный текст", "medical", "manual"],
        )
        .await
        .expect("insert record");
    }
    let only = ["medical".to_string()];
    let events = svc::list_events(
        &mut conn,
        Some(&only),
        Some(date(2026, 3, 1)),
        Some(date(2026, 3, 31)),
        50,
    )
    .await
    .expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].domain, "medical");
    assert!(events[0].title.contains("Осмотр невролога"));
    assert_eq!(events[0].detail.as_deref(), Some("Без патологии"));
    assert!(events[0].ref_.starts_with("medical_record:"));

    let labs = ["labs".to_string()];
    let events = svc::list_events(&mut conn, Some(&labs), None, None, 50)
        .await
        .expect("events");
    assert!(events.is_empty());
}

#[tokio::test]
async fn a_dose_phase_is_an_event_on_its_start_only() {
    let (_db, mut conn) = db().await;
    for (start, end, dose) in [
        (date(2026, 6, 1), Some(date(2026, 6, 20)), 12.5),
        (date(2026, 6, 21), None, 10.0),
    ] {
        conn.execute(
            "INSERT INTO glp1_dose_phases (domain, source, start_date, end_date, drug, dose_mg, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params!["glp1", "manual", start, end, "tirzepatide", dose, now_local(), now_local()],
        )
        .await
        .expect("phase");
    }
    let last_day = date(2026, 6, 20);
    let events = svc::list_events(&mut conn, None, Some(last_day), Some(last_day), 200)
        .await
        .expect("events");
    assert!(events.is_empty(), "{:?}", events.len());
    let switch = date(2026, 6, 21);
    let events = svc::list_events(&mut conn, None, Some(switch), Some(switch), 200)
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    assert!(events[0].title.contains("10"));
}
