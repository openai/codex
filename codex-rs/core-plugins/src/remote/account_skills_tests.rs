#![cfg(test)]

use super::AccountSkill;
use super::fetch_cloud_account_skills;
use crate::test_support::recording_remote_plugin_service_config;
use codex_login::CodexAuth;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_json;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[tokio::test]
async fn lists_uploaded_and_plugin_skills_across_resource_pages() {
    let server = MockServer::start().await;
    let first_uri = "skill://user/skill-1/review-plan";
    let second_uri = "skill://user/skill-2/review-plan";
    let plugin_uri = "skill://plugins_demo/review-plan";
    let cursor = "next-page/+";
    Mock::given(method("POST"))
        .and(path("/api/codex/ps/mcp"))
        .and(header("authorization", "Bearer Access Token"))
        .and(header("chatgpt-account-id", "account_id"))
        .and(header("x-openai-product-sku", "tpp"))
        .and(header("accept", "application/json"))
        .and(header("content-type", "application/json"))
        .and(body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "resources/list",
            "params": {"mimeType": "mcp/skill", "limit": 500},
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "resources": [
                    {"uri": plugin_uri, "mimeType": "mcp/skill", "_meta": {
                        "skill_name": "review-plan", "plugin_name": "Demo"
                    }},
                    {"uri": "skill://Plugin_demo/review-plan/SKILL.md", "mimeType": "mcp/skill", "_meta": {
                        "skill_name": "review-plan", "plugin_id": "Plugin_demo", "plugin_name": "Demo"
                    }},
                    {"uri": "skill://plugin_unrelated/review-plan", "mimeType": "mcp/skill", "_meta": {
                        "skill_name": "review-plan", "plugin_id": "Plugin_demo"
                    }},
                    {"uri": first_uri, "mimeType": "mcp/skill", "description": "Review a project plan", "_meta": {"skill_name": "review-plan"}},
                ],
                "nextCursor": cursor,
            },
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/codex/ps/mcp"))
        .and(header("authorization", "Bearer Access Token"))
        .and(header("chatgpt-account-id", "account_id"))
        .and(header("x-openai-product-sku", "tpp"))
        .and(body_json(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/list",
            "params": {"mimeType": "mcp/skill", "limit": 500, "cursor": cursor},
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "resources": [
                    {"uri": second_uri, "mimeType": "mcp/skill", "_meta": {"skill_name": "review-plan"}},
                    {"uri": first_uri, "mimeType": "mcp/skill", "_meta": {"skill_name": "review-plan"}},
                    {"uri": "skill://user/skill-3/unnamed"},
                ],
            },
        })))
        .expect(1)
        .mount(&server)
        .await;

    let (mut config, _) = recording_remote_plugin_service_config(server.uri());
    config.product_sku = "tpp".to_string();
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let skills = fetch_cloud_account_skills(&config, &auth).await.unwrap();

    assert_eq!(
        skills,
        vec![
            AccountSkill {
                uri: plugin_uri.to_string(),
                name: "review-plan".to_string(),
                description: None,
                plugin_name: Some("Demo".to_string()),
            },
            AccountSkill {
                uri: first_uri.to_string(),
                name: "review-plan".to_string(),
                description: Some("Review a project plan".to_string()),
                plugin_name: None,
            },
            AccountSkill {
                uri: second_uri.to_string(),
                name: "review-plan".to_string(),
                description: None,
                plugin_name: None,
            },
        ],
    );
}
