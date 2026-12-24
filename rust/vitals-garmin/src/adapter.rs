//! Adapter from `vitals_integrations::garmin::GarminClient` to the service's
//! testable `GarminApi` / `GarminWeightApi` traits.
//!
//! The only shape difference is activity-id typing (`u64` in the client vs a
//! JSON value here, because Garmin sometimes returns string ids).

use crate::garmin_service::{GarminApi, GarminError, GarminWeightApi};
use async_trait::async_trait;
use jiff::civil::{Date, DateTime};
use serde_json::Value;
use vitals_integrations::garmin::{GarminClient, GarminError as IntegrationError};

fn map_error(e: IntegrationError) -> GarminError {
    match e {
        IntegrationError::NotConfigured => GarminError::NotConfigured(
            "VITALS_GARMIN_EMAIL / VITALS_GARMIN_PASSWORD not set".to_string(),
        ),
        IntegrationError::Auth(m) => GarminError::Auth(m),
        // A timed-out/5xx refresh is not a credential rejection: keep it out of
        // the Auth category so it cannot raise the false auth alert.
        IntegrationError::TransientAuth(m) => GarminError::TransientAuth(m),
        IntegrationError::MfaRequired => {
            GarminError::MfaRequired("Garmin requires an MFA code".to_string())
        }
        IntegrationError::LoginThrottled(m) => GarminError::LoginThrottled(m),
        IntegrationError::LoginInProgress(m) => GarminError::LoginInProgress(m),
        IntegrationError::Request(m) => GarminError::Upstream(format!("GarminError: {m}")),
        IntegrationError::Other(m) => GarminError::Upstream(format!("GarminError: {m}")),
    }
}

fn parse_activity_id(value: &Value) -> Result<u64, GarminError> {
    if let Some(id) = value.as_u64() {
        return Ok(id);
    }
    if let Some(id) = value.as_i64() {
        if id >= 0 {
            return Ok(id as u64);
        }
    }
    if let Some(text) = value.as_str() {
        if let Ok(id) = text.trim().parse::<u64>() {
            return Ok(id);
        }
    }
    Err(GarminError::Upstream(format!(
        "GarminError: invalid activity id {value}"
    )))
}

#[async_trait]
impl GarminWeightApi for GarminClient {
    fn is_configured(&self) -> bool {
        GarminClient::is_configured(self)
    }

    fn token_warnings(&self) -> Vec<String> {
        GarminClient::token_warnings(self)
    }

    async fn fetch_daily_weigh_ins(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_daily_weigh_ins(self, on_date)
            .await
            .map_err(map_error)
    }

    async fn add_weigh_in(
        &self,
        weight_kg: f64,
        measured_at: DateTime,
    ) -> Result<Value, GarminError> {
        GarminClient::add_weigh_in(self, weight_kg, measured_at)
            .await
            .map_err(map_error)
    }

    async fn delete_weigh_in(&self, sample_pk: &str, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::delete_weigh_in(self, sample_pk, on_date)
            .await
            .map_err(map_error)
    }
}

#[async_trait]
impl GarminApi for GarminClient {
    async fn fetch_daily(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_daily(self, on_date)
            .await
            .map_err(map_error)
    }

    async fn fetch_summary(&self, on_date: Date) -> Result<Value, GarminError> {
        GarminClient::fetch_summary(self, on_date)
            .await
            .map_err(map_error)
    }

    async fn fetch_activities(&self, start: Date, end: Date) -> Result<Vec<Value>, GarminError> {
        GarminClient::fetch_activities(self, start, end)
            .await
            .map_err(map_error)
    }

    async fn fetch_activity_details(&self, activity_id: &Value) -> Result<Value, GarminError> {
        let id = parse_activity_id(activity_id)?;
        GarminClient::fetch_activity_details(self, id)
            .await
            .map_err(map_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_auth_is_not_mapped_to_permanent_auth() {
        let mapped = map_error(IntegrationError::TransientAuth(
            "refresh timed out".to_string(),
        ));
        assert!(
            !mapped.is_auth(),
            "transient timeout/5xx must not raise the auth alert: {mapped:?}"
        );
        assert!(
            matches!(mapped, GarminError::TransientAuth(_)),
            "{mapped:?}"
        );
        assert!(mapped.to_string().contains("refresh timed out"));

        let in_progress = map_error(IntegrationError::LoginInProgress(
            "login already running".to_string(),
        ));
        assert!(!in_progress.is_auth());
        assert!(matches!(in_progress, GarminError::LoginInProgress(_)));

        let auth = map_error(IntegrationError::Auth("bad credentials".to_string()));
        assert!(auth.is_auth());
        assert!(matches!(auth, GarminError::Auth(_)));
    }
}
