mod common;

use jiff::ToSpan;
use serde_json::{json, Value};
use vitals_core::db::Conn;
use vitals_core::errors::CoreError;
use vitals_core::timeutils::today_local;
use vitals_therapy::{hrt_catalog, hrt_cycle_service, hrt_template_service};

async fn build_staggered_cycle(conn: &mut Conn) -> vitals_therapy::models::HrtCycle {
    hrt_catalog::sync_catalog(conn).await.unwrap();
    let cycle =
        hrt_cycle_service::add_cycle(conn, "course", today_local(), Some("Cut stack"), None, None)
            .await
            .unwrap();
    hrt_cycle_service::add_cycle_item(
        conn,
        cycle.id,
        "testosterone_enanthate",
        &json!([{"dose": 250, "interval_days": 3.5, "duration_days": 91}]),
        None,
        0,
        None,
    )
    .await
    .unwrap();
    hrt_cycle_service::add_cycle_item(
        conn,
        cycle.id,
        "stanozolol_oral",
        &json!([{"dose": 30, "interval_days": 1, "duration_days": 28}]),
        None,
        28,
        None,
    )
    .await
    .unwrap();
    hrt_cycle_service::list_cycles(conn)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.id == cycle.id)
        .unwrap()
}

async fn template_cycle_id(conn: &mut Conn, id: i64) -> vitals_therapy::models::HrtCycle {
    hrt_cycle_service::list_cycles(conn)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.id == id)
        .unwrap()
}

#[tokio::test]
async fn save_cycle_as_template_snapshots_items() {
    let (_db, mut conn) = common::setup().await;
    let cycle = build_staggered_cycle(&mut conn).await;
    let template =
        hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "Cut v1", None)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(template.name, "Cut v1");
    assert_eq!(template.kind, "course");
    assert_eq!(template.items.len(), 2);
    let winny = template
        .items
        .iter()
        .find(|it| it.compound_key == "stanozolol_oral")
        .unwrap();
    assert_eq!(winny.start_offset_days, 28);
    let test = template
        .items
        .iter()
        .find(|it| it.compound_key == "testosterone_enanthate")
        .unwrap();
    assert_eq!(test.schedule[0]["dose"], 250.0);
}

#[tokio::test]
async fn save_template_requires_name_and_items() {
    let (_db, mut conn) = common::setup().await;
    let cycle = hrt_cycle_service::add_cycle(&mut conn, "course", today_local(), None, None, None)
        .await
        .unwrap();
    assert!(
        hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "   ", None)
            .await
            .is_err()
    );
    let err = hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "Empty", None)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(_)));
}

#[tokio::test]
async fn template_survives_cycle_deletion() {
    let (_db, mut conn) = common::setup().await;
    let cycle = build_staggered_cycle(&mut conn).await;
    let template =
        hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "Keeper", None)
            .await
            .unwrap()
            .unwrap();
    hrt_cycle_service::delete_cycle(&mut conn, cycle.id)
        .await
        .unwrap();
    let kept = hrt_template_service::get_template(&mut conn, template.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.items.len(), 2);
}

#[tokio::test]
async fn create_cycle_from_template_materializes_and_closes_open() {
    let (_db, mut conn) = common::setup().await;
    let cycle = build_staggered_cycle(&mut conn).await;
    let template =
        hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "Cut v1", None)
            .await
            .unwrap()
            .unwrap();
    let start = today_local() + 30.days();
    let new_cycle =
        hrt_template_service::create_cycle_from_template(&mut conn, template.id, start, None)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(new_cycle.kind, "course");
    assert_eq!(new_cycle.start_date, start);
    assert_eq!(new_cycle.name.as_deref(), Some("Cut v1"));
    assert_eq!(new_cycle.items.len(), 2);
    let winny = new_cycle
        .items
        .iter()
        .find(|it| it.compound_key == "stanozolol_oral")
        .unwrap();
    assert_eq!(winny.start_offset_days, 28);
    let test = new_cycle
        .items
        .iter()
        .find(|it| it.compound_key == "testosterone_enanthate")
        .unwrap();
    assert!(test.compound_id.is_some());

    // Applying it a second time auto-closes the previous open cycle.
    let next = hrt_template_service::create_cycle_from_template(
        &mut conn,
        template.id,
        today_local() + 7.days(),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(next.end_date.is_none());
    let closed = template_cycle_id(&mut conn, new_cycle.id).await;
    assert!(closed.end_date.is_some());
}

#[tokio::test]
async fn delete_template_cascades_items() {
    let (_db, mut conn) = common::setup().await;
    let cycle = build_staggered_cycle(&mut conn).await;
    let template = hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "Gone", None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        hrt_template_service::delete_template(&mut conn, template.id)
            .await
            .unwrap()
    );
    assert!(hrt_template_service::get_template(&mut conn, template.id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn export_is_date_free_and_versioned() {
    let (_db, mut conn) = common::setup().await;
    let cycle = build_staggered_cycle(&mut conn).await;
    let template =
        hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "Cut v1", None)
            .await
            .unwrap()
            .unwrap();
    let payload = hrt_template_service::export_template(&template);
    assert_eq!(payload["format"], hrt_template_service::EXPORT_FORMAT);
    assert_eq!(payload["version"], hrt_template_service::EXPORT_VERSION);
    let text = serde_json::to_string(&payload).unwrap();
    assert!(!text.contains("start_date"));
    let keys: Vec<&str> = payload["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["compound_key"].as_str().unwrap())
        .collect();
    assert!(keys.contains(&"testosterone_enanthate"));
    assert!(keys.contains(&"stanozolol_oral"));
    let pretty = hrt_template_service::export_template_json(&template);
    let parsed: Value = serde_json::from_str(&pretty).unwrap();
    assert_eq!(parsed["format"], hrt_template_service::EXPORT_FORMAT);
}

#[tokio::test]
async fn import_round_trip() {
    let (_db, mut conn) = common::setup().await;
    let cycle = build_staggered_cycle(&mut conn).await;
    let template =
        hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "Cut v1", None)
            .await
            .unwrap()
            .unwrap();
    let mut shared: Value =
        serde_json::from_str(&hrt_template_service::export_template_json(&template)).unwrap();
    shared["name"] = json!("Cut v1 (import)");
    let imported = hrt_template_service::import_template(&mut conn, &shared)
        .await
        .unwrap();
    assert_ne!(imported.id, template.id);
    assert_eq!(imported.name, "Cut v1 (import)");
    assert_eq!(imported.kind, "course");
    let winny = imported
        .items
        .iter()
        .find(|it| it.compound_key == "stanozolol_oral")
        .unwrap();
    assert_eq!(winny.start_offset_days, 28);
    let test = imported
        .items
        .iter()
        .find(|it| it.compound_key == "testosterone_enanthate")
        .unwrap();
    assert_eq!(test.schedule[0]["interval_days"], 3.5);
}

#[tokio::test]
async fn import_rejects_garbage_and_wrong_envelope() {
    let (_db, mut conn) = common::setup().await;
    let err = hrt_template_service::import_template(&mut conn, "not json {")
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("JSON")));
    let err = hrt_template_service::import_template(&mut conn, &json!({"format": "other"}))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("format")));
    let err = hrt_template_service::import_template(
        &mut conn,
        &json!({
            "format": hrt_template_service::EXPORT_FORMAT,
            "version": 99,
            "name": "X",
            "kind": "course",
            "items": [{}]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("version")));
}

fn payload(name: &str, kind: &str, items: Value) -> Value {
    json!({
        "format": hrt_template_service::EXPORT_FORMAT,
        "version": 1,
        "name": name,
        "kind": kind,
        "items": items
    })
}

#[tokio::test]
async fn import_rejects_unknown_key_kind_offset_schedule_unit_and_empty_name() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let err = hrt_template_service::import_template(
        &mut conn,
        &payload(
            "Sketchy",
            "course",
            json!([{"compound_key": "not_a_real_compound", "schedule": [{"dose": 10, "interval_days": 1}]}]),
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("not_a_real_compound")));

    let base_item =
        json!({"compound_key": "oxandrolone", "schedule": [{"dose": 10, "interval_days": 1}]});
    let err =
        hrt_template_service::import_template(&mut conn, &payload("X", "yolo", json!([base_item])))
            .await
            .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("kind")));

    let err = hrt_template_service::import_template(
        &mut conn,
        &payload(
            "X",
            "course",
            json!([{"compound_key": "oxandrolone", "start_offset_days": -3,
                    "schedule": [{"dose": 10, "interval_days": 1}]}]),
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("start_offset_days")));

    let err = hrt_template_service::import_template(
        &mut conn,
        &payload(
            "X",
            "course",
            json!([{"compound_key": "oxandrolone", "schedule": [{"dose": -5, "interval_days": 1}]}]),
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("positive")));

    let err = hrt_template_service::import_template(
        &mut conn,
        &payload(
            "X",
            "course",
            json!([{"compound_key": "oxandrolone", "unit": "pills",
                    "schedule": [{"dose": 20, "interval_days": 1}]}]),
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("unit")));

    let err = hrt_template_service::import_template(
        &mut conn,
        &payload("   ", "course", json!([base_item])),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("name")));

    let err = hrt_template_service::import_template(
        &mut conn,
        &payload("TooMany", "course", json!(vec![base_item; 51])),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("too many")));
}

#[tokio::test]
async fn import_normalizes_schedule_via_validator() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let imported = hrt_template_service::import_template(
        &mut conn,
        &payload(
            "Clean",
            "pct",
            json!([{
                "compound_key": "tamoxifen",
                "schedule": [{"dose": 20, "interval_days": 1, "duration_days": 14, "evil": "<script>"}]
            }]),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        imported.items[0].schedule,
        json!([{"dose": 20.0, "interval_days": 1.0, "duration_days": 14}])
    );
}

#[tokio::test]
async fn import_notes_dedup_and_name_clash() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let mut noted = payload(
        "Noted",
        "course",
        json!([{
            "compound_key": "oxandrolone",
            "schedule": [{"dose": 20, "interval_days": 1}],
            "note": "item-level note"
        }]),
    );
    noted["note"] = json!("template-level note");
    let imported = hrt_template_service::import_template(&mut conn, &noted)
        .await
        .unwrap();
    assert_eq!(imported.note.as_deref(), Some("template-level note"));
    assert_eq!(imported.items[0].note.as_deref(), Some("item-level note"));

    let err = hrt_template_service::import_template(&mut conn, &noted)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("already imported")));

    let other = payload(
        "Noted",
        "course",
        json!([{"compound_key": "oxandrolone", "schedule": [{"dose": 40, "interval_days": 1}]}]),
    );
    let numbered = hrt_template_service::import_template(&mut conn, &other)
        .await
        .unwrap();
    assert_eq!(numbered.name, "Noted (2)");
}

#[tokio::test]
async fn import_from_json_string() {
    let (_db, mut conn) = common::setup().await;
    hrt_catalog::sync_catalog(&mut conn).await.unwrap();
    let text = serde_json::to_string(&payload(
        "Stringy",
        "course",
        json!([{"compound_key": "oxandrolone", "schedule": [{"dose": 20, "interval_days": 1}]}]),
    ))
    .unwrap();
    let imported = hrt_template_service::import_template(&mut conn, text.as_str())
        .await
        .unwrap();
    assert_eq!(imported.name, "Stringy");
}

#[tokio::test]
async fn create_from_template_same_day_supersedes() {
    let (_db, mut conn) = common::setup().await;
    let cycle = build_staggered_cycle(&mut conn).await;
    let template =
        hrt_template_service::save_cycle_as_template(&mut conn, cycle.id, "Same day", None)
            .await
            .unwrap()
            .unwrap();
    let new_cycle = hrt_template_service::create_cycle_from_template(
        &mut conn,
        template.id,
        cycle.start_date,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let active = hrt_cycle_service::active_cycle(&mut conn, Some(cycle.start_date))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.id, new_cycle.id);
    let old = template_cycle_id(&mut conn, cycle.id).await;
    assert_eq!(old.end_date, Some(cycle.start_date));
}
