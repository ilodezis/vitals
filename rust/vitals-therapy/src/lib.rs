//! vitals-therapy — GLP-1, HRT compounds/cycles/templates/reminders.

pub mod glp1_service;
pub mod hrt_catalog;
pub mod hrt_cycle_service;
pub mod hrt_reminders;
pub mod hrt_service;
pub mod hrt_template_service;
pub mod models;
pub mod util;

use std::sync::Arc;
use vitals_core::conflict_engine;

/// Register the GLP-1 and HRT domain resolvers with the conflict engine.
pub fn register_domain_resolvers() {
    conflict_engine::register_domain_resolver(
        vitals_core::enums::Domain::Glp1.as_str(),
        Arc::new(glp1_service::Glp1Resolver),
    );
    conflict_engine::register_domain_resolver(
        vitals_core::enums::Domain::Hrt.as_str(),
        Arc::new(hrt_service::HrtResolver),
    );
}
