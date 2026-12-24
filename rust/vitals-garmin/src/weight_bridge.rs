//! Bridge between the Garmin domain and `vitals_weight::weight_service`.
//!
//! Python's `weight_service` lazily imports `garmin_weight_service`; the Rust
//! crate graph points the other way (`vitals-garmin` depends on
//! `vitals-weight`), so the weight service exposes a small hook trait instead.
//! This module implements and registers it, and provides the Garmin weigh-in
//! bridge used by `ingest_daily`.

use async_trait::async_trait;
use jiff::civil::Date;
use std::sync::{Arc, OnceLock};
use vitals_core::db::Conn;
use vitals_core::errors::CoreResult;
use vitals_weight::weight_service::{self, GarminWeightHooks, WeightLog};

use crate::garmin_weight_service;
use crate::models::{WeightLogRow, SOURCE_GARMIN_API};

struct GarminHooks;

#[async_trait]
impl GarminWeightHooks for GarminHooks {
    async fn lock_active_weight_change(&self, conn: &mut Conn) -> CoreResult<()> {
        garmin_weight_service::lock_active_weight_change(conn).await
    }

    async fn handle_active_weight_changed(&self, conn: &mut Conn) -> CoreResult<()> {
        garmin_weight_service::handle_active_weight_changed(conn, None).await
    }

    async fn handle_active_weight_deleted(
        &self,
        conn: &mut Conn,
        deleted_id: i64,
        on_date: Date,
        deleted_weight_kg: f64,
        replacement: Option<&WeightLog>,
    ) -> CoreResult<()> {
        let replacement_row = replacement.map(|r| WeightLogRow {
            id: r.id,
            weight_kg: r.weight_kg,
            date: r.date,
            source: r.source.clone(),
            superseded: r.superseded,
            note: r.note.clone(),
        });
        garmin_weight_service::handle_active_weight_deleted(
            conn,
            deleted_id,
            on_date,
            deleted_weight_kg,
            replacement_row.as_ref(),
            None,
        )
        .await
    }
}

/// Register the Garmin outbox hooks with `weight_service`. Idempotent; call it
/// from app wiring (and tests) before weight writes happen.
pub fn install_garmin_weight_hooks() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        weight_service::set_garmin_hooks(Arc::new(GarminHooks));
    });
}

fn ensure_hooks_installed() {
    install_garmin_weight_hooks();
}

/// Weight bridge invoked by `ingest_daily`: skip a rejected import, otherwise
/// log the Garmin weight (manual-over-Garmin priority enforced by the weight
/// service's `log_weight`).
pub async fn bridge_garmin_weight(
    conn: &mut Conn,
    on_date: Date,
    weight_kg: f64,
) -> CoreResult<()> {
    ensure_hooks_installed();
    if weight_service::is_rejected_import(conn, on_date, weight_kg).await? {
        return Ok(());
    }
    // Python's Garmin bridge logs the weight without linking the daily raw
    // payload row; keep raw-payload cleanup semantics identical.
    weight_service::log_weight(
        conn,
        on_date,
        weight_kg,
        SOURCE_GARMIN_API,
        None,
        None,
        false,
    )
    .await?;
    Ok(())
}
