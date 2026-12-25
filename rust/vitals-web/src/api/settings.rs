//! `/api/v1/settings` routes (ported from `web/api/settings.py`).
//!
//! All reads and writes for configuration, credentials, integrations, modules,
//! proactive schedules, and data portability. Secrets never leave in GET or
//! mutation responses: only `*_set` booleans and the non-secret identifiers are
//! returned.

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::Router;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Seek;
use std::path::{Path as FsPath, PathBuf};

use std::sync::{Arc, OnceLock};
use vitals_core::config::PASSKEY_CEREMONY_COOKIE;
use vitals_core::i18n;
use vitals_core::timeutils::today_local;
use vitals_core::CoreError;
use vitals_runtime::AppState;
use vitals_security::passkey_service::{self, PasskeyError};
use vitals_security::passwords;
use vitals_security::twofa_service;
use vitals_settings::modules_service::{self, ModuleToggleError};
use vitals_settings::weight_phase::{self, WeightPhase};
use vitals_settings::{language_service, prefs, profile_store};

use crate::api_errors;
use crate::auth::{self, Authed};
use crate::http_util::{self, get_cookie, json, json_ok, parse_json_object};

const SENTINEL: &str = "••••••••";

const PROFILE_KEYS: &[(&str, &str, &str)] = &[
    ("VITALS_HEIGHT_CM", "height_cm", "190"),
    ("VITALS_SEX", "sex", "male"),
    ("VITALS_USER_AGE", "user_age", "18"),
    ("VITALS_TIMEZONE", "timezone", "Europe/Chisinau"),
    ("VITALS_USER_PROGRAM", "user_program", ""),
    ("VITALS_USER_GOALS", "user_goals", ""),
];

const NUTRITION_KEYS: &[(&str, &str, &str)] = &[
    (
        "VITALS_NUTRITION_PROTEIN_TARGET_G",
        "nutrition_protein_target_g",
        "150",
    ),
    (
        "VITALS_NUTRITION_CALORIES_MIN",
        "nutrition_calories_min",
        "1300",
    ),
    (
        "VITALS_NUTRITION_CALORIES_MAX",
        "nutrition_calories_max",
        "1700",
    ),
];

// ── Small helpers ────────────────────────────────────────────────────────────

fn save_response() -> Response {
    json_ok(&json!({"saved": true, "adjusted": null, "message": null}))
}

fn save_adjusted_response(adjusted: bool) -> Response {
    json_ok(&json!({"saved": true, "adjusted": adjusted, "message": null}))
}

/// Reload the scheduler after a settings change that affects it. A reload
/// failure must never look like a clean save: log it and return 500 JSON so
/// the client knows the new config is stored but the running schedule is stale.
async fn reload_scheduler_or_error(state: &AppState) -> Result<(), Response> {
    match state.reload_scheduler().await {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::error!("scheduler reload failed after settings change: {e}");
            Err(json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "detail": format!("Settings were saved, but scheduler reload failed: {e}"),
                    "error": "scheduler_reload_failed",
                }),
            ))
        }
    }
}

fn detail_error(status: StatusCode, detail: &str) -> Response {
    json(status, &json!({"detail": detail}))
}

fn validation_error(loc: &[&str], msg: &str, kind: &str) -> Response {
    json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": [{"type": kind, "loc": loc, "msg": msg}]}),
    )
}

fn naive_datetime_iso(dt: jiff::civil::DateTime) -> String {
    super::common::iso_naive(dt)
}

fn core_error(err: CoreError) -> Response {
    api_errors::map_core_error(err)
}

fn field_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(validation_error(
            &["body", key],
            "Input should be a valid string",
            "string_type",
        )),
    }
}

fn required_string(map: &Map<String, Value>, key: &str) -> Result<String, Response> {
    match map.get(key) {
        None => Err(validation_error(
            &["body", key],
            "Field required",
            "missing",
        )),
        Some(Value::Null) => Err(validation_error(
            &["body", key],
            "Input should be a valid string",
            "string_type",
        )),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(validation_error(
            &["body", key],
            "Input should be a valid string",
            "string_type",
        )),
    }
}

fn required_bool(map: &Map<String, Value>, key: &str) -> Result<bool, Response> {
    match map.get(key) {
        None => Err(validation_error(
            &["body", key],
            "Field required",
            "missing",
        )),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(validation_error(
            &["body", key],
            "Input should be a valid boolean",
            "bool_type",
        )),
    }
}

fn optional_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(validation_error(
            &["body", key],
            "Input should be a valid boolean",
            "bool_type",
        )),
    }
}

fn optional_i64(map: &Map<String, Value>, key: &str) -> Result<Option<i64>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(n.as_i64()),
        Some(_) => Err(validation_error(
            &["body", key],
            "Input should be a valid integer",
            "int_type",
        )),
    }
}

fn optional_str_list(map: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    _ => {
                        return Err(validation_error(
                            &["body", key],
                            "Input should be a valid string",
                            "string_type",
                        ))
                    }
                }
            }
            Ok(Some(out))
        }
        Some(_) => Err(validation_error(
            &["body", key],
            "Input should be a valid list",
            "list_type",
        )),
    }
}

async fn user_rate_limit(
    state: &AppState,
    username: &str,
    bucket: &str,
    limit: i64,
    window: u64,
) -> Result<(), Response> {
    auth::check_user_rate(state, username, bucket, limit, window).await
}

fn origin_for_rp(state: &AppState) -> String {
    let live_cfg = crate::effective_web_config(state);
    if !live_cfg.public_origin.trim().is_empty() {
        live_cfg.public_origin
    } else {
        state.web_config.public_origin.clone()
    }
}

fn passkey_rp(state: &AppState) -> Option<passkey_service::RelyingParty> {
    let origin = origin_for_rp(state);
    passkey_service::relying_party(Some(&origin))
}

fn is_sentinel(value: &str) -> bool {
    value.trim() == SENTINEL
}

// ── .env writer (web/services/env_writer.py) ───────────────────────────────

fn env_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

fn env_file_path() -> PathBuf {
    match std::env::var("VITALS_ENV_FILE") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(".env"),
    }
}

fn read_env_file_if_exists(path: &FsPath) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn read_env_map() -> Result<HashMap<String, String>, String> {
    let path = env_file_path();
    let text = read_env_file_if_exists(&path)?;
    let mut map = HashMap::new();
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.starts_with('#') || !stripped.contains('=') {
            continue;
        }
        if let Some((k, v)) = stripped.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    Ok(map)
}

async fn read_env_map_async() -> Result<HashMap<String, String>, String> {
    tokio::task::spawn_blocking(read_env_map)
        .await
        .map_err(|e| format!("env read task failed: {e}"))?
}

async fn env_write_keys_async(updates: Vec<(String, String)>) -> Result<(), String> {
    tokio::task::spawn_blocking(move || env_write_keys(&updates))
        .await
        .map_err(|e| format!("env write task failed: {e}"))?
}

fn internal_settings_error(context: &str, err: impl std::fmt::Display) -> Response {
    tracing::error!("{context}: {err}");
    http_util::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({"error": "internal_error", "detail": "Internal Server Error"}),
    )
}

#[allow(dead_code)]
fn env_read_key(key: &str) -> Result<String, String> {
    Ok(read_env_map()?.remove(key).unwrap_or_default())
}

/// Write a temp `.env` copy with owner-only permissions on Unix (the file
/// holds secrets: password hash, API keys, tokens).
fn write_env_tmp(tmp: &FsPath, content: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(tmp)?;
        // `mode` only applies when creating; fix an existing temp file too.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(content.as_bytes())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(tmp, content)
    }
}

/// Ensure the final `.env` is owner-read/write only on Unix.
fn enforce_env_permissions(path: &FsPath) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_mode(0o600);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn env_write_keys(updates: &[(String, String)]) -> Result<(), String> {
    for (key, value) in updates {
        if value.contains('\n') || value.contains('\r') {
            return Err(format!("Value for {key:?} contains a newline character"));
        }
    }
    let path = env_file_path();
    let _guard = env_lock().lock().unwrap_or_else(|e| e.into_inner());
    let existing = read_env_file_if_exists(&path)?;
    let mut lines: Vec<String> = existing
        .split_inclusive('\n')
        .map(ToString::to_string)
        .collect();
    if !existing.is_empty() && lines.is_empty() {
        lines.push(existing.clone());
    }
    let mut remaining: Vec<(String, String)> = updates.to_vec();
    let mut new_lines: Vec<String> = Vec::new();
    for line in lines {
        let stripped = line.trim();
        if !stripped.starts_with('#') && stripped.contains('=') {
            let (k, _) = stripped.split_once('=').unwrap_or(("", ""));
            let key = k.trim().to_string();
            if let Some(pos) = remaining.iter().position(|(rk, _)| *rk == key) {
                let (_, value) = remaining.remove(pos);
                let nl = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
                new_lines.push(format!("{key}={value}{nl}"));
                continue;
            }
        }
        new_lines.push(line);
    }
    for (key, value) in remaining {
        new_lines.push(format!("{key}={value}\n"));
    }
    let content: String = new_lines.concat();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let tmp = PathBuf::from(format!("{}.tmp", path.to_string_lossy()));
    write_env_tmp(&tmp, &content).map_err(|e| e.to_string())?;
    if let Err(rename_err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "atomic rename of env file failed ({}): {rename_err}",
            path.display()
        ));
    }
    enforce_env_permissions(&path);
    Ok(())
}

#[allow(dead_code)]
fn env_write_map(updates: &[(&str, String)]) -> Result<(), String> {
    let owned: Vec<(String, String)> = updates
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    env_write_keys(&owned)
}

#[allow(dead_code)]
fn garmin_credentials() -> Result<(String, String), String> {
    let map = read_env_map()?;
    Ok((
        map.get("VITALS_GARMIN_EMAIL")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        map.get("VITALS_GARMIN_PASSWORD")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    ))
}

async fn garmin_credentials_async() -> Result<(String, String), String> {
    tokio::task::spawn_blocking(garmin_credentials)
        .await
        .map_err(|e| format!("env read task failed: {e}"))?
}

fn activate_garmin_credentials(email: &str, password: &str) {
    vitals_core::runtime_settings::set_env("VITALS_GARMIN_EMAIL", email);
    vitals_core::runtime_settings::set_env("VITALS_GARMIN_PASSWORD", password);
}

// ── Week template helper (vitals_proactive::day_plan) ───────────────────────

// ── Router ───────────────────────────────────────────────────────────────────

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/settings", get(read_settings))
        .route("/settings/profile", post(update_profile))
        .route("/settings/nutrition", post(update_nutrition_goals))
        .route("/settings/weight-phase", post(update_weight_phase))
        .route("/settings/language", post(update_language))
        .route("/settings/modules", post(toggle_module))
        .route("/settings/ai", post(update_ai))
        .route("/settings/hevy", post(update_hevy))
        .route("/settings/garmin", post(update_garmin))
        .route("/settings/garmin/weight-toggle", post(toggle_garmin_weight))
        .route("/settings/garmin/weight/send-now", post(send_garmin_weight))
        .route("/settings/mcp", post(update_mcp))
        .route("/settings/password", post(update_password))
        .route("/settings/2fa/start", post(start_twofa))
        .route("/settings/2fa/enable", post(enable_twofa))
        .route("/settings/2fa/disable", post(disable_twofa))
        .route(
            "/settings/passkeys/register/options",
            post(start_passkey_registration),
        )
        .route(
            "/settings/passkeys/register/verify",
            post(finish_passkey_registration),
        )
        .route("/settings/passkeys/{passkey_id}", delete(delete_passkey))
        .route("/settings/proactive", post(update_proactive))
        .route("/settings/export", get(export_backup))
        .route("/settings/export-llm", get(export_llm))
        .route(
            "/settings/import",
            // axum stops a body at 2 MB by default, less than a year of data.
            post(import_backup).layer(DefaultBodyLimit::max(MAX_BACKUP_BYTES + 1024 * 1024)),
        )
        .route("/settings/restart", post(restart))
}

// ── GET /settings ────────────────────────────────────────────────────────────

async fn read_settings(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
) -> Response {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    let twofa = match twofa_service::get_state(&mut conn).await {
        Ok(s) => s,
        Err(e) => return core_error(e),
    };
    let proactive = match prefs::get_prefs(&mut conn).await {
        Ok(p) => p,
        Err(e) => return core_error(e),
    };
    let week_template = match vitals_proactive::day_plan::get_week_template(&mut conn).await {
        Ok(t) => t,
        Err(e) => return core_error(e),
    };
    let breaker = vitals_integrations::login_breaker_state(Some(&state.redis)).await;
    let garmin_status = match vitals_garmin::garmin_weight_service::get_status(&mut conn).await {
        Ok(s) => s,
        Err(e) => return core_error(e),
    };
    let env_map = match read_env_map_async().await {
        Ok(m) => m,
        Err(e) => return internal_settings_error("read env file", e),
    };
    let env_get = |key: &str| env_map.get(key).cloned().unwrap_or_default();
    let garmin_email = env_get("VITALS_GARMIN_EMAIL").trim().to_string();
    let garmin_pwd = env_get("VITALS_GARMIN_PASSWORD").trim().to_string();

    let enabled_modules = modules_service::get_enabled_modules(&mut conn, Some(&state.redis)).await;
    let profile = match profile_store::read_profile(&mut conn).await {
        Ok(p) => p,
        Err(e) => return core_error(e),
    };
    let nutrition = match profile_store::read_nutrition_goals(&mut conn).await {
        Ok(p) => p,
        Err(e) => return core_error(e),
    };
    let phase = match weight_phase::get(&mut conn).await {
        Ok(p) => p,
        Err(e) => return core_error(e),
    };
    let lang_code = language_service::get_language(&mut conn, Some(&state.redis)).await;

    let profile_json = profile_object(&profile);
    let nutrition_json = nutrition_object(&nutrition);

    let modules_json = json!({
        "enabled_modules": enabled_modules,
        "registry": modules_service::module_registry_payload(),
    });

    let ai_key = env_get("VITALS_OPENROUTER_API_KEY");
    let ai = json!({
        "openrouter_api_key_set": !ai_key.is_empty(),
        "openrouter_base_url": nonempty_or(env_get("VITALS_OPENROUTER_BASE_URL"), "https://openrouter.ai/api/v1"),
        "llm_model_digest": nonempty_or(env_get("VITALS_LLM_MODEL_DIGEST"), "anthropic/claude-sonnet-4.6"),
        "llm_model_parser": nonempty_or(env_get("VITALS_LLM_MODEL_PARSER"), "anthropic/claude-haiku-5.5"),
        "llm_model_brief": env_get("VITALS_LLM_MODEL_BRIEF"),
    });
    let hevy = json!({"hevy_api_key_set": !env_get("VITALS_HEVY_API_KEY").is_empty()});
    let mcp = json!({
        "mcp_client_id": nonempty_or(env_get("VITALS_MCP_CLIENT_ID"), "vitals-claude-connector"),
        "mcp_client_secret_set": !env_get("VITALS_MCP_CLIENT_SECRET").is_empty(),
    });

    let status_json = json!({
        "enabled": garmin_status.enabled,
        "status": garmin_status.status,
        "date": garmin_status.date.map(|d| d.strftime("%Y-%m-%d").to_string()),
        "weight_kg": garmin_status.weight_kg,
        "exported_at": garmin_status.exported_at.map(naive_datetime_iso),
        "next_attempt_at": garmin_status.next_attempt_at.map(naive_datetime_iso),
        "last_error": garmin_status.last_error,
    });
    let garmin = json!({
        "garmin_email": garmin_email,
        "garmin_password_set": !garmin_pwd.is_empty(),
        "garmin_credentials_configured": !garmin_email.is_empty() && !garmin_pwd.is_empty(),
        "garmin_weight_export_enabled": garmin_status.enabled,
        "garmin_weight_status": status_json,
        "breaker": {"used": breaker.used, "max": breaker.max, "paused": breaker.paused},
    });

    let passkeys = match passkey_service::list_passkeys(&mut conn).await {
        Ok(p) => p,
        Err(e) => return passkey_error_response(e),
    };
    let passkey_handle = match passkey_service::peek_user_handle(&mut conn).await {
        Ok(h) => h,
        Err(e) => return passkey_error_response(e),
    };
    let rp = passkey_rp(&state);
    let passkey_items: Vec<Value> = passkeys
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "credential_id": passkey_service::credential_id_text(p),
                "backed_up": p.backed_up,
                "created_at": p
                    .created_at
                    .map(naive_datetime_iso)
                    .unwrap_or_default(),
                "last_used_at": p.last_used_at.map(naive_datetime_iso),
            })
        })
        .collect();
    let security = json!({
        "twofa_enabled": twofa.enabled(),
        "twofa_pending": twofa.pending(),
        "passkeys_available": rp.is_some(),
        "passkey_rp_id": rp.as_ref().map(|r| r.rp_id.clone()),
        "passkey_user_id": passkey_handle.as_ref().filter(|h| !h.is_empty()).map(|h| passkey_service::user_handle_text(h)),
        "passkeys": passkey_items,
    });

    let proactive_json = proactive_object(&proactive, week_template);

    json_ok(&json!({
        "username": username,
        "profile": profile_json,
        "nutrition_goals": nutrition_json,
        "weight_phase": phase.to_json(),
        "language": {"language": lang_code},
        "modules": modules_json,
        "ai": ai,
        "hevy": hevy,
        "garmin": garmin,
        "mcp": mcp,
        "security": security,
        "proactive": proactive_json,
    }))
}

fn nonempty_or(value: String, default: &str) -> String {
    if value.is_empty() {
        default.to_string()
    } else {
        value
    }
}

fn profile_object(profile: &BTreeMap<String, String>) -> Value {
    let mut map = Map::new();
    for (_, field, default) in PROFILE_KEYS {
        map.insert(
            (*field).to_string(),
            Value::String(
                profile
                    .get(*field)
                    .cloned()
                    .unwrap_or_else(|| (*default).to_string()),
            ),
        );
    }
    Value::Object(map)
}

fn nutrition_object(goals: &BTreeMap<String, String>) -> Value {
    let mut map = Map::new();
    for (_, field, default) in NUTRITION_KEYS {
        map.insert(
            (*field).to_string(),
            Value::String(
                goals
                    .get(*field)
                    .cloned()
                    .unwrap_or_else(|| (*default).to_string()),
            ),
        );
    }
    Value::Object(map)
}

fn proactive_object(prefs: &Value, week_template: Value) -> Value {
    let d = prefs::defaults();
    let get = |key: &str| -> Value {
        prefs
            .get(key)
            .cloned()
            .unwrap_or_else(|| d.get(key).cloned().unwrap_or(Value::Null))
    };
    json!({
        "brief_time": get("brief_time"),
        "evening_time": get("evening_time"),
        "skincare_morning_time": get("skincare_morning_time"),
        "skincare_evening_time": get("skincare_evening_time"),
        "day_end": get("day_end"),
        "quiet_start": get("quiet_start"),
        "quiet_end": get("quiet_end"),
        "daily_budget": get("daily_budget"),
        "garmin_sync_hours": get("garmin_sync_hours"),
        "garmin_weight_export_minutes": get("garmin_weight_export_minutes"),
        "garmin_weight_max_age_days": get("garmin_weight_max_age_days"),
        "pulse_seconds": get("pulse_seconds"),
        "pulse_start_hour": get("pulse_start_hour"),
        "pulse_end_hour": get("pulse_end_hour"),
        "nudges": get("nudges"),
        "week_template": week_template,
        "weekly_digest_enabled": get("weekly_digest_enabled"),
        "bot_enabled": get("bot_enabled"),
    })
}

fn passkey_error_response(err: PasskeyError) -> Response {
    if err.is_internal() {
        tracing::error!("passkey internal error: {err}");
        http_util::internal_error("Internal Server Error")
    } else {
        api_errors::invalid(err.to_string()).0
    }
}

// ── Profile / nutrition / language ──────────────────────────────────────────

async fn update_profile(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let update = match (
        field_string(&map, "height_cm"),
        field_string(&map, "sex"),
        field_string(&map, "user_age"),
        field_string(&map, "timezone"),
        field_string(&map, "user_program"),
        field_string(&map, "user_goals"),
    ) {
        (Ok(height_cm), Ok(sex), Ok(user_age), Ok(timezone), Ok(user_program), Ok(user_goals)) => {
            profile_store::ProfileUpdate {
                height_cm,
                sex,
                user_age,
                timezone,
                user_program,
                user_goals,
            }
        }
        (a, b, c, d, e, f) => {
            for r in [a, b, c, d, e, f] {
                if let Err(resp) = r {
                    return resp;
                }
            }
            return save_response();
        }
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    let written = match profile_store::apply_profile(&mut conn, &update).await {
        Ok(w) => w,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    if written.contains_key("VITALS_TIMEZONE") {
        if let Err(resp) = reload_scheduler_or_error(&state).await {
            return resp;
        }
    }
    save_response()
}

async fn update_nutrition_goals(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let (a, b, c) = (
        field_string(&map, "nutrition_protein_target_g"),
        field_string(&map, "nutrition_calories_min"),
        field_string(&map, "nutrition_calories_max"),
    );
    let update = match (a, b, c) {
        (
            Ok(nutrition_protein_target_g),
            Ok(nutrition_calories_min),
            Ok(nutrition_calories_max),
        ) => profile_store::NutritionGoalsUpdate {
            nutrition_protein_target_g,
            nutrition_calories_min,
            nutrition_calories_max,
        },
        (a, b, c) => {
            for r in [a, b, c] {
                if let Err(resp) = r {
                    return resp;
                }
            }
            return save_response();
        }
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    if let Err(e) = profile_store::apply_nutrition_goals(&mut conn, &update).await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    save_response()
}

async fn update_weight_phase(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let mode = match required_string(&map, "mode") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let kg = |key: &str| map.get(key).and_then(Value::as_f64);
    let phase = match WeightPhase::new(&mode, kg("min_kg"), kg("max_kg")) {
        Ok(p) => p,
        Err(e) => return core_error(e),
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    if let Err(e) = vitals_therapy::glp1_service::change_weight_phase(&mut conn, &phase).await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    save_response()
}

async fn update_language(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let language = match required_string(&map, "language") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    if let Err(e) = language_service::set_language(&mut conn, &language, Some(&state.redis)).await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    save_response()
}

async fn toggle_module(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "settings_modules", 30, 60).await {
        return resp;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let module = match required_string(&map, "module") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let enabled = match required_bool(&map, "enabled") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    match modules_service::set_module_enabled(&mut conn, Some(&state.redis), &module, enabled).await
    {
        Ok(_) => {}
        Err(ModuleToggleError::UnknownModule(m)) => {
            let _ = conn.rollback().await;
            return detail_error(StatusCode::BAD_REQUEST, &format!("unknown module '{m}'"));
        }
        Err(ModuleToggleError::CoreModule(m)) => {
            let _ = conn.rollback().await;
            return detail_error(
                StatusCode::BAD_REQUEST,
                &format!("module '{m}' is core and cannot be disabled"),
            );
        }
        Err(ModuleToggleError::Db(e)) => {
            let _ = conn.rollback().await;
            return core_error(e);
        }
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    if let Err(resp) = reload_scheduler_or_error(&state).await {
        return resp;
    }
    save_response()
}

// ── Env-backed integrations ─────────────────────────────────────────────────

fn is_disallowed_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || (o[0] == 192 && o[1] == 0 && o[2] == 2)
                || (o[0] == 198 && o[1] == 51 && o[2] == 100)
                || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(mapped));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link local
                || (seg[0] & 0xffc0) == 0xfec0 // site local (deprecated)
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // documentation
        }
    }
}

fn is_local_hostname(domain: &str) -> bool {
    domain == "localhost"
        || domain.ends_with(".localhost")
        || domain.ends_with(".local")
        || domain.ends_with(".internal")
        || domain == "metadata.google.internal"
}

fn openrouter_allowed_hosts() -> Vec<String> {
    let mut allowed = vec!["openrouter.ai".to_string()];
    if let Some(raw) = vitals_core::runtime_settings::env("VITALS_OPENROUTER_ALLOWED_HOSTS") {
        for entry in raw.split(',') {
            let entry = entry.trim().trim_end_matches('.').to_ascii_lowercase();
            if !entry.is_empty() {
                allowed.push(entry);
            }
        }
    }
    allowed
}

fn openrouter_host_allowed(host: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|entry| {
        let suffix = entry.strip_prefix("*.").unwrap_or(entry.as_str());
        let suffix = suffix.trim_start_matches('.');
        !suffix.is_empty() && (host == suffix || host.ends_with(&format!(".{suffix}")))
    })
}

/// Validate an operator-supplied OpenRouter-compatible base URL before it is
/// persisted and later used with `Authorization: Bearer <OPENROUTER_API_KEY>`.
///
/// Only HTTPS, no embedded credentials, no local/private/link-local/metadata
/// addresses, and the host must be `openrouter.ai` (or a subdomain) unless it
/// is explicitly listed in `VITALS_OPENROUTER_ALLOWED_HOSTS`.
fn validate_openrouter_base_url(raw: &str) -> Result<(), String> {
    if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(
            "openrouter_base_url must not contain whitespace or control characters".to_string(),
        );
    }
    let parsed = url::Url::parse(raw)
        .map_err(|_| "openrouter_base_url must be a valid absolute URL".to_string())?;
    if parsed.scheme() != "https" {
        return Err("openrouter_base_url must use https://".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("openrouter_base_url must not include userinfo (user:pass@host)".to_string());
    }
    let host = match parsed.host() {
        Some(url::Host::Ipv4(v4)) => {
            let ip = std::net::IpAddr::V4(v4);
            if is_disallowed_ip(ip) {
                return Err(
                    "openrouter_base_url must not point to a private, loopback, link-local or reserved IP address"
                        .to_string(),
                );
            }
            ip.to_string()
        }
        Some(url::Host::Ipv6(v6)) => {
            let ip = std::net::IpAddr::V6(v6);
            if is_disallowed_ip(ip) {
                return Err(
                    "openrouter_base_url must not point to a private, loopback, link-local or reserved IP address"
                        .to_string(),
                );
            }
            ip.to_string()
        }
        Some(url::Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            if domain.is_empty() {
                return Err("openrouter_base_url has an empty host".to_string());
            }
            if is_local_hostname(&domain) {
                return Err(
                    "openrouter_base_url must not point to localhost, .local or internal hostnames"
                        .to_string(),
                );
            }
            domain
        }
        None => return Err("openrouter_base_url must include a host".to_string()),
    };
    let allowed = openrouter_allowed_hosts();
    if !openrouter_host_allowed(&host, &allowed) {
        return Err(format!(
            "host '{host}' is not allowed; use openrouter.ai or add it to VITALS_OPENROUTER_ALLOWED_HOSTS"
        ));
    }
    Ok(())
}

async fn update_ai(
    State(_state): State<Arc<AppState>>,
    _auth: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let fields = [
        ("openrouter_api_key", "VITALS_OPENROUTER_API_KEY", true),
        ("openrouter_base_url", "VITALS_OPENROUTER_BASE_URL", false),
        ("llm_model_digest", "VITALS_LLM_MODEL_DIGEST", false),
        ("llm_model_parser", "VITALS_LLM_MODEL_PARSER", false),
        ("llm_model_brief", "VITALS_LLM_MODEL_BRIEF", false),
    ];
    let mut updates: Vec<(String, String)> = Vec::new();
    for (field, env_key, secret) in fields {
        let value = match field_string(&map, field) {
            Ok(v) => v,
            Err(r) => return r,
        };
        if let Some(raw) = value {
            let trimmed = raw.trim();
            if secret {
                if !trimmed.is_empty() && !is_sentinel(trimmed) {
                    updates.push((env_key.to_string(), trimmed.to_string()));
                }
            } else {
                if field == "openrouter_base_url" && !trimmed.is_empty() {
                    if let Err(msg) = validate_openrouter_base_url(trimmed) {
                        return validation_error(
                            &["body", "openrouter_base_url"],
                            &msg,
                            "value_error",
                        );
                    }
                }
                updates.push((env_key.to_string(), trimmed.to_string()));
            }
        }
    }
    if let Err(e) = env_write_keys_async(updates.clone()).await {
        return internal_settings_error("update ai env", e);
    }
    // Live at once via in-memory runtime overlay without mutating process env.
    for (k, v) in &updates {
        vitals_core::runtime_settings::set_env(k, v);
    }
    save_response()
}

async fn update_hevy(
    State(_state): State<Arc<AppState>>,
    _auth: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let mut updates: Vec<(String, String)> = Vec::new();
    match field_string(&map, "hevy_api_key") {
        Ok(Some(raw)) => {
            let key = raw.trim();
            if !key.is_empty() && !is_sentinel(key) {
                updates.push(("VITALS_HEVY_API_KEY".to_string(), key.to_string()));
            }
        }
        Ok(None) => {}
        Err(r) => return r,
    }
    if let Err(e) = env_write_keys_async(updates.clone()).await {
        return internal_settings_error("update hevy env", e);
    }
    for (k, v) in &updates {
        vitals_core::runtime_settings::set_env(k, v);
    }
    save_response()
}

async fn update_garmin(
    State(_state): State<Arc<AppState>>,
    _auth: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let submitted_email = match field_string(&map, "garmin_email") {
        Ok(v) => v.unwrap_or_default().trim().to_string(),
        Err(r) => return r,
    };
    let submitted_password = match field_string(&map, "garmin_password") {
        Ok(v) => v.unwrap_or_default().trim().to_string(),
        Err(r) => return r,
    };
    let (stored_email, stored_password) = match garmin_credentials_async().await {
        Ok(creds) => creds,
        Err(e) => return internal_settings_error("read garmin credentials", e),
    };
    let effective_email = if submitted_email.is_empty() {
        stored_email
    } else {
        submitted_email.clone()
    };
    let effective_password = if !submitted_password.is_empty() && !is_sentinel(&submitted_password)
    {
        submitted_password.clone()
    } else {
        stored_password
    };
    let mut updates: Vec<(String, String)> = Vec::new();
    if !submitted_email.is_empty() {
        updates.push(("VITALS_GARMIN_EMAIL".to_string(), submitted_email));
    }
    if !submitted_password.is_empty() && !is_sentinel(&submitted_password) {
        updates.push(("VITALS_GARMIN_PASSWORD".to_string(), submitted_password));
    }
    if let Err(e) = env_write_keys_async(updates).await {
        return internal_settings_error("update garmin env", e);
    }
    activate_garmin_credentials(&effective_email, &effective_password);
    save_response()
}

async fn toggle_garmin_weight(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "garmin_weight_toggle", 20, 60).await {
        return resp;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let enabled = match required_bool(&map, "enabled") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (email, password) = match garmin_credentials_async().await {
        Ok(creds) => creds,
        Err(e) => return internal_settings_error("read garmin credentials", e),
    };
    if enabled && (email.is_empty() || password.is_empty()) {
        return detail_error(StatusCode::BAD_REQUEST, "credentials_required");
    }
    if enabled {
        activate_garmin_credentials(&email, &password);
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    if let Err(e) =
        vitals_garmin::garmin_weight_service::set_enabled(&mut conn, enabled, None).await
    {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    save_response()
}

async fn send_garmin_weight(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "garmin_weight_send_now", 6, 3600).await {
        return resp;
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    let cfg = state.config();
    let client = vitals_integrations::GarminClient::from_config(&cfg, Some(state.redis.clone()));
    // Do not wrap the external Garmin HTTP call in an explicit BEGIN transaction.
    let result =
        vitals_garmin::garmin_weight_service::send_now(&mut conn, Some(&state.redis), &client)
            .await;
    let status = match result {
        Ok(res) => {
            if let Err(e) = conn.commit().await {
                return core_error(e);
            }
            if res.status.is_empty() {
                "done".to_string()
            } else {
                res.status
            }
        }
        Err(e) => {
            let _ = conn.rollback().await;
            tracing::error!("Could not run Garmin weight reconciliation: {e}");
            "error".to_string()
        }
    };
    json_ok(&json!({"status": status}))
}

async fn update_mcp(
    State(_state): State<Arc<AppState>>,
    _auth: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let mut updates: Vec<(String, String)> = Vec::new();
    let client_id = match field_string(&map, "mcp_client_id") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(raw) = client_id {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            updates.push(("VITALS_MCP_CLIENT_ID".to_string(), trimmed.to_string()));
        }
    }
    let secret = match field_string(&map, "mcp_client_secret") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(raw) = secret {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !is_sentinel(trimmed) {
            updates.push(("VITALS_MCP_CLIENT_SECRET".to_string(), trimmed.to_string()));
        }
    }
    // Rotating the client secret invalidates previously issued MCP tokens
    // immediately via a strict `issued_at > revoked_before` check.
    if updates
        .iter()
        .any(|(key, _)| key == "VITALS_MCP_CLIENT_SECRET")
    {
        updates.push((
            "VITALS_MCP_TOKENS_REVOKED_BEFORE".to_string(),
            vitals_security::unix_now().to_string(),
        ));
    }
    if let Err(e) = env_write_keys_async(updates.clone()).await {
        return internal_settings_error("update mcp env", e);
    }
    for (k, v) in &updates {
        vitals_core::runtime_settings::set_env(k, v);
    }
    save_response()
}

async fn update_password(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "password_change", 10, 300).await {
        return resp;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let old_password = match required_string(&map, "old_password") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let new_password = match required_string(&map, "new_password") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let new_password_confirm = match required_string(&map, "new_password_confirm") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let live_cfg = crate::effective_web_config(&state);
    let current_hash = live_cfg.auth_password_hash.clone();
    if !passwords::verify_password_async(old_password, Some(current_hash)).await {
        return detail_error(StatusCode::BAD_REQUEST, "wrong_password");
    }
    if new_password.is_empty() || new_password.chars().count() < 8 {
        return detail_error(StatusCode::BAD_REQUEST, "password_too_short");
    }
    if new_password != new_password_confirm {
        return detail_error(StatusCode::BAD_REQUEST, "password_mismatch");
    }
    let hashed = match passwords::hash_password_async(new_password).await {
        Ok(h) => h,
        Err(e) => return internal_settings_error("hash password", e),
    };
    // A password change revokes previously issued MCP OAuth tokens and all
    // other stateless session cookies. Write the hash and revocation cut-offs
    // atomically in one .env update and mint the fresh cookie strictly after
    // `revoked_before` so no token issued before the change survives.
    let revoked_ts = vitals_security::unix_now();
    let revoked_before = revoked_ts.to_string();
    let updates = vec![
        ("VITALS_AUTH_PASSWORD_HASH".to_string(), hashed.clone()),
        (
            "VITALS_MCP_TOKENS_REVOKED_BEFORE".to_string(),
            revoked_before.clone(),
        ),
        (
            "VITALS_SESSIONS_REVOKED_BEFORE".to_string(),
            revoked_before.clone(),
        ),
    ];
    if let Err(e) = env_write_keys_async(updates).await {
        return internal_settings_error("update password env", e);
    }
    vitals_core::runtime_settings::set_env("VITALS_AUTH_PASSWORD_HASH", &hashed);
    for key in [
        "VITALS_MCP_TOKENS_REVOKED_BEFORE",
        "VITALS_SESSIONS_REVOKED_BEFORE",
    ] {
        vitals_core::runtime_settings::set_env(key, &revoked_before);
    }
    let token = match vitals_security::URLSafeTimedSerializer::new(
        &live_cfg.session_secret,
        vitals_security::SALT_SESSION,
    )
    .dumps_at(&live_cfg.auth_username, revoked_ts + 1)
    {
        Ok(t) => t,
        Err(e) => return internal_settings_error("create session token", e),
    };
    let mut resp = save_response();
    auth::set_session_cookie(&state, &mut resp, &token);
    resp
}

// ── 2FA ──────────────────────────────────────────────────────────────────────

async fn start_twofa(State(state): State<Arc<AppState>>, Authed { username }: Authed) -> Response {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    let st = match twofa_service::get_state(&mut conn).await {
        Ok(s) => s,
        Err(e) => return core_error(e),
    };
    if st.enabled() {
        return detail_error(StatusCode::BAD_REQUEST, "twofa_already_enabled");
    }
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    let secret = match twofa_service::start_enrolment(&mut conn).await {
        Ok(s) => s,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error(e);
        }
    };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    let uri = twofa_service::provisioning_uri(&secret, &username);
    let qr = twofa_service::qr_svg(&uri);
    json_ok(&json!({
        "secret": twofa_service::format_secret(&secret),
        "otpauth_uri": uri,
        "qr_svg": qr,
    }))
}

async fn enable_twofa(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "twofa_setup", 10, 300).await {
        return resp;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let code = match required_string(&map, "code") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    let ok =
        match twofa_service::confirm_enrolment_with_replay(&mut conn, Some(&state.redis), &code)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                let _ = conn.rollback().await;
                return core_error(e);
            }
        };
    if !ok {
        let _ = conn.rollback().await;
        return detail_error(StatusCode::BAD_REQUEST, "twofa_bad_code");
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    save_response()
}

async fn disable_twofa(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "twofa_setup", 10, 300).await {
        return resp;
    }
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let code = match required_string(&map, "code") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    let ok = match twofa_service::disable_with_replay(&mut conn, Some(&state.redis), &code).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error(e);
        }
    };
    if !ok {
        let _ = conn.rollback().await;
        return detail_error(StatusCode::BAD_REQUEST, "twofa_bad_code");
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    save_response()
}

// ── Passkeys ─────────────────────────────────────────────────────────────────

fn passkey_rp_or_refuse(state: &AppState) -> Result<passkey_service::RelyingParty, Response> {
    match passkey_rp(state) {
        Some(rp) => Ok(rp),
        None => Err(api_errors::invalid(i18n::t("settings.passkeys_unavailable", &[])).0),
    }
}

async fn start_passkey_registration(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "passkey_setup", 20, 300).await {
        return resp;
    }
    let rp = match passkey_rp_or_refuse(&state) {
        Ok(rp) => rp,
        Err(r) => return r,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    let (options, challenge) =
        match passkey_service::registration_options(&mut conn, &rp, &username).await {
            Ok(v) => v,
            Err(e) => {
                let _ = conn.rollback().await;
                return passkey_error_response(e);
            }
        };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    let ceremony_id =
        match passkey_service::start_ceremony(&state.redis, passkey_service::REGISTER, &challenge)
            .await
        {
            Ok(id) => id,
            Err(_) => {
                tracing::warn!("passkey ceremony store unavailable");
                return detail_error(StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable");
            }
        };
    let parsed: Value = match serde_json::from_str(&options) {
        Ok(v) => v,
        Err(e) => return internal_settings_error("parse passkey registration options", e),
    };
    let mut resp = json_ok(&parsed);
    auth::set_passkey_cookie(&state, &mut resp, &ceremony_id);
    resp
}

async fn finish_passkey_registration(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "passkey_setup", 20, 300).await {
        return resp;
    }
    // Parse the raw body rather than snakeizing nested WebAuthn field names.
    let raw: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return validation_error(&["body"], "JSON decode error", "json_invalid");
        }
    };
    let Some(root) = raw.as_object() else {
        return validation_error(
            &["body"],
            "Input should be a valid dictionary or object",
            "model_attributes_type",
        );
    };
    let credential = match root.get("credential") {
        Some(v @ Value::Object(_)) => v.clone(),
        None => return validation_error(&["body", "credential"], "Field required", "missing"),
        Some(_) => {
            return validation_error(
                &["body", "credential"],
                "Input should be a valid dictionary or object",
                "dict_type",
            )
        }
    };
    let name = match root.get("name") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return validation_error(
                &["body", "name"],
                "Input should be a valid string",
                "string_type",
            )
        }
    };
    let rp = match passkey_rp_or_refuse(&state) {
        Ok(rp) => rp,
        Err(r) => return r,
    };
    let cookie = get_cookie(&headers, PASSKEY_CEREMONY_COOKIE);
    let challenge = passkey_service::take_ceremony(
        Some(&state.redis),
        cookie.as_deref(),
        passkey_service::REGISTER,
    )
    .await;
    let clear = |mut resp: Response| -> Response {
        auth::clear_passkey_cookie(&state, &mut resp);
        resp
    };
    let Some(challenge) = challenge else {
        let resp = api_errors::invalid(i18n::t("settings.error.passkey_expired", &[])).0;
        return clear(resp);
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return clear(core_error(e)),
    };
    let display_name = if name.trim().is_empty() {
        i18n::t("settings.passkey_default_name", &[])
    } else {
        name.trim().to_string()
    };
    if let Err(e) = conn.begin().await {
        return clear(core_error(e));
    }
    match passkey_service::finish_registration(
        &mut conn,
        &rp,
        &credential,
        &challenge,
        &display_name,
    )
    .await
    {
        Ok(_) => {}
        Err(PasskeyError::AlreadyRegistered) => {
            let _ = conn.rollback().await;
            return clear(
                api_errors::invalid(i18n::t("settings.error.passkey_already_registered", &[])).0,
            );
        }
        Err(e) => {
            let _ = conn.rollback().await;
            if e.is_internal() {
                tracing::error!("passkey registration internal error: {e}");
            }
            return clear(api_errors::invalid(i18n::t("settings.error.passkey_failed", &[])).0);
        }
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return clear(core_error(e));
    }
    clear(save_response())
}

async fn delete_passkey(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    Path(passkey_id): Path<i64>,
) -> Response {
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    match passkey_service::delete_passkey(&mut conn, passkey_id).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = conn.rollback().await;
            return api_errors::not_found().0;
        }
        Err(e) => {
            let _ = conn.rollback().await;
            return passkey_error_response(e);
        }
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    save_response()
}

// ── Proactive ────────────────────────────────────────────────────────────────

async fn update_proactive(
    State(state): State<Arc<AppState>>,
    _auth: Authed,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Keep nested week_template values raw (parse_json_object snakeizes keys
    // recursively; weekday keys are already lowercase, but keep the route exact).
    let map = match parse_json_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    let current = match prefs::get_prefs(&mut conn).await {
        Ok(v) => v,
        Err(e) => return core_error(e),
    };
    let mut raw = match current.clone() {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let string_fields = [
        "brief_time",
        "evening_time",
        "skincare_morning_time",
        "skincare_evening_time",
        "day_end",
        "quiet_start",
        "quiet_end",
    ];
    for key in string_fields {
        match field_string(&map, key) {
            Ok(Some(v)) => {
                raw.insert(key.to_string(), Value::String(v));
            }
            Ok(None) => {}
            Err(r) => return r,
        }
    }
    let int_fields = [
        "daily_budget",
        "garmin_sync_hours",
        "garmin_weight_export_minutes",
        "garmin_weight_max_age_days",
        "pulse_seconds",
        "pulse_start_hour",
        "pulse_end_hour",
    ];
    for key in int_fields {
        match optional_i64(&map, key) {
            Ok(Some(v)) => {
                raw.insert(key.to_string(), json!(v));
            }
            Ok(None) => {}
            Err(r) => return r,
        }
    }
    for key in ["weekly_digest_enabled", "bot_enabled"] {
        match optional_bool(&map, key) {
            Ok(Some(v)) => {
                raw.insert(key.to_string(), Value::Bool(v));
            }
            Ok(None) => {}
            Err(r) => return r,
        }
    }
    match optional_str_list(&map, "nudges") {
        Ok(Some(list)) => {
            let mut nudges = Map::new();
            for cat in prefs::NUDGE_CATEGORIES {
                nudges.insert(
                    (*cat).to_string(),
                    Value::Bool(list.iter().any(|s| s == cat)),
                );
            }
            raw.insert("nudges".into(), Value::Object(nudges));
        }
        Ok(None) => {}
        Err(r) => return r,
    }
    let week_template = match map.get("week_template") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Object(_)) => Some(v.clone()),
        Some(_) => {
            return validation_error(
                &["body", "week_template"],
                "Input should be a valid dictionary",
                "dict_type",
            )
        }
    };
    let raw_value = Value::Object(raw);
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    let settings = match prefs::set_prefs(&mut conn, &raw_value).await {
        Ok(v) => v,
        Err(e) => {
            let _ = conn.rollback().await;
            return core_error(e);
        }
    };
    if let Some(template) = week_template {
        if let Err(e) = vitals_proactive::day_plan::set_week_template(&mut conn, &template).await {
            let _ = conn.rollback().await;
            return core_error(e);
        }
    }
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    if let Err(resp) = reload_scheduler_or_error(&state).await {
        return resp;
    }
    let adjusted = raw_value != settings;
    save_adjusted_response(adjusted)
}

// ── Export / import ──────────────────────────────────────────────────────────

async fn export_backup(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "data_export", 2, 60).await {
        return resp;
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    // The history does not fit in memory, so the backup goes through an unnamed
    // temporary file. A failure is still an error response, never a cut-off file.
    let mut out = match tempfile::tempfile() {
        Ok(file) => std::io::BufWriter::new(file),
        Err(e) => return internal_settings_error("create backup file", e),
    };
    if let Err(e) = vitals_platform::data_portability_service::write_full(&mut conn, &mut out).await
    {
        return core_error(e);
    }
    drop(conn);
    let rewound = out
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)
        .and_then(|mut file| {
            let length = file.stream_position()?;
            file.rewind()?;
            Ok((file, length))
        });
    let (file, length) = match rewound {
        Ok(v) => v,
        Err(e) => return internal_settings_error("finish backup file", e),
    };
    let filename = format!("vitals_backup_{}.json", today_local().strftime("%Y%m%d"));
    match axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(axum::http::header::CONTENT_LENGTH, length)
        .header(
            axum::http::header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .body(crate::static_files::file_body(tokio::fs::File::from_std(
            file,
        ))) {
        Ok(resp) => resp,
        Err(e) => internal_settings_error("build backup response", e),
    }
}

fn attachment_response(body: &Value, filename: &str) -> Response {
    let bytes = match serde_json::to_vec_pretty(body) {
        Ok(b) => b,
        Err(e) => return internal_settings_error("serialize export backup", e),
    };
    let disposition = format!("attachment; filename=\"{filename}\"");
    match axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(axum::http::header::CONTENT_DISPOSITION, disposition)
        .body(axum::body::Body::from(bytes))
    {
        Ok(resp) => resp,
        Err(e) => internal_settings_error("build export response", e),
    }
}

fn llm_export_filename(
    since: Option<jiff::civil::Date>,
    until: Option<jiff::civil::Date>,
) -> String {
    match (since, until) {
        (Some(s), Some(u)) => format!(
            "vitals_llm_{}_{}.json",
            s.strftime("%Y-%m-%d"),
            u.strftime("%Y-%m-%d")
        ),
        (Some(s), None) => format!("vitals_llm_from_{}.json", s.strftime("%Y-%m-%d")),
        (None, Some(u)) => format!("vitals_llm_until_{}.json", u.strftime("%Y-%m-%d")),
        (None, None) => format!("vitals_llm_{}.json", today_local().strftime("%Y%m%d")),
    }
}

async fn export_llm(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "data_export", 2, 60).await {
        return resp;
    }
    let parse_q_date = |key: &str| -> Result<Option<jiff::civil::Date>, Response> {
        match query.get(key) {
            None => Ok(None),
            Some(raw) if raw.trim().is_empty() => Ok(None),
            Some(raw) => jiff::civil::Date::strptime("%Y-%m-%d", raw.trim())
                .map(Some)
                .map_err(|_| {
                    validation_error(
                        &["query", key],
                        "Input should be a valid date",
                        "date_from_datetime_parsing",
                    )
                }),
        }
    };
    let since = match parse_q_date("since") {
        Ok(v) => v,
        Err(r) => return r,
    };
    let until = match parse_q_date("until") {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let (Some(s), Some(u)) = (since, until) {
        if u < s {
            return api_errors::invalid(i18n::t("settings.export_llm_bad_period", &[])).0;
        }
    }
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    let snapshot =
        match vitals_platform::data_portability_service::export_llm(&mut conn, None, since, until)
            .await
        {
            Ok(v) => v,
            Err(CoreError::Validation(msg)) => return api_errors::invalid(msg).0,
            Err(e) => return core_error(e),
        };
    let filename = llm_export_filename(since, until);
    attachment_response(&snapshot, &filename)
}

fn extension_of(filename: &str) -> String {
    let base = FsPath::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    match base.rfind('.') {
        Some(idx) if idx + 1 < base.len() => base[idx..].to_lowercase(),
        _ => String::new(),
    }
}

/// Same ceiling as the export can reach; matches the genome upload.
const MAX_BACKUP_BYTES: usize = 100 * 1024 * 1024;

async fn import_backup(
    State(state): State<Arc<AppState>>,
    Authed { username }: Authed,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "data_import", 2, 60).await {
        return resp;
    }
    if crate::static_files::content_length_exceeds(&headers, MAX_BACKUP_BYTES + 1024 * 1024) {
        return detail_error(StatusCode::PAYLOAD_TOO_LARGE, "File too large (max 100 MB)");
    }
    let mut file: Option<(String, Vec<u8>)> = None;
    loop {
        match multipart.next_field().await {
            Ok(Some(mut field)) => {
                let name = field.name().unwrap_or("").to_string();
                if name != "backup_file" {
                    let _ = crate::static_files::drain_field(&mut field).await;
                    continue;
                }
                let filename = field.file_name().unwrap_or("").to_string();
                let mut data = Vec::new();
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            if data.len().saturating_add(chunk.len()) > MAX_BACKUP_BYTES {
                                return detail_error(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    "File too large (max 100 MB)",
                                );
                            }
                            data.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            return detail_error(
                                StatusCode::BAD_REQUEST,
                                &format!("multipart error: {e}"),
                            )
                        }
                    }
                }
                file = Some((filename, data));
                break;
            }
            Ok(None) => break,
            Err(e) => {
                return detail_error(StatusCode::BAD_REQUEST, &format!("multipart error: {e}"))
            }
        }
    }
    let Some((filename, raw)) = file else {
        return validation_error(&["body", "backup_file"], "Field required", "missing");
    };
    let ext = extension_of(&filename);
    if ext != ".json" {
        let shown = if ext.is_empty() {
            "unknown"
        } else {
            ext.as_str()
        };
        return detail_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &format!("Unsupported file type: {shown}"),
        );
    }
    let payload: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => {
            let detail = i18n::t(
                "import.error.bad_json",
                &[("msg", e.to_string()), ("line", e.line().to_string())],
            );
            return detail_error(StatusCode::BAD_REQUEST, &detail);
        }
    };
    let mut conn = match state.db.acquire().await {
        Ok(c) => c,
        Err(e) => return core_error(e),
    };
    if let Err(e) = conn.begin().await {
        return core_error(e);
    }
    let stats =
        match vitals_platform::data_portability_service::import_full(&mut conn, &payload).await {
            Ok(s) => s,
            Err(e) => {
                let _ = conn.rollback().await;
                tracing::error!("backup import failed: {e}");
                return detail_error(StatusCode::BAD_REQUEST, "import_failed");
            }
        };
    if let Err(e) = conn.commit().await {
        let _ = conn.rollback().await;
        return core_error(e);
    }
    if let Err(e) = profile_store::load(&mut conn).await {
        return core_error(e);
    }
    if let Err(resp) = reload_scheduler_or_error(&state).await {
        return resp;
    }
    let summary = stats.summary();
    json_ok(&json!({"summary": summary, "restored": true}))
}

fn restart_is_disabled() -> bool {
    let truthy = |key: &str| {
        std::env::var(key)
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
    };
    truthy("VITALS_RESTART_DISABLE") || truthy("VITALS_TESTING")
}

/// Schedule a delayed SIGTERM to our own process after the HTTP response has
/// been flushed, so Docker's restart policy (or the supervisor) starts a fresh
/// process that reloads the `.env` secrets. Disabled in tests.
fn schedule_self_restart() {
    if restart_is_disabled() {
        tracing::info!("restart requested, but self-SIGTERM is disabled in test mode");
        return;
    }
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        send_sigterm_to_self();
    });
}

#[cfg(unix)]
fn send_sigterm_to_self() {
    let pid = std::process::id() as libc::pid_t;
    // SAFETY: kill(2) with our own PID and SIGTERM has no memory-safety impact.
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    if rc == 0 {
        tracing::info!("sent SIGTERM to self (pid {pid}) to trigger container restart");
    } else {
        tracing::error!(
            "failed to send SIGTERM to self (pid {pid}): {}",
            std::io::Error::last_os_error()
        );
    }
}

#[cfg(not(unix))]
fn send_sigterm_to_self() {
    tracing::warn!(
        "self-restart via SIGTERM is not supported on this platform; falling back to marker/no-op"
    );
}

async fn restart(State(state): State<Arc<AppState>>, Authed { username }: Authed) -> Response {
    if let Err(resp) = user_rate_limit(&state, &username, "container_restart", 3, 300).await {
        return resp;
    }
    tracing::info!("User {username} requested container restart via API");
    if let Ok(marker) = std::env::var("VITALS_RESTART_MARKER") {
        if !marker.is_empty() {
            let content = format!("{username}\n");
            let marker_path = marker.clone();
            if let Err(e) =
                tokio::task::spawn_blocking(move || std::fs::write(&marker_path, content))
                    .await
                    .map_err(std::io::Error::other)
                    .and_then(|r| r)
            {
                tracing::warn!("could not write restart marker {marker}: {e}");
            }
        }
    }
    schedule_self_restart();
    json_ok(&json!({"status": "restarting"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::datetime;

    #[test]
    fn naive_datetime_iso_matches_python_isoformat_without_offset() {
        let with_micros = datetime(2026, 10, 27, 1, 50, 32, 332_432_000);
        assert_eq!(
            naive_datetime_iso(with_micros),
            "2026-10-27T01:50:32.332432"
        );
        let seconds = datetime(2026, 10, 27, 1, 50, 32, 0);
        assert_eq!(naive_datetime_iso(seconds), "2026-10-27T01:50:32");
    }
}
