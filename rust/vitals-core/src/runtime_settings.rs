//! Process-wide runtime env overlay (saved profile lives in app_settings and
//! overrides environment values until the next restart). Mirrors
//! `vitals/runtime_settings.py`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

static GENERATION: AtomicU64 = AtomicU64::new(0);

fn store() -> &'static RwLock<HashMap<String, String>> {
    static STORE: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    STORE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Monotonic counter bumped on every mutation to the runtime overlay so cached
/// `CoreConfig` instances know when to reload without re-reading env vars.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

fn bump_generation() {
    GENERATION.fetch_add(1, Ordering::Release);
}

pub fn env(key: &str) -> Option<String> {
    {
        let guard = store().read().ok()?;
        if let Some(v) = guard.get(key) {
            return Some(v.clone());
        }
    }
    std::env::var(key).ok()
}

pub fn env_or(key: &str, default: &str) -> String {
    env(key)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

pub fn set_env(key: &str, value: &str) {
    if let Ok(mut guard) = store().write() {
        guard.insert(key.to_string(), value.to_string());
        bump_generation();
    }
}

pub fn set_many(values: &[(String, String)]) {
    if let Ok(mut guard) = store().write() {
        for (k, v) in values {
            guard.insert(k.clone(), v.clone());
        }
        bump_generation();
    }
}

/// Atomically replace the entire overlay under a single write lock.
pub fn replace(values: &[(String, String)]) {
    if let Ok(mut guard) = store().write() {
        guard.clear();
        for (k, v) in values {
            guard.insert(k.clone(), v.clone());
        }
        bump_generation();
    }
}

pub fn discard(key: &str) {
    if let Ok(mut guard) = store().write() {
        guard.remove(key);
        bump_generation();
    }
}

pub fn clear() {
    if let Ok(mut guard) = store().write() {
        guard.clear();
        bump_generation();
    }
}
