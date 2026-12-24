//! Vitals environment domain — the bedroom's air.
//!
//! Ports `vitals/services/environment/*` (settings, stats, rollup, queries,
//! live, ingest, alerts, cubic) and `vitals/services/environment_context.py`
//! onto the dynamic `vitals_core::db` layer. Service functions take
//! `&mut Conn`; callers own the transaction boundary. Scheduler entry points
//! take `&AppState` and commit their own work.

pub mod alerts;
pub mod archive;
pub mod config;
pub mod context;
pub mod cubic;
pub mod ingest;
pub mod live;
pub mod queries;
pub mod rollup;
pub mod settings;
pub mod state;
pub mod stats;
pub mod types;

mod util;

pub use ingest::{PollOutcome, SampleValues, SnapshotSource};
pub use types::{
    Co2Stats, DaySummary, LiveNow, LiveState, LiveStation, NightSummary, PeriodSummary, Point,
    RangeStats, Resolution, Window, STATUS_NEVER, STATUS_OFFLINE, STATUS_ONLINE, STATUS_STALE,
    ZONE_BAD, ZONE_GOOD, ZONE_NONE, ZONE_OK, ZONE_WARN,
};

/// Backwards-compatible module names, matching the Python package layout.
pub mod environment_context {
    pub use crate::context::*;
}

/// Backwards-compatible module alias for `vitals.services.environment.live`.
pub use live as environment_live;
