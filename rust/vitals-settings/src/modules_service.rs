//! Dashboard modularity — which optional domains are visible.
//!
//! Single source of truth for the **module registry** (Core vs Optional) and a
//! fail-safe service to read/write the enabled set.
//!
//! Storage: one ``app_settings`` row, ``key='enabled_modules'``, ``value`` a JSON
//! object ``{"hevy": true, ...}``. Redis (``settings:enabled_modules``) is a
//! read-through cache; the DB is the source of truth.
//!
//! ``get_enabled_modules`` NEVER fails: on a broken/empty/corrupt config it
//! returns the safe default (Core -> true, Optional -> false) so the UI degrades
//! to "core only" instead of 500-ing.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde_json::{Map, Value};
use vitals_core::db::Conn;
use vitals_core::CoreError;
use vitals_runtime::RedisHandle;

use crate::store;
use crate::util::py_truthy;

pub const SETTINGS_KEY: &str = "enabled_modules";
pub const REDIS_KEY: &str = "settings:enabled_modules";
pub const REDIS_TTL: u64 = 300;

/// The enabled-module map: every registry key mapped to on/off.
pub type EnabledModules = BTreeMap<String, bool>;

/// Raised when a caller tries to toggle a non-existent or Core (locked)
/// module. Maps to HTTP 400. Database failures are kept distinct via [`Db`].
#[derive(Debug, thiserror::Error)]
pub enum ModuleToggleError {
    #[error("unknown module '{0}'")]
    UnknownModule(String),
    #[error("module '{0}' is core and cannot be disabled")]
    CoreModule(String),
    #[error(transparent)]
    Db(#[from] CoreError),
}

impl ModuleToggleError {
    /// True for the validation errors the HTTP layer maps to 400.
    pub fn is_client_error(&self) -> bool {
        matches!(
            self,
            ModuleToggleError::UnknownModule(_) | ModuleToggleError::CoreModule(_)
        )
    }
}

impl From<ModuleToggleError> for CoreError {
    fn from(err: ModuleToggleError) -> Self {
        match err {
            ModuleToggleError::UnknownModule(_) | ModuleToggleError::CoreModule(_) => {
                CoreError::Validation(err.to_string())
            }
            ModuleToggleError::Db(e) => e,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModuleSpec {
    pub key: &'static str,
    /// ``"core"`` | ``"optional"``
    pub category: &'static str,
    /// URL prefix / nav href
    pub route: &'static str,
    /// One of [`NAV_RUBRICS`]; ``""`` = not in nav
    pub rubric: &'static str,
    /// Overrides the rubric's masthead eyebrow for one section
    pub eyebrow: &'static str,
}

/// Rubric order = the order the sidebar rail renders its groups, and the
/// number in the masthead eyebrow ("SECTION 02 · Markers").
pub const NAV_RUBRICS: &[&str] = &["health", "markers", "lifestyle", "journal"];

const fn spec(
    key: &'static str,
    category: &'static str,
    route: &'static str,
    rubric: &'static str,
    eyebrow: &'static str,
) -> ModuleSpec {
    ModuleSpec {
        key,
        category,
        route,
        rubric,
        eyebrow,
    }
}

/// Ordered registry — the ONE source of truth for navigation. Order within a
/// rubric = render order.
pub const MODULE_REGISTRY: &[ModuleSpec] = &[
    // Health
    spec("weight", "core", "/weight", "health", ""),
    spec("garmin", "core", "/garmin", "health", ""),
    spec("environment", "optional", "/environment", "health", ""),
    spec("hevy", "optional", "/hevy", "health", ""),
    spec("nutrition", "optional", "/nutrition", "health", ""),
    // Markers
    spec("glp1", "optional", "/glp1", "markers", ""),
    spec("hrt", "optional", "/hrt", "markers", ""),
    spec("labs", "core", "/medical", "markers", ""),
    spec("genetics", "optional", "/genetics", "markers", ""),
    // Lifestyle
    spec("supplements", "optional", "/supplements", "lifestyle", ""),
    spec("skincare", "optional", "/skincare", "lifestyle", ""),
    spec("interactions", "optional", "/interactions", "lifestyle", ""),
    spec("signals", "optional", "/signals", "lifestyle", ""),
    // Body composition is a tab inside /weight, never a nav item of its own.
    spec("body_comp", "optional", "/weight", "", ""),
    // Journal
    spec("timeline", "optional", "/timeline", "journal", ""),
    spec("reports", "core", "/reports", "journal", "digest"),
    spec("charts", "core", "/charts", "journal", ""),
];

pub const CORE_KEYS: &[&str] = &["weight", "garmin", "labs", "reports", "charts"];

pub const OPTIONAL_KEYS: &[&str] = &[
    "environment",
    "hevy",
    "nutrition",
    "glp1",
    "hrt",
    "genetics",
    "supplements",
    "skincare",
    "interactions",
    "signals",
    "body_comp",
    "timeline",
];

/// Look up one registry entry by key.
pub fn module_spec(key: &str) -> Option<&'static ModuleSpec> {
    MODULE_REGISTRY.iter().find(|s| s.key == key)
}

pub fn is_core_key(key: &str) -> bool {
    CORE_KEYS.contains(&key)
}

/// Core module keys in registry order (derived from [`MODULE_REGISTRY`]).
pub fn core_keys() -> Vec<&'static str> {
    MODULE_REGISTRY
        .iter()
        .filter(|s| s.category == "core")
        .map(|s| s.key)
        .collect()
}

/// Optional module keys in registry order (derived from [`MODULE_REGISTRY`]).
pub fn optional_keys() -> Vec<&'static str> {
    MODULE_REGISTRY
        .iter()
        .filter(|s| s.category == "optional")
        .map(|s| s.key)
        .collect()
}

/// Safe fallback set: Core on, Optional off. Used ONLY when config is missing
/// or unreadable — not what the migration seeds (it seeds optional ON).
pub fn default_state() -> EnabledModules {
    let mut state = EnabledModules::new();
    for s in MODULE_REGISTRY {
        state.insert(s.key.to_string(), s.category == "core");
    }
    state
}

pub static DEFAULT_STATE: LazyLock<EnabledModules> = LazyLock::new(default_state);

/// Project arbitrary stored data onto the registry.
///
/// Core keys are forced true; Optional keys take ``bool(raw[key])`` when present
/// else their default (false); unknown keys are dropped. Resilient to schema
/// drift and to a non-dict ``raw`` (returns clean defaults).
pub fn sanitize(raw: &Value) -> EnabledModules {
    // Project onto the registry itself (not a second hand-kept key list) so a
    // newly registered optional module is picked up automatically.
    let mut state = default_state();
    if let Value::Object(map) = raw {
        for spec in MODULE_REGISTRY {
            if spec.category == "optional" {
                if let Some(v) = map.get(spec.key) {
                    state.insert(spec.key.to_string(), py_truthy(v));
                }
            }
        }
    }
    for spec in MODULE_REGISTRY {
        if spec.category == "core" {
            state.insert(spec.key.to_string(), true);
        }
    }
    state
}

fn state_to_json(state: &EnabledModules) -> Value {
    let mut map = Map::new();
    for (k, v) in state {
        map.insert(k.clone(), Value::Bool(*v));
    }
    Value::Object(map)
}

/// Write-through the resolved state into Redis. Best-effort (logged on fail).
pub async fn prime_cache(redis: Option<&RedisHandle>, state: &EnabledModules) {
    let Some(redis) = redis else { return };
    let payload = state_to_json(state).to_string();
    if !redis.set_ex(REDIS_KEY, &payload, REDIS_TTL).await {
        tracing::warn!("modules: Redis prime failed");
    }
}

/// Resolve the enabled-module map. Never fails — falls back to safe defaults.
///
/// Order: Redis cache -> DB (``app_settings``) -> [`DEFAULT_STATE`].
pub async fn get_enabled_modules(conn: &mut Conn, redis: Option<&RedisHandle>) -> EnabledModules {
    // 1) Redis read-through cache.
    if let Some(redis) = redis {
        if let Some(cached) = redis.get(REDIS_KEY).await {
            if !cached.is_empty() {
                match serde_json::from_str::<Value>(&cached) {
                    Ok(value) => return sanitize(&value),
                    Err(e) => {
                        tracing::warn!(
                            "modules: Redis cached value is unreadable ({e}); falling through to DB"
                        );
                    }
                }
            }
        }
    }

    // 2) Database (source of truth).
    match store::read_json(conn, SETTINGS_KEY).await {
        Ok(Some(value)) => {
            if value.is_object() {
                let state = sanitize(&value);
                prime_cache(redis, &state).await;
                return state;
            }
            tracing::warn!(
                "modules: app_settings[{}] is not an object; using defaults",
                SETTINGS_KEY
            );
            return default_state();
        }
        Ok(None) => {
            tracing::debug!("modules: no app_settings row; using defaults");
        }
        Err(e) => {
            tracing::warn!("modules: DB read failed; using safe defaults: {e}");
        }
    }

    // 3) Safe fallback.
    default_state()
}

/// Check if a module is currently enabled. Safe: never fails.
pub async fn is_enabled(conn: &mut Conn, key: &str, redis: Option<&RedisHandle>) -> bool {
    let state = get_enabled_modules(conn, redis).await;
    state.get(key).copied().unwrap_or(false)
}

/// Toggle an Optional module. Returns the new state.
///
/// Raises [`ModuleToggleError::UnknownModule`] / [`ModuleToggleError::CoreModule`]
/// for unknown keys or Core (locked) modules. The DB write happens immediately
/// on ``conn`` (the caller owns the surrounding transaction/commit). When
/// ``redis`` is supplied the new state is also primed into the cache.
pub async fn set_module_enabled(
    conn: &mut Conn,
    redis: Option<&RedisHandle>,
    key: &str,
    enabled: bool,
) -> Result<EnabledModules, ModuleToggleError> {
    if module_spec(key).is_none() {
        return Err(ModuleToggleError::UnknownModule(key.to_string()));
    }
    if is_core_key(key) {
        return Err(ModuleToggleError::CoreModule(key.to_string()));
    }

    // Lock the settings row FOR UPDATE so concurrent toggles serialize on it.
    let existing = store::read_json_for_update(conn, SETTINGS_KEY).await?;
    let mut state = match existing {
        Some(value) if value.is_object() => sanitize(&value),
        _ => default_state(),
    };
    state.insert(key.to_string(), enabled);
    store::write_json(conn, SETTINGS_KEY, &state_to_json(&state)).await?;
    prime_cache(redis, &state).await;
    Ok(state)
}

/// Flip one Optional module's current DB state and return the new map.
pub async fn toggle_module(
    conn: &mut Conn,
    redis: Option<&RedisHandle>,
    key: &str,
) -> Result<EnabledModules, ModuleToggleError> {
    if module_spec(key).is_none() {
        return Err(ModuleToggleError::UnknownModule(key.to_string()));
    }
    if is_core_key(key) {
        return Err(ModuleToggleError::CoreModule(key.to_string()));
    }
    // Read, flip, and write under the same row lock to prevent lost updates.
    let existing = store::read_json_for_update(conn, SETTINGS_KEY).await?;
    let mut state = match existing {
        Some(value) if value.is_object() => sanitize(&value),
        _ => default_state(),
    };
    let next = !state.get(key).copied().unwrap_or(false);
    state.insert(key.to_string(), next);
    store::write_json(conn, SETTINGS_KEY, &state_to_json(&state)).await?;
    prime_cache(redis, &state).await;
    Ok(state)
}

/// Navigation entries visible for ``enabled``, in registry order.
///
/// Core modules are always visible; Optional ones only when their key is on.
/// ``rubric`` narrows the result to one rail group.
pub fn nav_modules(enabled: &EnabledModules, rubric: Option<&str>) -> Vec<&'static ModuleSpec> {
    MODULE_REGISTRY
        .iter()
        .filter(|s| {
            !s.rubric.is_empty()
                && (s.category == "core" || enabled.get(s.key).copied().unwrap_or(false))
                && rubric.map(|r| s.rubric == r).unwrap_or(true)
        })
        .collect()
}

/// Phone bottom bar candidate slots, in draw order.
pub const BOTTOM_SLOT_CANDIDATES: &[(&str, &str)] = &[
    ("health", "rubric"),
    ("nutrition", "module"),
    ("lifestyle", "rubric"),
    ("markers", "rubric"),
];

pub const BOTTOM_SLOT_COUNT: usize = 3;

/// One middle column of the phone bottom bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavSlot {
    pub key: String,
    pub label_key: String,
    pub icon: String,
    pub route: String,
    pub routes: Vec<String>,
}

impl NavSlot {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "key": self.key,
            "label_key": self.label_key,
            "icon": self.icon,
            "route": self.route,
            "routes": self.routes,
        })
    }
}

/// The three middle slots of the phone bottom bar, always exactly three
/// (unless the registry itself has nothing left to show).
pub fn bottom_slots(enabled: &EnabledModules) -> Vec<NavSlot> {
    // A module with its own column also sits inside a rubric (nutrition is in
    // Health), so its route must not light up both slots — the narrower one wins.
    let own_column: Vec<&str> = BOTTOM_SLOT_CANDIDATES
        .iter()
        .filter(|(_, kind)| *kind == "module")
        .filter_map(|(key, _)| module_spec(key).map(|s| s.route))
        .collect();
    let mut out = Vec::new();
    for (key, kind) in BOTTOM_SLOT_CANDIDATES {
        if out.len() == BOTTOM_SLOT_COUNT {
            break;
        }
        if *kind == "rubric" {
            let members = nav_modules(enabled, Some(key));
            if members.is_empty() {
                continue;
            }
            let routes: Vec<String> = members
                .iter()
                .filter(|m| !own_column.contains(&m.route))
                .map(|m| m.route.to_string())
                .collect();
            let routes = if routes.is_empty() {
                members.iter().map(|m| m.route.to_string()).collect()
            } else {
                routes
            };
            out.push(NavSlot {
                key: (*key).to_string(),
                label_key: format!("nav.tab.{key}"),
                icon: members[0].key.to_string(),
                route: members[0].route.to_string(),
                routes,
            });
        } else if let Some(spec) = module_spec(key) {
            if spec.category != "core" && !enabled.get(*key).copied().unwrap_or(false) {
                continue;
            }
            out.push(NavSlot {
                key: (*key).to_string(),
                label_key: format!("nav.{key}"),
                icon: (*key).to_string(),
                route: spec.route.to_string(),
                routes: vec![spec.route.to_string()],
            });
        }
    }
    out
}

/// Rubrics that did NOT get a bottom-bar slot — the section list on /more.
pub fn more_rubrics(enabled: &EnabledModules) -> Vec<String> {
    let taken: Vec<String> = bottom_slots(enabled).into_iter().map(|s| s.key).collect();
    NAV_RUBRICS
        .iter()
        .filter(|r| !taken.iter().any(|t| t == *r) && !nav_modules(enabled, Some(r)).is_empty())
        .map(|r| (*r).to_string())
        .collect()
}

/// Path prefixes that light up the bottom bar's "More" cell.
pub fn more_routes(enabled: &EnabledModules) -> Vec<String> {
    let mut routes = vec![
        "/more".to_string(),
        "/share".to_string(),
        "/settings".to_string(),
    ];
    for rubric in more_rubrics(enabled) {
        for spec in nav_modules(enabled, Some(&rubric)) {
            routes.push(spec.route.to_string());
        }
    }
    routes
}

/// Registry payload for ``GET /api/v1/settings``: every switchable section in
/// registry order with its API rubric (body comp is a tab of Health).
pub fn module_registry_payload() -> Value {
    Value::Array(
        MODULE_REGISTRY
            .iter()
            .map(|spec| {
                let rubric = if spec.rubric.is_empty() {
                    "health"
                } else {
                    spec.rubric
                };
                serde_json::json!({
                    "key": spec.key,
                    "rubric": rubric,
                    "core": spec.category == "core",
                })
            })
            .collect(),
    )
}

/// Navigation payload for ``GET /api/v1/session``'s ``nav`` object.
pub fn nav_payload(enabled: &EnabledModules) -> Value {
    let items: Vec<Value> = nav_modules(enabled, None)
        .into_iter()
        .map(|spec| {
            serde_json::json!({
                "key": spec.key,
                "route": spec.route,
                "rubric": spec.rubric,
                "eyebrow": spec.eyebrow,
            })
        })
        .collect();
    let slots: Vec<Value> = bottom_slots(enabled).iter().map(|s| s.to_json()).collect();
    serde_json::json!({
        "items": items,
        "bottom_slots": slots,
        "more_rubrics": more_rubrics(enabled),
        "more_routes": more_routes(enabled),
    })
}
