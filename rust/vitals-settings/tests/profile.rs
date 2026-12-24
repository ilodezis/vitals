use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

use serde_json::json;
use vitals_core::config::CoreConfig;
use vitals_core::db::{Db, DbRowHelpers};
use vitals_core::runtime_settings;
use vitals_core::timeutils::format_iso_dt;
use vitals_settings::profile_store::{
    apply_nutrition_goals, apply_profile, is_valid_timezone, load, read, read_nutrition_goals,
    read_profile, save, NutritionGoalsUpdate, ProfileUpdate, SETTINGS_KEY,
};

static LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestEnv {
    saved: Vec<(String, Option<String>)>,
    root: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "vitals-settings-profile-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::create_dir_all(&root);
        Self {
            saved: Vec::new(),
            root,
        }
    }

    fn remember(&mut self, key: &str) {
        if !self.saved.iter().any(|(k, _)| k == key) {
            self.saved.push((key.to_string(), std::env::var(key).ok()));
        }
    }

    fn set(&mut self, key: &str, value: &str) {
        self.remember(key);
        std::env::set_var(key, value);
    }

    fn remove(&mut self, key: &str) {
        self.remember(key);
        std::env::remove_var(key);
    }

    fn env_file(&mut self, content: &str) -> PathBuf {
        let path = self.root.join("test.env");
        std::fs::write(&path, content).unwrap();
        let path_str = path.to_string_lossy().to_string();
        self.set("VITALS_ENV_FILE", &path_str);
        path
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..).rev() {
            match value {
                Some(v) => std::env::set_var(&key, v),
                None => std::env::remove_var(&key),
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
        runtime_settings::clear();
    }
}

fn reset_runtime_overlay() {
    runtime_settings::clear();
}

async fn test_conn() -> (Db, vitals_core::db::Conn) {
    let db = Db::connect_memory().await.unwrap();
    vitals_core::migrate::migrate(&db).await.unwrap();
    let conn = db.acquire().await.unwrap();
    (db, conn)
}

fn base_env() -> TestEnv {
    let mut env = TestEnv::new();
    env.set("VITALS_DATABASE_URL", "sqlite::memory:");
    env
}

#[tokio::test]
async fn saved_profile_reaches_load_config_at_once() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    env.set("VITALS_HEIGHT_CM", "190");
    env.set("VITALS_USER_AGE", "18");
    env.set("VITALS_SEX", "male");
    env.remove("VITALS_USER_GOALS");
    let (_db, mut conn) = test_conn().await;

    assert_eq!(CoreConfig::load().unwrap().height_cm, 190.0);

    let written = apply_profile(
        &mut conn,
        &ProfileUpdate {
            height_cm: Some("176".into()),
            user_age: Some("31".into()),
            sex: Some("female".into()),
            user_goals: Some("a, b".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        written,
        [
            ("VITALS_HEIGHT_CM".to_string(), "176".to_string()),
            ("VITALS_SEX".to_string(), "female".to_string()),
            ("VITALS_USER_AGE".to_string(), "31".to_string()),
            ("VITALS_USER_GOALS".to_string(), "a, b".to_string()),
        ]
        .into_iter()
        .collect()
    );
    let cfg = CoreConfig::load().unwrap();
    assert_eq!(cfg.height_cm, 176.0);
    assert_eq!(cfg.sex, "female");
    assert_eq!(cfg.user_age, 31);
    assert_eq!(cfg.user_goals, vec!["a".to_string(), "b".to_string()]);
}

#[tokio::test]
async fn saved_nutrition_goals_reach_the_corridor() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    env.set("VITALS_NUTRITION_PROTEIN_TARGET_G", "150");
    env.remove("VITALS_NUTRITION_CALORIES_MIN");
    env.remove("VITALS_NUTRITION_CALORIES_MAX");
    let (_db, mut conn) = test_conn().await;

    let written = apply_nutrition_goals(
        &mut conn,
        &NutritionGoalsUpdate {
            nutrition_protein_target_g: Some("170".into()),
            nutrition_calories_min: Some("1600".into()),
            nutrition_calories_max: Some("2000".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(written.len(), 3);
    let cfg = CoreConfig::load().unwrap();
    assert_eq!(cfg.nutrition_protein_target_g, 170.0);
    assert_eq!(cfg.nutrition_calories_min, 1600);
    assert_eq!(cfg.nutrition_calories_max, 2000);
    let goals = read_nutrition_goals(&mut conn).await.unwrap();
    assert_eq!(goals["nutrition_protein_target_g"], "170");
    assert_eq!(goals["nutrition_calories_min"], "1600");
    assert_eq!(goals["nutrition_calories_max"], "2000");
}

#[tokio::test]
async fn saved_height_changes_overlay_value_immediately() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    env.set("VITALS_HEIGHT_CM", "190");
    env.set("VITALS_SEX", "male");
    let (_db, mut conn) = test_conn().await;
    assert_eq!(
        runtime_settings::env("VITALS_HEIGHT_CM").as_deref(),
        Some("190")
    );

    apply_profile(
        &mut conn,
        &ProfileUpdate {
            height_cm: Some("170".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        runtime_settings::env("VITALS_HEIGHT_CM").as_deref(),
        Some("170")
    );
    assert_eq!(CoreConfig::load().unwrap().height_cm, 170.0);
}

#[tokio::test]
async fn saved_timezone_moves_local_clock_at_once() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    env.set("VITALS_TIMEZONE", "Pacific/Pago_Pago"); // UTC-11
    env.remove("VITALS_HEIGHT_CM");
    let (_db, mut conn) = test_conn().await;
    let naive = jiff::civil::Date::constant(2026, 3, 10).at(12, 0, 0, 0);
    assert!(format_iso_dt(naive, false, true).ends_with("-11:00"));

    apply_profile(
        &mut conn,
        &ProfileUpdate {
            timezone: Some("Pacific/Kiritimati".into()), // UTC+14
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let cfg = CoreConfig::load().unwrap();
    assert_eq!(cfg.timezone, "Pacific/Kiritimati");
    assert!(format_iso_dt(naive, false, true).ends_with("+14:00"));
}

#[tokio::test]
async fn env_file_is_the_fallback_when_nothing_was_saved() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    let env_file = env.env_file("VITALS_HEIGHT_CM=181\nVITALS_NUTRITION_CALORIES_MIN=1400\n");
    env.set("VITALS_HEIGHT_CM", "181");
    env.remove("VITALS_SEX");
    env.remove("VITALS_NUTRITION_CALORIES_MAX");
    let (_db, mut conn) = test_conn().await;

    let profile = read_profile(&mut conn).await.unwrap();
    assert_eq!(profile["height_cm"], "181");
    assert_eq!(profile["sex"], "male");
    let goals = read_nutrition_goals(&mut conn).await.unwrap();
    assert_eq!(goals["nutrition_calories_min"], "1400");
    assert_eq!(goals["nutrition_calories_max"], "1700");
    assert_eq!(CoreConfig::load().unwrap().height_cm, 181.0);

    // A save wins over .env, and .env itself is left alone.
    apply_profile(
        &mut conn,
        &ProfileUpdate {
            height_cm: Some("175".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(read_profile(&mut conn).await.unwrap()["height_cm"], "175");
    assert!(std::fs::read_to_string(env_file)
        .unwrap()
        .contains("VITALS_HEIGHT_CM=181"));
}

#[tokio::test]
async fn startup_load_restores_the_overlay_from_the_db() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    env.set("VITALS_HEIGHT_CM", "190");
    let (_db, mut conn) = test_conn().await;
    save(
        &mut conn,
        [
            ("VITALS_HEIGHT_CM", "168"),
            ("VITALS_TIMEZONE", "Asia/Tokyo"),
        ],
    )
    .await
    .unwrap();

    runtime_settings::clear(); // a fresh process: overlay empty, row still there
    assert_eq!(CoreConfig::load().unwrap().height_cm, 190.0);

    let restored = load(&mut conn).await.unwrap();
    assert_eq!(restored["VITALS_HEIGHT_CM"], "168");
    assert_eq!(restored["VITALS_TIMEZONE"], "Asia/Tokyo");
    let cfg = CoreConfig::load().unwrap();
    assert_eq!(cfg.height_cm, 168.0);
    assert_eq!(cfg.timezone, "Asia/Tokyo");
}

#[tokio::test]
async fn save_merges_into_one_row() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let _env = base_env();
    let (_db, mut conn) = test_conn().await;
    save(&mut conn, [("VITALS_HEIGHT_CM", "180")])
        .await
        .unwrap();
    save(&mut conn, [("VITALS_SEX", "female")]).await.unwrap();
    let row = conn
        .query_one(
            "SELECT value FROM app_settings WHERE key = ?",
            vitals_core::params![SETTINGS_KEY],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.json("value"),
        Some(json!({"VITALS_HEIGHT_CM": "180", "VITALS_SEX": "female"}))
    );
}

#[tokio::test]
async fn save_refuses_keys_that_are_not_profile_settings() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    env.remove("VITALS_SESSION_SECRET");
    let (_db, mut conn) = test_conn().await;
    let err = save(&mut conn, [("VITALS_SESSION_SECRET", "x")])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not a profile setting"));
    assert_eq!(runtime_settings::env("VITALS_SESSION_SECRET"), None);
}

#[tokio::test]
async fn malformed_row_reads_as_no_overrides() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let _env = base_env();
    let (_db, mut conn) = test_conn().await;
    runtime_settings::set_env("VITALS_HEIGHT_CM", "123");
    conn.execute(
        "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        vec![
            SETTINGS_KEY.into(),
            vitals_core::db::SqlVal::Json(json!({"VITALS_HEIGHT_CM": 5, "BOGUS": "1"})),
        ],
    )
    .await
    .unwrap();
    assert!(load(&mut conn).await.unwrap().is_empty());
    // load replaces the whole overlay, so the stale transient value is gone.
    assert_eq!(runtime_settings::env("VITALS_HEIGHT_CM"), None);
}

#[tokio::test]
async fn unknown_timezone_is_not_saved() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    env.remove("VITALS_TIMEZONE");
    let (_db, mut conn) = test_conn().await;
    let written = apply_profile(
        &mut conn,
        &ProfileUpdate {
            timezone: Some("Mars/Olympus".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(written.is_empty());
    assert_eq!(runtime_settings::env("VITALS_TIMEZONE"), None);
    assert!(is_valid_timezone("Europe/Berlin"));
    assert!(!is_valid_timezone("Mars/Olympus"));
}

#[tokio::test]
async fn read_profile_defaults_and_field_rules() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    let missing = env.root.join("nonexistent.env");
    env.set("VITALS_ENV_FILE", &missing.to_string_lossy());
    for key in [
        "VITALS_HEIGHT_CM",
        "VITALS_SEX",
        "VITALS_USER_AGE",
        "VITALS_TIMEZONE",
        "VITALS_USER_PROGRAM",
        "VITALS_USER_GOALS",
        "VITALS_NUTRITION_PROTEIN_TARGET_G",
        "VITALS_NUTRITION_CALORIES_MIN",
        "VITALS_NUTRITION_CALORIES_MAX",
    ] {
        env.remove(key);
    }
    let (_db, mut conn) = test_conn().await;

    let profile = read_profile(&mut conn).await.unwrap();
    assert_eq!(profile["height_cm"], "190");
    assert_eq!(profile["sex"], "male");
    assert_eq!(profile["user_age"], "18");
    assert_eq!(profile["timezone"], "Europe/Chisinau");
    assert_eq!(profile["user_program"], "");
    assert_eq!(profile["user_goals"], "");
    let goals = read_nutrition_goals(&mut conn).await.unwrap();
    assert_eq!(goals["nutrition_protein_target_g"], "150");
    assert_eq!(goals["nutrition_calories_min"], "1300");
    assert_eq!(goals["nutrition_calories_max"], "1700");

    let written = apply_profile(
        &mut conn,
        &ProfileUpdate {
            user_program: Some("  Fat   loss  and toning ".into()),
            user_age: Some("abc".into()),
            sex: Some("robot".into()),
            height_cm: Some("   ".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(written["VITALS_USER_PROGRAM"], "Fat loss and toning");
    assert_eq!(
        read(&mut conn).await.unwrap()["VITALS_USER_PROGRAM"],
        "Fat loss and toning"
    );
    // A malformed stored value is ignored on read.
    conn.execute(
        "UPDATE app_settings SET value = ? WHERE key = ?",
        vec![
            vitals_core::db::SqlVal::Json(json!({"VITALS_HEIGHT_CM": 5})),
            SETTINGS_KEY.into(),
        ],
    )
    .await
    .unwrap();
    assert!(read(&mut conn).await.unwrap().is_empty());
}

#[tokio::test]
async fn unreadable_env_file_returns_error_instead_of_defaults() {
    let _lock = LOCK.lock().await;
    reset_runtime_overlay();
    let mut env = base_env();
    let bad_env = env.root.join("corrupted.env");
    std::fs::write(&bad_env, b"\xff\xfe\nVITALS_HEIGHT_CM=185\n").unwrap();
    env.set("VITALS_ENV_FILE", &bad_env.to_string_lossy());
    let (_db, mut conn) = test_conn().await;

    assert!(matches!(
        read_profile(&mut conn).await,
        Err(vitals_core::CoreError::Internal(_))
    ));
    assert!(matches!(
        read_nutrition_goals(&mut conn).await,
        Err(vitals_core::CoreError::Internal(_))
    ));
}
