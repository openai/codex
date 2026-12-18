//! Retry registration only when ERS could not have committed the write.
//! Ambiguous failures must not be replayed: a timed-out request can still replace a newer registration.
//! The enclosing remote-transport future owns cancellation; retries spawn no background work.

use http::StatusCode;
use tokio::time::sleep;
use tracing::warn;

use super::CONCURRENCY_LIMIT;
use super::EnvironmentRegistryClient;
use crate::EnvironmentRegistryRegistrationRequest;
use crate::EnvironmentRegistryRegistrationResponse;
use crate::ExecServerError;
use crate::client::registry_recovery_retry_delay;

impl EnvironmentRegistryClient {
    pub(super) async fn register_environment_with_retry(
        &self,
        environment_id: &str,
        registration: &EnvironmentRegistryRegistrationRequest,
    ) -> Result<EnvironmentRegistryRegistrationResponse, ExecServerError> {
        // Competing executors for the same environment must not retry in lockstep.
        let retry_key = uuid::Uuid::new_v4().to_string();
        let mut attempt = 0_u32;
        loop {
            let result = self
                .register_environment(environment_id, registration)
                .await;
            let reason = match &result {
                Err(ExecServerError::RequestNotSent(_)) => "credentials_unavailable",
                Err(ExecServerError::EnvironmentRegistryHttp {
                    status,
                    code: Some(code),
                    ..
                }) => match (*status, code.as_str()) {
                    (StatusCode::SERVICE_UNAVAILABLE, "registration_conflict")
                    | (StatusCode::BAD_GATEWAY, "authentication_service_unavailable") => {
                        code.as_str()
                    }
                    (StatusCode::SERVICE_UNAVAILABLE, CONCURRENCY_LIMIT)
                    | (StatusCode::CONFLICT, "environment_conflict")
                        if registration.executor_registration_id.is_some() =>
                    {
                        code.as_str()
                    }
                    _ => return result,
                },
                _ => return result,
            };

            let delay = registry_recovery_retry_delay(&retry_key, attempt);
            attempt = attempt.saturating_add(1);
            warn!(
                noise_event = "registration",
                noise_outcome = "retry",
                noise_reason = reason,
                retry_attempt = attempt,
                retry_delay_ms = delay.as_millis() as u64,
                "Retrying uncommitted executor registration"
            );
            sleep(delay).await;
        }
    }
}

#[cfg(test)]
#[path = "registration_retry_tests.rs"]
mod tests;
