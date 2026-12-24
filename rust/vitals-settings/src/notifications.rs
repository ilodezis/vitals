//! Shared row projections used by multiple MCP tool handlers.

use serde_json::{Map, Value};
use vitals_core::db::{DbRow, DbRowHelpers};
use vitals_core::timeutils::format_iso;

/// Python `serialize_row` for `notifications`: drops bookkeeping and null
/// fields, formats `sent_at` as a local ISO timestamp.
pub fn serialize_notification(row: &DbRow) -> Value {
    let mut out = Map::new();
    if let Some(id) = row.int("id") {
        out.insert("id".into(), Value::from(id));
    }
    if let Some(sent_at) = row.opt_datetime("sent_at") {
        if let Some(text) = format_iso(Some(sent_at), false, true) {
            out.insert("sent_at".into(), Value::String(text));
        }
    }
    for key in ["category", "dedupe_key", "channel", "external_id"] {
        if let Some(value) = row.opt_str(key) {
            out.insert(key.to_string(), Value::String(value));
        }
    }
    if let Some(payload) = row.opt_json("payload") {
        if !payload.is_null() {
            out.insert("payload".into(), payload);
        }
    }
    Value::Object(out)
}
