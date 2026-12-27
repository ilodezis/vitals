//! `/api/v1` JSON API. Domain routers are merged here; each router declares
//! its own session guard (`Authed` extractor) and optional module gate.

pub mod alerts;
pub mod charts;
mod common;
pub mod environment;
pub mod garmin;
pub mod genetics;
pub mod glp1;
pub mod hevy;
pub mod hrt;
pub mod interactions;
pub mod labs;
pub mod nutrition;
mod photo_upload;
pub mod records;
pub mod reports;
pub mod session;
pub mod settings;
pub mod share;
pub mod signals;
pub mod skincare;
pub mod steps;
pub mod supplements;
pub mod timeline;
pub mod today;
pub mod weight;

use axum::Router;
use std::sync::Arc;
use vitals_runtime::AppState;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .merge(session::router())
        .merge(today::router())
        .merge(weight::router())
        .merge(garmin::router())
        .merge(environment::router())
        .merge(hevy::router())
        .merge(nutrition::router())
        .merge(glp1::router())
        .merge(hrt::router())
        .merge(labs::router())
        .merge(records::router())
        .merge(genetics::router())
        .merge(supplements::router())
        .merge(skincare::router())
        .merge(interactions::router())
        .merge(signals::router())
        .merge(timeline::router())
        .merge(steps::router())
        .merge(reports::router())
        .merge(charts::router())
        .merge(alerts::router())
        .merge(share::router())
        .merge(settings::router())
}
