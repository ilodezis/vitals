//! What the scale is supposed to do right now: move toward a goal, or stay
//! inside a corridor.
//!
//! One ``app_settings`` row (``weight_phase``). With no row the owner is on his
//! way to a goal, which is how the app behaved before phases existed. In
//! ``maintain`` a flat trend is the result he wants, so nothing that treats
//! standing still as a problem may speak up.

use serde_json::{json, Value};
use vitals_core::db::Conn;
use vitals_core::{CoreError, CoreResult};

use crate::store;

pub const SETTINGS_KEY: &str = "weight_phase";
pub const MODE_GOAL: &str = "goal";
pub const MODE_MAINTAIN: &str = "maintain";
pub const MODES: &[&str] = &[MODE_GOAL, MODE_MAINTAIN];
pub const MIN_KG: f64 = 30.0;
pub const MAX_KG: f64 = 400.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WeightPhase {
    Goal,
    Maintain { min_kg: f64, max_kg: f64 },
}

impl WeightPhase {
    /// Build a phase from the fields a form or a tool sends.
    pub fn new(mode: &str, min_kg: Option<f64>, max_kg: Option<f64>) -> CoreResult<Self> {
        match mode {
            MODE_GOAL => Ok(Self::Goal),
            MODE_MAINTAIN => {
                let (Some(min_kg), Some(max_kg)) = (min_kg, max_kg) else {
                    return Err(CoreError::Validation(
                        "maintain needs both min_kg and max_kg".to_string(),
                    ));
                };
                let sane = |kg: f64| kg.is_finite() && (MIN_KG..=MAX_KG).contains(&kg);
                if !sane(min_kg) || !sane(max_kg) {
                    return Err(CoreError::Validation(format!(
                        "the corridor must be between {MIN_KG} and {MAX_KG} kg"
                    )));
                }
                if min_kg >= max_kg {
                    return Err(CoreError::Validation(
                        "min_kg must be below max_kg".to_string(),
                    ));
                }
                Ok(Self::Maintain { min_kg, max_kg })
            }
            other => Err(CoreError::Validation(format!(
                "unknown weight phase '{other}', use: {}",
                MODES.join(", ")
            ))),
        }
    }

    pub fn is_maintain(&self) -> bool {
        matches!(self, Self::Maintain { .. })
    }

    /// Where a weight sits against the corridor; `None` outside `maintain`.
    pub fn status(&self, kg: f64) -> Option<&'static str> {
        let Self::Maintain { min_kg, max_kg } = *self else {
            return None;
        };
        Some(if kg < min_kg {
            "below"
        } else if kg > max_kg {
            "above"
        } else {
            "in"
        })
    }

    pub fn to_json(&self) -> Value {
        match *self {
            Self::Goal => json!({"mode": MODE_GOAL, "min_kg": null, "max_kg": null}),
            Self::Maintain { min_kg, max_kg } => {
                json!({"mode": MODE_MAINTAIN, "min_kg": min_kg, "max_kg": max_kg})
            }
        }
    }
}

/// The current phase. A malformed row reads as `goal`.
pub async fn get(conn: &mut Conn) -> CoreResult<WeightPhase> {
    let Some(raw) = store::read_json(conn, SETTINGS_KEY).await? else {
        return Ok(WeightPhase::Goal);
    };
    let kg = |key: &str| raw.get(key).and_then(Value::as_f64);
    let mode = raw.get("mode").and_then(Value::as_str).unwrap_or(MODE_GOAL);
    Ok(WeightPhase::new(mode, kg("min_kg"), kg("max_kg")).unwrap_or(WeightPhase::Goal))
}

/// Store the phase. The caller owns the transaction.
pub async fn set(conn: &mut Conn, phase: &WeightPhase) -> CoreResult<()> {
    store::write_json(conn, SETTINGS_KEY, &phase.to_json()).await
}
