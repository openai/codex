use anyhow::Context;
use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::ChatGptIdTokenClaims;
use app_test_support::TestAppServer;
use app_test_support::write_chatgpt_auth;
use codex_app_server_protocol::AddCreditsNudgeCreditType;
use codex_app_server_protocol::AddCreditsNudgeEmailStatus;
use codex_app_server_protocol::GetAccountParams;
use codex_app_server_protocol::GetAccountRateLimitsResponse;
use codex_app_server_protocol::GetAccountResponse;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::LoginAccountResponse;
use codex_app_server_protocol::RateLimitReachedType;
use codex_app_server_protocol::RateLimitResetCredit;
use codex_app_server_protocol::RateLimitResetCreditStatus;
use codex_app_server_protocol::RateLimitResetCreditsSummary;
use codex_app_server_protocol::RateLimitResetType;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_app_server_protocol::RateLimitWindow;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SendAddCreditsNudgeEmailParams;
use codex_app_server_protocol::SendAddCreditsNudgeEmailResponse;
use codex_app_server_protocol::SpendControlLimitSnapshot;
use codex_app_server_protocol::SpendControlUnit;
use codex_app_server_protocol::ThreadStartParams;
use codex_config::types::AuthCredentialsStoreMode;
use codex_protocol::account::PlanType as AccountPlanType;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const INVALID_REQUEST_ERROR_CODE: i64 = -32600;
const INTERNAL_ERROR_CODE: i64 = -32603;

#[tokio::test]
async fn get_account_rate_limits_requires_auth() -> Result<()> {
    let codex_home = TempDir::new()?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp.send_get_account_rate_limits_request().await?;

    let error: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;

    assert_eq!(error.id, RequestId::Integer(request_id));
    assert_eq!(error.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(
        error.error.message,
        "codex account authentication required to read rate limits"
    );

    Ok(())
}

#[tokio::test]
async fn get_account_rate_limits_requires_chatgpt_auth() -> Result<()> {
    let codex_home = TempDir::new()?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    login_with_api_key(&mut mcp, "sk-test-key").await?;

    let request_id = mcp.send_get_account_rate_limits_request().await?;

    let error: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;

    assert_eq!(error.id, RequestId::Integer(request_id));
    assert_eq!(error.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(
        error.error.message,
        "chatgpt authentication required to read rate limits"
    );

    Ok(())
}

#[test_case("enterprise_cbp_automation", AccountPlanType::EnterpriseCbpAutomation; "enterprise_automation")]
#[test_case("ent26", AccountPlanType::Ent26; "enterprise_usd")]
#[test_case("promax", AccountPlanType::ProMax; "pro_max")]
#[test_case("edu_plus", AccountPlanType::EduPlus; "edu_plus")]
#[test_case("edu_pro", AccountPlanType::EduPro; "edu_pro")]
#[test_case("sci", AccountPlanType::Sci; "sci")]
#[test_case("sci_plus", AccountPlanType::SciPlus; "sci_plus")]
#[tokio::test]
async fn get_account_rate_limits_returns_snapshot(
    plan_type: &str,
    expected_plan: AccountPlanType,
) -> Result<()> {
    let codex_home = TempDir::new()?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .chatgpt_user_id("user-123")
            .plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;

    let server = MockServer::start().await;
    let server_url = server.uri();
    let startup_server = MockServer::start().await;
    write_chatgpt_base_url(codex_home.path(), &startup_server.uri())?;

    let primary_reset_timestamp = chrono::DateTime::parse_from_rfc3339("2025-01-01T00:02:00Z")
        .expect("parse primary reset timestamp")
        .timestamp();
    let secondary_reset_timestamp = chrono::DateTime::parse_from_rfc3339("2025-01-01T01:00:00Z")
        .expect("parse secondary reset timestamp")
        .timestamp();
    let reset_credit_granted_at = chrono::DateTime::parse_from_rfc3339("2026-06-17T00:00:00Z")
        .expect("parse reset credit grant timestamp")
        .timestamp();
    let reset_credit_expires_at = chrono::DateTime::parse_from_rfc3339("2026-07-17T00:00:00Z")
        .expect("parse reset credit expiry timestamp")
        .timestamp();
    let second_reset_credit_granted_at =
        chrono::DateTime::parse_from_rfc3339("2026-06-18T00:00:00Z")
            .expect("parse second reset credit grant timestamp")
            .timestamp();
    let banner = json!({
        "banner_type": "selected_model_limit_reached",
        "title": "Usage limit reached",
        "description": "View your usage.",
        "ctas": [{"action": "view_usage", "label": "View usage"}]
    });
    let mut response_body = json!({
        "account_id": "account-123",
        "user_id": "user-123",
        "rate_limit_upsell": banner,

        "plan_type": plan_type,
        "rate_limit": {
            "allowed": true,
            "limit_reached": false,
            "primary_window": {
                "used_percent": 42,
                "limit_window_seconds": 3600,
                "reset_after_seconds": 120,
                "reset_at": primary_reset_timestamp,
            },
            "secondary_window": {
                "used_percent": 5,
                "limit_window_seconds": 86400,
                "reset_after_seconds": 43200,
                "reset_at": secondary_reset_timestamp,
            }
        },
        "rate_limit_reached_type": {
            "type": "workspace_member_usage_limit_reached",
        },
        "spend_control": {
            "reached": false,
            "individual_limit": {
                "source": "workspace_spend_controls",
                "limit": "25000",
                "used": "8000",
                "remaining": "17000",
                "used_percent": 32,
                "remaining_percent": 68,
                "reset_after_seconds": 43200,
                "reset_at": secondary_reset_timestamp,
            }
        },
        "additional_rate_limits": [
            {
                "limit_name": "codex_other",
                "metered_feature": "codex_other",
                "rate_limit": {
                    "allowed": true,
                    "limit_reached": false,
                    "primary_window": {
                        "used_percent": 88,
                        "limit_window_seconds": 1800,
                        "reset_after_seconds": 600,
                        "reset_at": 1735693200
                    }
                }
            }
        ],
        "rate_limit_reset_credits": { "available_count": 3 }
    });
    let expected_unit = if expected_plan == AccountPlanType::Ent26 {
        response_body["spend_control"]["individual_limit"]["unit"] = json!("usd");
        SpendControlUnit::Usd
    } else {
        SpendControlUnit::Credit
    };

    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", "Bearer chatgpt-token"))
        .and(header("chatgpt-account-id", "account-123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response_body))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/codex/rate-limit-reset-credits"))
        .and(header("authorization", "Bearer chatgpt-token"))
        .and(header("chatgpt-account-id", "account-123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "credits": [
                {
                    "id": "credit-1",
                    "reset_type": "codex_rate_limits",
                    "status": "available",
                    "granted_at": "2026-06-17T00:00:00Z",
                    "expires_at": "2026-07-17T00:00:00Z",
                    "title": "Full reset (Weekly + 5 hr)",
                    "description": "Ready to redeem"
                },
                {
                    "id": "credit-2",
                    "reset_type": "future_reset_type",
                    "status": "future_status",
                    "granted_at": "2026-06-18T00:00:00Z",
                    "expires_at": null
                }
            ],
            "available_count": 2,
            "total_earned_count": 4
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    // Account RPCs reload the effective config, but custom endpoints keep their original auth.
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            "chatgpt_base_url = {server_url:?}\n[features.runtime_agent_instances]\nenabled = true\nmode = \"assertion_only\"\n",
        ),
    )?;

    let request_id = mcp.send_get_account_rate_limits_request().await?;

    let received: GetAccountRateLimitsResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    let expected = GetAccountRateLimitsResponse {
        ordinary_usage_allowed: Some(true),
        account_id: Some("account-123".to_string()),
        rate_limit_upsell: Some(banner),
        rate_limits: RateLimitSnapshot {
            limit_id: Some("codex".to_string()),
            limit_name: None,
            normal_model_slug: None,
            primary: Some(RateLimitWindow {
                used_percent: 42,
                window_duration_mins: Some(60),
                resets_at: Some(primary_reset_timestamp),
            }),
            secondary: Some(RateLimitWindow {
                used_percent: 5,
                window_duration_mins: Some(1440),
                resets_at: Some(secondary_reset_timestamp),
            }),
            credits: None,
            individual_limit: Some(SpendControlLimitSnapshot {
                unit: expected_unit,
                limit: "25000".to_string(),
                used: "8000".to_string(),
                remaining_percent: 68,
                resets_at: secondary_reset_timestamp,
            }),
            spend_control_reached: Some(false),
            plan_type: Some(expected_plan),
            rate_limit_reached_type: Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached),
        },
        rate_limits_by_limit_id: Some(
            [
                (
                    "codex".to_string(),
                    RateLimitSnapshot {
                        limit_id: Some("codex".to_string()),
                        limit_name: None,
                        normal_model_slug: None,
                        primary: Some(RateLimitWindow {
                            used_percent: 42,
                            window_duration_mins: Some(60),
                            resets_at: Some(primary_reset_timestamp),
                        }),
                        secondary: Some(RateLimitWindow {
                            used_percent: 5,
                            window_duration_mins: Some(1440),
                            resets_at: Some(secondary_reset_timestamp),
                        }),
                        credits: None,
                        individual_limit: Some(SpendControlLimitSnapshot {
                            unit: expected_unit,
                            limit: "25000".to_string(),
                            used: "8000".to_string(),
                            remaining_percent: 68,
                            resets_at: secondary_reset_timestamp,
                        }),
                        spend_control_reached: Some(false),
                        plan_type: Some(expected_plan),
                        rate_limit_reached_type: Some(
                            RateLimitReachedType::WorkspaceMemberUsageLimitReached,
                        ),
                    },
                ),
                (
                    "codex_other".to_string(),
                    RateLimitSnapshot {
                        limit_id: Some("codex_other".to_string()),
                        limit_name: Some("codex_other".to_string()),
                        normal_model_slug: None,
                        primary: Some(RateLimitWindow {
                            used_percent: 88,
                            window_duration_mins: Some(30),
                            resets_at: Some(1735693200),
                        }),
                        secondary: None,
                        credits: None,
                        individual_limit: None,
                        spend_control_reached: None,
                        plan_type: Some(expected_plan),
                        rate_limit_reached_type: None,
                    },
                ),
            ]
            .into_iter()
            .collect(),
        ),
        rate_limit_reset_credits: Some(RateLimitResetCreditsSummary {
            available_count: 2,
            credits: Some(vec![
                RateLimitResetCredit {
                    id: "credit-1".to_string(),
                    reset_type: RateLimitResetType::CodexRateLimits,
                    status: RateLimitResetCreditStatus::Available,
                    granted_at: reset_credit_granted_at,
                    expires_at: Some(reset_credit_expires_at),
                    title: Some("Full reset (Weekly + 5 hr)".to_string()),
                    description: Some("Ready to redeem".to_string()),
                },
                RateLimitResetCredit {
                    id: "credit-2".to_string(),
                    reset_type: RateLimitResetType::Unknown,
                    status: RateLimitResetCreditStatus::Unknown,
                    granted_at: second_reset_credit_granted_at,
                    expires_at: None,
                    title: None,
                    description: None,
                },
            ]),
        }),
    };
    assert_eq!(received, expected);

    for request in server.received_requests().await.expect("recorded requests") {
        assert!(!request.headers.contains_key("x-openai-agent-assertion"));
    }
    Ok(())
}

#[test_case(Some("workspace-a"), Some("user-a"), /*restricted*/ false, /*permitted*/ true; "matching_identity")]
#[test_case(Some("workspace-b"), Some("user-a"), /*restricted*/ false, /*permitted*/ false; "account_mismatch")]
#[test_case(Some("workspace-a"), Some("user-b"), /*restricted*/ false, /*permitted*/ false; "user_mismatch")]
#[test_case(/*account*/ None, Some("user-a"), /*restricted*/ false, /*permitted*/ false; "missing_account")]
#[test_case(Some("workspace-a"), /*user*/ None, /*restricted*/ false, /*permitted*/ false; "missing_user")]
#[test_case(Some("workspace-a"), Some("user-a"), /*restricted*/ true, /*permitted*/ false; "restricted_account")]
#[tokio::test]
async fn get_account_rate_limits_filters_banner_by_identity(
    account: Option<&str>,
    user: Option<&str>,
    restricted: bool,
    permitted: bool,
) -> Result<()> {
    let codex_home = TempDir::new()?;
    let mut claims = ChatGptIdTokenClaims::new()
        .plan_type("team")
        .chatgpt_user_id("user-a");
    claims.chatgpt_account_is_fedramp = restricted;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("workspace-a")
            .claims(claims),
        AuthCredentialsStoreMode::File,
    )?;

    let server = MockServer::start().await;
    write_chatgpt_base_url(codex_home.path(), &server.uri())?;
    let banner = json!({
        "banner_type": "selected_model_limit", "model_slug": "test-model-a",
        "presentation": "inline", "title": "Usage limit reached",
        "description": "Contact your owner.",
        "ctas": [{"action": "notify_owner", "label": "Notify owner"}]
    });
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", "Bearer chatgpt-token"))
        .and(header("chatgpt-account-id", "workspace-a"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "account_id": account, "user_id": user, "plan_type": "team",
            "rate_limit": {"allowed": true, "limit_reached": false,
                "primary_window": {"used_percent": 42, "limit_window_seconds": 3600,
                    "reset_after_seconds": 120, "reset_at": 2000000000}},
            "rate_limit_upsell": banner, "rate_limit_reset_credits": {"available_count": 0}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/codex/rate-limit-reset-credits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "available_count": 0, "credits": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let request_id = mcp.send_get_account_rate_limits_request().await?;
    let received: GetAccountRateLimitsResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    let snapshot = json!({
        "limitId": "codex", "planType": "team",
        "primary": {"usedPercent": 42, "windowDurationMins": 60, "resetsAt": 2000000000}
    });
    let expected: GetAccountRateLimitsResponse = serde_json::from_value(json!({
        "ordinaryUsageAllowed": if permitted { Some(true) } else { None },
        "accountId": account, "rateLimitUpsell": if permitted { Some(banner) } else { None },
        "rateLimits": snapshot, "rateLimitsByLimitId": {"codex": snapshot},
        "rateLimitResetCredits": {"availableCount": 0, "credits": []}
    }))?;
    assert_eq!(received, expected);
    server.verify().await;
    Ok(())
}

#[tokio::test]
async fn get_account_rate_limits_preserves_count_when_reset_credit_details_fail() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;

    let server = MockServer::start().await;
    write_chatgpt_base_url(codex_home.path(), &server.uri())?;

    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "plan_type": "pro",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 42,
                    "limit_window_seconds": 3600,
                    "reset_after_seconds": 120,
                    "reset_at": 1735689720
                }
            },
            "rate_limit_reset_credits": { "available_count": 3 }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/codex/rate-limit-reset-credits"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .expect(1)
        .mount(&server)
        .await;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp.send_get_account_rate_limits_request().await?;
    let received: GetAccountRateLimitsResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(
        received.rate_limit_reset_credits,
        Some(RateLimitResetCreditsSummary {
            available_count: 3,
            credits: None,
        })
    );

    Ok(())
}

#[tokio::test]
async fn send_add_credits_nudge_email_requires_auth() -> Result<()> {
    let codex_home = TempDir::new()?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_add_credits_nudge_email_request(SendAddCreditsNudgeEmailParams {
            credit_type: AddCreditsNudgeCreditType::Credits,
        })
        .await?;

    let error: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;

    assert_eq!(error.id, RequestId::Integer(request_id));
    assert_eq!(error.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(
        error.error.message,
        "codex account authentication required to notify workspace owner"
    );

    Ok(())
}

#[tokio::test]
async fn send_add_credits_nudge_email_requires_chatgpt_auth() -> Result<()> {
    let codex_home = TempDir::new()?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    login_with_api_key(&mut mcp, "sk-test-key").await?;

    let request_id = mcp
        .send_add_credits_nudge_email_request(SendAddCreditsNudgeEmailParams {
            credit_type: AddCreditsNudgeCreditType::UsageLimit,
        })
        .await?;

    let error: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;

    assert_eq!(error.id, RequestId::Integer(request_id));
    assert_eq!(error.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(
        error.error.message,
        "chatgpt authentication required to notify workspace owner"
    );

    Ok(())
}

#[cfg_attr(target_os = "windows", ignore = "covered by Linux and macOS CI")]
#[tokio::test]
async fn send_add_credits_nudge_email_posts_expected_body() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;

    let server = MockServer::start().await;
    let server_url = server.uri();
    write_chatgpt_base_url(codex_home.path(), &server_url)?;

    Mock::given(method("POST"))
        .and(path("/api/codex/accounts/send_add_credits_nudge_email"))
        .and(header("authorization", "Bearer chatgpt-token"))
        .and(header("chatgpt-account-id", "account-123"))
        .and(wiremock::matchers::body_json(json!({
            "credit_type": "usage_limit",
        })))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_add_credits_nudge_email_request(SendAddCreditsNudgeEmailParams {
            credit_type: AddCreditsNudgeCreditType::UsageLimit,
        })
        .await?;

    let received: SendAddCreditsNudgeEmailResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(received.status, AddCreditsNudgeEmailStatus::Sent);

    Ok(())
}

#[cfg_attr(target_os = "windows", ignore = "covered by Linux and macOS CI")]
#[tokio::test]
async fn send_add_credits_nudge_email_maps_cooldown() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;

    let server = MockServer::start().await;
    let server_url = server.uri();
    write_chatgpt_base_url(codex_home.path(), &server_url)?;

    Mock::given(method("POST"))
        .and(path("/api/codex/accounts/send_add_credits_nudge_email"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_add_credits_nudge_email_request(SendAddCreditsNudgeEmailParams {
            credit_type: AddCreditsNudgeCreditType::Credits,
        })
        .await?;

    let received: SendAddCreditsNudgeEmailResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;

    assert_eq!(received.status, AddCreditsNudgeEmailStatus::CooldownActive);

    Ok(())
}

#[cfg_attr(target_os = "windows", ignore = "covered by Linux and macOS CI")]
#[tokio::test]
async fn send_add_credits_nudge_email_surfaces_backend_failure() -> Result<()> {
    let codex_home = TempDir::new()?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;

    let server = MockServer::start().await;
    let server_url = server.uri();
    write_chatgpt_base_url(codex_home.path(), &server_url)?;

    Mock::given(method("POST"))
        .and(path("/api/codex/accounts/send_add_credits_nudge_email"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    let request_id = mcp
        .send_add_credits_nudge_email_request(SendAddCreditsNudgeEmailParams {
            credit_type: AddCreditsNudgeCreditType::Credits,
        })
        .await?;

    let error: JSONRPCError = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
    )
    .await??;

    assert_eq!(error.id, RequestId::Integer(request_id));
    assert_eq!(error.error.code, INTERNAL_ERROR_CODE);
    assert!(
        error
            .error
            .message
            .contains("failed to notify workspace owner"),
        "unexpected error message: {}",
        error.error.message
    );
    assert_eq!(error.error.data, None);

    Ok(())
}

async fn login_with_api_key(mcp: &mut TestAppServer, api_key: &str) -> Result<()> {
    let request_id = mcp.send_login_account_api_key_request(api_key).await?;
    let login: LoginAccountResponse =
        timeout(DEFAULT_READ_TIMEOUT, mcp.read_response(request_id)).await??;
    assert_eq!(login, LoginAccountResponse::ApiKey {});

    Ok(())
}

#[tokio::test]
async fn provider_usage_for_managed_gateway_uses_api_key_and_reports_missing_endpoint() -> Result<()>
{
    let home = TempDir::new()?;
    let gateway = MockServer::start().await;
    let root = gateway.uri();
    std::fs::write(
        home.path().join("requirements.toml"),
        format!("[gateway]\nbase_url = '{root}/team/'\nrequires_openai_auth = true"),
    )?;
    let bundle = codex_config::test_support::CloudConfigBundleFixture::enterprise_config(
        "model = 'gpt-5.5'",
    )
    .into_bundle();
    Mock::given(method("GET"))
        .and(path("/team/codex/config/bundle"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(bundle))
        .mount(&gateway)
        .await;
    Mock::given(method("GET"))
        .and(path("/team/v1/usage/me"))
        .and(header("authorization", "Bearer sk-test-key"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "reached": false,
            "usage_periods": [{
                "period": "month", "period_start": 1793491200, "period_end": 1796083200,
                "current_usage_amount": {"amount": "12.00", "unit": "usd"},
                "effective_usage_limit": null
            }]
        })))
        .up_to_n_times(/*n*/ 1)
        .expect(/*r*/ 1)
        .mount(&gateway)
        .await;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(app_test_support::CLEARED_OPENAI_AUTH_ENV)
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let request = app.send_get_account_rate_limits_request().await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(request))
        .await?;
    assert!(
        error
            .error
            .message
            .contains("Sign in to your primary account"),
        "{}",
        error.error.message
    );
    assert!(
        gateway
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|req| req.url.path() != "/team/v1/usage/me")
    );

    login_with_api_key(&mut app, "sk-test-key").await?;
    let request = app.send_get_account_rate_limits_request().await?;
    let response: GetAccountRateLimitsResponse = app.read_response(request).await?;
    assert_eq!(response.rate_limits.limit_id.as_deref(), Some("gateway"));
    assert_eq!(response.rate_limits.individual_limit.unwrap().used, "12.00");

    Mock::given(method("GET"))
        .and(path("/team/v1/usage/me"))
        .respond_with(ResponseTemplate::new(/*s*/ 404))
        .expect(/*r*/ 1)
        .mount(&gateway)
        .await;
    let request = app.send_get_account_rate_limits_request().await?;
    let error = app
        .read_stream_until_error_message(RequestId::Integer(request))
        .await?;
    assert_eq!(error.error.code, INVALID_REQUEST_ERROR_CODE);
    assert_eq!(
        error.error.data,
        Some(json!({"reason": "usageUnavailable"}))
    );
    Ok(())
}

fn write_chatgpt_base_url(codex_home: &Path, base_url: &str) -> std::io::Result<()> {
    let config_toml = codex_home.join("config.toml");
    std::fs::write(config_toml, format!("chatgpt_base_url = \"{base_url}\"\n"))
}

#[test_case("disabled"; "disabled")]
#[test_case("dual_header"; "dual_header")]
#[test_case("assertion_only"; "assertion_only")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_requests_share_runtime_and_rotate_on_restart(mode: &str) -> Result<()> {
    use base64::Engine;
    use core_test_support::runtime_auth::PROBE_SERVER;
    use core_test_support::runtime_auth::run_harness_through_proxy;
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    let enabled = mode != "disabled";
    let token = format!("e30.{}.c2ln", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "exp": chrono::Utc::now().timestamp() + 3600,
            "session_id": "session-a", "iss": "https://auth.openai.com",
            "https://api.openai.com/auth": {"chatgpt_user_id": "user-123", "chatgpt_account_id": "account-123"},
        }))?
    ));
    if std::env::var(PROBE_SERVER).is_ok() {
        let home = TempDir::new()?;
        write_chatgpt_auth(
            home.path(),
            ChatGptAuthFixture::new(&token)
                .account_id("account-123")
                .chatgpt_user_id("user-123")
                .plan_type("pro"),
            AuthCredentialsStoreMode::File,
        )?;
        let before = std::fs::read(home.path().join("auth.json"))?;
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "chatgpt_base_url = \"https://chatgpt.com/backend-api\"\nfeatures.connectors = true\n[features.runtime_agent_instances]\nenabled = {enabled}\nmode = {mode:?}\n",
                mode = if enabled { mode } else { "dual_header" },
            ),
        )?;
        for _ in 0..2 {
            let mut app = TestAppServer::builder()
                .with_codex_home(home.path())
                .without_auto_env()
                .with_env_overrides(&[("OPENAI_API_KEY", None)])
                .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
                .await?;
            let id = app
                .send_get_account_request(GetAccountParams {
                    refresh_token: false,
                })
                .await?;
            let account: GetAccountResponse =
                timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
            assert_eq!(
                account
                    .workspace_routing
                    .context("workspace routing")?
                    .chatgpt_account_id,
                "account-123"
            );
            for _ in 0..2 {
                let id = app.send_get_account_rate_limits_request().await?;
                let result: GetAccountRateLimitsResponse =
                    timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
                assert_eq!(result.rate_limits.plan_type, Some(AccountPlanType::Pro));
                assert_eq!(
                    result
                        .rate_limits
                        .primary
                        .context("primary rate limit")?
                        .used_percent,
                    42
                );
            }
            let id = app
                .send_apps_list_request(codex_app_server_protocol::AppsListParams {
                    limit: None,
                    cursor: None,
                    thread_id: None,
                    force_refetch: true,
                })
                .await?;
            let apps: codex_app_server_protocol::AppsListResponse =
                timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
            assert!(!apps.data.is_empty(), "Apps list must return the mock app");
            let id = app
                .send_apps_read_request(codex_app_server_protocol::AppsReadParams {
                    app_ids: vec!["details-only".into()],
                    thread_id: None,
                    include_tools: false,
                })
                .await?;
            let apps: codex_app_server_protocol::AppsReadResponse =
                timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
            assert_eq!(apps.apps[0].id, "details-only");
            let id = app
                .send_request("account/securitySetup/read", /*params*/ None)
                .await?;
            let response: codex_app_server_protocol::GetAccountSecuritySetupResponse =
                timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
            assert_eq!(
                response.notice,
                Some(codex_app_server_protocol::AccountSecuritySetupNotice {
                    account_id: "account-123".into(),
                    user_id: "user-123".into(),
                    title: "Set up security".into(),
                    description: "Account security reminder".into(),
                    action: codex_app_server_protocol::AccountSecuritySetupAction {
                        label: "Settings".into(),
                        url: "https://chatgpt.com/cyber".into(),
                    },
                })
            );
        }
        assert_eq!(std::fs::read(home.path().join("auth.json"))?, before);
        return Ok(());
    }

    let server = MockServer::start().await;
    app_test_support::mount_workspace_routing(&server).await;
    core_test_support::apps_test_server::AppsTestServer::mount(&server).await?;
    Mock::given(method("GET")).and(wiremock::matchers::path_regex(".*/connectors/directory/(list|list_workspace)$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apps": [{"id": "directory-app", "name": "Directory app", "description": "An app from the directory"}],
            "nextToken": null,
        }))).mount(&server).await;
    Mock::given(method("POST")).and(wiremock::matchers::path_regex(".*/ps/apps/batch$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"apps": [{
            "id": "details-only", "name": "Details", "description": "An app read through the public RPC",
        }]}))).expect(2).mount(&server).await;
    let registrations = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/agent/register"))
        .respond_with(move |_: &wiremock::Request| {
            let id = registrations.fetch_add(1, Ordering::Relaxed) + 1;
            ResponseTemplate::new(200).set_body_json(json!({
                "runtime_agent_instance_id": format!("runtime-{id}"), "agent_host_id": "host-a",
                "actor": {"kind": "chatgpt", "user_id": "user-123", "account_id": "account-123"},
            }))
        })
        .expect(if enabled { 2 } else { 0 })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "account_id": "account-123", "user_id": "user-123", "plan_type": "pro",
            "rate_limit": {"allowed": true, "limit_reached": false, "primary_window": {
                "used_percent": 42, "limit_window_seconds": 3600,
                "reset_after_seconds": 120, "reset_at": 1900000000,
            }},
        })))
        .expect(4)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/rate-limit-reset-credits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "credits": [], "available_count": 0, "total_earned_count": 0,
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/security-setup"))
        .respond_with(
            ResponseTemplate::new(/*s*/ 200).set_body_json(json!({"notice": {
                "title": "Set up security", "description": "Account security reminder",
                "action": {"label": "Settings", "url": "https://chatgpt.com/cyber"},
            }})),
        )
        .expect(/*r*/ 2)
        .mount(&server)
        .await;
    run_harness_through_proxy(
        &server,
        &format!(
            "suite::v2::rate_limits::account_requests_share_runtime_and_rotate_on_restart::{mode}"
        ),
        /*realtime_target*/ None,
    )
    .await?;

    let requests = server
        .received_requests()
        .await
        .context("captured requests")?;
    let registrations: Vec<_> = requests
        .iter()
        .filter(|request| request.url.path() == "/agent/register")
        .collect();
    if enabled {
        let first: serde_json::Value = registrations[0].body_json()?;
        let second: serde_json::Value = registrations[1].body_json()?;
        assert_eq!(first["agent_host_auth"], second["agent_host_auth"]);
        assert_ne!(first["public_key"], second["public_key"]);
        assert_ne!(
            registrations[0].headers["idempotency-key"],
            registrations[1].headers["idempotency-key"]
        );
        for request in registrations {
            assert!(!request.headers.contains_key("authorization"));
            assert!(!request.headers.contains_key("x-openai-agent-assertion"));
        }
    }
    let mut proofs = BTreeSet::new();
    let mut runtimes = BTreeSet::new();
    for request in requests.iter().filter(|request| {
        let path = request.url.path();
        path.starts_with("/backend-api/wham/")
            || path.contains("/connectors/")
            || path.contains("/ps/")
    }) {
        assert_eq!(request.headers["chatgpt-account-id"], "account-123");
        let authorization = request.headers["authorization"].to_str()?;
        let proof = if mode == "assertion_only" {
            assert!(!request.headers.contains_key("x-openai-agent-assertion"));
            authorization
                .strip_prefix("AgentAssertion ")
                .with_context(|| {
                    format!(
                        "assertion-only authentication for {} {}",
                        request.method,
                        request.url.path()
                    )
                })?
        } else {
            assert!(authorization.starts_with("Bearer e30."));
            if !enabled {
                assert!(!request.headers.contains_key("x-openai-agent-assertion"));
                continue;
            }
            request
                .headers
                .get("x-openai-agent-assertion")
                .with_context(|| {
                    format!(
                        "runtime assertion for {} {}",
                        request.method,
                        request.url.path()
                    )
                })?
                .to_str()?
        };
        assert!(
            proofs.insert(proof.to_string()),
            "each request must get a fresh assertion"
        );
        let payload: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(proof.split('.').nth(2).context("assertion payload")?)?,
        )?;
        runtimes.insert(
            payload["runtime_agent_instance"]
                .as_str()
                .context("runtime ID")?
                .to_string(),
        );
    }
    if enabled {
        assert!(proofs.len() >= 4);
        assert_eq!(
            runtimes,
            BTreeSet::from(["runtime-1".to_string(), "runtime-2".to_string()])
        );
    }
    server.verify().await;
    Ok(())
}

#[test_case("api_key")]
#[test_case("fedramp")]
#[test_case("external_token")]
#[test_case("signed_out")]
#[tokio::test]
async fn security_setup_requires_matching_saved_chatgpt_login(kind: &str) -> Result<()> {
    use base64::Engine;
    let token = format!("e30.{}.c2ln", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({"exp": chrono::Utc::now().timestamp() + 3600,
            "https://api.openai.com/auth": {"chatgpt_user_id": "user-123", "chatgpt_account_id": "account-123"}}).to_string()));
    let home = TempDir::new()?;
    let server = MockServer::start().await;
    write_chatgpt_base_url(home.path(), &format!("{}/backend-api", server.uri()))?;
    if kind != "signed_out" {
        write_chatgpt_auth(
            home.path(),
            ChatGptAuthFixture::new(&token)
                .account_id("account-123")
                .claims(ChatGptIdTokenClaims {
                    chatgpt_account_id: Some("account-123".into()),
                    chatgpt_user_id: Some("user-123".into()),
                    chatgpt_account_is_fedramp: kind == "fedramp",
                    ..Default::default()
                }),
            AuthCredentialsStoreMode::File,
        )?;
    }
    app_test_support::mount_workspace_routing(&server).await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/security-setup"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({"notice": null})))
        .expect(/*r*/ 0)
        .mount(&server)
        .await;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .without_auto_env()
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    if kind == "api_key" {
        let id = app
            .send_request(
                "account/login/start",
                Some(json!({
                    "type": "apiKey", "apiKey": "selected-api-key",
                })),
            )
            .await?;
        let response: serde_json::Value =
            timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
        assert_eq!(response["type"], "apiKey");
    }
    if kind == "external_token" {
        let id = app
            .send_request(
                "account/login/start",
                Some(json!({
                    "type": "chatgptAuthTokens", "accessToken": token,
                    "chatgptAccountId": "account-123", "chatgptPlanType": "pro",
                })),
            )
            .await?;
        let response: serde_json::Value =
            timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
        assert_eq!(response["type"], "chatgptAuthTokens");
    }
    let id = app
        .send_request("account/securitySetup/read", /*params*/ None)
        .await?;
    let response: codex_app_server_protocol::GetAccountSecuritySetupResponse =
        timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
    assert_eq!(response.notice, None);
    server.verify().await;
    Ok(())
}

#[tokio::test]
async fn get_account_rate_limits_selects_the_loaded_threads_provider() -> Result<()> {
    let home = TempDir::new()?;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;
    let account = MockServer::start().await;
    let gateway = MockServer::start().await;
    write_chatgpt_base_url(home.path(), &account.uri())?;
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", "Bearer chatgpt-token"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "account_id": "account-123",
            "plan_type": "pro",
            "rate_limit": {
                "allowed": true, "limit_reached": false,
                "primary_window": {
                    "used_percent": 42, "limit_window_seconds": 3600,
                    "reset_after_seconds": 120, "reset_at": 1735689720
                }
            }
        })))
        .expect(/*r*/ 2)
        .mount(&account)
        .await;
    Mock::given(method("GET"))
        .and(path("/thread-usage"))
        .and(header("authorization", "Bearer gateway-token"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "reached": false,
            "usage_periods": [{
                "period": "month", "period_start": 1793491200, "period_end": 1796083200,
                "current_usage_amount": {"amount": "12.00", "unit": "usd"},
                "effective_usage_limit": {"amount": "20.00", "unit": "usd"}
            }]
        })))
        .expect(/*r*/ 2)
        .mount(&gateway)
        .await;

    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(app_test_support::CLEARED_OPENAI_AUTH_ENV)
        .with_env_overrides(&[("GATEWAY_TEST_TOKEN", Some("gateway-token"))])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    // The account client must not send ChatGPT credentials to a thread-supplied destination.
    let first_party = app
        .start_thread(ThreadStartParams {
            config: Some(HashMap::from([(
                "chatgpt_base_url".into(),
                json!(gateway.uri()),
            )])),
            ..Default::default()
        })
        .await?
        .thread;
    // This provider definition exists only in the thread's configuration.
    let custom = app
        .start_thread(ThreadStartParams {
            model_provider: Some("custom".into()),
            config: Some(HashMap::from([(
                "model_providers.custom".into(),
                json!({
                    "name": "Thread gateway",
                    "base_url": format!("{}/v1", gateway.uri()),
                    "usage_url": format!("{}/thread-usage", gateway.uri()),
                    "env_key": "GATEWAY_TEST_TOKEN"
                }),
            )])),
            ..Default::default()
        })
        .await?
        .thread;
    let unsupported = app
        .start_thread(ThreadStartParams {
            model_provider: Some("no-usage".into()),
            config: Some(HashMap::from([(
                "model_providers.no-usage".into(),
                json!({
                    "name": "No usage",
                    "base_url": format!("{}/v1", gateway.uri()),
                    "env_key": "GATEWAY_TEST_TOKEN"
                }),
            )])),
            ..Default::default()
        })
        .await?
        .thread;

    let method = "account/rateLimits/read";
    let request = app
        .send_request(
            method,
            Some(json!({
                "threadId": null, "excludeResetCreditDetails": true
            })),
        )
        .await?;
    let global: GetAccountRateLimitsResponse = app.read_response(request).await?;
    assert_eq!(global.account_id.as_deref(), Some("account-123"));

    let request = app
        .send_request(method, Some(json!({"threadId": custom.id})))
        .await?;
    let scoped: GetAccountRateLimitsResponse = app.read_response(request).await?;
    assert_eq!(scoped.rate_limits.limit_id.as_deref(), Some("custom"));
    assert_eq!(
        scoped.rate_limits.individual_limit,
        Some(SpendControlLimitSnapshot {
            unit: SpendControlUnit::Usd,
            limit: "20.00".into(),
            used: "12.00".into(),
            remaining_percent: 40,
            resets_at: 1796083200,
        })
    );

    // Change the default, including the definition of the same provider id.
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
chatgpt_base_url = "{backend}"
model_provider = "custom"
[model_providers.custom]
name = "Global gateway"
base_url = "{gateway}/v1"
usage_url = "{gateway}/global-usage"
env_key = "GATEWAY_TEST_TOKEN"
"#,
            backend = account.uri(),
            gateway = gateway.uri()
        ),
    )?;
    let request = app
        .send_request(
            method,
            Some(json!({
                "threadId": first_party.id, "excludeResetCreditDetails": true
            })),
        )
        .await?;
    let from_first_party: GetAccountRateLimitsResponse = app.read_response(request).await?;
    assert_eq!(from_first_party, global);
    let request = app
        .send_request(method, Some(json!({"threadId": custom.id})))
        .await?;
    let from_custom: GetAccountRateLimitsResponse = app.read_response(request).await?;
    assert_eq!(from_custom, scoped);

    for (thread_id, message, expected_data) in [
        (
            unsupported.id.as_str(),
            "usage is unavailable",
            Some(json!({ "reason": "usageUnavailable" })),
        ),
        ("not-a-thread", "invalid thread id", None),
        (
            "00000000-0000-4000-8000-000000000001",
            "thread not found",
            None,
        ),
    ] {
        let request = app
            .send_request(method, Some(json!({"threadId": thread_id})))
            .await?;
        let error = app
            .read_stream_until_error_message(RequestId::Integer(request))
            .await?;
        assert_eq!(error.error.code, INVALID_REQUEST_ERROR_CODE);
        assert_eq!(error.error.data, expected_data);
        assert!(
            error.error.message.contains(message),
            "{}",
            error.error.message
        );
    }
    assert!(
        gateway
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|req| {
                !matches!(
                    req.url.path(),
                    "/global-usage" | "/api/codex/usage" | "/api/codex/rate-limit-reset-credits"
                )
            })
    );
    Ok(())
}

#[tokio::test]
async fn provider_usage_takes_precedence_over_chatgpt_and_never_falls_back() -> Result<()> {
    let home = TempDir::new()?;
    write_chatgpt_auth(
        home.path(),
        ChatGptAuthFixture::new("chatgpt-token")
            .account_id("account-123")
            .plan_type("pro"),
        AuthCredentialsStoreMode::File,
    )?;
    let account = MockServer::start().await;
    let provider = MockServer::start().await;
    let other = MockServer::start().await;
    let config_path = home.path().join("config.toml");
    write_chatgpt_base_url(home.path(), &account.uri())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .without_auto_env()
        .with_env_overrides(app_test_support::CLEARED_OPENAI_AUTH_ENV)
        .with_env_overrides(&[("GATEWAY_TEST_TOKEN", Some("gateway-token"))])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;
    let config = |endpoint: &str| {
        format!(
            r#"
chatgpt_base_url = "{backend}"
model_provider = "gateway"
[model_providers.gateway]
name = "Gateway"
base_url = "{gateway}/v1"
usage_url = "{gateway}/{endpoint}?key=private-query"
env_key = "GATEWAY_TEST_TOKEN"
query_params = {{ tenant = "sample" }}
"#,
            backend = account.uri(),
            gateway = provider.uri()
        )
    };

    for (endpoint, limit, reached) in [
        ("spend", json!(null), false),
        ("near-cap", json!({"amount": "12.35", "unit": "usd"}), false),
        ("zero", json!({"amount": "0.00", "unit": "usd"}), true),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/{endpoint}")))
            .and(wiremock::matchers::query_param("key", "private-query"))
            .and(wiremock::matchers::query_param("tenant", "sample"))
            .and(header("authorization", "Bearer gateway-token"))
            .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
                "reached": reached,
                "usage_periods": [{
                    "period": "month", "period_start": 1793491200, "period_end": 1796083200,
                    "current_usage_amount": {"amount": "12.3456789", "unit": "usd"},
                    "effective_usage_limit": limit
                }]
            })))
            .expect(/*r*/ 1)
            .mount(&provider)
            .await;
    }
    for (endpoint, status) in [("broken", 403), ("v1/usage/me", 404)] {
        Mock::given(method("GET"))
            .and(path(format!("/{endpoint}")))
            .respond_with(ResponseTemplate::new(status).set_body_string("private-response-body"))
            .expect(/*r*/ 1)
            .mount(&provider)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/redirect"))
        .respond_with(
            ResponseTemplate::new(/*s*/ 307)
                .insert_header("location", format!("{}/token", other.uri())),
        )
        .expect(/*r*/ 1)
        .mount(&provider)
        .await;
    for (endpoint, limit, remaining_percent, reached) in [
        ("spend", "unlimited", 100, false),
        ("near-cap", "12.35", 0, false),
        ("zero", "0.00", 0, true),
    ] {
        std::fs::write(&config_path, config(endpoint))?;
        let request = app.send_get_account_rate_limits_request().await?;
        let response: GetAccountRateLimitsResponse =
            timeout(DEFAULT_READ_TIMEOUT, app.read_response(request)).await??;
        assert_eq!(
            response.rate_limits.individual_limit,
            Some(SpendControlLimitSnapshot {
                unit: SpendControlUnit::Usd,
                limit: limit.to_string(),
                used: "12.3456789".into(),
                remaining_percent,
                resets_at: 1796083200,
            })
        );
        assert_eq!(response.rate_limits.spend_control_reached, Some(reached));
        assert_eq!(response.rate_limits.primary, None);
        assert_eq!(response.account_id, None);
    }
    for endpoint in ["broken", "v1/usage/me", "redirect"] {
        std::fs::write(&config_path, config(endpoint))?;
        let request = app.send_get_account_rate_limits_request().await?;
        let error: JSONRPCError = timeout(
            DEFAULT_READ_TIMEOUT,
            app.read_stream_until_error_message(RequestId::Integer(request)),
        )
        .await??;
        assert_eq!(error.error.code, INTERNAL_ERROR_CODE);
        assert_eq!(error.error.data, None);
        assert!(!error.error.message.contains("private-"));
        assert!(!error.error.message.contains("gateway-token"));
        if endpoint == "broken" {
            assert!(error.error.message.contains("403"));
        } else if endpoint == "v1/usage/me" {
            assert!(error.error.message.contains("404"));
        }
    }
    assert!(other.received_requests().await.unwrap().is_empty());
    assert!(
        account
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|req| {
                !matches!(
                    req.url.path(),
                    "/api/codex/usage" | "/api/codex/rate-limit-reset-credits"
                )
            })
    );
    Ok(())
}
