//! Weight and body-composition domain services.
//!
//! Ports `vitals/services/weight_service.py` and
//! `vitals/services/body_scan_service.py` onto the dynamic `vitals_core::db`
//! layer. All service functions take `&mut Conn`; callers own the transaction
//! boundary.

pub mod body_scan_service;
pub mod weight_service;

mod util;
