//! Environment-driven configuration (core + web).
//! Mirrors `vitals/config.py` and `web/config.py`.

use crate::runtime_settings;
use std::sync::OnceLock;

pub const DEFAULT_DB_STATEMENT_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_DB_POOL_SIZE: u32 = 20;
pub const DEFAULT_DB_MAX_OVERFLOW: u32 = 10;
pub const DEFAULT_DB_POOL_TIMEOUT: u64 = 30;
pub const DEFAULT_DB_POOL_RECYCLE: u64 = 1800;
pub const DEFAULT_TIMEZONE: &str = "Europe/Chisinau";
pub const DEFAULT_LLM_MODEL_DIGEST: &str = "anthropic/claude-sonnet-4.6";
pub const DEFAULT_LLM_MODEL_PARSER: &str = "anthropic/claude-haiku-5.5";
pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_HEVY_BASE_URL: &str = "https://api.hevyapp.com";
pub const DEFAULT_GARMIN_TOKEN_DIR: &str = "/data/garmin_session";
pub const DEFAULT_ENV_STATION_ID: &str = "bedroom";
pub const DEFAULT_ENV_POLL_SECONDS: i64 = 10;
pub const ENV_POLL_SECONDS_RANGE: (i64, i64) = (5, 60);
pub const DEFAULT_ENV_CUBIC_INTERVAL_SECONDS: i64 = 30;
pub const ENV_CUBIC_INTERVAL_RANGE: (i64, i64) = (10, 300);
pub const DEFAULT_ENV_EFFECTIVE_DELAY_SECONDS: i64 = 45;
pub const DEFAULT_ENV_STALE_SECONDS: i64 = 90;

pub const SESSION_COOKIE: &str = "vitals_session";
pub const DEFAULT_SESSION_TTL: i64 = 30 * 24 * 3600;
pub const API_PATH_PREFIX: &str = "/api/";
pub const PENDING_2FA_COOKIE: &str = "vitals_2fa";
pub const PENDING_2FA_TTL: i64 = 300;
pub const PASSKEY_CEREMONY_COOKIE: &str = "vitals_passkey";
pub const PASSKEY_CEREMONY_TTL: i64 = 300;
pub const DEFAULT_MCP_REDIRECT_HOSTS: &[&str] = &[
    "claude.ai",
    "chatgpt.com",
    "oauth-redirect.googleusercontent.com",
];
pub const MIN_MCP_AGENT_TOKEN_LENGTH: usize = 32;

fn env_int(name: &str, default: i64) -> i64 {
    match runtime_settings::env(name) {
        Some(raw) => raw.trim().parse::<i64>().unwrap_or(default),
        None => default,
    }
}

fn env_float(name: &str, default: f64) -> f64 {
    match runtime_settings::env(name) {
        Some(raw) => raw.trim().parse::<f64>().unwrap_or(default),
        None => default,
    }
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(raw) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

fn pos_int_env(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(raw) => {
            let t = raw.trim();
            if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
                t.parse::<u64>().ok().filter(|v| *v > 0).unwrap_or(default)
            } else {
                default
            }
        }
        Err(_) => default,
    }
}

fn csv_env(name: &str, default: &[&str]) -> Vec<String> {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => {
            let vals: Vec<String> = raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if vals.is_empty() {
                default.iter().map(|s| s.to_string()).collect()
            } else {
                vals
            }
        }
        _ => default.iter().map(|s| s.to_string()).collect(),
    }
}

/// Pool and per-statement timeout settings shared by `Db::connect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbSettings {
    pub statement_timeout_ms: u64,
    pub pool_size: u32,
    pub max_overflow: u32,
    pub pool_timeout: u64,
    pub pool_recycle: u64,
}

impl Default for DbSettings {
    fn default() -> Self {
        Self {
            statement_timeout_ms: DEFAULT_DB_STATEMENT_TIMEOUT_MS,
            pool_size: DEFAULT_DB_POOL_SIZE,
            max_overflow: DEFAULT_DB_MAX_OVERFLOW,
            pool_timeout: DEFAULT_DB_POOL_TIMEOUT,
            pool_recycle: DEFAULT_DB_POOL_RECYCLE,
        }
    }
}

impl DbSettings {
    /// Read the `VITALS_DB_*` variables without requiring the rest of the
    /// config (notably `VITALS_DATABASE_URL`, which tests often omit).
    pub fn from_env() -> Self {
        Self {
            statement_timeout_ms: pos_int_env(
                "VITALS_DB_STATEMENT_TIMEOUT_MS",
                DEFAULT_DB_STATEMENT_TIMEOUT_MS,
            ),
            pool_size: pos_int_env("VITALS_DB_POOL_SIZE", DEFAULT_DB_POOL_SIZE as u64) as u32,
            max_overflow: pos_int_env("VITALS_DB_MAX_OVERFLOW", DEFAULT_DB_MAX_OVERFLOW as u64)
                as u32,
            pool_timeout: pos_int_env("VITALS_DB_POOL_TIMEOUT", DEFAULT_DB_POOL_TIMEOUT),
            pool_recycle: pos_int_env("VITALS_DB_POOL_RECYCLE", DEFAULT_DB_POOL_RECYCLE),
        }
    }

    pub fn from_config(cfg: &CoreConfig) -> Self {
        Self {
            statement_timeout_ms: cfg.db_statement_timeout_ms,
            pool_size: cfg.db_pool_size,
            max_overflow: cfg.db_max_overflow,
            pool_timeout: cfg.db_pool_timeout,
            pool_recycle: cfg.db_pool_recycle,
        }
    }

    /// SQLAlchemy semantics: `pool_size + max_overflow` total connections.
    pub fn pg_max_connections(&self) -> u32 {
        self.pool_size.saturating_add(self.max_overflow).max(1)
    }
}

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub database_url: String,
    pub redis_url: String,
    pub timezone: String,
    pub height_cm: f64,
    pub sex: String,
    pub body_fat_source: String,
    pub user_age: i64,
    pub user_program: String,
    pub user_goals: Vec<String>,
    pub openrouter_api_key: String,
    pub openrouter_base_url: String,
    pub openrouter_http_referer: Option<String>,
    pub openrouter_x_title: Option<String>,
    pub llm_model_digest: String,
    pub llm_model_parser: String,
    pub llm_model_brief: String,
    pub nutrition_protein_target_g: f64,
    pub nutrition_calories_min: i64,
    pub nutrition_calories_max: i64,
    pub hevy_api_key: String,
    pub hevy_base_url: String,
    pub garmin_email: String,
    pub garmin_password: String,
    pub garmin_token_dir: String,
    pub telegram_bot_token: String,
    pub telegram_chat_id: String,
    pub telegram_webhook_path: String,
    pub telegram_webhook_secret: String,
    pub env_station_url: String,
    pub env_station_user: String,
    pub env_station_password: String,
    pub env_station_id: String,
    pub env_poll_seconds: i64,
    pub env_cubic_url: String,
    pub env_cubic_interval_seconds: i64,
    pub db_statement_timeout_ms: u64,
    pub db_pool_size: u32,
    pub db_max_overflow: u32,
    pub db_pool_timeout: u64,
    pub db_pool_recycle: u64,
}

impl CoreConfig {
    pub fn load() -> Result<Self, String> {
        let database_url = std::env::var("VITALS_DATABASE_URL")
            .map_err(|_| "VITALS_DATABASE_URL is not set".to_string())?;
        if database_url.trim().is_empty() {
            return Err("VITALS_DATABASE_URL is not set".to_string());
        }
        let redis_url = std::env::var("VITALS_REDIS_URL")
            .unwrap_or_else(|_| "redis://vitals_redis:6379/0".to_string());
        let sex_raw = runtime_settings::env("VITALS_SEX").unwrap_or_else(|| "male".to_string());
        let sex = sex_raw.trim().to_ascii_lowercase();
        let sex = if sex == "female" { "female" } else { "male" }.to_string();
        let bfs = runtime_settings::env("VITALS_BODY_FAT_SOURCE")
            .unwrap_or_else(|| "latest".to_string())
            .trim()
            .to_ascii_lowercase();
        let body_fat_source = if matches!(bfs.as_str(), "latest" | "navy" | "bia") {
            bfs
        } else {
            "latest".to_string()
        };
        let user_program = runtime_settings::env("VITALS_USER_PROGRAM")
            .unwrap_or_else(|| {
                "рекомпозиция тела (снижение жира, сохраняя мышцы) на протоколе GLP-1, с силовыми тренировками и отслеживанием восстановления".to_string()
            });
        let goals_raw = runtime_settings::env("VITALS_USER_GOALS").unwrap_or_default();
        let user_goals = if goals_raw.trim().is_empty() {
            vec!["снижение жира".to_string(), "сохранение мышц".to_string()]
        } else {
            goals_raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        let timezone = runtime_settings::env("VITALS_TIMEZONE")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_TIMEZONE.to_string());
        let db = DbSettings::from_env();
        Ok(Self {
            database_url,
            redis_url,
            timezone,
            height_cm: env_float("VITALS_HEIGHT_CM", 190.0),
            sex,
            body_fat_source,
            user_age: env_int("VITALS_USER_AGE", 18),
            user_program,
            user_goals,
            openrouter_api_key: std::env::var("VITALS_OPENROUTER_API_KEY").unwrap_or_default(),
            openrouter_base_url: std::env::var("VITALS_OPENROUTER_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_OPENROUTER_BASE_URL.to_string()),
            openrouter_http_referer: std::env::var("VITALS_OPENROUTER_HTTP_REFERER")
                .ok()
                .filter(|s| !s.is_empty()),
            openrouter_x_title: std::env::var("VITALS_OPENROUTER_X_TITLE")
                .ok()
                .filter(|s| !s.is_empty()),
            llm_model_digest: std::env::var("VITALS_LLM_MODEL_DIGEST")
                .unwrap_or_else(|_| DEFAULT_LLM_MODEL_DIGEST.to_string()),
            llm_model_parser: std::env::var("VITALS_LLM_MODEL_PARSER")
                .unwrap_or_else(|_| DEFAULT_LLM_MODEL_PARSER.to_string()),
            llm_model_brief: std::env::var("VITALS_LLM_MODEL_BRIEF")
                .unwrap_or_default()
                .trim()
                .to_string(),
            nutrition_protein_target_g: env_float("VITALS_NUTRITION_PROTEIN_TARGET_G", 150.0),
            nutrition_calories_min: env_int("VITALS_NUTRITION_CALORIES_MIN", 1300),
            nutrition_calories_max: env_int("VITALS_NUTRITION_CALORIES_MAX", 1700),
            hevy_api_key: std::env::var("VITALS_HEVY_API_KEY").unwrap_or_default(),
            hevy_base_url: std::env::var("VITALS_HEVY_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_HEVY_BASE_URL.to_string()),
            garmin_email: std::env::var("VITALS_GARMIN_EMAIL").unwrap_or_default(),
            garmin_password: std::env::var("VITALS_GARMIN_PASSWORD").unwrap_or_default(),
            garmin_token_dir: std::env::var("VITALS_GARMIN_TOKEN_DIR")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_GARMIN_TOKEN_DIR.to_string()),
            telegram_bot_token: std::env::var("VITALS_TELEGRAM_BOT_TOKEN")
                .unwrap_or_default()
                .trim()
                .to_string(),
            telegram_chat_id: std::env::var("VITALS_TELEGRAM_CHAT_ID")
                .unwrap_or_default()
                .trim()
                .to_string(),
            telegram_webhook_path: std::env::var("VITALS_TELEGRAM_WEBHOOK_PATH")
                .unwrap_or_default()
                .trim()
                .to_string(),
            telegram_webhook_secret: std::env::var("VITALS_TELEGRAM_WEBHOOK_SECRET")
                .unwrap_or_default()
                .trim()
                .to_string(),
            env_station_url: std::env::var("VITALS_ENV_STATION_URL")
                .unwrap_or_default()
                .trim()
                .to_string(),
            env_station_user: std::env::var("VITALS_ENV_STATION_USER").unwrap_or_default(),
            env_station_password: std::env::var("VITALS_ENV_STATION_PASSWORD").unwrap_or_default(),
            env_station_id: std::env::var("VITALS_ENV_STATION_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_ENV_STATION_ID.to_string())
                .trim()
                .chars()
                .take(16)
                .collect(),
            env_poll_seconds: env_int("VITALS_ENV_POLL_SECONDS", DEFAULT_ENV_POLL_SECONDS)
                .clamp(ENV_POLL_SECONDS_RANGE.0, ENV_POLL_SECONDS_RANGE.1),
            env_cubic_url: std::env::var("VITALS_ENV_CUBIC_URL")
                .or_else(|_| std::env::var("VITALS_CUBIC_URL"))
                .unwrap_or_default()
                .trim()
                .to_string(),
            env_cubic_interval_seconds: env_int(
                "VITALS_ENV_CUBIC_INTERVAL_SECONDS",
                DEFAULT_ENV_CUBIC_INTERVAL_SECONDS,
            )
            .clamp(ENV_CUBIC_INTERVAL_RANGE.0, ENV_CUBIC_INTERVAL_RANGE.1),
            db_statement_timeout_ms: db.statement_timeout_ms,
            db_pool_size: db.pool_size,
            db_max_overflow: db.max_overflow,
            db_pool_timeout: db.pool_timeout,
            db_pool_recycle: db.pool_recycle,
        })
    }

    pub fn load_cached() -> &'static CoreConfig {
        static CACHE: OnceLock<CoreConfig> = OnceLock::new();
        CACHE.get_or_init(|| {
            Self::load().unwrap_or_else(|e| {
                tracing::warn!("config load failed: {e}");
                Self::defaults()
            })
        })
    }

    pub fn defaults() -> Self {
        Self {
            database_url: "sqlite://local_vitals.db".to_string(),
            redis_url: "redis://localhost:6379/0".to_string(),
            timezone: DEFAULT_TIMEZONE.to_string(),
            height_cm: 190.0,
            sex: "male".to_string(),
            body_fat_source: "latest".to_string(),
            user_age: 18,
            user_program: "рекомпозиция тела (снижение жира, сохраняя мышцы) на протоколе GLP-1, с силовыми тренировками и отслеживанием восстановления".to_string(),
            user_goals: vec!["снижение жира".to_string(), "сохранение мышц".to_string()],
            openrouter_api_key: String::new(),
            openrouter_base_url: DEFAULT_OPENROUTER_BASE_URL.to_string(),
            openrouter_http_referer: None,
            openrouter_x_title: None,
            llm_model_digest: DEFAULT_LLM_MODEL_DIGEST.to_string(),
            llm_model_parser: DEFAULT_LLM_MODEL_PARSER.to_string(),
            llm_model_brief: String::new(),
            nutrition_protein_target_g: 150.0,
            nutrition_calories_min: 1300,
            nutrition_calories_max: 1700,
            hevy_api_key: String::new(),
            hevy_base_url: DEFAULT_HEVY_BASE_URL.to_string(),
            garmin_email: String::new(),
            garmin_password: String::new(),
            garmin_token_dir: DEFAULT_GARMIN_TOKEN_DIR.to_string(),
            telegram_bot_token: String::new(),
            telegram_chat_id: String::new(),
            telegram_webhook_path: String::new(),
            telegram_webhook_secret: String::new(),
            env_station_url: String::new(),
            env_station_user: String::new(),
            env_station_password: String::new(),
            env_station_id: DEFAULT_ENV_STATION_ID.to_string(),
            env_poll_seconds: DEFAULT_ENV_POLL_SECONDS,
            env_cubic_url: String::new(),
            env_cubic_interval_seconds: DEFAULT_ENV_CUBIC_INTERVAL_SECONDS,
            db_statement_timeout_ms: DEFAULT_DB_STATEMENT_TIMEOUT_MS,
            db_pool_size: DEFAULT_DB_POOL_SIZE,
            db_max_overflow: DEFAULT_DB_MAX_OVERFLOW,
            db_pool_timeout: DEFAULT_DB_POOL_TIMEOUT,
            db_pool_recycle: DEFAULT_DB_POOL_RECYCLE,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebConfig {
    pub session_secret: String,
    pub auth_username: String,
    pub auth_password_hash: String,
    pub session_ttl: i64,
    pub cookie_secure: bool,
    pub cookie_samesite: String,
    pub mcp_client_id: String,
    pub mcp_client_secret: String,
    pub mcp_redirect_hosts: Vec<String>,
    pub mcp_agent_token: String,
    pub external_api_token: String,
    pub public_origin: String,
}

impl WebConfig {
    pub fn load() -> Result<Self, String> {
        let session_secret = std::env::var("VITALS_SESSION_SECRET")
            .map_err(|_| "VITALS_SESSION_SECRET is not set".to_string())?;
        if session_secret.is_empty() {
            return Err("VITALS_SESSION_SECRET is not set".to_string());
        }
        let auth_username = std::env::var("VITALS_AUTH_USERNAME")
            .map_err(|_| "VITALS_AUTH_USERNAME is not set".to_string())?;
        if auth_username.is_empty() {
            return Err("VITALS_AUTH_USERNAME is not set".to_string());
        }
        let password_hash = std::env::var("VITALS_AUTH_PASSWORD_HASH").unwrap_or_default();
        let agent_token = std::env::var("VITALS_MCP_AGENT_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();
        if !agent_token.is_empty() && agent_token.chars().count() < MIN_MCP_AGENT_TOKEN_LENGTH {
            return Err(format!(
                "VITALS_MCP_AGENT_TOKEN must be at least {MIN_MCP_AGENT_TOKEN_LENGTH} characters (or leave it empty to disable it)"
            ));
        }
        let hosts = csv_env("VITALS_MCP_REDIRECT_HOSTS", DEFAULT_MCP_REDIRECT_HOSTS)
            .into_iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        Ok(Self {
            session_secret,
            auth_username,
            auth_password_hash: password_hash,
            session_ttl: pos_int_env("VITALS_SESSION_TTL", DEFAULT_SESSION_TTL as u64) as i64,
            cookie_secure: env_bool("VITALS_COOKIE_SECURE", true),
            cookie_samesite: std::env::var("VITALS_COOKIE_SAMESITE")
                .unwrap_or_else(|_| "lax".to_string()),
            mcp_client_id: std::env::var("VITALS_MCP_CLIENT_ID")
                .unwrap_or_else(|_| "vitals-claude-connector".to_string()),
            mcp_client_secret: std::env::var("VITALS_MCP_CLIENT_SECRET").unwrap_or_default(),
            mcp_redirect_hosts: hosts,
            mcp_agent_token: agent_token,
            external_api_token: std::env::var("VITALS_EXTERNAL_API_TOKEN").unwrap_or_default(),
            public_origin: std::env::var("VITALS_PUBLIC_ORIGIN")
                .unwrap_or_default()
                .trim()
                .to_string(),
        })
    }
}

/// All registry modules switched on (used by tests/UI fixtures).
pub fn default_modules_all() -> Vec<(&'static str, bool)> {
    vec![
        ("weight", true),
        ("garmin", true),
        ("environment", true),
        ("hevy", true),
        ("nutrition", true),
        ("glp1", true),
        ("hrt", true),
        ("labs", true),
        ("genetics", true),
        ("supplements", true),
        ("skincare", true),
        ("interactions", true),
        ("signals", true),
        ("body_comp", true),
        ("timeline", true),
        ("reports", true),
        ("charts", true),
    ]
}

/// The `enabled_modules` map a fresh database ends up with after the Python
/// Alembic chain through 0041: migration 0012 seeded the initial optional
/// modules ON, 0013/0015/0016/0018 merged nutrition/body_comp/interactions/
/// timeline ON, while `environment` (0035), `hrt` (0024) and `signals` (0029)
/// were never merged and therefore stay off. `charts` is a core module that
/// `modules_service::sanitize` force-enables even when absent from the row.
pub fn seeded_modules() -> Vec<(&'static str, bool)> {
    vec![
        ("weight", true),
        ("garmin", true),
        ("environment", false),
        ("hevy", true),
        ("nutrition", true),
        ("glp1", true),
        ("hrt", false),
        ("labs", true),
        ("genetics", true),
        ("supplements", true),
        ("skincare", true),
        ("interactions", true),
        ("signals", false),
        ("body_comp", true),
        ("timeline", true),
        ("reports", true),
        ("charts", true),
    ]
}

pub fn core_module_keys() -> &'static [&'static str] {
    &["weight", "garmin", "labs", "reports", "charts"]
}
