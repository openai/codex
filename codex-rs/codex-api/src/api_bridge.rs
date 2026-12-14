use crate::TransportError;
use crate::error::ApiError;
use crate::error::STRONG_SESSION_GUIDANCE;
use crate::error::STRONG_SESSION_REQUIRED;
use crate::error::parse_terminal_provider_error;
use crate::rate_limits::parse_promo_message;
use crate::rate_limits::parse_rate_limit_for_limit;
use crate::rate_limits::parse_rate_limit_reached_type;
use base64::Engine;
use chrono::DateTime;
use chrono::Utc;
use codex_http_client::CodexHeaderMap;
use codex_protocol::auth::PlanType;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::CodexErrorSubreason;
use codex_protocol::error::ConnectionFailedError;
use codex_protocol::error::ProviderRejection;
use codex_protocol::error::RetryLimitReachedError;
use codex_protocol::error::UnexpectedResponseError;
use codex_protocol::error::UsageLimitReachedError;
use codex_protocol::protocol::MisalignmentErrorDetails;
use serde::Deserialize;
use serde_json::Value;

pub fn map_api_error(err: ApiError) -> CodexErr {
    let retry_after = match &err {
        ApiError::Retryable { retry_after, .. }
        | ApiError::RateLimitExceeded { retry_after, .. }
        | ApiError::ServerOverloaded { retry_after }
        | ApiError::PolicyCapacityUnavailable { retry_after }
        | ApiError::Transport(TransportError::Http { retry_after, .. }) => *retry_after,
        ApiError::Transport(_)
        | ApiError::Api { .. }
        | ApiError::Stream(_)
        | ApiError::WebsocketMessageTooLarge
        | ApiError::ContentFilter
        | ApiError::ResponseIncomplete(_)
        | ApiError::ContextWindowExceeded
        | ApiError::SpendLimitExceeded(_)
        | ApiError::QuotaExceeded
        | ApiError::UsageNotIncluded
        | ApiError::SessionBudgetExceeded
        | ApiError::FlexUnavailable
        | ApiError::RateLimit(_)
        | ApiError::InvalidRequest { .. }
        | ApiError::AccessProgramNotEnabled { .. }
        | ApiError::StrongSessionRequired { .. }
        | ApiError::InvalidAudioInput { .. }
        | ApiError::ModelNotFound { .. }
        | ApiError::InvalidPrompt { .. }
        | ApiError::InferenceHookDenied { .. }
        | ApiError::ContentPolicyViolation { .. }
        | ApiError::CyberPolicy { .. }
        | ApiError::BioPolicy { .. }
        | ApiError::MisalignmentPolicyViolation { .. } => None,
    };
    let error = map_api_error_details(err);
    match retry_after {
        Some(retry_after) => error.with_retry_after(retry_after),
        None => error,
    }
}

fn map_api_error_details(err: ApiError) -> CodexErr {
    match err {
        ApiError::ContextWindowExceeded => CodexErr::ContextWindowExceeded,
        ApiError::SpendLimitExceeded(scope) => {
            CodexErrorDetails::APISpendLimitExceeded(scope).into()
        }
        ApiError::QuotaExceeded => CodexErr::QuotaExceeded,
        ApiError::UsageNotIncluded => CodexErr::UsageNotIncluded,
        ApiError::SessionBudgetExceeded => CodexErr::SessionBudgetExceeded,
        ApiError::Retryable { message, .. } => CodexErr::Stream(message),
        ApiError::RateLimitExceeded { message, .. } => {
            CodexErr::new(CodexErrorDetails::RateLimitExceeded(message))
        }
        ApiError::Stream(msg) => CodexErr::Stream(msg),
        ApiError::WebsocketMessageTooLarge => {
            CodexErr::new(CodexErrorDetails::WebsocketMessageTooLarge)
        }
        ApiError::ContentFilter => CodexErr::new(CodexErrorDetails::ContentFilter),
        ApiError::ResponseIncomplete(incomplete) => {
            CodexErr::new(CodexErrorDetails::ResponseIncomplete(incomplete))
        }
        ApiError::ServerOverloaded { .. } => CodexErr::ServerOverloaded,
        ApiError::PolicyCapacityUnavailable { .. } => {
            CodexErr::new(CodexErrorDetails::PolicyCapacityUnavailable)
        }
        ApiError::FlexUnavailable => CodexErr::new(CodexErrorDetails::FlexUnavailable),
        ApiError::Api { status, message } => {
            let user_message = api_error_user_message(status, &message);
            CodexErr::UnexpectedStatus(UnexpectedResponseError {
                status,
                body: message,
                user_message,
                url: None,
                cf_ray: None,
                request_id: None,
                identity_authorization_error: None,
                identity_error_code: None,
            })
        }
        ApiError::InvalidRequest { message } => CodexErr::InvalidRequest(message),
        ApiError::AccessProgramNotEnabled { message } => {
            CodexErrorDetails::AccessProgramNotEnabled(ProviderRejection::Stream(message)).into()
        }
        ApiError::StrongSessionRequired { message } => {
            CodexErrorDetails::StrongSessionRequired(ProviderRejection::Stream(message)).into()
        }
        ApiError::InvalidAudioInput { message, kind } => {
            CodexErr::new(CodexErrorDetails::InvalidAudioInput { message, kind })
        }
        ApiError::ModelNotFound {
            message,
            status,
            subreason,
        } => CodexErr::new(CodexErrorDetails::ModelNotFound { message, status })
            .with_subreason(subreason),
        ApiError::InvalidPrompt { message } => {
            CodexErr::new(CodexErrorDetails::InvalidPrompt { message })
        }
        ApiError::InferenceHookDenied { message } => {
            CodexErr::new(CodexErrorDetails::InferenceHookDenied { message })
        }
        ApiError::ContentPolicyViolation { message, status } => {
            CodexErrorDetails::ContentPolicyViolation { message, status }.into()
        }
        ApiError::CyberPolicy { message } => {
            CodexErr::new(CodexErrorDetails::CyberPolicy { message })
        }
        ApiError::BioPolicy { message } => CodexErr::new(CodexErrorDetails::BioPolicy { message }),
        ApiError::MisalignmentPolicyViolation {
            message,
            misalignment,
        } => CodexErr::new(CodexErrorDetails::MisalignmentPolicyViolation {
            message,
            misalignment,
        }),
        ApiError::Transport(transport) => match transport {
            TransportError::Http {
                status,
                url,
                headers,
                body,
                ..
            } => {
                let response_headers = headers.as_ref().map(CodexHeaderMap::from_http);
                let body_text = body.unwrap_or_default();
                let parsed_body = serde_json::from_str::<Value>(&body_text).ok();
                let provider_error = parsed_body.as_ref().and_then(|body| body.get("error"));
                if let Some(error) = parse_terminal_provider_error(provider_error, Some(status)) {
                    return map_api_error_details(error);
                }

                if status == http::StatusCode::SERVICE_UNAVAILABLE
                    && let Some(error) = provider_error
                {
                    match error.get("code").and_then(Value::as_str) {
                        Some("policy_capacity_unavailable") => {
                            return CodexErr::new(CodexErrorDetails::PolicyCapacityUnavailable);
                        }
                        Some("server_is_overloaded") => return CodexErr::ServerOverloaded,
                        Some("slow_down") => {
                            return CodexErr::new(CodexErrorDetails::RateLimitExceeded(
                                error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                            ));
                        }
                        _ => {}
                    }
                }

                if (status == http::StatusCode::BAD_REQUEST
                    || status == http::StatusCode::FORBIDDEN)
                    && let Some(error) = provider_error
                    && error.get("code").and_then(Value::as_str)
                        == Some(MISALIGNMENT_POLICY_VIOLATION_ERROR_CODE)
                {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|message| !message.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            MISALIGNMENT_POLICY_VIOLATION_FALLBACK_MESSAGE.to_string()
                        });
                    return CodexErr::new(CodexErrorDetails::MisalignmentPolicyViolation {
                        message,
                        misalignment: error.get("misalignment").cloned().and_then(|details| {
                            serde_json::from_value::<MisalignmentErrorDetails>(details).ok()
                        }),
                    });
                }

                if status == http::StatusCode::BAD_REQUEST {
                    if let Some(error) = provider_error
                        && let Some(
                            code @ (CYBER_POLICY_ERROR_CODE
                            | BIO_POLICY_ERROR_CODE
                            | INVALID_PROMPT_ERROR_CODE),
                        ) = error.get("code").and_then(Value::as_str)
                    {
                        let fallback_message = if code == BIO_POLICY_ERROR_CODE {
                            BIO_POLICY_FALLBACK_MESSAGE
                        } else if code == INVALID_PROMPT_ERROR_CODE {
                            INVALID_PROMPT_FALLBACK_MESSAGE
                        } else {
                            CYBER_POLICY_FALLBACK_MESSAGE
                        };
                        let message = error
                            .get("message")
                            .and_then(Value::as_str)
                            .filter(|message| !message.trim().is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| fallback_message.to_string());
                        if code == BIO_POLICY_ERROR_CODE {
                            CodexErr::new(CodexErrorDetails::BioPolicy { message })
                        } else if code == INVALID_PROMPT_ERROR_CODE {
                            CodexErr::new(CodexErrorDetails::InvalidPrompt { message })
                        } else {
                            CodexErr::new(CodexErrorDetails::CyberPolicy { message })
                        }
                    } else if body_text
                        .contains("The image data you provided does not represent a valid image")
                    {
                        CodexErr::InvalidImageRequest()
                    } else {
                        let subreason = provider_error.and_then(|error| {
                            (error.get("type")?.as_str()? == "invalid_request_error"
                                && error.get("code")?.as_str()? == "unsupported_value")
                                .then_some(CodexErrorSubreason::UnsupportedValue)
                        });
                        CodexErr::InvalidRequest(body_text).with_subreason(subreason)
                    }
                } else if status == http::StatusCode::INTERNAL_SERVER_ERROR {
                    CodexErr::InternalServerError
                } else if status == http::StatusCode::TOO_MANY_REQUESTS {
                    let code = provider_error.and_then(|error| error.get("code")?.as_str());
                    if let Some(error) = provider_error {
                        let error_type = error.get("type").and_then(Value::as_str);
                        if error_type == Some("usage_limit_reached") {
                            let limit_id = response_headers.and_then(CodexHeaderMap::active_limit);
                            let rate_limit_reached_type =
                                headers.as_ref().and_then(parse_rate_limit_reached_type);
                            let rate_limits = headers
                                .as_ref()
                                .and_then(|map| parse_rate_limit_for_limit(map, limit_id))
                                .map(|mut snapshot| {
                                    snapshot.rate_limit_reached_type = rate_limit_reached_type;
                                    Box::new(snapshot)
                                });
                            if code == Some("spend_limit_reached") {
                                let message = error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .filter(|message| !message.trim().is_empty())
                                    .unwrap_or("You've reached your spend limit. Contact your administrator for more access.")
                                    .to_owned();
                                let rate_limits = rate_limits.filter(|snapshot| {
                                    crate::rate_limits::has_rate_limit_data(snapshot)
                                        || snapshot.rate_limit_reached_type.is_some()
                                });
                                return CodexErrorDetails::GatewaySpendLimitExceeded {
                                    message,
                                    rate_limits,
                                }
                                .into();
                            }
                            if let Ok(usage) = UsageLimitMetadata::deserialize(error) {
                                let resets_at = usage.resets_at.and_then(|seconds| {
                                    DateTime::<Utc>::from_timestamp(seconds, 0)
                                });
                                return CodexErr::UsageLimitReached(UsageLimitReachedError {
                                    plan_type: usage.plan_type,
                                    resets_at,
                                    limit_window_minutes: usage
                                        .limit_window_minutes
                                        .as_ref()
                                        .and_then(Value::as_u64)
                                        .and_then(|minutes| u16::try_from(minutes).ok()),
                                    rate_limits,
                                    promo_message: headers.as_ref().and_then(parse_promo_message),
                                    rate_limit_reached_type,
                                });
                            }
                        } else if error_type == Some("usage_not_included") {
                            return CodexErr::UsageNotIncluded;
                        } else if error_type == Some("insufficient_quota")
                            || matches!(
                                code,
                                Some(
                                    "insufficient_quota"
                                        | "credit_balance_exhausted"
                                        | "organization_usage_limit_exceeded"
                                )
                            )
                        {
                            return CodexErr::QuotaExceeded;
                        }
                    }

                    let subreason = (code == Some("route_rate_limit_exceeded"))
                        .then_some(CodexErrorSubreason::RouteRateLimitExceeded);
                    CodexErr::RetryLimit(RetryLimitReachedError {
                        status,
                        request_id: response_headers
                            .and_then(|headers| {
                                headers.preferred_request_id().or_else(|| headers.cf_ray())
                            })
                            .map(str::to_owned),
                    })
                    .with_subreason(subreason)
                } else {
                    let mut response = UnexpectedResponseError {
                        status,
                        user_message: api_error_user_message(status, &body_text),
                        body: body_text,
                        url,
                        cf_ray: response_headers
                            .and_then(CodexHeaderMap::cf_ray)
                            .map(str::to_owned),
                        request_id: response_headers
                            .and_then(CodexHeaderMap::preferred_request_id)
                            .map(str::to_owned),
                        identity_authorization_error: response_headers
                            .and_then(CodexHeaderMap::authorization_error)
                            .map(str::to_owned),
                        identity_error_code: response_headers.and_then(extract_x_error_json_code),
                    };
                    let body_code = parsed_body.as_ref().and_then(|body| {
                        ["/detail/code", "/error/code"]
                            .into_iter()
                            .find_map(|path| body.pointer(path)?.as_str())
                    });
                    let code = body_code.or(response.identity_error_code.as_deref());
                    match (status, code) {
                        (
                            http::StatusCode::FORBIDDEN,
                            Some("invalid_workspace_selected" | "codex_workspace_access_denied"),
                        ) => CodexErrorDetails::WorkspaceAccessDenied(response).into(),
                        (http::StatusCode::FORBIDDEN, Some(STRONG_SESSION_REQUIRED)) => {
                            response.user_message = Some(
                                response
                                    .extract_error_message()
                                    .unwrap_or_else(|| STRONG_SESSION_GUIDANCE.to_owned()),
                            );
                            CodexErrorDetails::StrongSessionRequired(ProviderRejection::Http(
                                response,
                            ))
                            .into()
                        }
                        (http::StatusCode::FORBIDDEN, Some("access_program_not_enabled")) => {
                            CodexErrorDetails::AccessProgramNotEnabled(ProviderRejection::Http(
                                response,
                            ))
                            .into()
                        }
                        (http::StatusCode::FORBIDDEN, Some("request_authorization_denied"))
                            if body_code.is_some() =>
                        {
                            CodexErr::UnexpectedStatus(response).with_subreason(Some(
                                CodexErrorSubreason::RequestAuthorizationDenied,
                            ))
                        }
                        _ => CodexErr::UnexpectedStatus(response),
                    }
                }
            }
            TransportError::RetryLimit => CodexErr::RetryLimit(RetryLimitReachedError {
                status: http::StatusCode::INTERNAL_SERVER_ERROR,
                request_id: None,
            }),
            TransportError::Timeout => CodexErr::RequestTimeout,
            TransportError::Policy(denied) => CodexErr::Fatal(denied.to_string()),
            TransportError::Connection(source) => {
                CodexErr::ConnectionFailed(ConnectionFailedError { source })
            }
            TransportError::Network(msg) | TransportError::Build(msg) => CodexErr::Stream(msg),
            error @ TransportError::ResponseTooLarge { .. } => {
                CodexErr::InvalidRequest(error.to_string())
            }
        },
        ApiError::RateLimit(msg) => CodexErr::Stream(msg),
    }
}

const INVALID_PROMPT_ERROR_CODE: &str = "invalid_prompt";
const INVALID_PROMPT_FALLBACK_MESSAGE: &str = "Invalid request.";
const CYBER_POLICY_ERROR_CODE: &str = "cyber_policy";
const CYBER_POLICY_FALLBACK_MESSAGE: &str =
    "This request has been flagged for possible cybersecurity risk.";
const BIO_POLICY_ERROR_CODE: &str = "bio_policy";
const BIO_POLICY_FALLBACK_MESSAGE: &str = "This content was flagged for possible biological risk.";
const MISALIGNMENT_POLICY_VIOLATION_ERROR_CODE: &str = "misalignment_policy_violation";
const MISALIGNMENT_POLICY_VIOLATION_FALLBACK_MESSAGE: &str =
    "This request was blocked due to a misalignment policy violation.";
const CLOUDFLARE_BLOCKED_MESSAGE: &str =
    "Access blocked by Cloudflare. This usually happens when connecting from a restricted region";

#[cfg(test)]
#[path = "api_bridge_tests.rs"]
mod tests;

fn api_error_user_message(status: http::StatusCode, body: &str) -> Option<String> {
    if status == http::StatusCode::FORBIDDEN
        && body.contains("Cloudflare")
        && body.contains("blocked")
    {
        Some(format!("{CLOUDFLARE_BLOCKED_MESSAGE} (status {status})"))
    } else {
        None
    }
}

fn extract_x_error_json_code(headers: &CodexHeaderMap) -> Option<String> {
    let encoded = headers.encoded_error_json()?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let parsed = serde_json::from_slice::<Value>(&decoded).ok()?;
    parsed
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[derive(Debug, Deserialize)]
struct UsageLimitMetadata {
    plan_type: Option<PlanType>,
    resets_at: Option<i64>,
    limit_window_minutes: Option<Value>,
}
