//! Domain enums carried over from `vitals/enums.py`.
//! Strings are the single source of truth stored in VARCHAR columns.

use serde::{Deserialize, Serialize};

pub const SEVERITIES: &[&str] = &["note", "info", "warn", "block"];
pub const RULE_TYPES: &[&str] = &["hard_block", "soft_warn", "timing_separation"];
pub const DOMAINS: &[&str] = &[
    "weight",
    "body_comp",
    "glp1",
    "supplements",
    "genetics",
    "skincare",
    "workouts",
    "garmin",
    "labs",
    "nutrition",
    "hrt",
    "milestones",
    "timeline",
    "signals",
    "environment",
    "medical",
    "system",
];
pub const SOURCES: &[&str] = &[
    "manual",
    "mcp",
    "garmin_api",
    "health_auto_export",
    "hevy_api",
    "lab_parser",
    "doc_parser",
    "body_scan",
    "vcf_import",
    "telegram",
    "esphome",
    "template",
    "inferred",
    "scheduler",
    "system",
];
pub const INJECTION_SITES: &[&str] = &[
    "abdomen_left",
    "abdomen_right",
    "thigh_left",
    "thigh_right",
    "arm_left",
    "arm_right",
];
pub const ROUTES: &[&str] = &["intramuscular", "subcutaneous", "oral", "transdermal"];
pub const DOSE_UNITS: &[&str] = &["mg", "iu", "mcg"];
pub const HRT_INJECTION_SITES: &[&str] = &[
    "glute_left",
    "glute_right",
    "ventroglute_left",
    "ventroglute_right",
    "delt_left",
    "delt_right",
    "quad_left",
    "quad_right",
    "vastus_lateralis_left",
    "vastus_lateralis_right",
];
pub const CYCLE_KINDS: &[&str] = &["course", "pct"];
pub const LAB_FLAGS: &[&str] = &[
    "normal",
    "low",
    "high",
    "suspect",
    "critical_low",
    "critical_high",
];
pub const NOISE_DIRECTIONS: &[&str] = &["up", "down", "neutral"];
pub const ANNOTATION_KINDS: &[&str] =
    &["life_event", "illness", "travel", "protocol_change", "note"];
pub const MILESTONE_STATUSES: &[&str] = &["active", "achieved", "missed", "paused"];
pub const SIGNAL_KINDS: &[&str] = &["state", "symptom", "exposure"];
pub const DIGEST_KINDS: &[&str] = &["weekly", "daily_brief", "evening"];
pub const MEDICAL_RECORD_KINDS: &[&str] = &[
    "consultation",
    "imaging",
    "prescription",
    "discharge",
    "certificate",
    "other",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Note,
    Info,
    Warn,
    Block,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Note => "note",
            Severity::Info => "info",
            Severity::Warn => "warn",
            Severity::Block => "block",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleType {
    HardBlock,
    SoftWarn,
    TimingSeparation,
}

impl RuleType {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleType::HardBlock => "hard_block",
            RuleType::SoftWarn => "soft_warn",
            RuleType::TimingSeparation => "timing_separation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Domain {
    Weight,
    BodyComp,
    Glp1,
    Supplements,
    Genetics,
    Skincare,
    Workouts,
    Garmin,
    Labs,
    Nutrition,
    Hrt,
    Milestones,
    Timeline,
    Signals,
    Environment,
    Medical,
    System,
}

impl Domain {
    pub fn as_str(self) -> &'static str {
        use Domain::*;
        match self {
            Weight => "weight",
            BodyComp => "body_comp",
            Glp1 => "glp1",
            Supplements => "supplements",
            Genetics => "genetics",
            Skincare => "skincare",
            Workouts => "workouts",
            Garmin => "garmin",
            Labs => "labs",
            Nutrition => "nutrition",
            Hrt => "hrt",
            Milestones => "milestones",
            Timeline => "timeline",
            Signals => "signals",
            Environment => "environment",
            Medical => "medical",
            System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Manual,
    Mcp,
    GarminApi,
    HealthAutoExport,
    HevyApi,
    LabParser,
    DocParser,
    BodyScan,
    VcfImport,
    Telegram,
    Esphome,
    Template,
    Inferred,
    Scheduler,
    System,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        use Source::*;
        match self {
            Manual => "manual",
            Mcp => "mcp",
            GarminApi => "garmin_api",
            HealthAutoExport => "health_auto_export",
            HevyApi => "hevy_api",
            LabParser => "lab_parser",
            DocParser => "doc_parser",
            BodyScan => "body_scan",
            VcfImport => "vcf_import",
            Telegram => "telegram",
            Esphome => "esphome",
            Template => "template",
            Inferred => "inferred",
            Scheduler => "scheduler",
            System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabFlag {
    Normal,
    Low,
    High,
    Suspect,
    CriticalLow,
    CriticalHigh,
}

impl LabFlag {
    pub fn as_str(self) -> &'static str {
        match self {
            LabFlag::Normal => "normal",
            LabFlag::Low => "low",
            LabFlag::High => "high",
            LabFlag::Suspect => "suspect",
            LabFlag::CriticalLow => "critical_low",
            LabFlag::CriticalHigh => "critical_high",
        }
    }
}

pub fn is_valid(list: &[&str], value: &str) -> bool {
    list.contains(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn medical_domain_source_and_record_kinds_are_registered() {
        assert!(is_valid(DOMAINS, "medical"));
        assert_eq!(Domain::Medical.as_str(), "medical");
        assert_eq!(
            serde_json::to_string(&Domain::Medical).expect("serialize domain"),
            "\"medical\""
        );

        assert!(is_valid(SOURCES, "doc_parser"));
        assert_eq!(Source::DocParser.as_str(), "doc_parser");
        assert_eq!(
            serde_json::to_string(&Source::DocParser).expect("serialize source"),
            "\"doc_parser\""
        );

        assert_eq!(
            MEDICAL_RECORD_KINDS,
            &[
                "consultation",
                "imaging",
                "prescription",
                "discharge",
                "certificate",
                "other",
            ]
        );
        for kind in MEDICAL_RECORD_KINDS {
            assert!(is_valid(MEDICAL_RECORD_KINDS, kind));
        }
        assert!(!is_valid(MEDICAL_RECORD_KINDS, "unknown"));
    }
}
