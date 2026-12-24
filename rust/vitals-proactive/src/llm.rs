//! Injectable LLM boundary for the proactive layer.
//!
//! Services accept `&dyn Llm` so tests can record calls and answer without a
//! network; production jobs share a cached `LlmClient` keyed by the active
//! configuration.

use std::sync::{Mutex, OnceLock};

use async_trait::async_trait;
use serde_json::Value;
use vitals_core::config::CoreConfig;
use vitals_core::runtime_settings;
use vitals_integrations::llm::{CompleteOptions, ExtractOptions, LlmClient, LlmConfig, LlmError};

#[async_trait]
pub trait Llm: Send + Sync {
    fn digest_model(&self) -> Option<String>;
    fn brief_model(&self) -> Option<String> {
        self.digest_model()
    }
    async fn complete_text(
        &self,
        prompt: &str,
        options: CompleteOptions,
    ) -> Result<String, LlmError>;
    async fn extract_json(&self, prompt: &str, options: ExtractOptions) -> Result<Value, LlmError>;
}

#[async_trait]
impl Llm for LlmClient {
    fn digest_model(&self) -> Option<String> {
        Some(LlmClient::digest_model(self).to_string())
    }

    fn brief_model(&self) -> Option<String> {
        Some(LlmClient::brief_model(self).to_string())
    }

    async fn complete_text(
        &self,
        prompt: &str,
        options: CompleteOptions,
    ) -> Result<String, LlmError> {
        LlmClient::complete_text(self, prompt, options).await
    }

    async fn extract_json(&self, prompt: &str, options: ExtractOptions) -> Result<Value, LlmError> {
        LlmClient::extract_json(self, prompt, options).await
    }
}

/// `CoreConfig::load()` with a fallback to defaults + minimal LLM/channel env
/// overrides when `VITALS_DATABASE_URL` is absent (unit tests, offline tools).
pub fn load_config() -> CoreConfig {
    match CoreConfig::load() {
        Ok(config) => config,
        Err(_) => {
            let mut cfg = CoreConfig::defaults();
            let env_str = |key: &str| runtime_settings::env(key).map(|v| v.trim().to_string());
            if let Some(v) = env_str("VITALS_TIMEZONE").filter(|v| !v.is_empty()) {
                cfg.timezone = v;
            }
            if let Some(v) =
                env_str("VITALS_NUTRITION_PROTEIN_TARGET_G").and_then(|v| v.parse::<f64>().ok())
            {
                cfg.nutrition_protein_target_g = v;
            }
            if let Some(v) = env_str("VITALS_OPENROUTER_API_KEY") {
                cfg.openrouter_api_key = v;
            }
            if let Some(v) = env_str("VITALS_OPENROUTER_BASE_URL").filter(|v| !v.is_empty()) {
                cfg.openrouter_base_url = v;
            }
            cfg.openrouter_http_referer =
                env_str("VITALS_OPENROUTER_HTTP_REFERER").filter(|v| !v.is_empty());
            cfg.openrouter_x_title = env_str("VITALS_OPENROUTER_X_TITLE").filter(|v| !v.is_empty());
            if let Some(v) = env_str("VITALS_LLM_MODEL_DIGEST").filter(|v| !v.is_empty()) {
                cfg.llm_model_digest = v;
            }
            if let Some(v) = env_str("VITALS_LLM_MODEL_PARSER").filter(|v| !v.is_empty()) {
                cfg.llm_model_parser = v;
            }
            if let Some(v) = env_str("VITALS_LLM_MODEL_BRIEF") {
                cfg.llm_model_brief = v;
            }
            if let Some(v) = env_str("VITALS_TELEGRAM_BOT_TOKEN") {
                cfg.telegram_bot_token = v;
            }
            if let Some(v) = env_str("VITALS_TELEGRAM_CHAT_ID") {
                cfg.telegram_chat_id = v;
            }
            cfg
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ClientKey {
    generation: u64,
    api_key: String,
    base_url: String,
    http_referer: Option<String>,
    x_title: Option<String>,
    model_digest: String,
    model_parser: String,
    model_brief: String,
}

impl ClientKey {
    fn from_config(cfg: &CoreConfig) -> Self {
        Self {
            generation: runtime_settings::generation(),
            api_key: cfg.openrouter_api_key.clone(),
            base_url: cfg.openrouter_base_url.clone(),
            http_referer: cfg.openrouter_http_referer.clone(),
            x_title: cfg.openrouter_x_title.clone(),
            model_digest: cfg.llm_model_digest.clone(),
            model_parser: cfg.llm_model_parser.clone(),
            model_brief: cfg.llm_model_brief.clone(),
        }
    }
}

static CLIENT_CACHE: OnceLock<Mutex<Option<(ClientKey, LlmClient)>>> = OnceLock::new();

/// Return a pooled `LlmClient` reflecting the active configuration, rebuilding
/// only when runtime settings or relevant config fields change.
pub fn llm_client() -> LlmClient {
    let cfg = load_config();
    let key = ClientKey::from_config(&cfg);
    let cache = CLIENT_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cache.lock() {
        if let Some((cached_key, cached_client)) = guard.as_ref() {
            if *cached_key == key {
                return cached_client.clone();
            }
        }
        let client = LlmClient::new(LlmConfig::from_core(&cfg));
        *guard = Some((key, client.clone()));
        return client;
    }
    LlmClient::new(LlmConfig::from_core(&cfg))
}
