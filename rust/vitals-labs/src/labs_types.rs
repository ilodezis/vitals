//! Public types and input bundles for the labs service.

use async_trait::async_trait;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vitals_core::errors::CoreResult;

use crate::labs_logic::ExtractedRow;

/// Python keyword-argument bundle for `add_result`.
#[derive(Debug, Clone)]
pub struct NewLabResult {
    pub date: Date,
    pub marker: String,
    pub value: f64,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
    pub lab_name: Option<String>,
    pub note: Option<String>,
    pub source: String,
    pub raw_payload_id: Option<i64>,
    pub override_conflict: bool,
}

impl NewLabResult {
    pub fn new(date: Date, marker: impl Into<String>, value: f64) -> Self {
        Self {
            date,
            marker: marker.into(),
            value,
            unit: None,
            ref_low: None,
            ref_high: None,
            lab_name: None,
            note: None,
            source: "manual".to_string(),
            raw_payload_id: None,
            override_conflict: false,
        }
    }

    pub fn unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    pub fn range(mut self, low: Option<f64>, high: Option<f64>) -> Self {
        self.ref_low = low;
        self.ref_high = high;
        self
    }

    pub fn lab_name(mut self, lab_name: impl Into<String>) -> Self {
        self.lab_name = Some(lab_name.into());
        self
    }

    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    pub fn raw_payload_id(mut self, id: i64) -> Self {
        self.raw_payload_id = Some(id);
        self
    }

    pub fn override_conflict(mut self, value: bool) -> Self {
        self.override_conflict = value;
        self
    }
}

/// Input bundle for `update_result` (`None` = leave unchanged).
#[derive(Debug, Clone, Default)]
pub struct UpdateLabResult {
    pub on_date: Option<Date>,
    pub marker: Option<String>,
    pub value: Option<f64>,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
    pub lab_name: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MarkerInput {
    pub name: String,
    pub category: Option<String>,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
    pub tier: Option<i64>,
    pub retest_interval_days: Option<i64>,
    pub defer_until: Option<Date>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MarkerPatch {
    pub category: Option<String>,
    pub unit: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
    pub tier: Option<i64>,
    pub retest_interval_days: Option<i64>,
    pub defer_until: Option<Date>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryPoint {
    pub date: String,
    pub value: f64,
    pub flag: Option<String>,
    pub ref_low: Option<f64>,
    pub ref_high: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IngestSummary {
    pub created: usize,
    pub skipped: usize,
    pub results: Vec<crate::models::LabResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LabPreview {
    pub date: String,
    pub lab_name: Option<String>,
    pub file_key: Option<String>,
    pub raw_payload_id: Option<i64>,
    pub markers: Vec<ExtractedRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UploadParseResult {
    pub ok: bool,
    pub reason: Option<String>,
    pub message: Option<String>,
    pub lab: Option<LabPreview>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfirmResult {
    pub ok: bool,
    pub created: usize,
}

/// Adapter so `confirm_extracted` accepts both typed `ExtractedRow` rows and
/// raw JSON objects (owner-edited API payloads).
pub trait MarkerLike {
    fn marker_text(&self) -> Option<String>;
    fn value_num(&self) -> Option<f64>;
    fn unit_text(&self) -> Option<String>;
    fn ref_low_num(&self) -> Option<f64>;
    fn ref_high_num(&self) -> Option<f64>;
}

impl MarkerLike for ExtractedRow {
    fn marker_text(&self) -> Option<String> {
        Some(self.marker.clone())
    }
    fn value_num(&self) -> Option<f64> {
        Some(self.value)
    }
    fn unit_text(&self) -> Option<String> {
        self.unit.clone()
    }
    fn ref_low_num(&self) -> Option<f64> {
        self.ref_low
    }
    fn ref_high_num(&self) -> Option<f64> {
        self.ref_high
    }
}

impl MarkerLike for Value {
    fn marker_text(&self) -> Option<String> {
        self.get("marker")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }
    fn value_num(&self) -> Option<f64> {
        crate::labs_logic::parse_num_value(self.get("value"))
    }
    fn unit_text(&self) -> Option<String> {
        self.get("unit")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }
    fn ref_low_num(&self) -> Option<f64> {
        crate::labs_logic::parse_num_value(self.get("ref_low"))
    }
    fn ref_high_num(&self) -> Option<f64> {
        crate::labs_logic::parse_num_value(self.get("ref_high"))
    }
}

/// Thin LLM vision-client hook, so lab parsing is unit-testable without network.
#[async_trait]
pub trait LabLlmClient: Send + Sync {
    async fn extract_json(
        &self,
        prompt: &str,
        system: &str,
        image_urls: Vec<String>,
    ) -> CoreResult<Value>;
}
