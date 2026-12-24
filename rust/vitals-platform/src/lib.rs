//! Vitals platform services: doctor share reports and chart SVG, milestones,
//! today screen assembly, charts/custom charts, reports, data portability,
//! nav status and conflict-rule browsing.

pub mod chart_data_service;
pub mod chart_registry;
pub mod charts_service;
pub mod conflict_service;
pub mod custom_charts_service;
pub mod data_portability_service;
pub mod milestones_service;
pub mod nav_status_service;
pub mod reports_service;
pub mod share_chart;
pub mod share_service;
pub mod today_service;

mod util;
