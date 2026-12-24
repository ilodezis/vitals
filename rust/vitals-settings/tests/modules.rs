use std::collections::BTreeSet;

use serde_json::{json, Value};
use vitals_core::db::{Db, SqlVal};
use vitals_core::params;
use vitals_runtime::RedisHandle;
use vitals_settings::modules_service::{
    self, bottom_slots, default_state, get_enabled_modules, is_enabled, module_registry_payload,
    module_spec, more_routes, more_rubrics, nav_modules, nav_payload, prime_cache,
    set_module_enabled, toggle_module, EnabledModules, ModuleSpec, ModuleToggleError,
    BOTTOM_SLOT_COUNT, CORE_KEYS, DEFAULT_STATE, MODULE_REGISTRY, NAV_RUBRICS, OPTIONAL_KEYS,
    REDIS_KEY, SETTINGS_KEY,
};

async fn test_conn() -> (Db, vitals_core::db::Conn) {
    let db = Db::connect_memory().await.unwrap();
    vitals_core::migrate::migrate(&db).await.unwrap();
    let conn = db.acquire().await.unwrap();
    (db, conn)
}

async fn put_setting(conn: &mut vitals_core::db::Conn, value: Value) {
    conn.execute(
        "DELETE FROM app_settings WHERE key = ?",
        params![SETTINGS_KEY],
    )
    .await
    .unwrap();
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        vec![SETTINGS_KEY.into(), SqlVal::Json(value)],
    )
    .await
    .unwrap();
}

async fn clear_settings(conn: &mut vitals_core::db::Conn) {
    conn.execute(
        "DELETE FROM app_settings WHERE key = ?",
        params![SETTINGS_KEY],
    )
    .await
    .unwrap();
}

fn all_on() -> EnabledModules {
    MODULE_REGISTRY
        .iter()
        .map(|s| (s.key.to_string(), true))
        .collect()
}

#[tokio::test]
async fn defaults_on_empty_db() {
    let (_db, mut conn) = test_conn().await;
    clear_settings(&mut conn).await;
    let state = get_enabled_modules(&mut conn, None).await;
    assert!(state["weight"]);
    assert!(state["garmin"]);
    assert!(state["labs"]);
    assert!(state["reports"]);
    assert!(!state["hevy"]);
    assert!(!state["glp1"]);
    assert_eq!(state, *DEFAULT_STATE);
}

#[tokio::test]
async fn core_forced_true_even_if_stored_false() {
    let (_db, mut conn) = test_conn().await;
    put_setting(
        &mut conn,
        json!({"weight": false, "labs": false, "hevy": true}),
    )
    .await;
    let state = get_enabled_modules(&mut conn, None).await;
    assert!(state["weight"]);
    assert!(state["labs"]);
    assert!(state["hevy"]);
}

#[tokio::test]
async fn set_optional_persists() {
    let (_db, mut conn) = test_conn().await;
    let returned = set_module_enabled(&mut conn, None, "hevy", true)
        .await
        .unwrap();
    assert!(returned["hevy"]);
    let fresh = get_enabled_modules(&mut conn, None).await;
    assert!(fresh["hevy"]);
}

#[tokio::test]
async fn toggle_isolation() {
    let (_db, mut conn) = test_conn().await;
    clear_settings(&mut conn).await;
    set_module_enabled(&mut conn, None, "hevy", true)
        .await
        .unwrap();
    set_module_enabled(&mut conn, None, "supplements", true)
        .await
        .unwrap();
    set_module_enabled(&mut conn, None, "hevy", false)
        .await
        .unwrap();
    let state = get_enabled_modules(&mut conn, None).await;
    assert!(!state["hevy"]);
    assert!(state["supplements"]);
    assert!(!state["glp1"]);
}

#[tokio::test]
async fn cannot_disable_core() {
    let (_db, mut conn) = test_conn().await;
    let err = set_module_enabled(&mut conn, None, "weight", false)
        .await
        .unwrap_err();
    assert!(matches!(err, ModuleToggleError::CoreModule(_)));
    assert!(err.is_client_error());
    assert_eq!(
        err.to_string(),
        "module 'weight' is core and cannot be disabled"
    );
}

#[tokio::test]
async fn unknown_module_raises() {
    let (_db, mut conn) = test_conn().await;
    let err = set_module_enabled(&mut conn, None, "does_not_exist", true)
        .await
        .unwrap_err();
    assert!(matches!(err, ModuleToggleError::UnknownModule(_)));
    assert_eq!(err.to_string(), "unknown module 'does_not_exist'");
}

#[tokio::test]
async fn unknown_keys_dropped() {
    let (_db, mut conn) = test_conn().await;
    put_setting(&mut conn, json!({"foobar": true, "hevy": true})).await;
    let state = get_enabled_modules(&mut conn, None).await;
    assert!(!state.contains_key("foobar"));
    assert!(state["hevy"]);
    let keys: BTreeSet<&String> = state.keys().collect();
    let expected: BTreeSet<String> = DEFAULT_STATE.keys().cloned().collect();
    assert_eq!(keys, expected.iter().collect::<BTreeSet<_>>());
}

#[tokio::test]
async fn malformed_value_falls_back() {
    let (_db, mut conn) = test_conn().await;
    put_setting(&mut conn, json!("garbage-not-a-dict")).await;
    let state = get_enabled_modules(&mut conn, None).await;
    assert_eq!(state, *DEFAULT_STATE);
}

#[tokio::test]
async fn redis_cache_is_read_through() {
    let (_db, mut conn) = test_conn().await;
    clear_settings(&mut conn).await;
    let redis = RedisHandle::memory();
    let mut primed = default_state();
    primed.insert("hevy".into(), true);
    prime_cache(Some(&redis), &primed).await;
    let cached: Value = serde_json::from_str(&redis.get(REDIS_KEY).await.unwrap()).unwrap();
    assert_eq!(cached["hevy"], Value::Bool(true));

    let state = get_enabled_modules(&mut conn, Some(&redis)).await;
    assert!(state["hevy"]);
}

#[tokio::test]
async fn get_primes_cache_from_db() {
    let (_db, mut conn) = test_conn().await;
    put_setting(&mut conn, json!({"glp1": true})).await;
    let redis = RedisHandle::memory();
    get_enabled_modules(&mut conn, Some(&redis)).await;
    let cached: Value = serde_json::from_str(&redis.get(REDIS_KEY).await.unwrap()).unwrap();
    assert_eq!(cached["glp1"], Value::Bool(true));
}

#[tokio::test]
async fn set_primes_cache_and_toggle_helper_flips() {
    let (_db, mut conn) = test_conn().await;
    let redis = RedisHandle::memory();
    let state = set_module_enabled(&mut conn, Some(&redis), "genetics", true)
        .await
        .unwrap();
    assert!(state["genetics"]);
    let cached: Value = serde_json::from_str(&redis.get(REDIS_KEY).await.unwrap()).unwrap();
    assert_eq!(cached["genetics"], Value::Bool(true));
    assert!(is_enabled(&mut conn, "genetics", Some(&redis)).await);

    let toggled = toggle_module(&mut conn, Some(&redis), "genetics")
        .await
        .unwrap();
    assert!(!toggled["genetics"]);
    assert!(!is_enabled(&mut conn, "genetics", Some(&redis)).await);
}

#[tokio::test]
async fn bottom_bar_is_five_fixed_columns_whatever_is_enabled() {
    let enabled = all_on();
    let keys: Vec<String> = bottom_slots(&enabled).into_iter().map(|s| s.key).collect();
    assert_eq!(keys, vec!["health", "nutrition", "lifestyle"]);

    for key in OPTIONAL_KEYS {
        let mut one_off = enabled.clone();
        one_off.insert(key.to_string(), false);
        assert_eq!(bottom_slots(&one_off).len(), BOTTOM_SLOT_COUNT, "{key}");
    }

    let core_only: EnabledModules = MODULE_REGISTRY
        .iter()
        .map(|s| (s.key.to_string(), s.category == "core"))
        .collect();
    let slots = bottom_slots(&core_only);
    let keys: Vec<String> = slots.iter().map(|s| s.key.clone()).collect();
    assert_eq!(keys, vec!["health", "markers"]);
    assert!(slots.iter().all(|s| !s.route.is_empty()));
}

#[test]
fn every_nav_module_has_a_known_rubric() {
    for spec in MODULE_REGISTRY {
        assert!(
            spec.rubric.is_empty() || NAV_RUBRICS.contains(&spec.rubric),
            "{}",
            spec.key
        );
    }
}

#[test]
fn bottom_bar_and_more_screen_cover_every_visible_module() {
    let enabled = all_on();
    let every: BTreeSet<&str> = nav_modules(&enabled, None).iter().map(|s| s.key).collect();
    let slots = bottom_slots(&enabled);
    assert_eq!(slots.len(), 3);

    let mut reachable: BTreeSet<&str> = BTreeSet::new();
    for slot in &slots {
        for s in nav_modules(&enabled, None) {
            if slot.routes.iter().any(|r| r == s.route) {
                reachable.insert(s.key);
            }
        }
        if NAV_RUBRICS.contains(&slot.key.as_str()) {
            for s in nav_modules(&enabled, Some(&slot.key)) {
                reachable.insert(s.key);
            }
        }
    }
    for rubric in more_rubrics(&enabled) {
        for s in nav_modules(&enabled, Some(&rubric)) {
            reachable.insert(s.key);
        }
    }
    assert_eq!(reachable, every);

    let by_rubric: Vec<&ModuleSpec> = NAV_RUBRICS
        .iter()
        .flat_map(|r| nav_modules(&enabled, Some(r)))
        .collect();
    assert_eq!(by_rubric, nav_modules(&enabled, None));
}

#[test]
fn a_module_with_its_own_column_does_not_light_up_its_rubric_too() {
    let enabled = all_on();
    let slots: std::collections::BTreeMap<String, modules_service::NavSlot> =
        bottom_slots(&enabled)
            .into_iter()
            .map(|s| (s.key.clone(), s))
            .collect();
    assert!(slots.contains_key("nutrition"));
    assert!(!slots["health"].routes.iter().any(|r| r == "/nutrition"));
}

#[test]
fn bottom_bar_keeps_three_slots_when_a_slot_module_is_off() {
    let mut enabled = all_on();
    enabled.insert("nutrition".into(), false);
    let keys: Vec<String> = bottom_slots(&enabled).into_iter().map(|s| s.key).collect();
    assert_eq!(keys, vec!["health", "lifestyle", "markers"]);
    assert_eq!(more_rubrics(&enabled), vec!["journal"]);
}

#[test]
fn disabled_optional_module_leaves_every_nav_surface() {
    for key in OPTIONAL_KEYS {
        let Some(spec) = module_spec(key) else {
            panic!("missing spec for {key}");
        };
        if spec.rubric.is_empty() {
            continue;
        }
        let mut enabled = all_on();
        enabled.insert((*key).to_string(), false);
        assert!(!nav_modules(&enabled, None).iter().any(|s| s.key == *key));
        assert!(!bottom_slots(&enabled)
            .iter()
            .flat_map(|slot| slot.routes.iter())
            .any(|r| r == spec.route));
    }
}

#[test]
fn core_and_optional_keys_cover_registry() {
    let all: BTreeSet<&str> = MODULE_REGISTRY.iter().map(|s| s.key).collect();
    let mut split: BTreeSet<&str> = BTreeSet::new();
    split.extend(CORE_KEYS);
    split.extend(OPTIONAL_KEYS);
    assert_eq!(split, all);
    for spec in MODULE_REGISTRY {
        if spec.category == "core" {
            assert!(CORE_KEYS.contains(&spec.key));
        } else {
            assert!(OPTIONAL_KEYS.contains(&spec.key));
        }
    }
    assert!(DEFAULT_STATE["weight"]);
    assert!(!DEFAULT_STATE["environment"]);
}

#[test]
fn module_registry_payload_matches_settings_api() {
    let payload = module_registry_payload();
    let arr = payload.as_array().unwrap();
    assert_eq!(arr.len(), MODULE_REGISTRY.len());
    let registry: std::collections::BTreeMap<String, Value> = arr
        .iter()
        .map(|m| (m["key"].as_str().unwrap().to_string(), m.clone()))
        .collect();
    assert_eq!(
        registry["genetics"],
        json!({"key": "genetics", "rubric": "markers", "core": false})
    );
    assert_eq!(registry["nutrition"]["rubric"], "health");
    assert_eq!(registry["weight"]["core"], true);
    assert_eq!(registry["body_comp"]["rubric"], "health");
}

#[test]
fn nav_payload_matches_session_api() {
    let enabled = all_on();
    let nav = nav_payload(&enabled);
    let item_keys: Vec<&str> = nav["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        item_keys,
        vec![
            "weight",
            "garmin",
            "environment",
            "hevy",
            "nutrition",
            "glp1",
            "hrt",
            "labs",
            "genetics",
            "supplements",
            "skincare",
            "interactions",
            "signals",
            "timeline",
            "reports",
            "charts",
        ]
    );
    assert_eq!(
        nav["items"][0],
        json!({"key": "weight", "route": "/weight", "rubric": "health", "eyebrow": ""})
    );
    let reports = nav["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["key"] == "reports")
        .unwrap();
    assert_eq!(reports["eyebrow"], "digest");
    assert!(!item_keys.contains(&"body_comp"));

    let slot_keys: Vec<&str> = nav["bottom_slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["key"].as_str().unwrap())
        .collect();
    assert_eq!(slot_keys, vec!["health", "nutrition", "lifestyle"]);
    let health = &nav["bottom_slots"][0];
    assert_eq!(health["label_key"], "nav.tab.health");
    assert_eq!(health["icon"], "weight");
    assert_eq!(health["route"], "/weight");
    assert!(health["routes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "/garmin"));

    assert_eq!(nav["more_rubrics"], json!(["markers", "journal"]));
    let more: Vec<&str> = nav["more_routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    assert_eq!(&more[..3], &["/more", "/share", "/settings"]);
    assert!(more.contains(&"/glp1"));

    let mut off = enabled.clone();
    off.insert("glp1".into(), false);
    let nav_off = nav_payload(&off);
    assert!(!nav_off["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["key"] == "glp1"));
    assert!(!nav_off["more_routes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r == "/glp1"));
    assert!(nav_off["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["key"] == "hrt"));
    assert!(more_routes(&off).iter().all(|r| r != "/glp1"));
}
