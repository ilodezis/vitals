//! Vitals settings services (ported from Python ``vitals/services``):
//!
//! * [`modules_service`] — module registry, navigation helpers, enabled-module
//!   map with Redis read-through cache (`get_enabled_modules`,
//!   `set_module_enabled`, `nav_modules`, `bottom_slots`, `module_registry_payload`,
//!   `nav_payload`).
//! * [`language_service`] — UI language (`get_language`, `set_language`, en/ru).
//! * [`profile_store`] — profile/nutrition overrides in `app_settings` + runtime
//!   overlay (`read`, `load`, `save`, `read_profile`, `read_nutrition_goals`,
//!   `apply_profile`, `apply_nutrition_goals`).
//! * [`weight_phase`] — whether the weight is moving to a goal or held in a corridor.
//! * [`prefs`] — proactive settings JSON (`get_prefs(conn).await?` returns a
//!   `serde_json::Value` object, `set_prefs`, `sanitize`, `routine_today`,
//!   `bot_enabled`).
//!
//! All service functions take `&mut vitals_core::db::Conn`; callers own the
//! transaction/commit.

pub mod language_service;
pub mod modules_service;
pub mod notifications;
pub mod prefs;
pub mod profile_store;
pub mod weight_phase;

mod store;
mod util;
