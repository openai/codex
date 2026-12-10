#![cfg(test)]

use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

use super::super::extract;
use super::RESOURCE_ACTIVITIES;

fn call(id: &str, server: &str, tool: &str, result: Value) -> Value {
    json!({
        "type": "mcpToolCall",
        "id": id,
        "server": server,
        "tool": tool,
        "status": "completed",
        "arguments": {"privateBody": "the original item retains this"},
        "result": result,
    })
}

fn facts(items: impl IntoIterator<Item = Value>) -> Option<Vec<Value>> {
    let mut facts = Vec::new();
    for item in items {
        let item = serde_json::from_value(item).unwrap();
        for record in extract(item, /*in_summary*/ false)? {
            facts.push(serde_json::to_value(record).unwrap());
        }
    }
    Some(facts)
}

#[test]
fn a_call_keeps_all_resource_occurrences_in_source_order() {
    let resources = (0..300)
        .map(|i| {
            json!({
                "id": "page-a",
                "url": "https://example.com/page-a",
                "title": format!("Edit {i}"),
                "activities": ["updated", "read", "updated"], "mimeType": "text/plain",
            })
        })
        .collect::<Vec<_>>();
    let records = facts([call(
        "edit",
        "docs",
        "edit",
        json!({
            "content": [],
            "_meta": { RESOURCE_ACTIVITIES: {"version": 1, "resources": resources} },
        }),
    )])
    .unwrap();
    assert_eq!(records.len(), 1);
    let resources = records[0]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 300);
    for (i, resource) in resources.iter().enumerate() {
        assert_eq!(
            *resource,
            json!({
                "id": "page-a", "url": "https://example.com/page-a",
                "title": format!("Edit {i}"), "mimeType": "text/plain", "activities": ["read", "updated"],
            })
        );
    }
}

#[test]
fn observed_notion_fetch_result_supplies_the_page_read() {
    let page = json!({
        "id": "page-a", "url": "https://app.notion.com/p/page-a", "title": "Recorded page",
        "text": "Private page body", "metadata": {"type": "page"},
    });
    let result = json!({
        "content": [{"type": "text", "text": page.to_string()}],
        "structuredContent": page,
    });
    let bare = facts([call("fetch", "notion", "fetch", result.clone())]).unwrap();
    assert_eq!(bare[0]["resources"], json!([]));
    let records = facts([call("fetch", "notion", "notion-fetch", result.clone())]).unwrap();
    assert_eq!(
        records[0],
        json!({
            "type": "mcpToolCall", "server": "notion", "tool": "notion-fetch",
            "pluginId": null, "appContext": null, "resourceUri": null,
            "providers": null, "hasExplicitResourceActivities": false,
            "resources": [{
                "id": "page-a", "url": "https://app.notion.com/p/page-a",
                "title": "Recorded page", "activities": ["read"],
            }],
        })
    );
    let mut empty = result.clone();
    empty["_meta"][RESOURCE_ACTIVITIES] = json!({"version": 1, "resources": []});
    let records = facts([call("fetch", "notion", "notion-fetch", empty)]).unwrap();
    assert_eq!(records[0]["hasExplicitResourceActivities"], true);
    assert_eq!(records[0]["resources"], json!([]));

    let mut invalid = result;
    invalid["_meta"][RESOURCE_ACTIVITIES] = json!({"version": 2, "resources": []});
    assert_eq!(facts([call("fetch", "notion", "fetch", invalid)]), None);
}

#[test]
fn widgets_and_errors_keep_the_call_listable_but_require_the_original_item() {
    let mut widget = call("widget", "docs", "view", json!({"content": []}));
    widget["mcpAppUi"] =
        json!({"resourceUri": "ui://docs/view", "preferredModelDisplayMode": "inline"});
    let session = call(
        "session",
        "docs",
        "view",
        json!({
            "content": [], "_meta": {"openai/widgetSessionId": "private"},
        }),
    );
    let mut failed = call("failed", "docs", "view", Value::Null);
    failed["status"] = json!("failed");
    let mut proxy = call(
        "proxy",
        "codex_apps",
        "view",
        json!({
            "content": [], "structuredContent": {
                "content": [], "isError": true, "meta": {}, "structuredContent": null,
            }
        }),
    );
    let sources = json!({"version": 1, "resources": [
        {"id": "guide", "url": "https://example.org/guide", "activities": ["read"]}
    ]});
    failed["result"] = json!({"content": [], "_meta": {RESOURCE_ACTIVITIES: sources}});
    proxy["appContext"] = json!({"connectorId":"guide"});
    proxy["result"]["structuredContent"]["meta"]["openai/toolSource"] = json!({"version": 2});
    proxy["result"]["_meta"] = json!({RESOURCE_ACTIVITIES: sources});
    let mut legacy = call("legacy", "docs", "view", json!({"content": []}));
    legacy["mcpAppResourceUri"] = json!("ui://docs/legacy");
    let mut route = legacy.clone();
    route["mcpAppResourceUri"] = json!("/guide/lookup");
    let routing = facts([route.clone()]).unwrap();
    assert_eq!(routing[0]["resourceUri"], "/guide/lookup");
    assert!(routing[0].get("requiresFullItem").is_none());
    route["result"]["_meta"] = json!({"openai/outputTemplate": "app://docs/template"});
    let records = facts([widget, session, failed, proxy, legacy, route]).unwrap();
    assert_eq!(records.len(), 6);
    assert_eq!(records[0]["resourceUri"], "ui://docs/view");
    assert_eq!(records[2]["providers"], json!([]));
    assert_eq!(records[3]["providers"], json!([]));
    assert_eq!(records[2]["resources"], json!([]));
    assert_eq!(
        records[3]["resources"][0]["url"],
        "https://example.org/guide"
    );
    for record in records {
        assert_eq!(record["type"], "mcpToolCall");
        assert_eq!(record["requiresFullItem"], true);
    }
}

#[test]
fn proxy_widgets_prefer_outer_metadata_and_keep_inner_provider_credits() {
    let mut item = call(
        "proxy",
        "codex_apps",
        "lookup",
        json!({
            "content": [], "_meta": {"openai/outputTemplate": "ui://outer"},
            "structuredContent": {"content": [], "isError": false, "meta": {}, "structuredContent": null}
        }),
    );
    item["appContext"] = json!({"connectorId":"guide"});
    let plain = item.clone();
    let providers = json!([{"id":"news","title":"News"}]);
    item["result"]["structuredContent"]["meta"] = json!({
        "ui": {"resourceUri":"ui://inner"},
        "openai/toolSource": {"version":1,"providers":providers}
    });
    let records = facts([plain, item]).unwrap();
    assert_eq!(records[1]["providers"], providers);
    for record in records {
        assert_eq!(record["resourceUri"], "ui://outer");
        assert_eq!(record["requiresFullItem"], true);
    }
}

#[test]
fn provider_declarations_outside_apps_with_context_do_not_hide_resources() {
    let rows = json!([{"id":"a","url":"https://example.org/a","activities":["read"]}]);
    let result = json!({"content": [], "_meta": {
        "openai/toolSource": {"version": 2},
        RESOURCE_ACTIVITIES: {"version": 1, "resources": rows}
    }});
    let mut other = call("other", "docs", "lookup", result.clone());
    other["appContext"] = json!({"connectorId":"docs"});
    let no_context = call("lookup", "codex_apps", "lookup", result);
    for record in facts([other, no_context]).unwrap() {
        assert_eq!(record.get("providers"), Some(&Value::Null));
        assert_eq!(record["resources"], rows);
    }
}

#[test]
fn unsafe_urls_and_missing_activities_decline_the_item() {
    for resource in [
        json!({"id":"a","url":"https://user@example.com","activities":["read"]}),
        json!({"id":"a","url":"https://example.com","actions":["read"]}),
        json!({"id":"a","url":"https://example.com","title":null,"activities":["read"]}),
    ] {
        let result = json!({
            "content": [],
            "_meta": {RESOURCE_ACTIVITIES: {"version": 1, "resources": [resource]}},
        });
        assert_eq!(facts([call("fetch", "docs", "fetch", result)]), None);
    }
}

#[test]
fn provider_credits_preserve_defaults_explicit_empty_and_source_order() {
    let credits = |id, providers| {
        let mut item = call(
            id,
            "codex_apps",
            "lookup",
            json!({
                "content": [],
                "structuredContent": {
                    "content": [],
                    "isError": false,
                    "structuredContent": {"body": "private"},
                    "meta": {"openai/toolSource": {"version": 1, "providers": providers}}
                }
            }),
        );
        item["appContext"] = json!({"connectorId":"lookup"});
        item
    };
    let sparse = json!([
        {"id":"news","title":"News","icons":[{"src":"https://example.org/icon"}]},
        {"id":"maps","title":"Maps","icons":[{"src":"https://user@example.org"}]},
        {"id":"docs","title":"Docs","icons":[{"src":false}]},
        {"id":"books","title":"Books","icons":[{"src":"https://example.org","theme":null}]}
    ]);
    let records = facts([credits("sparse", sparse)]).unwrap();
    assert_eq!(
        records[0]["providers"],
        json!([
            {"id":"news","title":"News","icons":[{"src":"https://example.org/icon"}]},
            {"id":"maps","title":"Maps"},
            {"id":"docs","title":"Docs"},
            {"id":"books","title":"Books"}
        ])
    );
    let invalid = json!([{"id":"news","title":"News","delayMinutes":null}]);
    assert_eq!(facts([credits("invalid", invalid)]), None);
    let providers = (0..32)
        .map(|i| {
            json!({
                "id": format!("news-{i}"), "title": "News",
                "icons": [], "accessMode": "web", "delayMinutes": 10,
            })
        })
        .collect::<Vec<_>>();
    let records = facts([
        call("default", "docs", "fetch", json!({"content": []})),
        credits("empty", json!([])),
        credits("attributed", json!(providers)),
    ])
    .unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].get("providers"), Some(&Value::Null));
    assert_eq!(records[1]["providers"], json!([]));
    assert_eq!(records[2]["providers"], json!(providers));
    assert!(!serde_json::to_string(&records).unwrap().contains("private"));
}

#[test]
fn hosted_task_stays_listable_but_needs_the_original_assignment() {
    let mut item = call(
        "task",
        "cloud_asb_thread_management",
        "create_thread",
        json!({
            "content": [], "structuredContent": {"threadId":"child","turnId":"first"}
        }),
    );
    item["arguments"] = json!({"assignment":"Inspect the patch"});
    let mut plugin = item.clone();
    plugin["pluginId"] = json!("other");
    let mut app = item.clone();
    app["appContext"] = json!({"connectorId":"other"});
    let records = facts([item, plugin, app]).unwrap();
    assert_eq!(records[0]["requiresFullItem"], true);
    assert!(records[0].get("card").is_none());
    assert!(
        records[1..]
            .iter()
            .all(|r| r.get("requiresFullItem").is_none())
    );
}

#[test]
fn connector_sources_use_outer_activities_and_require_only_missing_details() {
    let rows = json!({"version":1, "resources":[{"id":"a","url":"https://example.org/a","activities":["read"]}]});
    let mut item = call(
        "lookup",
        "codex_apps",
        "lookup",
        json!({
            "content": [], "structuredContent": {
                "content": [], "isError": false, "structuredContent": null,
                "meta": {RESOURCE_ACTIVITIES: rows}
            }
        }),
    );
    let nested = facts([item.clone()]).unwrap();
    assert_eq!(nested[0]["hasExplicitResourceActivities"], false);
    assert_eq!(nested[0]["resources"], json!([]));
    item["appContext"] =
        json!({"connectorId":"connector_openai_findata","resourceUri":"/findata/lookup"});
    item["result"]["_meta"] = json!({RESOURCE_ACTIVITIES: rows});
    let plain = facts([item.clone()]).unwrap();
    assert_eq!(plain[0]["resources"], rows["resources"]);
    assert_eq!(plain[0]["resourceUri"], Value::Null);
    assert_eq!(plain[0]["appContext"]["resourceUri"], "/findata/lookup");
    assert!(plain[0].get("requiresFullItem").is_none());
    let mut citation = item.clone();
    citation["result"]["_meta"]["openai/inline-resources"] = json!({
        "ref": {"mimeType":"application/vnd.openai.citation+json","value":{"url":"https://example.org/a"}}
    });
    item["result"]["structuredContent"] = json!({"company_pages":[{"id":"company"}]});
    for record in facts([citation, item]).unwrap() {
        assert_eq!(record["requiresFullItem"], true);
    }
}

#[test]
fn environment_is_one_card_without_secret_values() {
    let result = json!({"content": []});
    let mut setup = call("env", "codex_app", "finalize_environment", result);
    setup["arguments"] = json!({
        "name": "build", "access": "private", "networkEnabled": true,
        "repositories": ["api", "web", "worker"],
        "secretNames": ["TOKEN", "KEY", "USER", "PASSWORD"],
    });
    let mut card = setup["arguments"].clone();
    card["type"] = json!("environmentSetup");
    card["success"] = json!(true);
    setup["arguments"]["secretValues"] = json!({"TOKEN": "sensitive"});
    let domains = ('a'..='i')
        .map(|c| format!("{c}.example.org"))
        .collect::<Vec<_>>();
    for list in [Value::Null, json!([]), json!(domains)] {
        if !list.is_null() {
            setup["arguments"]["networkDomains"] = list.clone();
        }
        card["networkDomains"] = list;
        let records = facts([setup.clone()]).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["card"], card);
    }
    setup["arguments"]["networkDomains"] = Value::Null;
    assert_eq!(facts([setup]), None);
}

#[test]
fn created_task_uses_only_the_first_text_block() {
    let task = |first| {
        let content = json!([first, {"type": "text", "text": r#"{"threadId":" child ","hostId":" remote ","clientThreadId":"client-new-thread:pending"}"#}]);
        call(
            "task",
            "codex_app",
            "create_thread",
            json!({"content": content}),
        )
    };
    let records = facts([task(json!({"type": "image", "data": "preview"}))]).unwrap();
    assert_eq!(
        records[0]["card"],
        json!({
            "type": "createdTask", "kind": "codex", "threadId": "child",
            "clientThreadId": null, "hostId": "remote", "target": null,
        })
    );
    for (kind, id, host, expected) in [
        (
            "codex",
            "client-new-thread:pending ",
            json!("remote"),
            "client-new-thread:pending ",
        ),
        ("chatgpt", " pending ", Value::Null, "pending"),
    ] {
        let text = json!({"kind":kind, "threadId":" ", "clientThreadId":id, "hostId":host});
        let rows = facts([task(json!({"type":"text", "text":text.to_string()}))]).unwrap();
        assert_eq!(
            rows[0]["card"],
            json!({
                "type":"createdTask","kind":kind,"threadId":null,"clientThreadId":expected,
                "hostId":host,"target":null
            })
        );
    }
    for text in [
        "Starting",
        r#"{"threadId":"other","hostId":" "}"#,
        r#"{"clientThreadId":" client-new-thread:pending"}"#,
        r#"{"kind":"chatgpt","clientThreadId":" "}"#,
        r#"{"threadId":"other","kind":null}"#,
        r#"{"threadId":"other","hostId":null}"#,
    ] {
        assert_eq!(facts([task(json!({"type":"text","text":text}))]), None);
    }
}

#[test]
fn automation_accepts_a_status_line_but_not_competing_results() {
    let result = json!({
        "mode": "delete", "automationId": "job", "deleteStatus": "deleted",
        "snapshot": {"kind": "cron", "name": "Digest", "rrule": "FREQ=DAILY", "prompt": "private"}
    });
    let automation = |intro: &str| {
        json!({
            "type": "dynamicToolCall", "id": "auto", "namespace": "codex_app",
            "tool": "automation_update", "status": "completed", "success": true,
            "arguments": {"mode": "delete", "id": "requested"},
            "contentItems": [
                {"type": "inputText", "text": intro},
                {"type": "inputText", "text": result.to_string()}
            ]
        })
    };
    let records = facts([automation("Deleted automation in the app.")]).unwrap();
    assert_eq!(
        records[0]["card"],
        json!({
            "type": "automationDelete", "automationId": "job", "status": "deleted",
            "snapshot": {"kind": "cron", "name": "Digest", "rrule": "FREQ=DAILY"},
        })
    );
    let mut missing = automation("");
    missing["contentItems"][1]["text"] =
        json!(r#"{"mode":"delete","automationId":"job","deleteStatus":"not_found"}"#);
    assert_eq!(
        facts([missing]).unwrap()[0]["card"],
        json!({"type":"automationDelete","automationId":"job","status":"not_found","snapshot":null})
    );
    assert_eq!(facts([automation(r#"{"deleteStatus":"not_found"}"#)]), None);
    let mut invalid = automation("");
    invalid["arguments"]["id"] = json!(" ");
    assert_eq!(facts([invalid]), None);
    let mut invalid = automation("");
    invalid["contentItems"][1]["text"] = json!(
        r#"{"mode":"delete","automationId":"job","deleteStatus":"deleted","snapshot":{"name":"Digest"}}"#
    );
    assert_eq!(facts([invalid]), None);
}

#[test]
fn automation_view_keeps_its_requested_id_and_declines_unrelated_results() {
    let mut view = json!({
        "type": "dynamicToolCall", "id": "view", "namespace": "codex_app",
        "tool": "automation_update", "status": "completed", "success": true,
        "arguments": {"mode": "view", "id": "wanted"},
        "contentItems": [{"type": "inputText", "text": "Rendered automation card in the app."}]
    });
    assert_eq!(
        facts([view.clone()]).unwrap()[0]["card"],
        json!({"type": "automationView", "automationId": "wanted"})
    );
    let mut extra = view.clone();
    extra["arguments"]["name"] = json!("other");
    assert_eq!(facts([extra]), None);
    view["contentItems"][0]["text"] = json!(r#"{"automationId":"other","mode":"bogus"}"#);
    assert_eq!(facts([view]), None);
}

#[test]
fn unnamespaced_review_preserves_disclosure_but_cannot_create_a_task() {
    let mut call = json!({"type":"dynamicToolCall", "id":"review", "tool":"request_environment_input",
        "status":"completed", "success":true, "arguments":{"mode":"review"},
        "contentItems":[{"type":"inputText", "text":r#"{"threadId":"other"}"#}]});
    assert_eq!(
        facts([call.clone()]),
        Some(vec![
            json!({"type":"toolCard", "card":{"type":"environmentReview"}})
        ])
    );
    call["tool"] = json!("create_thread");
    assert_eq!(facts([call]), None);
}

fn hosted(tool: &str, result: Value) -> Value {
    call(
        "hosted",
        "codex_apps",
        tool,
        json!({"content": [], "structuredContent": result}),
    )
}

fn receipt(item: Value) -> Option<Value> {
    let records = facts([item])?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["type"], "mcpToolCall");
    Some(records[0]["card"].clone())
}

#[test]
fn sites_use_the_invocation_uri_without_matching_sharepoint_content() {
    let result = json!({
        "project_id": "web", "id": "d1", "version_id": "v1",
        "status": "pending", "is_async_publication": true
    });
    let mut item = hosted("deploy_private_site_version", result.clone());
    item["result"]["structuredContent"]["schedule_suggestion"] =
        json!({"title": "Digest", "prompt": " "});
    for prefix in [
        "/sites/",
        "/connector_20205bf7d4e99a89d7154bb849718324/implicit_link::connector_20205bf7d4e99a89d7154bb849718324/",
    ] {
        item["mcpAppResourceUri"] = json!(format!("{prefix}deploy_private_site_version"));
        assert_eq!(
            receipt(item.clone()),
            Some(json!({"type": "site", "receipt": result}))
        );
    }
    item["tool"] = json!("google.drive.fetch");
    item["result"]["structuredContent"]["url"] = json!("https://docs.google.com/document/d/report");
    assert_eq!(facts([item]), None);

    let mut other = hosted("sharepoint.fetch", json!({}));
    other["result"]["content"] = json!([{
        "type": "resource_link", "uri": "https://example.sharepoint.com/sites/team"
    }]);
    assert_eq!(receipt(other), Some(Value::Null));
}

#[test]
fn sites_keep_only_publication_and_schedule_display_fields() {
    let receipt = |item| {
        let encoded = receipt(item)?;
        let cached: crate::ThreadTurnToolCard = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(serde_json::to_value(cached).unwrap(), encoded);
        Some(encoded)
    };
    for current in [true, false] {
        let published = json!({
            "project_id": "web", "id": "d2", "kind": "publish", "status": "succeeded",
            "is_current": current, "url": "https://Example.org:443/Live?ref=%2f"
        });
        let mut item = hosted("sites.republish_site", json!({"result": published}));
        item["result"]["structuredContent"]["result"]["source"] = json!("private");
        item["arguments"] =
            json!({"project_id": "web", "archive": "private", "archive_path": "private"});
        assert_eq!(
            receipt(item),
            Some(json!({"type": "site", "receipt": published}))
        );
    }

    let invalid = json!({"structuredContent": false, "structured_content": {"project_id": "web"}});
    assert_eq!(facts([hosted("sites.publish", invalid)]), None);

    let deployment = json!({
        "project_id": "web", "id": "d1", "version_id": "v1",
        "status": "pending", "is_async_publication": true
    });
    let mut basic = json!({"id": "web", "deployment": deployment, "has_mcp": null, "schedule_suggestion": null});
    basic["error"] = json!({"message": "private"});
    basic["deployment"]["archive_path"] = json!("private");
    assert_eq!(
        receipt(hosted("sites.create_and_deploy_basic_site", basic)).unwrap()["receipt"],
        json!({
            "id": "web", "deployment": deployment, "error": true,
            "has_mcp": null, "schedule_suggestion": null
        })
    );

    let suggestion = |prompt, schedule| {
        receipt(hosted(
            "sites.validate_suggested_schedule",
            json!({
                "project_id": "web", "mcp_connection": {"plugin_id": "private"},
                "schedule_suggestion": {"title": "Digest", "prompt": prompt, "schedule": schedule}
            }),
        ))
    };
    for schedule in [json!("FREQ=DAILY"), Value::Null] {
        assert_eq!(
            suggestion("private", schedule.clone()).unwrap()["receipt"],
            json!({
                "project_id": "web", "mcp_connection": {},
                "schedule_suggestion": {"title": "Digest", "schedule": schedule}
            })
        );
    }
    assert_eq!(
        suggestion("private", json!(42)).unwrap()["receipt"],
        json!({"project_id": "web", "mcp_connection": {}})
    );
}

#[test]
fn browser_preserves_call_order_and_session_identity_without_private_details() {
    let surface = json!({
        "kind": "browserUse", "backend": "chrome", "browserFamily": "edge",
        "extensionInstanceId": "ext", "sessionEnded": true, "openTabs": [],
        "browserId": "b1", "history": {"provider": "edge", "browser_id": "b1"}
    });
    let mut item = call(
        "browser",
        "cua_repl",
        "js",
        json!({"content": [], "_meta": {
            "browser_use": {"url": "https://example.org"}, "codex/toolSurface":surface
        }}),
    );
    item["arguments"]["title"] = json!(" Read guide ");
    let source = &mut item["result"]["_meta"]["codex/toolSurface"];
    source["screenshot"] = json!({"url": "private", "pageUrl": "https://example.org/old"});
    source["webMcpCalls"] = json!([
        {"kind": "listTools", "name": "webmcp_list_tools"},
        {"kind": "invokeTool", "name": "status"},
        {
            "kind": "invokeTool", "name": "query", "title": "Check conditions", "sourceHostname": "example.org",
            "inputJson": "private", "outputJson": "private"
        }
    ]);
    let mut expected = surface;
    expected["webMcpCalls"] = json!([
        {"kind": "listTools", "name": "webmcp_list_tools"},
        {"kind": "invokeTool", "name": "status"},
        {"kind": "invokeTool", "name": "query", "title": "Check conditions", "sourceHostname": "example.org", "hasDetails": true}
    ]);
    assert_eq!(
        receipt(item.clone()),
        Some(json!({
            "type": "browserTool", "pageUrl": "https://example.org", "title": "Read guide",
            "computerUseChrome": false, "surface": expected
        }))
    );
    let mut malformed = item.clone();
    malformed["result"]["_meta"]["codex/toolSurface"]["webMcpCalls"][1]["readOnlyHint"] =
        json!("yes");
    assert!(
        receipt(malformed).unwrap()["surface"]
            .get("webMcpCalls")
            .is_none()
    );

    let source = &mut item["result"]["_meta"]["codex/toolSurface"];
    source["history"]["screenshot"] = json!(true);
    source["screenshot"]["canPersist"] = json!(true);
    assert_eq!(facts([item]), None);
}

#[test]
fn computer_use_preserves_only_native_app_identity_and_chrome_usage() {
    let item = call(
        "native",
        "node_repl",
        "js",
        json!({"content": [], "_meta": {
            "codex/computerUseChrome":true, "codex/toolSurface":{"kind": "computerUse",
                "app": {"kind": "appId", "appId": "com.example.App", "title": "private"}}
        }}),
    );
    assert_eq!(
        receipt(item),
        Some(json!({
            "type": "browserTool", "pageUrl": null, "title": null, "computerUseChrome": true,
            "surface": {"kind": "computerUse", "app": {"kind": "appId", "appId": "com.example.App"}}
        }))
    );
}

#[test]
fn page_titles_follow_confirmed_operations_in_request_order() {
    let patch = |tool, status| {
        let mut item = hosted(
            tool,
            json!({"result": {"operation_results": [
                {"operation_index": 1, "status": "applied"},
                {"operation_index": 0},
                {"operation_index": 2, "status": status}
            ]}}),
        );
        item["arguments"] = json!({"page_id": "p", "operations": [
            {"op": "set_title", "title": "Before"}, {"op": "set_title", "title": "Current"},
            {"op": "set_title", "title": "Unconfirmed"}
        ]});
        receipt(item)
    };
    for tool in ["pages_patch_page", "pages_edit_page"] {
        assert_eq!(
            patch(tool, "rejected"),
            Some(json!({
                "type": "page", "pageId": "p", "title": "Current", "activity": "updated"
            }))
        );
        assert_eq!(patch(tool, "deferred"), None);
    }
    let mut read = hosted(
        "pages_read_page_changes",
        json!({
            "page_id": "p", "title": "Current", "through_sequence": 5
        }),
    );
    read["arguments"] = json!({"page_id": "p"});
    read["result"]["content"] = json!([{
        "type": "text", "text": read["result"]["structuredContent"].to_string()
    }]);
    read["result"]["structuredContent"]["truncated"] = json!("yes");
    read["result"]["structuredContent"]["title"] = json!("Wrong");
    assert_eq!(
        receipt(read),
        Some(json!({"type": "page", "pageId": "p", "title": "Current", "activity": "read"}))
    );
}

#[test]
fn drive_keeps_distinct_aliases_even_with_explicitly_empty_resources() {
    let first = "https://Docs.google.com:443/document/d/abc?tab=%2f";
    let second = "https://drive.google.com/file/d/def";
    let mut item = hosted(
        "google_drive.fetch",
        json!({
            "document_url": first, "url": second, "webViewLink": second, "document": "private",
            "properties": {"title": " Brief "}, "mime_type": "text/plain"
        }),
    );
    let implicit = facts([item.clone()]).unwrap();
    for alias in ["google.drive.fetch", "google__drive.fetch"] {
        item["tool"] = json!(alias);
        assert_eq!(receipt(item.clone()).unwrap(), implicit[0]["card"]);
    }
    item["result"]["_meta"][RESOURCE_ACTIVITIES] = json!({"version": 1, "resources": []});
    let explicit = facts([item]).unwrap();
    assert_eq!(implicit[0]["hasExplicitResourceActivities"], false);
    assert_eq!(explicit[0]["hasExplicitResourceActivities"], true);
    assert_eq!(implicit[0]["card"], explicit[0]["card"]);
    assert_eq!(explicit.len(), 1);
    assert_eq!(
        explicit[0]["card"],
        json!({
            "type": "drive", "urls": [first, second], "title": "Brief", "mimeType": "text/plain"
        })
    );
}

#[test]
fn drive_uses_outer_proxy_metadata_only() {
    let mut item = hosted(
        "google_drive.fetch",
        json!({
            "content": [], "meta": null, "isError": false,
            "structuredContent": {"url": "https://example.org/nested", "title": "Nested"}
        }),
    );
    assert_eq!(receipt(item.clone()), Some(Value::Null));
    item["result"]["structuredContent"]["url"] = json!("https://example.org/outer");
    assert_eq!(
        receipt(item),
        Some(json!({
            "type": "drive", "urls": ["https://example.org/outer"], "title": null, "mimeType": null
        }))
    );
}

#[test]
fn unsupported_hosted_urls_decline_the_item_instead_of_changing_its_links() {
    let url = "https://user@example.org/file";
    let drive = json!({"documentUrl": url, "webViewLink": "https://drive.google.com/file/d/abc"});
    assert_eq!(facts([hosted("google_drive.fetch", drive)]), None);
    for site in [
        json!({"current_live_url": "data:text/plain,body"}),
        json!({"deployment": {"url": url}}),
    ] {
        assert_eq!(facts([hosted("sites.publish", site)]), None);
    }
}

#[test]
fn created_site_schedules_keep_display_fields_and_validate_all_run_times() {
    let time = "2026-12-10T17:00:00Z";
    let mut automation = json!({"id":"a","title":"Daily","schedule":"FREQ=DAILY",
        "is_enabled":true,"display_schedule":"Daily at 9","next_run_times":[time]});
    let expected = json!({"type":"siteSchedule","automation":automation});
    automation["prompt"] = json!("private");
    automation["next_run_times"] = json!([time, "2026-12-11T17:00:00Z"]);
    let mut item = call(
        "s",
        "sites",
        "sites_create_schedule",
        json!({"content":[],"structuredContent":{"success":true,"automation":automation}}),
    );
    item["pluginId"] = json!("sites@openai-curated-remote");
    assert_eq!(facts([item.clone()]).unwrap()[0]["card"], expected);
    item["server"] = json!("codex_apps");
    item["tool"] = json!("alias");
    item["appContext"] = json!({"connectorId":"connector_20205bf7d4e99a89d7154bb849718324",
        "actionName":"create_schedule"});
    assert_eq!(facts([item.clone()]).unwrap()[0]["card"], expected);
    item["result"]["structuredContent"]["automation"]["next_run_times"][1] = json!("invalid");
    assert_eq!(facts([item]), None);
}
