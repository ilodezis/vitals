#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use vitals_core::db::{Conn, Db};
use vitals_integrations::llm::{CompleteOptions, ExtractOptions, LlmError};
use vitals_notify::channels::{Buttons, Notifier, NotifyResult};
use vitals_proactive::llm::Llm;

pub async fn setup() -> Db {
    let db = Db::connect_memory().await.expect("memory db");
    vitals_core::migrate::migrate(&db).await.expect("migrate");
    {
        let mut conn = db.acquire().await.expect("conn");
        conn.execute("DELETE FROM skincare_products", vec![])
            .await
            .expect("clear seeded skincare products");
        // Mirror tests/conftest.py's client/all_modules_on fixtures: migrations
        // leave environment/hrt/signals off, service tests opt into all-on.
        let all_on = Value::Object(
            vitals_core::config::default_modules_all()
                .into_iter()
                .map(|(k, v)| (k.to_string(), Value::Bool(v)))
                .collect(),
        );
        conn.execute(
            "INSERT INTO app_settings (key, value, created_at, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            vec![
                "enabled_modules".into(),
                vitals_core::db::SqlVal::Json(all_on),
            ],
        )
        .await
        .expect("seed all modules on");
        conn.commit().await.expect("commit setup");
    }
    vitals_core::conflict_registrations::register_all_resolvers();
    db
}

/// Test connection wrapper: the Rust services take `&mut Conn` and expect the
/// caller to own commit/rollback, while these ported tests (like the Python
/// suite's autocommit session) seed data in short blocks and drop the binding.
/// Commit any open transaction asynchronously before returning the connection
/// to the pool; `Drop` of the underlying `Conn` still rolls back on failure.
pub struct TestConn(Option<Conn>);

impl std::ops::Deref for TestConn {
    type Target = Conn;
    fn deref(&self) -> &Conn {
        self.0.as_ref().expect("conn")
    }
}

impl std::ops::DerefMut for TestConn {
    fn deref_mut(&mut self) -> &mut Conn {
        self.0.as_mut().expect("conn")
    }
}

impl Drop for TestConn {
    fn drop(&mut self) {
        let Some(mut conn) = self.0.take() else {
            return;
        };
        if !conn.is_in_transaction() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = conn.commit().await;
            });
        }
    }
}

pub async fn conn_of(db: &Db) -> TestConn {
    TestConn(Some(db.acquire().await.expect("conn")))
}

pub fn date(y: i16, m: i8, d: i8) -> jiff::civil::Date {
    jiff::civil::Date::new(y, m, d).expect("date")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sent {
    pub text: String,
    pub buttons: Option<Buttons>,
    pub reply_to: Option<String>,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    pub message_id: String,
    pub text: String,
    pub buttons: Option<Buttons>,
}

pub struct FakeNotifier {
    pub sent: Mutex<Vec<Sent>>,
    pub acks: Mutex<Vec<(String, String)>>,
    pub edits: Mutex<Vec<Edit>>,
    pub fail: Mutex<bool>,
    pub failures_left: Mutex<usize>,
    pub fail_edits: Mutex<bool>,
    next_id: Mutex<i64>,
}

impl FakeNotifier {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            acks: Mutex::new(Vec::new()),
            edits: Mutex::new(Vec::new()),
            fail: Mutex::new(false),
            failures_left: Mutex::new(0),
            fail_edits: Mutex::new(false),
            next_id: Mutex::new(700),
        })
    }

    pub fn refuse_edits(&self) {
        *self.fail_edits.lock().unwrap() = true;
    }

    pub fn failing(failures: usize) -> Arc<Self> {
        let n = Self::new();
        *n.failures_left.lock().unwrap() = failures;
        n
    }

    pub fn sent_list(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }

    pub fn acks_list(&self) -> Vec<(String, String)> {
        self.acks.lock().unwrap().clone()
    }

    pub fn edits_list(&self) -> Vec<Edit> {
        self.edits.lock().unwrap().clone()
    }
}

#[async_trait]
impl Notifier for FakeNotifier {
    fn channel(&self) -> &str {
        "telegram"
    }

    async fn send(
        &self,
        text: &str,
        buttons: Option<&Buttons>,
        reply_to: Option<&str>,
    ) -> NotifyResult<String> {
        {
            let fail = self.fail.lock().unwrap();
            if *fail {
                return Err("telegram is having a bad minute".to_string());
            }
            let mut left = self.failures_left.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err("telegram is having a bad minute".to_string());
            }
        }
        let mut next = self.next_id.lock().unwrap();
        *next += 1;
        let id = next.to_string();
        self.sent.lock().unwrap().push(Sent {
            text: text.to_string(),
            buttons: buttons.cloned(),
            reply_to: reply_to.map(str::to_string),
            id: id.clone(),
        });
        Ok(id)
    }

    async fn answer_callback(&self, callback_id: &str, text: &str) -> NotifyResult<()> {
        self.acks
            .lock()
            .unwrap()
            .push((callback_id.to_string(), text.to_string()));
        Ok(())
    }

    async fn edit(
        &self,
        message_id: &str,
        text: &str,
        buttons: Option<&Buttons>,
    ) -> NotifyResult<()> {
        if *self.fail_edits.lock().unwrap() {
            return Err("message can't be edited".to_string());
        }
        self.edits.lock().unwrap().push(Edit {
            message_id: message_id.to_string(),
            text: text.to_string(),
            buttons: buttons.cloned(),
        });
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct LlmCall {
    pub prompt: String,
    pub model: Option<String>,
    pub system: Option<String>,
    pub max_tokens: Option<u32>,
    pub extract: bool,
}

pub struct FakeLlm {
    pub digest_model: Option<String>,
    pub brief_model: Option<String>,
    pub default_answer: Mutex<String>,
    pub answers: Mutex<HashMap<String, String>>,
    pub blank_models: Mutex<HashSet<String>>,
    pub failing_models: Mutex<HashSet<String>>,
    pub model_errors: Mutex<HashMap<String, LlmError>>,
    pub default_error: Mutex<Option<LlmError>>,
    pub calls: Mutex<Vec<LlmCall>>,
    pub json_result: Mutex<Value>,
    pub json_error: Mutex<Option<String>>,
}

impl FakeLlm {
    pub fn new(answer: &str) -> Arc<Self> {
        Arc::new(Self {
            digest_model: Some("fake/digest".to_string()),
            brief_model: Some("fake/brief".to_string()),
            default_answer: Mutex::new(answer.to_string()),
            answers: Mutex::new(HashMap::new()),
            blank_models: Mutex::new(HashSet::new()),
            failing_models: Mutex::new(HashSet::new()),
            model_errors: Mutex::new(HashMap::new()),
            default_error: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
            json_result: Mutex::new(json!({"signals": []})),
            json_error: Mutex::new(None),
        })
    }

    pub fn with_answer(answer: &str) -> Arc<Self> {
        Self::new(answer)
    }

    pub fn set_answer_for(&self, model: &str, answer: &str) {
        self.answers
            .lock()
            .unwrap()
            .insert(model.to_string(), answer.to_string());
    }

    pub fn blank_model(&self, model: &str) {
        self.blank_models.lock().unwrap().insert(model.to_string());
    }

    pub fn fail_model(&self, model: &str) {
        self.failing_models
            .lock()
            .unwrap()
            .insert(model.to_string());
    }

    pub fn set_error_for(&self, model: &str, error: LlmError) {
        self.model_errors
            .lock()
            .unwrap()
            .insert(model.to_string(), error);
    }

    pub fn set_default_error(&self, error: LlmError) {
        *self.default_error.lock().unwrap() = Some(error);
    }

    pub fn set_json_result(&self, value: Value) {
        *self.json_result.lock().unwrap() = value;
    }

    pub fn set_json_error(&self, message: &str) {
        *self.json_error.lock().unwrap() = Some(message.to_string());
    }

    pub fn calls_list(&self) -> Vec<LlmCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Llm for FakeLlm {
    fn digest_model(&self) -> Option<String> {
        self.digest_model.clone()
    }

    fn brief_model(&self) -> Option<String> {
        self.brief_model.clone()
    }

    async fn complete_text(
        &self,
        prompt: &str,
        options: CompleteOptions,
    ) -> Result<String, LlmError> {
        self.calls.lock().unwrap().push(LlmCall {
            prompt: prompt.to_string(),
            model: options.model.clone(),
            system: options.system.clone(),
            max_tokens: options.max_tokens,
            extract: false,
        });
        if let Some(model) = &options.model {
            if let Some(error) = self.model_errors.lock().unwrap().get(model).cloned() {
                return Err(error);
            }
            if self.failing_models.lock().unwrap().contains(model) {
                return Err(LlmError::Request("provider down".to_string()));
            }
            if self.blank_models.lock().unwrap().contains(model) {
                return Ok(String::new());
            }
            if let Some(answer) = self.answers.lock().unwrap().get(model) {
                return Ok(answer.clone());
            }
        }
        if let Some(error) = self.default_error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(self.default_answer.lock().unwrap().clone())
    }

    async fn extract_json(&self, prompt: &str, options: ExtractOptions) -> Result<Value, LlmError> {
        self.calls.lock().unwrap().push(LlmCall {
            prompt: prompt.to_string(),
            model: options.model.clone(),
            system: options.system.clone(),
            max_tokens: None,
            extract: true,
        });
        if let Some(err) = self.json_error.lock().unwrap().clone() {
            return Err(LlmError::Request(err));
        }
        Ok(self.json_result.lock().unwrap().clone())
    }
}

pub fn py_round1(v: f64) -> f64 {
    format!("{v:.1}").parse().unwrap()
}
