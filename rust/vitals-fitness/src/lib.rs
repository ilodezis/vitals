//! Fitness domain services: Hevy workouts and nutrition.
//!
//! Ported from `vitals/services/{hevy_service,nutrition_service}.py`. DB
//! functions take `&mut vitals_core::db::Conn`; callers own the transaction.

pub mod hevy_service;
pub mod nutrition_service;
