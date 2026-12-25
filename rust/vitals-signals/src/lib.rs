//! `signals_service` captures free text into `signals` rows (raw payload first),
//! folds key aliases on read and exposes the day-context rows.
//! `timeline_service` owns manual annotations, the cross-domain derived event
//! feed and per-domain chart overlays.
//!
//! `plan_steps_service` keeps what is planned next, with dates.
//!
//! The shared alert and raw-payload helpers come from `vitals-core`.

pub use vitals_core::{alerts_service, raw_payload_service};

pub mod plan_steps_service;
pub mod signals_service;
pub mod timeline_service;
