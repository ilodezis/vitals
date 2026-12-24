//! Profile and nutrition-goal overrides stored in ``app_settings``.
//!
//! The owner's profile (height, sex, age, timezone, program, goals) and
//! nutrition goals live in one ``app_settings`` row (``profile_overrides``, a
//! JSON map of ``VITALS_*`` key to text) and in the in-process overlay
//! (:mod:`vitals_core::runtime_settings`), so ``CoreConfig::load()``, the Navy
//! formula, the nutrition corridor and the local clock see a save on the next
//! call. ``.env`` stays the fallback for keys that were never saved.
//!
//! [`save`] updates the DB immediately on `conn` and the overlay (the caller
//! owns commit). A caller that rolls back should call [`load`] to resync.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use vitals_core::db::Conn;
use vitals_core::runtime_settings;
use vitals_core::timeutils::parse_tz;
use vitals_core::{CoreError, CoreResult};

use crate::store;

pub const SETTINGS_KEY: &str = "profile_overrides";

/// ``VITALS_*`` key -> (public field name, default shown when nothing is set).
pub const PROFILE_KEYS: &[(&str, &str, &str)] = &[
    ("VITALS_HEIGHT_CM", "height_cm", "190"),
    ("VITALS_SEX", "sex", "male"),
    ("VITALS_USER_AGE", "user_age", "18"),
    ("VITALS_TIMEZONE", "timezone", "Europe/Chisinau"),
    ("VITALS_USER_PROGRAM", "user_program", ""),
    ("VITALS_USER_GOALS", "user_goals", ""),
];

pub const NUTRITION_KEYS: &[(&str, &str, &str)] = &[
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

pub const SEXES: &[&str] = &["male", "female"];

/// Stored override map (`VITALS_*` key -> text).
pub type Overrides = BTreeMap<String, String>;

fn is_allowed_key(key: &str) -> bool {
    PROFILE_KEYS.iter().any(|(k, _, _)| *k == key)
        || NUTRITION_KEYS.iter().any(|(k, _, _)| *k == key)
}

/// Keep only known keys with text values; a malformed row reads as empty.
fn clean(raw: Option<Value>) -> Overrides {
    let mut out = Overrides::new();
    if let Some(Value::Object(map)) = raw {
        for (key, value) in map {
            if is_allowed_key(&key) {
                if let Value::String(s) = value {
                    out.insert(key, s);
                }
            }
        }
    }
    out
}

fn overrides_to_json(map: &Overrides) -> Value {
    let mut obj = Map::new();
    for (k, v) in map {
        obj.insert(k.clone(), Value::String(v.clone()));
    }
    Value::Object(obj)
}

/// Atomically swap the runtime env overlay under a single write lock.
fn replace_overlay(map: &Overrides) {
    let pairs: Vec<(String, String)> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    runtime_settings::replace(&pairs);
}

/// The stored overrides, without touching the overlay.
pub async fn read(conn: &mut Conn) -> CoreResult<Overrides> {
    let raw = store::read_json(conn, SETTINGS_KEY).await?;
    Ok(clean(raw))
}

/// Read the stored overrides and make them the process overlay.
pub async fn load(conn: &mut Conn) -> CoreResult<Overrides> {
    let overrides = read(conn).await?;
    replace_overlay(&overrides);
    Ok(overrides)
}

/// Merge `updates` into the stored row and the overlay; return the full map.
///
/// Unknown keys are a programming error, not input to filter, so they return
/// [`CoreError::Validation`]. The caller owns the transaction/commit.
pub async fn save<K, V, I>(conn: &mut Conn, updates: I) -> CoreResult<Overrides>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut incoming = Overrides::new();
    for (k, v) in updates {
        incoming.insert(k.as_ref().to_string(), v.as_ref().to_string());
    }
    let unknown: BTreeSet<String> = incoming
        .keys()
        .filter(|k| !is_allowed_key(k))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        let list = unknown.into_iter().collect::<Vec<_>>().join(", ");
        return Err(CoreError::Validation(format!(
            "not a profile setting: {list}"
        )));
    }
    if incoming.is_empty() {
        return read(conn).await;
    }

    let existing = store::read_json(conn, SETTINGS_KEY).await?;
    let mut merged = clean(existing);
    for (k, v) in incoming {
        merged.insert(k, v);
    }
    store::write_json(conn, SETTINGS_KEY, &overrides_to_json(&merged)).await?;
    replace_overlay(&merged);
    Ok(merged)
}

/// True for an IANA zone name this machine can load (``Europe/Berlin``).
pub fn is_valid_timezone(name: &str) -> bool {
    parse_tz(name).is_some()
}

/// Read and parse the project's ``.env`` file (``VITALS_ENV_FILE`` overrides
/// the location) off the async worker thread using the canonical dotenv parser.
async fn read_env_file_map() -> CoreResult<BTreeMap<String, String>> {
    let path = match std::env::var("VITALS_ENV_FILE") {
        Ok(override_path) if !override_path.is_empty() => std::path::PathBuf::from(override_path),
        _ => std::path::Path::new(".env").to_path_buf(),
    };
    tokio::task::spawn_blocking(move || {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(CoreError::Internal(format!("read {}: {e}", path.display()))),
        };
        let bindings = vitals_core::dotenv::parse_dotenv(&text);
        let resolved = vitals_core::dotenv::resolve_dotenv(&bindings, &|_| None);
        let mut out = BTreeMap::new();
        for (k, v) in resolved {
            if let Some(val) = v {
                out.insert(k, val);
            }
        }
        Ok(out)
    })
    .await
    .map_err(|e| CoreError::Internal(format!("env file task failed: {e}")))?
}

fn read_field_map(
    keys: &[(&str, &str, &str)],
    overrides: &Overrides,
    env_file: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (env, field, default) in keys {
        let value = if let Some(val) = overrides.get(*env).filter(|s| !s.is_empty()) {
            val.clone()
        } else if let Some(from_file) = env_file.get(*env).filter(|s| !s.is_empty()) {
            from_file.clone()
        } else {
            (*default).to_string()
        };
        out.insert((*field).to_string(), value);
    }
    out
}

/// The profile as the Settings screen shows it (strings, defaults filled in).
/// Does not mutate the process-wide runtime overlay.
pub async fn read_profile(conn: &mut Conn) -> CoreResult<BTreeMap<String, String>> {
    let overrides = read(conn).await?;
    let env_file = read_env_file_map().await?;
    Ok(read_field_map(PROFILE_KEYS, &overrides, &env_file))
}

/// The nutrition goals as the Settings screen shows them.
/// Does not mutate the process-wide runtime overlay.
pub async fn read_nutrition_goals(conn: &mut Conn) -> CoreResult<BTreeMap<String, String>> {
    let overrides = read(conn).await?;
    let env_file = read_env_file_map().await?;
    Ok(read_field_map(NUTRITION_KEYS, &overrides, &env_file))
}

/// Body of ``POST /api/v1/settings/profile`` (all fields optional = keep).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileUpdate {
    pub height_cm: Option<String>,
    pub sex: Option<String>,
    pub user_age: Option<String>,
    pub timezone: Option<String>,
    pub user_program: Option<String>,
    pub user_goals: Option<String>,
}

/// Body of ``POST /api/v1/settings/nutrition``.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NutritionGoalsUpdate {
    pub nutrition_protein_target_g: Option<String>,
    pub nutrition_calories_min: Option<String>,
    pub nutrition_calories_max: Option<String>,
}

/// Store the fields that were given and pass the form's rules. `None` = keep.
/// Returns the ``VITALS_*`` keys written.
pub async fn apply_profile(
    conn: &mut Conn,
    update: &ProfileUpdate,
) -> CoreResult<BTreeMap<String, String>> {
    let mut updates: BTreeMap<String, String> = BTreeMap::new();
    if let Some(height_cm) = update.height_cm.as_deref() {
        let trimmed = height_cm.trim();
        if !trimmed.is_empty() {
            updates.insert("VITALS_HEIGHT_CM".into(), trimmed.to_string());
        }
    }
    if let Some(sex) = update.sex.as_deref() {
        if SEXES.contains(&sex) {
            updates.insert("VITALS_SEX".into(), sex.to_string());
        }
    }
    if let Some(user_age) = update.user_age.as_deref() {
        let trimmed = user_age.trim();
        if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
            updates.insert("VITALS_USER_AGE".into(), trimmed.to_string());
        }
    }
    if let Some(timezone) = update.timezone.as_deref() {
        let trimmed = timezone.trim();
        if !trimmed.is_empty() && is_valid_timezone(trimmed) {
            updates.insert("VITALS_TIMEZONE".into(), trimmed.to_string());
        }
    }
    if let Some(user_program) = update.user_program.as_deref() {
        let normalized = user_program
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        updates.insert("VITALS_USER_PROGRAM".into(), normalized);
    }
    if let Some(user_goals) = update.user_goals.as_deref() {
        updates.insert("VITALS_USER_GOALS".into(), user_goals.trim().to_string());
    }
    if !updates.is_empty() {
        save(conn, &updates).await?;
    }
    Ok(updates)
}

/// Strict variant of [`apply_profile`] that returns [`CoreError::Validation`]
/// instead of silently dropping invalid field values.
pub async fn apply_profile_strict(
    conn: &mut Conn,
    update: &ProfileUpdate,
) -> CoreResult<BTreeMap<String, String>> {
    let mut updates: BTreeMap<String, String> = BTreeMap::new();
    if let Some(height_cm) = update.height_cm.as_deref() {
        let trimmed = height_cm.trim();
        if !trimmed.is_empty() {
            let parsed: f64 = trimmed
                .parse()
                .map_err(|_| CoreError::Validation("height_cm must be a number".to_string()))?;
            if !parsed.is_finite() || !(50.0..=300.0).contains(&parsed) {
                return Err(CoreError::Validation(
                    "height_cm must be between 50 and 300".to_string(),
                ));
            }
            updates.insert("VITALS_HEIGHT_CM".into(), trimmed.to_string());
        }
    }
    if let Some(sex) = update.sex.as_deref() {
        if !SEXES.contains(&sex) {
            return Err(CoreError::Validation(
                "sex must be 'male' or 'female'".to_string(),
            ));
        }
        updates.insert("VITALS_SEX".into(), sex.to_string());
    }
    if let Some(user_age) = update.user_age.as_deref() {
        let trimmed = user_age.trim();
        if !trimmed.is_empty() {
            let parsed: i64 = trimmed
                .parse()
                .map_err(|_| CoreError::Validation("user_age must be an integer".to_string()))?;
            if !(1..=130).contains(&parsed) {
                return Err(CoreError::Validation(
                    "user_age must be between 1 and 130".to_string(),
                ));
            }
            updates.insert("VITALS_USER_AGE".into(), trimmed.to_string());
        }
    }
    if let Some(timezone) = update.timezone.as_deref() {
        let trimmed = timezone.trim();
        if !trimmed.is_empty() {
            if !is_valid_timezone(trimmed) {
                return Err(CoreError::Validation(format!(
                    "unknown timezone: {trimmed}"
                )));
            }
            updates.insert("VITALS_TIMEZONE".into(), trimmed.to_string());
        }
    }
    if let Some(user_program) = update.user_program.as_deref() {
        let normalized = user_program
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        updates.insert("VITALS_USER_PROGRAM".into(), normalized);
    }
    if let Some(user_goals) = update.user_goals.as_deref() {
        updates.insert("VITALS_USER_GOALS".into(), user_goals.trim().to_string());
    }
    if !updates.is_empty() {
        save(conn, &updates).await?;
    }
    Ok(updates)
}

/// Strict variant of [`apply_nutrition_goals`] validating positive finite
/// numbers and ensuring `calories_min <= calories_max`.
pub async fn apply_nutrition_goals_strict(
    conn: &mut Conn,
    update: &NutritionGoalsUpdate,
) -> CoreResult<BTreeMap<String, String>> {
    let mut updates: BTreeMap<String, String> = BTreeMap::new();
    if let Some(v) = update.nutrition_protein_target_g.as_deref() {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            let parsed: f64 = trimmed.parse().map_err(|_| {
                CoreError::Validation("nutrition_protein_target_g must be a number".to_string())
            })?;
            if !parsed.is_finite() || parsed <= 0.0 {
                return Err(CoreError::Validation(
                    "nutrition_protein_target_g must be positive".to_string(),
                ));
            }
            updates.insert(
                "VITALS_NUTRITION_PROTEIN_TARGET_G".into(),
                trimmed.to_string(),
            );
        }
    }
    let mut cal_min: Option<i64> = None;
    let mut cal_max: Option<i64> = None;
    if let Some(v) = update.nutrition_calories_min.as_deref() {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            let parsed: i64 = trimmed.parse().map_err(|_| {
                CoreError::Validation("nutrition_calories_min must be an integer".to_string())
            })?;
            if parsed <= 0 {
                return Err(CoreError::Validation(
                    "nutrition_calories_min must be positive".to_string(),
                ));
            }
            cal_min = Some(parsed);
            updates.insert("VITALS_NUTRITION_CALORIES_MIN".into(), trimmed.to_string());
        }
    }
    if let Some(v) = update.nutrition_calories_max.as_deref() {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            let parsed: i64 = trimmed.parse().map_err(|_| {
                CoreError::Validation("nutrition_calories_max must be an integer".to_string())
            })?;
            if parsed <= 0 {
                return Err(CoreError::Validation(
                    "nutrition_calories_max must be positive".to_string(),
                ));
            }
            cal_max = Some(parsed);
            updates.insert("VITALS_NUTRITION_CALORIES_MAX".into(), trimmed.to_string());
        }
    }
    if let (Some(min), Some(max)) = (cal_min, cal_max) {
        if min > max {
            return Err(CoreError::Validation(
                "nutrition_calories_min must be <= nutrition_calories_max".to_string(),
            ));
        }
    }
    if !updates.is_empty() {
        save(conn, &updates).await?;
    }
    Ok(updates)
}

/// Same contract as [`apply_profile`], for the nutrition goals.
pub async fn apply_nutrition_goals(
    conn: &mut Conn,
    update: &NutritionGoalsUpdate,
) -> CoreResult<BTreeMap<String, String>> {
    let mut updates: BTreeMap<String, String> = BTreeMap::new();
    if let Some(v) = update.nutrition_protein_target_g.as_deref() {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            updates.insert(
                "VITALS_NUTRITION_PROTEIN_TARGET_G".into(),
                trimmed.to_string(),
            );
        }
    }
    if let Some(v) = update.nutrition_calories_min.as_deref() {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            updates.insert("VITALS_NUTRITION_CALORIES_MIN".into(), trimmed.to_string());
        }
    }
    if let Some(v) = update.nutrition_calories_max.as_deref() {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            updates.insert("VITALS_NUTRITION_CALORIES_MAX".into(), trimmed.to_string());
        }
    }
    if !updates.is_empty() {
        save(conn, &updates).await?;
    }
    Ok(updates)
}
