#![cfg(test)]

use super::AccountSkill;
use super::AccountSkillCatalog;
use super::fetch_cloud_account_skills;
use super::fetch_cloud_builtin_skill_files;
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
use wiremock::matchers::query_param;

#[tokio::test]
async fn combines_cloud_resource_pages_with_chatgpt_skill_completions() {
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
                    {"uri": first_uri, "mimeType": "mcp/skill", "description": "Review a project plan", "_meta": {"skill_name": "review-plan", "skill_id": "skill-1"}},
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

    Mock::given(method("GET"))
        .and(path("/hazelnuts"))
        .and(query_param("scope", "installed"))
        .and(query_param("include_plugin_skills", "false"))
        .and(query_param("include_permissions", "true"))
        .and(header("authorization", "Bearer Access Token"))
        .and(header("chatgpt-account-id", "account_id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"hazelnuts": [
            {"id": "skill-1", "name": "renamed-plan", "description": "Already linked.", "enabled": true},
            {"id": "system_review-plan", "name": "review-plan", "description": "Review a ChatGPT plan.", "enabled": true, "files":{"SKILL.md":{"length":22710}}, "permissions": {"can_read": null}},
            {"id": "system_review-plan", "name": "duplicate", "description": "Duplicate ID.", "enabled": true, "permissions": {}},
            {"id": "disabled", "name": "disabled", "description": "Disabled.", "enabled": false},
            {"id": "restricted", "name": "restricted", "description": "Restricted.", "enabled": true, "permissions": {"can_read": false}},
            {"id": "invalid", "name": "two words", "description": "Invalid mention.", "enabled": true},
        ]})))
        .expect(1)
        .mount(&server)
        .await;

    let (mut config, _) = recording_remote_plugin_service_config(server.uri());
    config.product_sku = "tpp".to_string();
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let mut catalog = AccountSkillCatalog::default();
    let full = fetch_cloud_account_skills(&config, &auth).await.unwrap();
    assert!(full.is_complete());
    let skills = catalog.update(full);

    assert_eq!(
        skills,
        vec![
            AccountSkill {
                uri: Some(plugin_uri.to_string()),
                name: "review-plan".to_string(),
                description: None,
                plugin_name: Some("Demo".to_string()),
            },
            AccountSkill {
                uri: Some(first_uri.to_string()),
                name: "review-plan".to_string(),
                description: Some("Review a project plan".to_string()),
                plugin_name: None,
            },
            AccountSkill {
                uri: Some(second_uri.to_string()),
                name: "review-plan".to_string(),
                description: None,
                plugin_name: None,
            },
            AccountSkill {
                uri: Some("skill://system/system_review-plan/review-plan".to_string()),
                name: "review-plan".to_string(),
                description: Some("Review a ChatGPT plan.".to_string()),
                plugin_name: None,
            },
        ],
    );

    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"hazelnuts": [
            {"id": "skill-1", "name": "duplicate", "description": "Linked.", "enabled": true},
            {"id": "system_review-plan", "name": "review-plan", "description": "Review a ChatGPT plan.", "enabled": true, "files":{"SKILL.md":{"length":22710}}}
        ]})))
        .mount(&server).await;
    let chatgpt = fetch_cloud_account_skills(&config, &auth).await.unwrap();
    assert!(!chatgpt.is_complete());
    assert_eq!(catalog.update(chatgpt), skills);

    server.reset().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 1, "result": {"resources": [{"uri": first_uri, "mimeType": "mcp/skill", "description": "Review a project plan", "_meta": {"skill_name": "review-plan", "skill_id": "skill-1"}}]}
        })))
        .mount(&server).await;
    let linked = fetch_cloud_account_skills(&config, &auth).await.unwrap();
    assert!(!linked.is_complete());
    let retained = vec![skills[1].clone(), skills[3].clone()];
    assert_eq!(catalog.update(linked), retained);
    assert_eq!(catalog.update(AccountSkillCatalog::default()), retained);

    // An empty successful source removes its own rows, even when the other source fails.
    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"hazelnuts": []})))
        .mount(&server)
        .await;
    let empty = fetch_cloud_account_skills(&config, &auth).await.unwrap();
    assert_eq!(catalog.update(empty), vec![skills[1].clone()]);
}

#[tokio::test]
async fn downloads_builtin_text_with_fresh_access_and_size_checks() {
    let server = MockServer::start().await;
    let (config, _) =
        recording_remote_plugin_service_config(format!("{}/backend-api/", server.uri()));
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let uris = ["skill://system/system_plan/plan".to_string()];
    for (body, expected) in [
        (format!("{}é", "x".repeat(2999)).into_bytes(), true),
        (vec![0xff], false),
        (vec![b'x'; 256 * 1024 + 1], false),
    ] {
        Mock::given(method("GET"))
            .and(query_param("scope", "installed"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"hazelnuts": [{
                    "id": "system_plan", "name": "plan", "description": "Review", "enabled": true,
                    "files": {"SKILL.md": {}, "references/workflows.md": {}}
                }]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/backend-api/hazelnuts/system_plan/files/download"))
            .and(header("authorization", "Bearer Access Token"))
            .and(header("chatgpt-account-id", "account_id"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .expect(if expected { 2 } else { 1 })
            .mount(&server)
            .await;
        let result = fetch_cloud_builtin_skill_files(&config, &auth, &uris).await;
        if expected {
            assert_eq!(
                result.unwrap(),
                ["SKILL.md", "references/workflows.md"]
                    .into_iter()
                    .flat_map(|path| [
                        format!(
                            "Built-in skill plan file {path} (text part 1):\n{}",
                            "x".repeat(2999)
                        ),
                        format!("Built-in skill plan file {path} (text part 2):\né"),
                    ])
                    .collect::<Vec<_>>()
            );
            let requests = server.received_requests().await.unwrap();
            assert_eq!(
                requests[1].body_json::<serde_json::Value>().unwrap(),
                json!({"path": "SKILL.md"})
            );
            assert_eq!(
                requests[2].body_json::<serde_json::Value>().unwrap(),
                json!({"path": "references/workflows.md"})
            );
        } else {
            assert!(result.is_err());
        }
        server.reset().await;
    }
    // A saved URI cannot bypass a newly disabled skill.
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"hazelnuts": [{
                "id": "system_plan", "name": "plan", "description": "Review", "enabled": false,
                "files": {"SKILL.md": {}}
            }]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        fetch_cloud_builtin_skill_files(&config, &auth, &uris)
            .await
            .is_err()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
