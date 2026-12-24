use serde_json::{json, Value};
use vitals_settings::notifications::serialize_notification;

#[test]
fn notification_row_projection_omits_nulls_and_formats_sent_at() {
    let row: vitals_core::db::DbRow = serde_json::from_value(json!({
        "id": 7,
        "sent_at": "2026-07-01 09:30:00",
        "category": "brief",
        "dedupe_key": "brief:2026-07-01",
        "channel": "telegram",
        "external_id": null,
        "payload": {"text": "hi"},
        "domain": "proactive",
        "created_at": "2026-07-01 09:30:00",
        "updated_at": "2026-07-01 09:30:00"
    }))
    .unwrap();
    let out = serialize_notification(&row);
    let obj = out.as_object().unwrap();
    assert_eq!(obj["id"], json!(7));
    assert!(obj["sent_at"]
        .as_str()
        .unwrap()
        .starts_with("2026-07-01T09:30:00"));
    assert_eq!(obj["category"], json!("brief"));
    assert_eq!(obj["dedupe_key"], json!("brief:2026-07-01"));
    assert_eq!(obj["channel"], json!("telegram"));
    assert_eq!(obj["payload"], json!({"text": "hi"}));
    assert!(!obj.contains_key("external_id"));
    assert!(!obj.contains_key("domain"));
    assert!(!obj.contains_key("created_at"));
    assert!(!obj.values().any(Value::is_null));
}
