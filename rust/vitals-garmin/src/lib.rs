//! vitals-garmin: Garmin activity & recovery service and the opt-in Garmin
//! weight export outbox.

pub mod adapter;
pub mod garmin_service;
pub mod garmin_weight_service;
pub mod models;
pub mod redis_lock;
pub mod weight_bridge;

pub use garmin_service::{GarminApi, GarminError, GarminWeightApi};
pub use models::*;
