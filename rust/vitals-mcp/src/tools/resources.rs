//! MCP resources (`vitals://profile`, `vitals://digest/latest`).

use serde_json::{json, Value};
use std::sync::Arc;
use vitals_runtime::AppState;

use crate::tools::common::resource_error;
use crate::tools::profile;

pub async fn read_resource(uri: &str, state: &Arc<AppState>) -> Result<String, String> {
    match uri {
        "vitals://profile" => {
            let value = profile::get_user_profile(state)
                .await
                .map_err(|e| resource_error("vitals://profile", e))?;
            Ok(serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string()))
        }
        "vitals://digest/latest" => {
            let mut conn = state
                .db
                .acquire()
                .await
                .map_err(|e| resource_error("vitals://digest/latest acquire", e))?;
            let row = vitals_proactive::digest_service::latest_digest(&mut conn, "weekly")
                .await
                .map_err(|e| resource_error("vitals://digest/latest query", e))?;
            let payload: Value = match row {
                None => json!({"error": "No digests yet"}),
                Some(d) => json!({
                    "date": d.date.strftime("%Y-%m-%d").to_string(),
                    "content": d.content,
                    "model": d.model,
                }),
            };
            Ok(serde_json::to_string(&payload).unwrap_or_else(|_| "null".to_string()))
        }
        other => Err(format!("Unknown resource: {other}")),
    }
}
