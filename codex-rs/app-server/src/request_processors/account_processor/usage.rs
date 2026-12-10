//! Map provider spend to account rate limits.

use super::*;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_app_server_protocol::SpendControlLimitSnapshot;
use codex_app_server_protocol::SpendControlUnit;

pub(super) fn unavailable(provider_id: &str) -> JSONRPCErrorError {
    let mut error = invalid_request(format!(
        "usage is unavailable for model provider `{provider_id}`"
    ));
    error.data = Some(serde_json::json!({ "reason": "usageUnavailable" }));
    error
}

pub(super) async fn read(
    config: &Config,
    auth_manager: Arc<AuthManager>,
) -> Result<GetAccountRateLimitsResponse, JSONRPCErrorError> {
    let Some(spend) = codex_model_provider::read_provider_usage(
        &config.model_provider,
        auth_manager,
        config.http_client_factory(),
    )
    .await
    .map_err(internal_error)?
    else {
        let requirements = config.config_layer_stack.requirements();
        if requirements.gateway_enrolled && config.model_provider_id == "gateway" {
            return Err(unavailable(&config.model_provider_id));
        }
        return Err(internal_error("Gateway usage request failed (HTTP 404)"));
    };
    let limit_id = config.model_provider_id.clone();
    let snapshot = RateLimitSnapshot {
        limit_id: Some(limit_id.clone()),
        limit_name: Some(config.model_provider.name.clone()),
        normal_model_slug: None,
        primary: None,
        secondary: None,
        credits: None,
        individual_limit: Some(SpendControlLimitSnapshot {
            unit: SpendControlUnit::Usd,
            limit: spend.limit_usd.unwrap_or_else(|| "unlimited".to_string()),
            used: spend.used_usd,
            remaining_percent: 100 - spend.used_percent.unwrap_or(0),
            resets_at: spend.resets_at,
        }),
        spend_control_reached: Some(spend.reached),
        plan_type: None,
        rate_limit_reached_type: None,
    };
    Ok(GetAccountRateLimitsResponse {
        rate_limits: snapshot.clone(),
        rate_limits_by_limit_id: Some(HashMap::from([(limit_id, snapshot)])),
        ordinary_usage_allowed: None,
        rate_limit_reset_credits: None,
        account_id: None,
        rate_limit_upsell: None,
    })
}
