use super::*;
use crate::ServerNotification;
use codex_protocol::approvals::ElicitationRequest as CoreElicitationRequest;
use codex_protocol::approvals::GuardianAssessmentAction as CoreGuardianAssessmentAction;
use codex_protocol::config_types::MultiAgentMode;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::CollabAgentTool as CoreCollabAgentTool;
use codex_protocol::items::CollabAgentToolCallItem;
use codex_protocol::items::CollabAgentToolCallStatus as CoreCollabAgentToolCallStatus;
use codex_protocol::items::CommandExecutionItem;
use codex_protocol::items::CommandExecutionStatus as CoreCommandExecutionStatus;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus as CoreDynamicToolCallStatus;
use codex_protocol::items::FileChangeItem;
use codex_protocol::items::ImageViewItem;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::McpToolCallStatus as CoreMcpToolCallStatus;
use codex_protocol::items::ReasoningItem;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::items::WebSearchItem as CoreWebSearchItem;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::mcp::McpServerInfo;
use codex_protocol::memory_citation::MemoryCitation as CoreMemoryCitation;
use codex_protocol::memory_citation::MemoryCitationEntry as CoreMemoryCitationEntry;
use codex_protocol::models::AdditionalPermissionProfile as CoreAdditionalPermissionProfile;
use codex_protocol::models::AudioReference;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::FileSystemPermissions as CoreFileSystemPermissions;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference as CoreImageReference;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::NetworkPermissions as CoreNetworkPermissions;
use codex_protocol::models::WebSearchAction as CoreWebSearchAction;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::permissions::FileSystemAccessMode as CoreFileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath as CoreFileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry as CoreFileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath as CoreFileSystemSpecialPath;
use codex_protocol::protocol::AgentStatus as CoreAgentStatus;
use codex_protocol::protocol::AskForApproval as CoreAskForApproval;
use codex_protocol::protocol::CodexErrorInfo as CoreCodexErrorInfo;
use codex_protocol::protocol::ConversationTextRole;
use codex_protocol::protocol::ExecCommandSource as CoreExecCommandSource;
use codex_protocol::protocol::GranularApprovalConfig as CoreGranularApprovalConfig;
use codex_protocol::protocol::NetworkAccess as CoreNetworkAccess;
use codex_protocol::protocol::SubAgentActivityKind as CoreSubAgentActivityKind;
use codex_protocol::request_permissions::RequestPermissionProfile as CoreRequestPermissionProfile;
use codex_protocol::user_input::UserInput as CoreUserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::test_support::PathBufExt;
use codex_utils_absolute_path::test_support::test_path_buf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn absolute_path_string(path: &str) -> String {
    let path = format!("/{}", path.trim_start_matches('/'));
    test_path_buf(&path).display().to_string()
}

fn absolute_path(path: &str) -> AbsolutePathBuf {
    let path = format!("/{}", path.trim_start_matches('/'));
    test_path_buf(&path).abs()
}

fn test_absolute_path() -> AbsolutePathBuf {
    absolute_path("readable")
}

#[test]
fn managed_hooks_requirements_default_interrupt_to_empty() {
    let value = json!({
        "managedDir": null,
        "windowsManagedDir": null,
        "PreToolUse": [],
        "PermissionRequest": [],
        "PostToolUse": [],
        "PreCompact": [],
        "PostCompact": [],
        "SessionStart": [],
        "SessionEnd": [],
        "UserPromptSubmit": [],
        "SubagentStart": [],
        "SubagentStop": [],
        "Stop": []
    });

    let parsed: ManagedHooksRequirements =
        serde_json::from_value(value).expect("deserialize managed hooks requirements");

    assert_eq!(parsed.interrupt, Vec::new());
}

#[test]
fn mcp_oauth_login_response_accepts_older_servers_without_login_id() {
    let response = serde_json::from_value::<McpServerOauthLoginResponse>(json!({
        "authorizationUrl": "https://example.com/authorize",
    }))
    .expect("older login response should deserialize");

    assert_eq!(
        response,
        McpServerOauthLoginResponse {
            authorization_url: "https://example.com/authorize".to_string(),
            login_id: None,
        }
    );
}

#[test]
fn external_agent_config_detect_response_defaults_connectors_for_older_servers() {
    let response = serde_json::from_value::<ExternalAgentConfigDetectResponse>(json!({
        "items": [],
    }))
    .expect("older detect response should deserialize");

    assert_eq!(
        response,
        ExternalAgentConfigDetectResponse {
            items: Vec::new(),
            connectors: Vec::new(),
        }
    );
}

#[test]
fn thread_background_terminals_list_response_round_trips_foreign_paths() {
    for (uri, expected_cwd) in [
        ("file:///home/alice/repo", "/home/alice/repo"),
        (
            "file:///C:/Users/Alice%20Smith/repo",
            r"C:\Users\Alice Smith\repo",
        ),
        ("file://server/share/repo", r"\\server\share\repo"),
    ] {
        let response = ThreadBackgroundTerminalsListResponse {
            data: vec![ThreadBackgroundTerminal {
                item_id: "item_123".to_string(),
                process_id: "42".to_string(),
                command: "run server".to_string(),
                cwd: PathUri::parse(uri)
                    .expect("cross-platform path URI should parse")
                    .into(),
                os_pid: None,
                cpu_percent: None,
                rss_kb: None,
            }],
            next_cursor: None,
        };
        let expected = json!({
            "data": [{
                "itemId": "item_123",
                "processId": "42",
                "command": "run server",
                "cwd": expected_cwd,
                "osPid": null,
                "cpuPercent": null,
                "rssKb": null,
            }],
            "nextCursor": null,
        });

        assert_eq!(
            serde_json::to_value(&response).expect("response should serialize"),
            expected,
            "serializing {uri}",
        );
        assert_eq!(
            serde_json::from_value::<ThreadBackgroundTerminalsListResponse>(expected)
                .expect("response should deserialize"),
            response,
            "deserializing {uri}",
        );
    }
}

#[test]
fn thread_sources_round_trip_as_scalar_labels() {
    for (source, label) in [
        (ThreadSource::User, "user"),
        (ThreadSource::Subagent, "subagent"),
        (ThreadSource::GuardianReview, "guardian_review"),
        (
            ThreadSource::Feature("automation".to_string()),
            "automation",
        ),
        (ThreadSource::MemoryConsolidation, "memory_consolidation"),
    ] {
        let value = serde_json::to_value(&source).expect("serialize thread source");

        assert_eq!(value, json!(label));
        assert_eq!(
            serde_json::from_value::<ThreadSource>(value).expect("deserialize thread source"),
            source
        );

        let core_source: codex_protocol::protocol::ThreadSource = source.clone().into();
        assert_eq!(ThreadSource::from(core_source), source);
    }
}

#[test]
fn approvals_reviewer_serializes_auto_review_and_accepts_legacy_guardian_subagent() {
    assert_eq!(
        serde_json::to_string(&ApprovalsReviewer::User).expect("serialize reviewer"),
        "\"user\""
    );
    assert_eq!(
        serde_json::to_string(&ApprovalsReviewer::AutoReview).expect("serialize reviewer"),
        "\"auto_review\""
    );

    for value in ["user", "auto_review", "guardian_subagent"] {
        let json = format!("\"{value}\"");
        let reviewer: ApprovalsReviewer =
            serde_json::from_str(&json).expect("deserialize reviewer");
        let expected = if value == "user" {
            ApprovalsReviewer::User
        } else {
            ApprovalsReviewer::AutoReview
        };
        assert_eq!(expected, reviewer);
    }
}

#[test]
fn turn_defaults_legacy_missing_items_view_to_full() {
    let turn: Turn = serde_json::from_value(json!({
        "id": "turn_123",
        "items": [],
        "status": "completed",
        "error": null,
        "startedAt": null,
        "completedAt": null,
        "durationMs": null,
    }))
    .expect("legacy turn should deserialize");

    assert_eq!(turn.items_view, TurnItemsView::Full);
}

#[test]
fn thread_turns_list_params_accepts_items_view() {
    let params = serde_json::from_value::<ThreadTurnsListParams>(json!({
        "threadId": "thr_123",
        "cursor": null,
        "limit": 25,
        "sortDirection": "desc",
        "itemsView": "notLoaded",
    }))
    .expect("thread turns list params should deserialize");

    assert_eq!(params.thread_id, "thr_123");
    assert_eq!(params.items_view, Some(TurnItemsView::NotLoaded));
}

#[test]
fn thread_resume_params_accept_turns_page_bootstrap() {
    let params = serde_json::from_value::<ThreadResumeParams>(json!({
        "threadId": "thr_123",
        "initialTurnsPage": {
            "limit": 25,
            "sortDirection": "asc",
            "itemsView": "full",
        },
    }))
    .expect("thread resume params should deserialize");

    assert_eq!(params.thread_id, "thr_123");
    assert_eq!(
        params.initial_turns_page,
        Some(ThreadResumeInitialTurnsPageParams {
            limit: Some(25),
            sort_direction: Some(SortDirection::Asc),
            items_view: Some(TurnItemsView::Full),
        })
    );
}

#[test]
fn thread_resume_response_round_trips_initial_turns_page() {
    let response = ThreadResumeResponse {
        disabled_plugin_ids: Vec::new(),
        thread: Thread {
            originator: Some("future_client".to_string()),
            environments: Some(vec![ThreadEnvironment {
                environment_id: "remote".to_string(),
                cwd: LegacyAppPathString::from_string(r"C:\workspace"),
                runtime_workspace_roots: vec![LegacyAppPathString::from_string(
                    r"C:\workspace\src",
                )],
            }]),
            id: "thr_123".to_string(),
            extra: None,
            session_id: "thr_123".to_string(),
            forked_from_id: None,
            attached_to_thread_id: None,
            parent_thread_id: None,
            preview: String::new(),
            ephemeral: false,
            section: Some(ThreadSection {
                id: "01984de2-8f74-7c91-a3b2-5c5e937cf318".to_string(),
                name: "Pinned".to_string(),
                appearance: None,
            }),
            section_entered_at: Some(1),
            project_id: None,
            history_mode: Default::default(),
            model_provider: "openai".to_string(),
            model: None,
            reasoning_effort: None,
            created_at: 1,
            updated_at: 1,
            recency_at: Some(1),
            status: ThreadStatus::Idle,
            path: None,
            cwd: absolute_path("tmp").into(),
            cli_version: "0.0.0".to_string(),
            source: SessionSource::Exec,
            can_accept_direct_input: None,
            thread_source: None,
            agent_nickname: None,
            agent_role: None,
            git_info: None,
            name: None,
            daybreak_enabled: None,
            daybreak_program_propagation_enrolled: None,
            turns: Vec::new(),
        },
        model: "gpt-5".to_string(),
        model_provider: "openai".to_string(),
        service_tier: None,
        cwd: absolute_path("tmp").into(),
        runtime_workspace_roots: Vec::new(),
        instruction_sources: Vec::new(),
        approval_policy: AskForApproval::OnRequest,
        approvals_reviewer: ApprovalsReviewer::User,
        sandbox: SandboxPolicy::DangerFullAccess,
        active_permission_profile: None,
        reasoning_effort: None,
        collaboration_mode: None,
        multi_agent_mode: Default::default(),
        initial_turns_page: Some(TurnsPage {
            data: Vec::new(),
            next_cursor: Some("cursor_next".to_string()),
            backwards_cursor: Some("cursor_back".to_string()),
        }),
        turns_backwards_cursor: Some("turns_head".to_string()),
        items_backwards_cursor: Some("items_head".to_string()),
        items_revision: Some("items_revision".to_string()),
    };

    let value = serde_json::to_value(&response).expect("serialize thread resume response");
    assert_eq!(value["thread"]["originator"], json!("future_client"));
    assert_eq!(
        value["thread"]["environments"],
        json!([{
            "environmentId": "remote", "cwd": r"C:\workspace", "runtimeWorkspaceRoots": [r"C:\workspace\src"]
        }])
    );
    assert_eq!(
        value["thread"]["section"],
        json!({
            "id": "01984de2-8f74-7c91-a3b2-5c5e937cf318",
            "name": "Pinned",
            "appearance": null,
        })
    );
    assert_eq!(value["thread"]["sectionEnteredAt"], json!(1));

    let mut legacy_thread = value["thread"].clone();
    let legacy_thread_fields = legacy_thread
        .as_object_mut()
        .expect("serialized thread should be an object");
    legacy_thread_fields.remove("section");
    legacy_thread_fields.remove("sectionEnteredAt");
    legacy_thread_fields.remove("projectId");
    legacy_thread_fields.remove("environments");
    legacy_thread_fields.remove("originator");
    let legacy_thread =
        serde_json::from_value::<Thread>(legacy_thread).expect("deserialize legacy thread");
    assert_eq!(legacy_thread.section, None);
    assert_eq!(legacy_thread.section_entered_at, None);
    assert_eq!(legacy_thread.project_id, None);
    assert_eq!(legacy_thread.environments, None);
    assert_eq!(legacy_thread.originator, None);

    assert_eq!(
        value.get("initialTurnsPage"),
        Some(&json!({
            "data": [],
            "nextCursor": "cursor_next",
            "backwardsCursor": "cursor_back",
        }))
    );
    assert_eq!(
        value.get("turnsBackwardsCursor"),
        Some(&json!("turns_head"))
    );
    assert_eq!(
        value.get("itemsBackwardsCursor"),
        Some(&json!("items_head"))
    );
    assert_eq!(value.get("itemsRevision"), Some(&json!("items_revision")));
    let mut legacy = value.clone();
    legacy
        .as_object_mut()
        .expect("serialized resume response")
        .remove("itemsRevision");
    assert_eq!(
        serde_json::from_value::<ThreadResumeResponse>(legacy)
            .expect("deserialize older resume response")
            .items_revision,
        None
    );
    let decoded = serde_json::from_value::<ThreadResumeResponse>(value)
        .expect("deserialize thread resume response");
    assert_eq!(decoded, response);
}

#[test]
fn thread_turns_list_reads_older_response_without_items_revision() {
    let mut expected = json!({ "data": [], "nextCursor": null, "backwardsCursor": null });
    let page = serde_json::from_value::<ThreadTurnsListResponse>(expected.clone())
        .expect("deserialize older turns list response");
    expected["itemsRevision"] = serde_json::Value::Null;
    assert_eq!(
        serde_json::to_value(page).expect("serialize turns list response"),
        expected
    );
}

#[test]
fn thread_items_list_round_trips() {
    let params = ThreadItemsListParams {
        thread_id: "thr_123".to_string(),
        defer_images: false,
        turn_id: Some("turn_456".to_string()),
        cursor: Some(ThreadItemsListCursor::Opaque("cursor_1".to_string())),
        limit: Some(50),
        sort_direction: Some(SortDirection::Asc),
        defer_output: None,
    };

    assert_eq!(
        serde_json::to_value(&params).expect("serialize params"),
        json!({
            "threadId": "thr_123",
            "turnId": "turn_456",
            "cursor": "cursor_1",
            "limit": 50,
            "sortDirection": "asc",
        })
    );
    for cursor in [
        json!("cursor_1"),
        json!({"type": "item", "itemId": "item-1"}),
        serde_json::Value::Null,
    ] {
        let mut value = serde_json::to_value(&params).unwrap();
        value["cursor"] = cursor;
        let request = serde_json::from_value::<ThreadItemsListParams>(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), value);
    }
    for invalid in [
        json!({"type": "other", "itemId": "item-1"}),
        json!({"type": "item"}),
        json!({"type": "item", "itemId": 1}),
        json!(42),
    ] {
        let mut value = serde_json::to_value(&params).unwrap();
        value["cursor"] = invalid;
        assert!(serde_json::from_value::<ThreadItemsListParams>(value).is_err());
    }
    for (started_at_ms, completed_at_ms) in [
        (Some(1_789_855_978_123), Some(1_789_855_979_456)),
        (Some(1_789_855_978_123), None),
        (Some(1_789_855_978_123), Some(1_789_855_978_123)),
        (None, None),
    ] {
        let response = ThreadItemsListResponse {
            data: vec![ThreadItemEntry {
                turn_id: "turn_456".to_string(),
                output_deferred: false,
                item: ThreadItem {
                    payload: ThreadItemPayload::ContextCompaction {
                        id: "item_1".to_string(),
                    },
                    started_at_ms,
                    completed_at_ms,
                },
                started_at_ms,
                completed_at_ms,
            }],
            next_cursor: None,
            backwards_cursor: Some("cursor_0".to_string()),
        };
        let value = serde_json::to_value(&response).expect("serialize response");
        assert_eq!(
            value,
            json!({
                "data": [{
                    "turnId": "turn_456",
                    "item": {"type": "contextCompaction", "id": "item_1", "startedAtMs": started_at_ms, "completedAtMs": completed_at_ms},
                    "startedAtMs": started_at_ms,
                    "completedAtMs": completed_at_ms,
                }],
                "nextCursor": null,
                "backwardsCursor": "cursor_0",
            })
        );
        assert_eq!(
            serde_json::from_value::<ThreadItemsListResponse>(value).expect("deserialize response"),
            response
        );
    }

    let params_without_turn = ThreadItemsListParams {
        thread_id: "thr_123".to_string(),
        defer_images: false,
        turn_id: None,
        cursor: None,
        limit: None,
        sort_direction: None,
        defer_output: None,
    };

    assert_eq!(
        serde_json::to_value(&params_without_turn).expect("serialize params without turn"),
        json!({
            "threadId": "thr_123",
            "turnId": null,
            "cursor": null,
            "limit": null,
            "sortDirection": null,
        })
    );
    assert_eq!(
        serde_json::from_value::<ThreadItemsListParams>(json!({
            "threadId": "thr_123",
        }))
        .expect("deserialize params without turn"),
        params_without_turn
    );
}

#[test]
fn thread_list_params_accepts_single_cwd() {
    let params = serde_json::from_value::<ThreadListParams>(json!({
        "cwd": "/workspace",
    }))
    .expect("single cwd should deserialize");

    assert_eq!(
        params.cwd,
        Some(ThreadListCwdFilter::One("/workspace".to_string()))
    );
    assert!(!params.use_state_db_only);
}

#[test]
fn thread_list_params_accepts_multiple_cwds() {
    let params = serde_json::from_value::<ThreadListParams>(json!({
        "cwd": ["/workspace", "/other-workspace"],
    }))
    .expect("cwd array should deserialize");

    assert_eq!(
        params.cwd,
        Some(ThreadListCwdFilter::Many(vec![
            "/workspace".to_string(),
            "/other-workspace".to_string(),
        ]))
    );
}

#[test]
fn thread_list_params_accepts_state_db_only_flag() {
    let params = serde_json::from_value::<ThreadListParams>(json!({
        "useStateDbOnly": true,
    }))
    .expect("state db only flag should deserialize");

    assert!(params.use_state_db_only);
}

#[test]
fn thread_list_params_accepts_section_id_filter() {
    for section_id in [
        "01984de2-8f74-7c91-a3b2-5c5e937cf318",
        "01984de2-8f74-7c91-a3b2-5c5e937cf319",
    ] {
        let params = serde_json::from_value::<ThreadListParams>(json!({
            "sectionId": section_id,
        }))
        .expect("section ID filter should deserialize");

        assert_eq!(
            params.section_id.as_ref().map(|section| section.as_deref()),
            Some(Some(section_id))
        );
        assert_eq!(
            serde_json::to_value(&params)
                .expect("section ID filter should serialize")
                .get("sectionId"),
            Some(&json!(section_id))
        );
    }

    let params = serde_json::from_value::<ThreadListParams>(json!({
        "sectionId": null,
    }))
    .expect("unsectioned thread filter should deserialize");
    assert_eq!(params.section_id, Some(None));
    assert_eq!(
        serde_json::to_value(&params)
            .expect("unsectioned thread filter should serialize")
            .get("sectionId"),
        Some(&json!(null))
    );

    let params = serde_json::from_value::<ThreadListParams>(json!({}))
        .expect("omitted section ID filter should deserialize");
    assert_eq!(params.section_id, None);
    assert!(
        serde_json::to_value(&params)
            .expect("omitted section ID filter should serialize")
            .get("sectionId")
            .is_none()
    );
}

#[test]
fn thread_section_list_params_and_response_round_trip() {
    let legacy = serde_json::from_value::<ThreadSection>(json!({
        "id": "legacy",
        "name": "Legacy",
    }))
    .expect("legacy sections without appearance should deserialize");
    assert_eq!(legacy.appearance, None);

    let params = serde_json::from_value::<ThreadSectionListParams>(json!({
        "cursor": "section-cursor",
        "limit": 25,
    }))
    .expect("section list parameters should deserialize");
    assert_eq!(
        params,
        ThreadSectionListParams {
            cursor: Some("section-cursor".to_string()),
            limit: Some(25),
        }
    );

    let response = ThreadSectionListResponse {
        data: vec![ThreadSection {
            id: "01984de2-8f74-7c91-a3b2-5c5e937cf318".to_string(),
            name: "Pinned".to_string(),
            appearance: None,
        }],
        next_cursor: None,
    };
    let value = serde_json::to_value(&response).expect("section list should serialize");
    assert_eq!(
        value,
        json!({
            "data": [{
                "id": "01984de2-8f74-7c91-a3b2-5c5e937cf318",
                "name": "Pinned",
                "appearance": null,
            }],
            "nextCursor": null,
        })
    );
    assert_eq!(
        serde_json::from_value::<ThreadSectionListResponse>(value)
            .expect("section list should deserialize"),
        response
    );
}

#[test]
fn thread_section_updates_distinguish_omitted_and_cleared_appearance() {
    for (value, appearance) in [
        (json!({ "sectionId": "section", "name": "Work" }), None),
        (
            json!({ "sectionId": "section", "name": "Work", "appearance": null }),
            Some(None),
        ),
    ] {
        let params = serde_json::from_value::<ThreadSectionUpdateParams>(value)
            .expect("section update should deserialize");
        assert_eq!(params.appearance, appearance);
    }
}

#[test]
fn collab_agent_state_maps_interrupted_status() {
    assert_eq!(
        CollabAgentState::from(CoreAgentStatus::Interrupted),
        CollabAgentState {
            status: CollabAgentStatus::Interrupted,
            message: None,
        }
    );
}

#[test]
fn external_agent_config_plugins_details_round_trip() {
    let item: ExternalAgentConfigMigrationItem = serde_json::from_value(json!({
        "itemType": "PLUGINS",
        "description": "Install supported plugins from Claude settings",
        "cwd": absolute_path_string("repo"),
        "details": {
            "plugins": [
                {
                    "marketplaceName": "team-marketplace",
                    "pluginNames": ["asana"]
                }
            ]
        }
    }))
    .expect("plugins migration item should deserialize");

    assert_eq!(
        item,
        ExternalAgentConfigMigrationItem {
            item_type: ExternalAgentConfigMigrationItemType::Plugins,
            description: "Install supported plugins from Claude settings".to_string(),
            cwd: Some(PathBuf::from(absolute_path_string("repo"))),
            details: Some(MigrationDetails {
                plugins: vec![PluginsMigration {
                    marketplace_name: "team-marketplace".to_string(),
                    plugin_names: vec!["asana".to_string()],
                }],
                ..Default::default()
            }),
        }
    );
}

#[test]
fn external_agent_config_import_params_accept_legacy_plugin_details() {
    let params: ExternalAgentConfigImportParams = serde_json::from_value(json!({
        "migrationItems": [{
            "itemType": "PLUGINS",
            "description": "Install supported plugins from Claude settings",
            "cwd": absolute_path_string("repo"),
            "details": {
                "plugins": [
                    {
                        "marketplaceName": "team-marketplace",
                        "pluginNames": ["asana"]
                    }
                ]
            }
        }]
    }))
    .expect("legacy plugin import params should deserialize");

    assert_eq!(
        params,
        ExternalAgentConfigImportParams {
            migration_items: vec![ExternalAgentConfigMigrationItem {
                item_type: ExternalAgentConfigMigrationItemType::Plugins,
                description: "Install supported plugins from Claude settings".to_string(),
                cwd: Some(PathBuf::from(absolute_path_string("repo"))),
                details: Some(MigrationDetails {
                    plugins: vec![PluginsMigration {
                        marketplace_name: "team-marketplace".to_string(),
                        plugin_names: vec!["asana".to_string()],
                    }],
                    ..Default::default()
                }),
            }],
            source: None,
            provider_id: None,
            migration_source: None,
        }
    );
}

#[test]
fn command_execution_request_approval_localization_rejects_relative_additional_permission_paths() {
    let params = serde_json::from_value::<CommandExecutionRequestApprovalParams>(json!({
        "threadId": "thr_123",
        "turnId": "turn_123",
        "itemId": "call_123",
        "startedAtMs": 1,
        "command": "cat file",
        "cwd": absolute_path_string("tmp"),
        "commandActions": null,
        "reason": null,
        "networkApprovalContext": null,
        "additionalPermissions": {
            "network": null,
            "fileSystem": {
                "read": ["relative/path"],
                "write": null
            }
        },
        "proposedExecpolicyAmendment": null,
        "proposedNetworkPolicyAmendments": null,
        "availableDecisions": null
    }))
    .expect("API paths should deserialize before localization");
    let additional_permissions = params
        .additional_permissions
        .expect("additional permissions should be present");

    let err = CoreAdditionalPermissionProfile::try_from(additional_permissions)
        .expect_err("relative additional permission paths should fail localization");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn permissions_request_approval_uses_request_permission_profile() {
    let read_only_path = if cfg!(windows) {
        r"C:\tmp\read-only"
    } else {
        "/tmp/read-only"
    };
    let read_write_path = if cfg!(windows) {
        r"C:\tmp\read-write"
    } else {
        "/tmp/read-write"
    };
    let params = serde_json::from_value::<PermissionsRequestApprovalParams>(json!({
        "threadId": "thr_123",
        "turnId": "turn_123",
        "itemId": "call_123",
        "environmentId": "remote",
        "startedAtMs": 1,
        "cwd": absolute_path_string("repo"),
        "reason": "Select a workspace root",
        "permissions": {
            "network": {
                "enabled": true,
            },
            "fileSystem": {
                "read": [read_only_path],
                "write": [read_write_path],
            },
        },
    }))
    .expect("permissions request should deserialize");

    assert_eq!(
        params.cwd,
        LegacyAppPathString::from_abs_path(&absolute_path("repo"))
    );
    assert_eq!(params.environment_id.as_deref(), Some("remote"));
    assert_eq!(
        params.permissions,
        RequestPermissionProfile {
            network: Some(AdditionalNetworkPermissions {
                enabled: Some(true),
            }),
            file_system: Some(AdditionalFileSystemPermissions {
                read: Some(vec![
                    serde_json::from_value(json!(read_only_path))
                        .expect("API path string should deserialize")
                ]),
                write: Some(vec![
                    serde_json::from_value(json!(read_write_path))
                        .expect("API path string should deserialize")
                ]),
                glob_scan_max_depth: None,
                entries: None,
            }),
        }
    );

    assert_eq!(
        CoreRequestPermissionProfile::try_from(params.permissions)
            .expect("API paths should convert to native paths"),
        CoreRequestPermissionProfile {
            network: Some(CoreNetworkPermissions {
                enabled: Some(true),
            }),
            file_system: Some(CoreFileSystemPermissions::from_read_write_roots(
                Some(vec![
                    AbsolutePathBuf::try_from(PathBuf::from(read_only_path))
                        .expect("path must be absolute"),
                ]),
                Some(vec![
                    AbsolutePathBuf::try_from(PathBuf::from(read_write_path))
                        .expect("path must be absolute"),
                ]),
            )),
        }
    );
}

#[test]
fn permissions_request_approval_rejects_macos_permissions() {
    let err = serde_json::from_value::<PermissionsRequestApprovalParams>(json!({
        "threadId": "thr_123",
        "turnId": "turn_123",
        "itemId": "call_123",
        "startedAtMs": 1,
        "cwd": absolute_path_string("repo"),
        "reason": "Select a workspace root",
        "permissions": {
            "network": null,
            "fileSystem": null,
            "macos": {
                "preferences": "read_only",
                "automations": "none",
                "launchServices": false,
                "accessibility": false,
                "calendar": false,
                "reminders": false,
                "contacts": "none",
            },
        },
    }))
    .expect_err("permissions request should reject macos permissions");

    assert!(
        err.to_string().contains("unknown field `macos`"),
        "unexpected error: {err}"
    );
}

#[test]
fn additional_file_system_permissions_preserves_canonical_entries() {
    let core_permissions = CoreFileSystemPermissions {
        entries: vec![
            CoreFileSystemSandboxEntry {
                path: CoreFileSystemPath::Special {
                    value: CoreFileSystemSpecialPath::Root,
                },
                access: CoreFileSystemAccessMode::Write,
                missing_path_behavior: None,
            },
            CoreFileSystemSandboxEntry {
                path: CoreFileSystemPath::GlobPattern {
                    pattern: "**/*.env".to_string(),
                },
                access: CoreFileSystemAccessMode::Deny,
                missing_path_behavior: None,
            },
        ],
        glob_scan_max_depth: NonZeroUsize::new(2),
    };

    let permissions = AdditionalFileSystemPermissions::from(core_permissions.clone());
    assert_eq!(
        permissions,
        AdditionalFileSystemPermissions {
            read: None,
            write: None,
            glob_scan_max_depth: NonZeroUsize::new(2),
            entries: Some(vec![
                FileSystemSandboxEntry {
                    path: FileSystemPath::Special {
                        value: FileSystemSpecialPath::Root,
                    },
                    access: FileSystemAccessMode::Write,
                },
                FileSystemSandboxEntry {
                    path: FileSystemPath::GlobPattern {
                        pattern: "**/*.env".to_string(),
                    },
                    access: FileSystemAccessMode::Deny,
                },
            ]),
        }
    );
    assert_eq!(
        CoreFileSystemPermissions::try_from(permissions)
            .expect("API paths should convert to native paths"),
        core_permissions
    );

    for path in [r"C:\workspace\read-only", r"\\server\share\read-only"] {
        let path = LegacyAppPathString::from_string(path);
        let core_permissions = CoreFileSystemPermissions::from_read_write_path_uris(
            Some(vec![
                PathUri::try_from(path.clone()).expect("valid foreign permission path"),
            ]),
            /*write*/ None,
        );
        let permissions = AdditionalFileSystemPermissions::from(core_permissions.clone());
        assert_eq!(permissions.read, Some(vec![path]));
        assert_eq!(permissions.entries.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            CoreFileSystemPermissions::try_from(permissions)
                .expect("foreign API paths should round-trip"),
            core_permissions
        );
    }
    #[cfg(windows)]
    for path in ["//server/share/read-only", r"/\server/share/read-only"] {
        let path = LegacyAppPathString::from_string(path);
        let core_permissions =
            CoreFileSystemPermissions::try_from(AdditionalFileSystemPermissions {
                read: Some(vec![path.clone()]),
                write: None,
                glob_scan_max_depth: None,
                entries: None,
            })
            .expect("native slash UNC permission path");
        let permissions = AdditionalFileSystemPermissions::from(core_permissions);
        assert_eq!(
            permissions.read,
            Some(vec![LegacyAppPathString::from_string(
                r"\\server\share\read-only"
            )])
        );
    }
    assert!(
        CoreFileSystemPermissions::try_from(AdditionalFileSystemPermissions {
            read: Some(vec![LegacyAppPathString::from_string(r"\\localhost\share")]),
            write: None,
            glob_scan_max_depth: None,
            entries: None,
        })
        .is_ok()
    );
}

#[test]
fn additional_file_system_permissions_populates_entries_for_legacy_roots() {
    let read_only_path = absolute_path("read-only");
    let read_write_path = absolute_path("read-write");
    let core_permissions = CoreFileSystemPermissions::from_read_write_roots(
        Some(vec![read_only_path.clone()]),
        Some(vec![read_write_path.clone()]),
    );

    let permissions = AdditionalFileSystemPermissions::from(core_permissions.clone());
    let read_only_api_path = LegacyAppPathString::from_abs_path(&read_only_path);
    let read_write_api_path = LegacyAppPathString::from_abs_path(&read_write_path);

    assert_eq!(
        permissions,
        AdditionalFileSystemPermissions {
            read: Some(vec![read_only_api_path.clone()]),
            write: Some(vec![read_write_api_path.clone()]),
            glob_scan_max_depth: None,
            entries: Some(vec![
                FileSystemSandboxEntry {
                    path: FileSystemPath::Path {
                        path: read_only_api_path,
                    },
                    access: FileSystemAccessMode::Read,
                },
                FileSystemSandboxEntry {
                    path: FileSystemPath::Path {
                        path: read_write_api_path,
                    },
                    access: FileSystemAccessMode::Write,
                },
            ]),
        }
    );
    assert_eq!(
        CoreFileSystemPermissions::try_from(permissions)
            .expect("API paths should convert to native paths"),
        core_permissions
    );
}

#[test]
fn additional_file_system_permissions_rejects_zero_glob_scan_depth() {
    serde_json::from_value::<AdditionalFileSystemPermissions>(json!({
        "read": null,
        "write": null,
        "globScanMaxDepth": 0,
        "entries": [],
    }))
    .expect_err("zero glob scan depth should fail deserialization");
}

#[test]
fn legacy_current_working_directory_special_path_deserializes_as_project_roots() {
    let special_path = serde_json::from_value::<FileSystemSpecialPath>(json!({
        "kind": "current_working_directory",
    }))
    .expect("legacy cwd special path should deserialize");

    assert_eq!(
        special_path,
        FileSystemSpecialPath::ProjectRoots { subpath: None }
    );
    assert_eq!(
        serde_json::to_value(&special_path).expect("serialize special path"),
        json!({
            "kind": "project_roots",
            "subpath": null,
        })
    );
}

#[test]
fn permissions_request_approval_response_uses_granted_permission_profile_without_macos() {
    let read_only_path = if cfg!(windows) {
        r"C:\tmp\read-only"
    } else {
        "/tmp/read-only"
    };
    let read_write_path = if cfg!(windows) {
        r"C:\tmp\read-write"
    } else {
        "/tmp/read-write"
    };
    let response = serde_json::from_value::<PermissionsRequestApprovalResponse>(json!({
        "permissions": {
            "network": {
                "enabled": true,
            },
            "fileSystem": {
                "read": [read_only_path],
                "write": [read_write_path],
            },
        },
    }))
    .expect("permissions response should deserialize");

    assert_eq!(
        response.permissions,
        GrantedPermissionProfile {
            network: Some(AdditionalNetworkPermissions {
                enabled: Some(true),
            }),
            file_system: Some(AdditionalFileSystemPermissions {
                read: Some(vec![
                    serde_json::from_value(json!(read_only_path))
                        .expect("API path string should deserialize")
                ]),
                write: Some(vec![
                    serde_json::from_value(json!(read_write_path))
                        .expect("API path string should deserialize")
                ]),
                glob_scan_max_depth: None,
                entries: None,
            }),
        }
    );

    assert_eq!(
        CoreAdditionalPermissionProfile::try_from(response.permissions)
            .expect("API paths should convert to native paths"),
        CoreAdditionalPermissionProfile {
            network: Some(CoreNetworkPermissions {
                enabled: Some(true),
            }),
            file_system: Some(CoreFileSystemPermissions::from_read_write_roots(
                Some(vec![
                    AbsolutePathBuf::try_from(PathBuf::from(read_only_path))
                        .expect("path must be absolute"),
                ]),
                Some(vec![
                    AbsolutePathBuf::try_from(PathBuf::from(read_write_path))
                        .expect("path must be absolute"),
                ]),
            )),
        }
    );
}

#[test]
fn permissions_request_approval_response_defaults_scope_to_turn() {
    let response = serde_json::from_value::<PermissionsRequestApprovalResponse>(json!({
        "permissions": {},
    }))
    .expect("response should deserialize");

    assert_eq!(response.scope, PermissionGrantScope::Turn);
    assert_eq!(response.strict_auto_review, None);
}

#[test]
fn permissions_request_approval_response_accepts_strict_auto_review() {
    let response = serde_json::from_value::<PermissionsRequestApprovalResponse>(json!({
        "permissions": {},
        "strictAutoReview": true,
    }))
    .expect("response should deserialize");

    assert_eq!(response.strict_auto_review, Some(true));
}

#[test]
fn permission_profile_selection_uses_id_string() {
    let start: ThreadStartParams = serde_json::from_value(json!({
        "permissions": BUILT_IN_PERMISSION_PROFILE_WORKSPACE,
    }))
    .expect("thread/start params deserialize");
    assert_eq!(
        start.permissions,
        Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string())
    );

    let turn: TurnStartParams = serde_json::from_value(json!({
        "threadId": "thread-1",
        "input": [],
        "permissions": "dev",
    }))
    .expect("turn/start params deserialize");
    assert_eq!(turn.permissions, Some("dev".to_string()));

    let command: CommandExecParams = serde_json::from_value(json!({
        "command": ["echo", "hello"],
        "permissionProfile": "dev",
    }))
    .expect("command/exec params deserialize");
    assert_eq!(command.permission_profile, Some("dev".to_string()));

    let resume: ThreadResumeParams = serde_json::from_value(json!({
        "threadId": "thread-1",
        "permissions": BUILT_IN_PERMISSION_PROFILE_WORKSPACE,
    }))
    .expect("thread/resume params deserialize");
    assert_eq!(
        resume.permissions,
        Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string())
    );

    let fork: ThreadForkParams = serde_json::from_value(json!({
        "threadId": "thread-1",
        "permissions": BUILT_IN_PERMISSION_PROFILE_WORKSPACE,
    }))
    .expect("thread/fork params deserialize");
    assert_eq!(
        fork.permissions,
        Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE.to_string())
    );
}

#[test]
fn thread_path_params_deserialize_empty_path_as_none() {
    let resume: ThreadResumeParams = serde_json::from_value(json!({
        "threadId": "thread-1",
        "path": "",
    }))
    .expect("thread/resume params deserialize");
    assert_eq!(resume.path, None);

    let fork: ThreadForkParams = serde_json::from_value(json!({
        "threadId": "thread-1",
        "path": "",
    }))
    .expect("thread/fork params deserialize");
    assert_eq!(fork.path, None);

    let resume_with_path: ThreadResumeParams = serde_json::from_value(json!({
        "threadId": "thread-1",
        "path": "/tmp/resume-thread.jsonl",
    }))
    .expect("thread/resume params deserialize");
    assert_eq!(
        resume_with_path.path,
        Some(PathBuf::from("/tmp/resume-thread.jsonl"))
    );
}

#[test]
fn thread_fork_last_turn_id_round_trips() {
    let params: ThreadForkParams = serde_json::from_value(json!({
        "threadId": "thread-1",
        "lastTurnId": "turn-2",
    }))
    .expect("thread/fork params deserialize");

    assert_eq!(params.last_turn_id, Some("turn-2".to_string()));
    let serialized = serde_json::to_value(params).expect("thread/fork params serialize");
    assert_eq!(serialized["lastTurnId"], json!("turn-2"));

    let omitted = serde_json::to_value(ThreadForkParams {
        thread_id: "thread-1".to_string(),
        ..Default::default()
    })
    .expect("thread/fork params without last turn id serialize");
    assert_eq!(
        omitted["lastTurnId"],
        serde_json::Value::Null,
        "optional lastTurnId should serialize as null when omitted"
    );
}

#[test]
fn fs_get_metadata_response_round_trips_minimal_fields() {
    let response = FsGetMetadataResponse {
        is_directory: false,
        is_file: true,
        is_symlink: false,
        created_at_ms: 123,
        modified_at_ms: 456,
        size_bytes: Some(5),
    };

    let value = serde_json::to_value(&response).expect("serialize fs/getMetadata response");
    assert_eq!(
        value,
        json!({
            "isDirectory": false,
            "isFile": true,
            "isSymlink": false,
            "createdAtMs": 123,
            "modifiedAtMs": 456,
            "sizeBytes": 5,
        })
    );

    let decoded = serde_json::from_value::<FsGetMetadataResponse>(value.clone())
        .expect("deserialize fs/getMetadata response");
    assert_eq!(decoded, response);

    let mut legacy_value = value;
    legacy_value
        .as_object_mut()
        .expect("metadata object")
        .remove("sizeBytes");
    let legacy = serde_json::from_value::<FsGetMetadataResponse>(legacy_value)
        .expect("deserialize fs/getMetadata response from an older server");
    assert_eq!(
        legacy,
        FsGetMetadataResponse {
            size_bytes: None,
            ..response
        }
    );
}

#[test]
fn fs_read_file_response_round_trips_base64_data() {
    let response = FsReadFileResponse {
        data_base64: "aGVsbG8=".to_string(),
    };

    let value = serde_json::to_value(&response).expect("serialize fs/readFile response");
    assert_eq!(
        value,
        json!({
            "dataBase64": "aGVsbG8=",
        })
    );

    let decoded = serde_json::from_value::<FsReadFileResponse>(value)
        .expect("deserialize fs/readFile response");
    assert_eq!(decoded, response);
}

#[test]
fn fs_read_file_params_round_trip() {
    let params = FsReadFileParams {
        path: absolute_path("tmp/example.txt"),
    };

    let value = serde_json::to_value(&params).expect("serialize fs/readFile params");
    assert_eq!(
        value,
        json!({
            "path": absolute_path_string("tmp/example.txt"),
        })
    );

    let decoded =
        serde_json::from_value::<FsReadFileParams>(value).expect("deserialize fs/readFile params");
    assert_eq!(decoded, params);
}

#[test]
fn fs_create_directory_params_round_trip_with_default_recursive() {
    let params = FsCreateDirectoryParams {
        path: absolute_path("tmp/example"),
        recursive: None,
    };

    let value = serde_json::to_value(&params).expect("serialize fs/createDirectory params");
    assert_eq!(
        value,
        json!({
            "path": absolute_path_string("tmp/example"),
            "recursive": null,
        })
    );

    let decoded = serde_json::from_value::<FsCreateDirectoryParams>(value)
        .expect("deserialize fs/createDirectory params");
    assert_eq!(decoded, params);
}

#[test]
fn fs_write_file_params_round_trip_with_base64_data() {
    let params = FsWriteFileParams {
        path: absolute_path("tmp/example.bin"),
        data_base64: "AAE=".to_string(),
    };

    let value = serde_json::to_value(&params).expect("serialize fs/writeFile params");
    assert_eq!(
        value,
        json!({
            "path": absolute_path_string("tmp/example.bin"),
            "dataBase64": "AAE=",
        })
    );

    let decoded = serde_json::from_value::<FsWriteFileParams>(value)
        .expect("deserialize fs/writeFile params");
    assert_eq!(decoded, params);
}

#[test]
fn fs_copy_params_round_trip_with_recursive_directory_copy() {
    let params = FsCopyParams {
        source_path: absolute_path("tmp/source"),
        destination_path: absolute_path("tmp/destination"),
        recursive: true,
    };

    let value = serde_json::to_value(&params).expect("serialize fs/copy params");
    assert_eq!(
        value,
        json!({
            "sourcePath": absolute_path_string("tmp/source"),
            "destinationPath": absolute_path_string("tmp/destination"),
            "recursive": true,
        })
    );

    let decoded =
        serde_json::from_value::<FsCopyParams>(value).expect("deserialize fs/copy params");
    assert_eq!(decoded, params);
}

#[test]
fn thread_shell_command_params_round_trip() {
    for timeout_ms in [None, Some(0), Some(28_800_000)] {
        let params = ThreadShellCommandParams {
            thread_id: "thr_123".to_string(),
            command: "printf 'hello world\\n'".to_string(),
            timeout_ms,
        };

        let value = serde_json::to_value(&params).expect("serialize thread/shellCommand params");
        assert_eq!(
            value,
            json!({
                "threadId": "thr_123",
                "command": "printf 'hello world\\n'",
                "timeoutMs": timeout_ms,
            })
        );

        let decoded = serde_json::from_value::<ThreadShellCommandParams>(value)
            .expect("deserialize thread/shellCommand params");
        assert_eq!(decoded, params);
    }
}

#[test]
fn thread_shell_command_params_without_timeout_remain_valid() {
    let decoded = serde_json::from_value::<ThreadShellCommandParams>(json!({
        "threadId": "thr_123",
        "command": "echo hello",
    }))
    .expect("deserialize thread/shellCommand params without timeoutMs");
    assert_eq!(
        decoded,
        ThreadShellCommandParams {
            thread_id: "thr_123".to_string(),
            command: "echo hello".to_string(),
            timeout_ms: None,
        }
    );
}

#[test]
fn thread_shell_command_response_round_trip() {
    let response = ThreadShellCommandResponse {};

    let value = serde_json::to_value(&response).expect("serialize thread/shellCommand response");
    assert_eq!(value, json!({}));

    let decoded = serde_json::from_value::<ThreadShellCommandResponse>(value)
        .expect("deserialize thread/shellCommand response");
    assert_eq!(decoded, response);
}

#[test]
fn fs_changed_notification_round_trips() {
    let notification = FsChangedNotification {
        watch_id: "0195ec6b-1d6f-7c2e-8c7a-56f2c4a8b9d1".to_string(),
        changed_paths: vec![
            absolute_path("tmp/repo/.git/HEAD"),
            absolute_path("tmp/repo/.git/FETCH_HEAD"),
        ],
    };

    let value = serde_json::to_value(&notification).expect("serialize fs/changed notification");
    assert_eq!(
        value,
        json!({
            "watchId": "0195ec6b-1d6f-7c2e-8c7a-56f2c4a8b9d1",
            "changedPaths": [
                absolute_path_string("tmp/repo/.git/HEAD"),
                absolute_path_string("tmp/repo/.git/FETCH_HEAD"),
            ],
        })
    );

    let decoded = serde_json::from_value::<FsChangedNotification>(value)
        .expect("deserialize fs/changed notification");
    assert_eq!(decoded, notification);
}

#[test]
fn command_exec_params_default_optional_streaming_flags() {
    let params = serde_json::from_value::<CommandExecParams>(json!({
        "command": ["ls", "-la"],
        "timeoutMs": 1000,
        "cwd": "/tmp"
    }))
    .expect("command/exec payload should deserialize");

    assert_eq!(
        params,
        CommandExecParams {
            command: vec!["ls".to_string(), "-la".to_string()],
            process_id: None,
            tty: false,
            stream_stdin: false,
            stream_stdout_stderr: false,
            output_bytes_cap: None,
            disable_output_cap: false,
            disable_timeout: false,
            timeout_ms: Some(1000),
            cwd: Some(PathBuf::from("/tmp")),
            env: None,
            size: None,
            sandbox_policy: None,
            permission_profile: None,
        }
    );
}

#[test]
fn command_exec_params_round_trips_disable_timeout() {
    let params = CommandExecParams {
        command: vec!["sleep".to_string(), "30".to_string()],
        process_id: Some("sleep-1".to_string()),
        tty: false,
        stream_stdin: false,
        stream_stdout_stderr: false,
        output_bytes_cap: None,
        disable_output_cap: false,
        disable_timeout: true,
        timeout_ms: None,
        cwd: None,
        env: None,
        size: None,
        sandbox_policy: None,
        permission_profile: None,
    };

    let value = serde_json::to_value(&params).expect("serialize command/exec params");
    assert_eq!(
        value,
        json!({
            "command": ["sleep", "30"],
            "processId": "sleep-1",
            "disableTimeout": true,
            "timeoutMs": null,
            "cwd": null,
            "env": null,
            "size": null,
            "sandboxPolicy": null,
            "permissionProfile": null,
            "outputBytesCap": null,
        })
    );

    let decoded =
        serde_json::from_value::<CommandExecParams>(value).expect("deserialize round-trip");
    assert_eq!(decoded, params);
}

#[test]
fn process_spawn_params_round_trips_without_sandbox_policy() {
    let params = ProcessSpawnParams {
        command: vec!["sleep".to_string(), "30".to_string()],
        process_handle: "sleep-1".to_string(),
        cwd: test_absolute_path(),
        tty: false,
        stream_stdin: false,
        stream_stdout_stderr: false,
        output_bytes_cap: None,
        timeout_ms: None,
        env: None,
        size: None,
    };

    let value = serde_json::to_value(&params).expect("serialize process/spawn params");
    assert_eq!(
        value,
        json!({
            "command": ["sleep", "30"],
            "processHandle": "sleep-1",
            "cwd": absolute_path_string("readable"),
            "env": null,
            "size": null,
        })
    );

    let decoded =
        serde_json::from_value::<ProcessSpawnParams>(value).expect("deserialize round-trip");
    assert_eq!(decoded, params);
}

#[test]
fn process_spawn_params_distinguish_omitted_null_and_value_limits() {
    let base = json!({
        "command": ["sleep", "30"],
        "processHandle": "sleep-1",
        "cwd": absolute_path_string("readable"),
    });

    let expected_omitted = ProcessSpawnParams {
        command: vec!["sleep".to_string(), "30".to_string()],
        process_handle: "sleep-1".to_string(),
        cwd: test_absolute_path(),
        tty: false,
        stream_stdin: false,
        stream_stdout_stderr: false,
        output_bytes_cap: None,
        timeout_ms: None,
        env: None,
        size: None,
    };
    let decoded =
        serde_json::from_value::<ProcessSpawnParams>(base).expect("deserialize omitted limits");
    assert_eq!(decoded, expected_omitted);

    let decoded = serde_json::from_value::<ProcessSpawnParams>(json!({
        "command": ["sleep", "30"],
        "processHandle": "sleep-1",
        "cwd": absolute_path_string("readable"),
        "outputBytesCap": null,
        "timeoutMs": null,
    }))
    .expect("deserialize disabled limits");
    assert_eq!(
        decoded,
        ProcessSpawnParams {
            output_bytes_cap: Some(None),
            timeout_ms: Some(None),
            ..expected_omitted.clone()
        }
    );

    let decoded = serde_json::from_value::<ProcessSpawnParams>(json!({
        "command": ["sleep", "30"],
        "processHandle": "sleep-1",
        "cwd": absolute_path_string("readable"),
        "outputBytesCap": 123,
        "timeoutMs": 456,
    }))
    .expect("deserialize explicit limits");
    assert_eq!(
        decoded,
        ProcessSpawnParams {
            output_bytes_cap: Some(Some(123)),
            timeout_ms: Some(Some(456)),
            ..expected_omitted
        }
    );
}

#[test]
fn command_exec_params_round_trips_disable_output_cap() {
    let params = CommandExecParams {
        command: vec!["yes".to_string()],
        process_id: Some("yes-1".to_string()),
        tty: false,
        stream_stdin: false,
        stream_stdout_stderr: true,
        output_bytes_cap: None,
        disable_output_cap: true,
        disable_timeout: false,
        timeout_ms: None,
        cwd: None,
        env: None,
        size: None,
        sandbox_policy: None,
        permission_profile: None,
    };

    let value = serde_json::to_value(&params).expect("serialize command/exec params");
    assert_eq!(
        value,
        json!({
            "command": ["yes"],
            "processId": "yes-1",
            "streamStdoutStderr": true,
            "outputBytesCap": null,
            "disableOutputCap": true,
            "timeoutMs": null,
            "cwd": null,
            "env": null,
            "size": null,
            "sandboxPolicy": null,
            "permissionProfile": null,
        })
    );

    let decoded =
        serde_json::from_value::<CommandExecParams>(value).expect("deserialize round-trip");
    assert_eq!(decoded, params);
}

#[test]
fn command_exec_params_round_trips_env_overrides_and_unsets() {
    let params = CommandExecParams {
        command: vec!["printenv".to_string(), "FOO".to_string()],
        process_id: Some("env-1".to_string()),
        tty: false,
        stream_stdin: false,
        stream_stdout_stderr: false,
        output_bytes_cap: None,
        disable_output_cap: false,
        disable_timeout: false,
        timeout_ms: None,
        cwd: None,
        env: Some(HashMap::from([
            ("FOO".to_string(), Some("override".to_string())),
            ("BAR".to_string(), Some("added".to_string())),
            ("BAZ".to_string(), None),
        ])),
        size: None,
        sandbox_policy: None,
        permission_profile: None,
    };

    let value = serde_json::to_value(&params).expect("serialize command/exec params");
    assert_eq!(
        value,
        json!({
            "command": ["printenv", "FOO"],
            "processId": "env-1",
            "outputBytesCap": null,
            "timeoutMs": null,
            "cwd": null,
            "env": {
                "FOO": "override",
                "BAR": "added",
                "BAZ": null,
            },
            "size": null,
            "sandboxPolicy": null,
            "permissionProfile": null,
        })
    );

    let decoded =
        serde_json::from_value::<CommandExecParams>(value).expect("deserialize round-trip");
    assert_eq!(decoded, params);
}

#[test]
fn command_exec_write_round_trips_close_only_payload() {
    let params = CommandExecWriteParams {
        process_id: "proc-7".to_string(),
        delta_base64: None,
        close_stdin: true,
    };

    let value = serde_json::to_value(&params).expect("serialize command/exec/write params");
    assert_eq!(
        value,
        json!({
            "processId": "proc-7",
            "deltaBase64": null,
            "closeStdin": true,
        })
    );

    let decoded =
        serde_json::from_value::<CommandExecWriteParams>(value).expect("deserialize round-trip");
    assert_eq!(decoded, params);
}

#[test]
fn command_exec_terminate_round_trips() {
    let params = CommandExecTerminateParams {
        process_id: "proc-8".to_string(),
    };

    let value = serde_json::to_value(&params).expect("serialize command/exec/terminate params");
    assert_eq!(
        value,
        json!({
            "processId": "proc-8",
        })
    );

    let decoded = serde_json::from_value::<CommandExecTerminateParams>(value)
        .expect("deserialize round-trip");
    assert_eq!(decoded, params);
}

#[test]
fn command_exec_params_round_trip_with_size() {
    let params = CommandExecParams {
        command: vec!["top".to_string()],
        process_id: Some("pty-1".to_string()),
        tty: true,
        stream_stdin: false,
        stream_stdout_stderr: false,
        output_bytes_cap: None,
        disable_output_cap: false,
        disable_timeout: false,
        timeout_ms: None,
        cwd: None,
        env: None,
        size: Some(CommandExecTerminalSize {
            rows: 40,
            cols: 120,
        }),
        sandbox_policy: None,
        permission_profile: None,
    };

    let value = serde_json::to_value(&params).expect("serialize command/exec params");
    assert_eq!(
        value,
        json!({
            "command": ["top"],
            "processId": "pty-1",
            "tty": true,
            "outputBytesCap": null,
            "timeoutMs": null,
            "cwd": null,
            "env": null,
            "size": {
                "rows": 40,
                "cols": 120,
            },
            "sandboxPolicy": null,
            "permissionProfile": null,
        })
    );

    let decoded =
        serde_json::from_value::<CommandExecParams>(value).expect("deserialize round-trip");
    assert_eq!(decoded, params);
}

#[test]
fn command_exec_resize_round_trips() {
    let params = CommandExecResizeParams {
        process_id: "proc-9".to_string(),
        size: CommandExecTerminalSize {
            rows: 50,
            cols: 160,
        },
    };

    let value = serde_json::to_value(&params).expect("serialize command/exec/resize params");
    assert_eq!(
        value,
        json!({
            "processId": "proc-9",
            "size": {
                "rows": 50,
                "cols": 160,
            },
        })
    );

    let decoded =
        serde_json::from_value::<CommandExecResizeParams>(value).expect("deserialize round-trip");
    assert_eq!(decoded, params);
}

#[test]
fn command_exec_output_delta_round_trips() {
    let notification = CommandExecOutputDeltaNotification {
        process_id: "proc-1".to_string(),
        stream: CommandExecOutputStream::Stdout,
        delta_base64: "AQI=".to_string(),
        cap_reached: false,
    };

    let value = serde_json::to_value(&notification)
        .expect("serialize command/exec/outputDelta notification");
    assert_eq!(
        value,
        json!({
            "processId": "proc-1",
            "stream": "stdout",
            "deltaBase64": "AQI=",
            "capReached": false,
        })
    );

    let decoded = serde_json::from_value::<CommandExecOutputDeltaNotification>(value)
        .expect("deserialize round-trip");
    assert_eq!(decoded, notification);
}

#[test]
fn process_control_params_round_trip() {
    let write = ProcessWriteStdinParams {
        process_handle: "proc-7".to_string(),
        delta_base64: None,
        close_stdin: true,
    };
    let value = serde_json::to_value(&write).expect("serialize process/writeStdin params");
    assert_eq!(
        value,
        json!({
            "processHandle": "proc-7",
            "deltaBase64": null,
            "closeStdin": true,
        })
    );
    let decoded = serde_json::from_value::<ProcessWriteStdinParams>(value)
        .expect("deserialize process/writeStdin params");
    assert_eq!(decoded, write);

    let resize = ProcessResizePtyParams {
        process_handle: "proc-7".to_string(),
        size: ProcessTerminalSize {
            rows: 50,
            cols: 160,
        },
    };
    let value = serde_json::to_value(&resize).expect("serialize process/resizePty params");
    assert_eq!(
        value,
        json!({
            "processHandle": "proc-7",
            "size": {
                "rows": 50,
                "cols": 160,
            },
        })
    );
    let decoded = serde_json::from_value::<ProcessResizePtyParams>(value)
        .expect("deserialize process/resizePty params");
    assert_eq!(decoded, resize);

    let kill = ProcessKillParams {
        process_handle: "proc-7".to_string(),
    };
    let value = serde_json::to_value(&kill).expect("serialize process/kill params");
    assert_eq!(
        value,
        json!({
            "processHandle": "proc-7",
        })
    );
    let decoded =
        serde_json::from_value::<ProcessKillParams>(value).expect("deserialize process/kill");
    assert_eq!(decoded, kill);
}

#[test]
fn process_notifications_round_trip() {
    let delta = ProcessOutputDeltaNotification {
        process_handle: "proc-1".to_string(),
        stream: ProcessOutputStream::Stdout,
        delta_base64: "AQI=".to_string(),
        cap_reached: false,
    };
    let value = serde_json::to_value(&delta).expect("serialize process/outputDelta");
    assert_eq!(
        value,
        json!({
            "processHandle": "proc-1",
            "stream": "stdout",
            "deltaBase64": "AQI=",
            "capReached": false,
        })
    );
    let decoded = serde_json::from_value::<ProcessOutputDeltaNotification>(value)
        .expect("deserialize process/outputDelta");
    assert_eq!(decoded, delta);

    let exited = ProcessExitedNotification {
        process_handle: "proc-1".to_string(),
        exit_code: 0,
        output_drain_timed_out: Some(true),
        stdout: "out".to_string(),
        stdout_cap_reached: false,
        stderr: "err".to_string(),
        stderr_cap_reached: true,
    };
    let value = serde_json::to_value(&exited).expect("serialize process/exited");
    assert_eq!(
        value,
        json!({
            "processHandle": "proc-1",
            "exitCode": 0,
            "outputDrainTimedOut": true,
            "stdout": "out",
            "stdoutCapReached": false,
            "stderr": "err",
            "stderrCapReached": true,
        })
    );
    let decoded = serde_json::from_value::<ProcessExitedNotification>(value.clone())
        .expect("deserialize process/exited");
    assert_eq!(decoded, exited);

    let mut legacy = value;
    legacy
        .as_object_mut()
        .unwrap()
        .remove("outputDrainTimedOut");
    let decoded = serde_json::from_value::<ProcessExitedNotification>(legacy)
        .expect("deserialize process/exited from an older server");
    assert_eq!(decoded.output_drain_timed_out, None);
}

#[test]
fn command_execution_output_delta_round_trips() {
    let notification = CommandExecutionOutputDeltaNotification {
        thread_id: "thread-1".to_string(),
        turn_id: "turn-1".to_string(),
        item_id: "item-1".to_string(),
        delta: "\u{fffd}a\n".to_string(),
    };

    let value = serde_json::to_value(&notification)
        .expect("serialize item/commandExecution/outputDelta notification");
    assert_eq!(
        value,
        json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "delta": "\u{fffd}a\n",
        })
    );

    let decoded = serde_json::from_value::<CommandExecutionOutputDeltaNotification>(value)
        .expect("deserialize round-trip");
    assert_eq!(decoded, notification);
}

#[test]
fn sandbox_policy_round_trips_external_sandbox_network_access() {
    let v2_policy = SandboxPolicy::ExternalSandbox {
        network_access: NetworkAccess::Enabled,
    };

    let core_policy = v2_policy.try_to_core().unwrap();
    assert_eq!(
        core_policy,
        codex_protocol::protocol::SandboxPolicy::ExternalSandbox {
            network_access: CoreNetworkAccess::Enabled,
        }
    );

    let back_to_v2 = SandboxPolicy::from(core_policy);
    assert_eq!(back_to_v2, v2_policy);
}

#[test]
fn sandbox_policy_round_trips_read_only_network_access() {
    let v2_policy = SandboxPolicy::ReadOnly {
        network_access: true,
    };

    let core_policy = v2_policy.try_to_core().unwrap();
    assert_eq!(
        core_policy,
        codex_protocol::protocol::SandboxPolicy::ReadOnly {
            network_access: true,
        }
    );

    let back_to_v2 = SandboxPolicy::from(core_policy);
    assert_eq!(back_to_v2, v2_policy);
}

#[test]
fn ask_for_approval_granular_round_trips_request_permissions_flag() {
    let v2_policy = AskForApproval::Granular {
        sandbox_approval: true,
        rules: false,
        skill_approval: false,
        request_permissions: true,
        mcp_elicitations: false,
    };

    let core_policy = v2_policy.to_core();
    assert_eq!(
        core_policy,
        CoreAskForApproval::Granular(CoreGranularApprovalConfig {
            sandbox_approval: true,
            rules: false,
            skill_approval: false,
            request_permissions: true,
            mcp_elicitations: false,
        })
    );

    let back_to_v2 = AskForApproval::from(core_policy);
    assert_eq!(back_to_v2, v2_policy);
}

#[test]
fn ask_for_approval_granular_defaults_missing_optional_flags_to_false() {
    let decoded = serde_json::from_value::<AskForApproval>(serde_json::json!({
        "granular": {
            "sandbox_approval": true,
            "rules": false,
            "mcp_elicitations": true,
        }
    }))
    .expect("granular approval policy should deserialize");

    assert_eq!(
        decoded,
        AskForApproval::Granular {
            sandbox_approval: true,
            rules: false,
            skill_approval: false,
            request_permissions: false,
            mcp_elicitations: true,
        }
    );
}

#[test]
fn ask_for_approval_granular_is_marked_experimental() {
    let reason =
        crate::experimental_api::ExperimentalApi::experimental_reason(&AskForApproval::Granular {
            sandbox_approval: true,
            rules: false,
            skill_approval: false,
            request_permissions: false,
            mcp_elicitations: true,
        });

    assert_eq!(reason, Some("askForApproval.granular"));
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&AskForApproval::OnRequest,),
        None
    );
}

#[test]
fn config_granular_approval_policy_is_marked_experimental() {
    let reason = crate::experimental_api::ExperimentalApi::experimental_reason(&Config {
        model: None,
        review_model: None,
        model_context_window: None,
        model_auto_compact_token_limit: None,
        model_auto_compact_token_limit_scope: None,
        model_provider: None,
        approval_policy: Some(AskForApproval::Granular {
            sandbox_approval: false,
            rules: true,
            skill_approval: false,
            request_permissions: false,
            mcp_elicitations: true,
        }),
        approvals_reviewer: None,
        sandbox_mode: None,
        sandbox_workspace_write: None,
        forced_chatgpt_workspace_id: None,
        forced_login_method: None,
        web_search: None,
        tools: None,
        instructions: None,
        developer_instructions: None,
        compact_prompt: None,
        model_reasoning_effort: None,
        model_reasoning_summary: None,
        model_verbosity: None,
        service_tier: None,
        analytics: None,
        apps: None,
        browser_use: None,
        computer_use: None,
        desktop: None,
        additional: HashMap::new(),
    });

    assert_eq!(reason, Some("askForApproval.granular"));
}

#[test]
fn config_approvals_reviewer_is_marked_experimental() {
    let reason = crate::experimental_api::ExperimentalApi::experimental_reason(&Config {
        model: None,
        review_model: None,
        model_context_window: None,
        model_auto_compact_token_limit: None,
        model_auto_compact_token_limit_scope: None,
        model_provider: None,
        approval_policy: None,
        approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
        sandbox_mode: None,
        sandbox_workspace_write: None,
        forced_chatgpt_workspace_id: None,
        forced_login_method: None,
        web_search: None,
        tools: None,
        instructions: None,
        developer_instructions: None,
        compact_prompt: None,
        model_reasoning_effort: None,
        model_reasoning_summary: None,
        model_verbosity: None,
        service_tier: None,
        analytics: None,
        apps: None,
        browser_use: None,
        computer_use: None,
        desktop: None,
        additional: HashMap::new(),
    });

    assert_eq!(reason, Some("config/read.approvalsReviewer"));
}

#[test]
fn config_requirements_granular_allowed_approval_policy_is_marked_experimental() {
    let reason =
        crate::experimental_api::ExperimentalApi::experimental_reason(&ConfigRequirements {
            model_provider: None,
            allowed_model_providers: None,
            model_providers: None,
            allowed_login_methods: None,
            application: None,
            cli_auth_credentials_store: None,
            chatgpt_base_url: None,
            additional_developer_instructions: None,
            workspace_announcements: None,
            allowed_approval_policies: Some(vec![AskForApproval::Granular {
                sandbox_approval: true,
                rules: true,
                skill_approval: false,
                request_permissions: false,
                mcp_elicitations: false,
            }]),
            allowed_approvals_reviewers: None,
            allowed_sandbox_modes: None,
            allowed_windows_sandbox_implementations: None,
            allowed_permission_profiles: None,
            default_permissions: None,
            allowed_web_search_modes: None,
            allow_managed_hooks_only: None,
            allow_browser_and_computer_use: None,
            allow_appshots: None,
            allow_remote_control: None,
            allow_local: true,
            computer_use: None,
            browser_use: None,
            in_app_browser: None,
            feature_requirements: None,
            hooks: None,
            enforce_residency: None,
            network: None,
            auto_review: None,
            models: None,
            sqlite_home: None,
            log_dir: None,
            model_catalog_json: None,
            check_for_update_on_startup: None,
            allow_login_shell: None,
            feedback: None,
            otel: None,
        });

    assert_eq!(reason, Some("askForApproval.granular"));
}

#[test]
fn config_requirements_read_defaults_allow_local_for_older_servers() {
    let response: ConfigRequirementsReadResponse = serde_json::from_value(json!({
        "requirements": { "allowRemoteControl": false }
    }))
    .expect("older requirements response should deserialize");

    assert!(
        response
            .requirements
            .expect("managed requirements")
            .allow_local
    );
}

#[test]
fn config_requirements_read_accepts_foreign_path_uris() {
    let response: ConfigRequirementsReadResponse = serde_json::from_value(json!({
        "requirements": {
            "sqliteHome": "file:///C:/Users/alice/.codex/state",
            "logDir": "file:///C:/Users/alice/.codex/logs",
            "modelCatalogJson": "file:///C:/Users/alice/.codex/models.json"
        }
    }))
    .expect("requirements response with foreign paths should deserialize");
    let requirements = response
        .requirements
        .expect("requirements should be present");

    assert_eq!(
        requirements.sqlite_home,
        Some(PathUri::parse("file:///C:/Users/alice/.codex/state").expect("valid URI"))
    );
    assert_eq!(
        requirements.log_dir,
        Some(PathUri::parse("file:///C:/Users/alice/.codex/logs").expect("valid URI"))
    );
    assert_eq!(
        requirements.model_catalog_json,
        Some(PathUri::parse("file:///C:/Users/alice/.codex/models.json").expect("valid URI"))
    );
}

#[test]
fn client_request_thread_start_granular_approval_policy_is_marked_experimental() {
    let reason = crate::experimental_api::ExperimentalApi::experimental_reason(
        &crate::ClientRequest::ThreadStart {
            request_id: crate::RequestId::Integer(1),
            params: ThreadStartParams {
                approval_policy: Some(AskForApproval::Granular {
                    sandbox_approval: true,
                    rules: false,
                    skill_approval: false,
                    request_permissions: true,
                    mcp_elicitations: false,
                }),
                ..Default::default()
            },
        },
    );

    assert_eq!(reason, Some("askForApproval.granular"));
}

#[test]
fn client_request_thread_resume_granular_approval_policy_is_marked_experimental() {
    let reason = crate::experimental_api::ExperimentalApi::experimental_reason(
        &crate::ClientRequest::ThreadResume {
            request_id: crate::RequestId::Integer(2),
            params: ThreadResumeParams {
                thread_id: "thr_123".to_string(),
                approval_policy: Some(AskForApproval::Granular {
                    sandbox_approval: false,
                    rules: true,
                    skill_approval: false,
                    request_permissions: false,
                    mcp_elicitations: true,
                }),
                ..Default::default()
            },
        },
    );

    assert_eq!(reason, Some("askForApproval.granular"));
}

#[test]
fn client_request_thread_fork_granular_approval_policy_is_marked_experimental() {
    let reason = crate::experimental_api::ExperimentalApi::experimental_reason(
        &crate::ClientRequest::ThreadFork {
            request_id: crate::RequestId::Integer(3),
            params: ThreadForkParams {
                thread_id: "thr_456".to_string(),
                approval_policy: Some(AskForApproval::Granular {
                    sandbox_approval: true,
                    rules: false,
                    skill_approval: false,
                    request_permissions: false,
                    mcp_elicitations: true,
                }),
                ..Default::default()
            },
        },
    );

    assert_eq!(reason, Some("askForApproval.granular"));
}

#[test]
fn client_request_turn_start_granular_approval_policy_is_marked_experimental() {
    let reason = crate::experimental_api::ExperimentalApi::experimental_reason(
        &crate::ClientRequest::TurnStart {
            request_id: crate::RequestId::Integer(4),
            params: TurnStartParams {
                thread_id: "thr_123".to_string(),
                client_user_message_id: None,
                input: Vec::new(),
                approval_policy: Some(AskForApproval::Granular {
                    sandbox_approval: false,
                    rules: true,
                    skill_approval: false,
                    request_permissions: false,
                    mcp_elicitations: true,
                }),
                ..Default::default()
            },
        },
    );

    assert_eq!(reason, Some("askForApproval.granular"));
}

#[test]
fn mcp_server_elicitation_response_round_trips_rmcp_result() {
    let rmcp_result = rmcp::model::ElicitResult::new(rmcp::model::ElicitationAction::Accept)
        .with_content(json!({
            "confirmed": true,
        }));

    let v2_response = McpServerElicitationRequestResponse::from(rmcp_result.clone());
    assert_eq!(
        v2_response,
        McpServerElicitationRequestResponse {
            action: McpServerElicitationAction::Accept,
            content: Some(json!({
                "confirmed": true,
            })),
            meta: None,
        }
    );
    assert_eq!(rmcp::model::ElicitResult::from(v2_response), rmcp_result);
}

#[test]
fn mcp_server_elicitation_request_from_core_url_request() {
    let request = McpServerElicitationRequest::try_from(CoreElicitationRequest::Url {
        meta: None,
        message: "Finish sign-in".to_string(),
        url: "https://example.com/complete".to_string(),
        elicitation_id: "elicitation-123".to_string(),
    })
    .expect("URL request should convert");

    assert_eq!(
        request,
        McpServerElicitationRequest::Url {
            meta: None,
            message: "Finish sign-in".to_string(),
            url: "https://example.com/complete".to_string(),
            elicitation_id: "elicitation-123".to_string(),
        }
    );
}

#[test]
fn mcp_server_user_verification_metadata_round_trips_from_core() {
    for meta in [
        None,
        Some(json!({"example/display": {"label": "Operation"}})),
    ] {
        let mut wire = json!({
            "mode": "openai/userVerification",
            "title": "Approve",
            "description": "Review operation",
            "challenge": "AQID",
        });
        if let Some(meta) = &meta {
            wire["_meta"] = meta.clone();
        }
        let core: CoreElicitationRequest = serde_json::from_value(wire.clone()).unwrap();
        let request = McpServerElicitationRequest::try_from(core).unwrap();
        assert_eq!(
            request,
            McpServerElicitationRequest::UserVerification {
                meta: meta.clone(),
                title: "Approve".into(),
                description: "Review operation".into(),
                challenge: "AQID".into(),
            }
        );
        assert_eq!(
            serde_json::from_value::<McpServerElicitationRequest>(wire.clone()).unwrap(),
            request
        );
        wire["_meta"] = json!(meta);
        assert_eq!(serde_json::to_value(request).unwrap(), wire);
    }
}

#[test]
fn mcp_server_elicitation_request_from_core_form_request() {
    let request = McpServerElicitationRequest::try_from(CoreElicitationRequest::Form {
        meta: None,
        message: "Allow this request?".to_string(),
        requested_schema: json!({
            "type": "object",
            "properties": {
                "confirmed": {
                    "type": "boolean",
                }
            },
            "required": ["confirmed"],
        }),
    })
    .expect("form request should convert");

    let expected_schema: McpElicitationSchema = serde_json::from_value(json!({
        "type": "object",
        "properties": {
            "confirmed": {
                "type": "boolean",
            }
        },
        "required": ["confirmed"],
    }))
    .expect("expected schema should deserialize");

    assert_eq!(
        request,
        McpServerElicitationRequest::Form {
            meta: None,
            message: "Allow this request?".to_string(),
            requested_schema: expected_schema,
        }
    );
}

#[test]
fn mcp_server_elicitation_request_from_core_openai_form_request() {
    let requested_schema = json!({
        "type": "object",
        "properties": {
            "template": {
                "type": "openai/imagePicker",
                "title": "Template",
                "items": [{
                    "id": "monthly-review",
                    "title": "Monthly review",
                    "image": "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciLz4=",
                }],
            },
        },
        "required": ["template"],
    });
    let request = McpServerElicitationRequest::try_from(CoreElicitationRequest::OpenAiForm {
        meta: None,
        message: "Choose a report".to_string(),
        requested_schema: requested_schema.clone(),
    })
    .expect("OpenAI form request should convert");

    assert_eq!(
        request,
        McpServerElicitationRequest::OpenAiForm {
            meta: None,
            message: "Choose a report".to_string(),
            requested_schema,
        }
    );
}

#[test]
fn mcp_elicitation_schema_matches_mcp_2025_11_25_primitives() {
    let schema: McpElicitationSchema = serde_json::from_value(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "email": {
                "type": "string",
                "title": "Email",
                "description": "Work email address",
                "format": "email",
                "default": "dev@example.com",
            },
            "count": {
                "type": "integer",
                "title": "Count",
                "description": "How many items to create",
                "minimum": 1,
                "maximum": 5,
                "default": 3,
            },
            "confirmed": {
                "type": "boolean",
                "title": "Confirm",
                "description": "Approve the pending action",
                "default": true,
            },
            "legacyChoice": {
                "type": "string",
                "title": "Action",
                "description": "Legacy titled enum form",
                "enum": ["allow", "deny"],
                "enumNames": ["Allow", "Deny"],
                "default": "allow",
            },
        },
        "required": ["email", "confirmed"],
    }))
    .expect("schema should deserialize");

    assert_eq!(
        schema,
        McpElicitationSchema {
            schema_uri: Some("https://json-schema.org/draft/2020-12/schema".to_string()),
            type_: McpElicitationObjectType::Object,
            properties: BTreeMap::from([
                (
                    "confirmed".to_string(),
                    McpElicitationPrimitiveSchema::Boolean(McpElicitationBooleanSchema {
                        type_: McpElicitationBooleanType::Boolean,
                        title: Some("Confirm".to_string()),
                        description: Some("Approve the pending action".to_string()),
                        default: Some(true),
                    }),
                ),
                (
                    "count".to_string(),
                    McpElicitationPrimitiveSchema::Number(McpElicitationNumberSchema {
                        type_: McpElicitationNumberType::Integer,
                        title: Some("Count".to_string()),
                        description: Some("How many items to create".to_string()),
                        minimum: Some(1.into()),
                        maximum: Some(5.into()),
                        default: Some(3.into()),
                    }),
                ),
                (
                    "email".to_string(),
                    McpElicitationPrimitiveSchema::String(McpElicitationStringSchema {
                        type_: McpElicitationStringType::String,
                        title: Some("Email".to_string()),
                        description: Some("Work email address".to_string()),
                        min_length: None,
                        max_length: None,
                        format: Some(McpElicitationStringFormat::Email),
                        default: Some("dev@example.com".to_string()),
                    }),
                ),
                (
                    "legacyChoice".to_string(),
                    McpElicitationPrimitiveSchema::Enum(McpElicitationEnumSchema::Legacy(
                        McpElicitationLegacyTitledEnumSchema {
                            type_: McpElicitationStringType::String,
                            title: Some("Action".to_string()),
                            description: Some("Legacy titled enum form".to_string()),
                            enum_: vec!["allow".to_string(), "deny".to_string()],
                            enum_names: Some(vec!["Allow".to_string(), "Deny".to_string(),]),
                            default: Some("allow".to_string()),
                        },
                    )),
                ),
            ]),
            required: Some(vec!["email".to_string(), "confirmed".to_string()]),
        }
    );
}

#[test]
fn mcp_elicitation_preserves_integer_and_number_schema_wire_values() {
    let integers = json!({
        "type": "integer",
        "minimum": i64::MIN + 1,
        "maximum": u64::MAX,
        "default": 9_007_199_254_740_993_i64,
    });
    let numbers = json!({"type": "number", "minimum": 1.0, "maximum": 99.0, "default": 30.0});
    for (input, expected) in [
        (integers.clone(), integers),
        (numbers.clone(), numbers),
        (
            json!({"type": "integer", "minimum": 1.5, "maximum": 99.0, "default": 30.0}),
            json!({"type": "integer", "minimum": 1.5, "maximum": 99, "default": 30}),
        ),
    ] {
        let schema: McpElicitationPrimitiveSchema = serde_json::from_value(input).unwrap();
        assert_eq!(serde_json::to_value(schema).unwrap(), expected);
    }
}

#[test]
fn mcp_server_elicitation_request_rejects_null_core_form_schema() {
    let result = McpServerElicitationRequest::try_from(CoreElicitationRequest::Form {
        meta: Some(json!({
            "persist": "session",
        })),
        message: "Allow this request?".to_string(),
        requested_schema: JsonValue::Null,
    });

    assert!(result.is_err());
}

#[test]
fn mcp_server_elicitation_request_rejects_invalid_core_form_schema() {
    let result = McpServerElicitationRequest::try_from(CoreElicitationRequest::Form {
        meta: None,
        message: "Allow this request?".to_string(),
        requested_schema: json!({
            "type": "object",
            "properties": {
                "confirmed": {
                    "type": "object",
                }
            },
        }),
    });

    assert!(result.is_err());
}

#[test]
fn mcp_server_elicitation_response_serializes_nullable_content() {
    let response = McpServerElicitationRequestResponse {
        action: McpServerElicitationAction::Decline,
        content: None,
        meta: None,
    };

    assert_eq!(
        serde_json::to_value(response).expect("response should serialize"),
        json!({
            "action": "decline",
            "content": null,
            "_meta": null,
        })
    );
}

#[test]
fn mcp_server_status_serializes_absent_server_info_as_null() {
    let response = ListMcpServerStatusResponse {
        data: vec![McpServerStatus {
            environment_id: None,
            tool_list_meta: None,
            server_capabilities: None,
            tools_error: None,
            name: "not-ready".to_string(),
            runtime_status: None,
            plugin_id: None,
            http_origin: None,
            http_url: None,
            server_info: None,
            tools: HashMap::new(),
            resources: Vec::new(),
            resource_templates: Vec::new(),
            auth_status: McpAuthStatus::Unknown,
        }],
        next_cursor: None,
    };

    assert_eq!(
        serde_json::to_value(response).expect("response should serialize"),
        json!({
            "data": [{
                "name": "not-ready",
                "environmentId": null,
                "runtimeStatus": null,
                "pluginId": null,
                "httpOrigin": null,
                "httpUrl": null,
                "serverInfo": null,
                "serverCapabilities": null,
                "toolListMeta": null,
                "tools": {},
                "toolsError": null,
                "resources": [],
                "resourceTemplates": [],
                "authStatus": "unknown",
            }],
            "nextCursor": null,
        })
    );
}

#[test]
fn mcp_server_status_accepts_older_inventory_without_runtime_status() {
    let status: McpServerStatus = serde_json::from_value(json!({
        "name": "older-server",
        "pluginId": null,
        "serverInfo": null,
        "tools": {},
        "resources": [],
        "resourceTemplates": [],
        "authStatus": "unknown",
    }))
    .expect("older app-server inventory should deserialize");
    assert_eq!(
        status,
        McpServerStatus {
            environment_id: None,
            tool_list_meta: None,
            server_capabilities: None,
            tools_error: None,
            name: "older-server".to_string(),
            runtime_status: None,
            plugin_id: None,
            http_origin: None,
            http_url: None,
            server_info: None,
            tools: HashMap::new(),
            resources: Vec::new(),
            resource_templates: Vec::new(),
            auth_status: McpAuthStatus::Unknown,
        }
    );
}

#[test]
fn mcp_server_status_updated_accepts_missing_thread_id_and_duration() {
    let notification: McpServerStatusUpdatedNotification = serde_json::from_value(json!({
        "name": "optional_broken",
        "status": "failed",
        "error": "handshake failed",
    }))
    .expect("notification without threadId should deserialize");

    let expected = McpServerStatusUpdatedNotification {
        thread_id: None,
        name: "optional_broken".to_string(),
        environment_id: None,
        status: McpServerStartupState::Failed,
        duration_ms: None,
        error: Some("handshake failed".to_string()),
        failure_reason: None,
    };
    assert_eq!(notification, expected);
    assert_eq!(
        serde_json::to_value(notification).expect("notification should serialize"),
        json!({
            "threadId": null,
            "name": "optional_broken",
            "environmentId": null,
            "status": "failed",
            "durationMs": null,
            "error": "handshake failed",
            "failureReason": null,
        })
    );
}

#[test]
fn mcp_server_status_updated_serializes_failure_reason_and_duration() {
    let notification =
        ServerNotification::McpServerStatusUpdated(McpServerStatusUpdatedNotification {
            thread_id: Some("thread-1".to_string()),
            name: "expired-oauth".to_string(),
            environment_id: Some("remote".to_string()),
            status: McpServerStartupState::Failed,
            duration_ms: Some(482),
            error: Some("OAuth credentials expired".to_string()),
            failure_reason: Some(McpServerStartupFailureReason::ReauthenticationRequired),
        });

    assert_eq!(
        serde_json::to_value(notification).expect("notification should serialize"),
        json!({
            "method": "mcpServer/startupStatus/updated",
            "params": {
                "threadId": "thread-1",
                "name": "expired-oauth",
                "environmentId": "remote",
                "status": "failed",
                "durationMs": 482,
                "error": "OAuth credentials expired",
                "failureReason": "reauthenticationRequired",
            },
        })
    );
}

#[test]
fn mcp_server_status_serializes_absent_server_info_metadata_as_null() {
    let response = ListMcpServerStatusResponse {
        data: vec![McpServerStatus {
            environment_id: None,
            tool_list_meta: None,
            server_capabilities: None,
            tools_error: None,
            name: "initialized".to_string(),
            runtime_status: None,
            plugin_id: Some("lookup@test".to_string()),
            http_origin: None,
            http_url: None,
            server_info: Some(McpServerInfo {
                name: "lookup-server".to_string(),
                title: None,
                version: "1.0.0".to_string(),
                description: None,
                icons: None,
                website_url: None,
            }),
            tools: HashMap::new(),
            resources: Vec::new(),
            resource_templates: Vec::new(),
            auth_status: McpAuthStatus::Unsupported,
        }],
        next_cursor: None,
    };

    assert_eq!(
        serde_json::to_value(response).expect("response should serialize"),
        json!({
            "data": [{
                "name": "initialized",
                "environmentId": null,
                "runtimeStatus": null,
                "pluginId": "lookup@test",
                "httpOrigin": null,
                "httpUrl": null,
                "serverCapabilities": null,
                "toolListMeta": null,
                "serverInfo": {
                    "name": "lookup-server",
                    "title": null,
                    "version": "1.0.0",
                    "description": null,
                    "icons": null,
                    "websiteUrl": null,
                },
                "tools": {},
                "toolsError": null,
                "resources": [],
                "resourceTemplates": [],
                "authStatus": "unsupported",
            }],
            "nextCursor": null,
        })
    );
}

#[test]
fn sandbox_policy_round_trips_workspace_write_access() {
    let directory = tempfile::tempdir().expect("tempdir");
    let root = AbsolutePathBuf::from_absolute_path(directory.path()).expect("absolute root");
    std::fs::create_dir(root.join(".git")).expect("git metadata");
    let v2_policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![root.clone().into(), root.clone().into()],
        network_access: true,
        exclude_tmpdir_env_var: false,
        exclude_slash_tmp: false,
    };

    let core_policy = v2_policy.try_to_core().unwrap();
    assert_eq!(
        core_policy,
        codex_protocol::protocol::SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![root.clone(), root],
            network_access: true,
            exclude_tmpdir_env_var: false,
            exclude_slash_tmp: false,
        }
    );

    let profile = codex_protocol::models::PermissionProfile::from_legacy_sandbox_policy_template(
        &core_policy,
    );
    assert!(
        !profile
            .file_system_sandbox_policy()
            .entries
            .iter()
            .any(|entry| {
                entry.access == codex_protocol::permissions::FileSystemAccessMode::Read
                    && matches!(
                        entry.path,
                        codex_protocol::permissions::FileSystemPath::Path { .. }
                    )
            })
    );

    assert_eq!(
        SandboxPolicy::from(
            profile
                .to_legacy_sandbox_policy_template()
                .expect("portable legacy template")
        ),
        v2_policy,
    );

    let back_to_v2 = SandboxPolicy::from(core_policy);
    assert_eq!(back_to_v2, v2_policy);
}

#[test]
fn sandbox_policy_template_preserves_foreign_writable_roots() {
    let root = if cfg!(windows) { "/extra" } else { r"C:\extra" };
    let policy: SandboxPolicy = serde_json::from_value(json!({
        "type": "workspaceWrite",
        "writableRoots": [root],
    }))
    .expect("workspace-write policy");
    let root = PathUri::try_from(LegacyAppPathString::from_string(root)).expect("foreign root");
    let file_system = policy
        .permission_profile_template()
        .expect("permission profile template")
        .file_system_sandbox_policy();
    assert!(file_system.entries.iter().any(|entry| {
        entry.access.can_write()
            && matches!(&entry.path, codex_protocol::permissions::FileSystemPath::Path { path } if path == &root)
    }));
}

#[test]
fn sandbox_policy_rejects_home_relative_writable_roots_for_enforcement() {
    let policy: SandboxPolicy = serde_json::from_value(json!({
        "type": "workspaceWrite",
        "writableRoots": ["~/extra"],
    }))
    .expect("workspace-write policy");
    let home = std::env::current_dir().expect("current directory");
    let result =
        codex_utils_absolute_path::AbsolutePathBufGuard::with_home_directory(&home, || {
            policy.try_to_core()
        });
    assert_eq!(
        result.expect_err("writable roots must be absolute").kind(),
        std::io::ErrorKind::InvalidInput
    );
}

#[test]
fn sandbox_policy_deserializes_legacy_read_only_full_access_field() {
    let policy = serde_json::from_value::<SandboxPolicy>(json!({
        "type": "readOnly",
        "access": {
            "type": "fullAccess"
        },
        "networkAccess": true
    }))
    .expect("read-only policy should ignore legacy fullAccess field");
    assert_eq!(
        policy,
        SandboxPolicy::ReadOnly {
            network_access: true
        }
    );
}

#[test]
fn sandbox_policy_deserializes_legacy_workspace_write_full_access_field() {
    let writable_root = absolute_path("/workspace");
    let policy = serde_json::from_value::<SandboxPolicy>(json!({
        "type": "workspaceWrite",
        "writableRoots": [writable_root],
        "readOnlyAccess": {
            "type": "fullAccess"
        },
        "networkAccess": true,
        "excludeTmpdirEnvVar": true,
        "excludeSlashTmp": true
    }))
    .expect("workspace-write policy should ignore legacy fullAccess field");
    assert_eq!(
        policy,
        SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![absolute_path("/workspace").into()],
            network_access: true,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
        }
    );
}

#[test]
fn sandbox_policy_rejects_legacy_read_only_restricted_access_field() {
    let err = serde_json::from_value::<SandboxPolicy>(json!({
        "type": "readOnly",
        "access": {
            "type": "restricted",
            "includePlatformDefaults": false,
            "readableRoots": []
        }
    }))
    .expect_err("read-only policy should reject removed restricted access field");
    assert!(err.to_string().contains("readOnly.access"));
}

#[test]
fn sandbox_policy_rejects_legacy_workspace_write_restricted_read_access_field() {
    let err = serde_json::from_value::<SandboxPolicy>(json!({
        "type": "workspaceWrite",
        "writableRoots": [],
        "readOnlyAccess": {
            "type": "restricted",
            "includePlatformDefaults": false,
            "readableRoots": []
        },
        "networkAccess": false,
        "excludeTmpdirEnvVar": false,
        "excludeSlashTmp": false
    }))
    .expect_err("workspace-write policy should reject removed restricted readOnlyAccess field");
    assert!(err.to_string().contains("workspaceWrite.readOnlyAccess"));
}

#[test]
fn automatic_approval_review_deserializes_aborted_status() {
    let review: GuardianApprovalReview = serde_json::from_value(json!({
        "status": "aborted",
        "riskLevel": null,
        "userAuthorization": null,
        "rationale": null
    }))
    .expect("aborted automatic review should deserialize");
    assert_eq!(
        review,
        GuardianApprovalReview {
            status: GuardianApprovalReviewStatus::Aborted,
            risk_level: None,
            user_authorization: None,
            rationale: None,
        }
    );
}

#[test]
fn guardian_approval_review_action_round_trips_foreign_command_path() {
    let value = json!({
        "type": "command",
        "source": "shell",
        "command": r"Remove-Item C:\workspace\example.sqlite",
        "cwd": r"C:\workspace",
    });
    let action: GuardianApprovalReviewAction =
        serde_json::from_value(value.clone()).expect("guardian review action");

    assert_eq!(
        action,
        GuardianApprovalReviewAction::Command {
            source: GuardianCommandSource::Shell,
            command: r"Remove-Item C:\workspace\example.sqlite".to_string(),
            cwd: LegacyAppPathString::from_string(r"C:\workspace"),
        }
    );
    assert_eq!(
        serde_json::to_value(&action).expect("serialize guardian review action"),
        value
    );
}

#[test]
fn guardian_stdin_review_action_round_trips_native_and_foreign_paths() {
    for (cwd_uri, cwd_native) in [
        ("file:///home/alice/repo", "/home/alice/repo"),
        (
            "file:///C:/Users/Alice%20Smith/repo",
            r"C:\Users\Alice Smith\repo",
        ),
        ("file://server/share/repo", r"\\server\share\repo"),
    ] {
        let core_action = CoreGuardianAssessmentAction::WriteStdin {
            approval_id: "stdin-approval".into(),
            process_id: "42".into(),
            stdin: "yes\n".into(),
            cwd: PathUri::parse(cwd_uri).expect("valid cwd URI"),
        };
        let action = GuardianApprovalReviewAction::from(core_action.clone());
        let value = json!({
            "type": "writeStdin",
            "approvalId": "stdin-approval",
            "processId": "42",
            "stdin": "yes\n",
            "cwd": cwd_native,
        });

        assert_eq!(
            serde_json::to_value(&action).expect("serialize stdin review action"),
            value,
        );
        let deserialized: GuardianApprovalReviewAction =
            serde_json::from_value(value).expect("deserialize stdin review action");
        assert_eq!(deserialized, action);
        assert_eq!(
            CoreGuardianAssessmentAction::try_from(deserialized)
                .expect("convert stdin review action"),
            core_action,
        );
    }
}

#[test]
fn network_requirements_deserializes_legacy_fields() {
    let requirements: NetworkRequirements = serde_json::from_value(json!({
        "allowedDomains": ["api.openai.com"],
        "deniedDomains": ["blocked.example.com"],
        "allowUnixSockets": ["/tmp/proxy.sock"]
    }))
    .expect("legacy network requirements should deserialize");

    assert_eq!(
        requirements,
        NetworkRequirements {
            enabled: None,
            http_port: None,
            socks_port: None,
            allow_upstream_proxy: None,
            dangerously_allow_non_loopback_proxy: None,
            dangerously_allow_all_unix_sockets: None,
            domains: None,
            review_domains: None,
            managed_allowed_domains_only: None,
            allowed_domains: Some(vec!["api.openai.com".to_string()]),
            denied_domains: Some(vec!["blocked.example.com".to_string()]),
            unix_sockets: None,
            allow_unix_sockets: Some(vec!["/tmp/proxy.sock".to_string()]),
            allow_local_binding: None,
        }
    );
}

#[test]
fn network_requirements_serializes_canonical_and_legacy_fields() {
    let requirements = NetworkRequirements {
        enabled: Some(true),
        http_port: Some(8080),
        socks_port: Some(1080),
        allow_upstream_proxy: Some(false),
        dangerously_allow_non_loopback_proxy: Some(false),
        dangerously_allow_all_unix_sockets: Some(true),
        domains: Some(BTreeMap::from([
            ("api.openai.com".to_string(), NetworkDomainPermission::Allow),
            (
                "blocked.example.com".to_string(),
                NetworkDomainPermission::Deny,
            ),
        ])),
        review_domains: Some(vec!["api.openai.com".to_string()]),
        managed_allowed_domains_only: Some(true),
        allowed_domains: Some(vec!["api.openai.com".to_string()]),
        denied_domains: Some(vec!["blocked.example.com".to_string()]),
        unix_sockets: Some(BTreeMap::from([
            (
                "/tmp/proxy.sock".to_string(),
                NetworkUnixSocketPermission::Allow,
            ),
            (
                "/tmp/ignored.sock".to_string(),
                NetworkUnixSocketPermission::Deny,
            ),
        ])),
        allow_unix_sockets: Some(vec!["/tmp/proxy.sock".to_string()]),
        allow_local_binding: Some(true),
    };

    assert_eq!(
        serde_json::to_value(requirements).expect("network requirements should serialize"),
        json!({
            "enabled": true,
            "httpPort": 8080,
            "socksPort": 1080,
            "allowUpstreamProxy": false,
            "dangerouslyAllowNonLoopbackProxy": false,
            "dangerouslyAllowAllUnixSockets": true,
            "domains": {
                "api.openai.com": "allow",
                "blocked.example.com": "deny"
            },
            "reviewDomains": ["api.openai.com"],
            "managedAllowedDomainsOnly": true,
            "allowedDomains": ["api.openai.com"],
            "deniedDomains": ["blocked.example.com"],
            "unixSockets": {
                "/tmp/ignored.sock": "deny",
                "/tmp/proxy.sock": "allow"
            },
            "allowUnixSockets": ["/tmp/proxy.sock"],
            "allowLocalBinding": true
        })
    );
}

#[test]
fn audio_references_round_trip_through_core_and_json() {
    for wire in [
        json!({"type": "audio", "url": "data:audio/wav;base64,AAA"}),
        json!({"type": "audio", "fileId": "file_audio"}),
    ] {
        let input: UserInput = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(UserInput::from(input.into_core())).unwrap(),
            wire
        );
    }
    let old_input: UserInput = serde_json::from_value(
        json!({"type": "audio", "fileId": "file_audio", "durationMs": 1_000}),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(UserInput::from(old_input.into_core())).unwrap(),
        json!({"type": "audio", "fileId": "file_audio"})
    );
}

#[test]
fn answer_moderation_preserves_the_display_instruction() {
    for display in [
        JsonValue::Null,
        json!({"version":1, "mode":"show", "trustedContacts":"check",
            "annotation":{"kind":"wellbeingHelpline", "subject":"prompt"}}),
        json!({"version":1, "mode":"hide", "replacement":{"kind":"wellbeingPromptHelpline"}}),
        json!({"version":1, "mode":"block", "reason":{"kind":"protection","protectionType":"omnimod"}}),
        json!({"version":1, "mode":"block", "reason":{"kind":"cyber","trustedAccess":false}}),
    ] {
        let mut stored = json!({"moderated": !display.is_null(), "display": display});
        let mut with_extra_fields = stored.clone();
        if let Some(object) = with_extra_fields["display"].as_object_mut() {
            object.insert("additionalV1Field".into(), json!(true));
        }
        let core = serde_json::from_value::<codex_protocol::items::AgentMessageModeration>(
            with_extra_fields,
        )
        .unwrap();
        stored["promptWellbeingResults"] = JsonValue::Null;
        assert_eq!(
            serde_json::to_value(AgentMessageModeration::from(core)).unwrap(),
            stored
        );
    }
}

#[test]
fn prompt_wellbeing_results_round_trip_with_or_without_display() {
    for display in [
        json!({"version": 1, "mode": "show", "trustedContacts": "check"}),
        JsonValue::Null,
    ] {
        let stored = json!({
            "moderated": true,
            "display": display,
            "promptWellbeingResults": [{"inputItemId":"msg_input_1","labels":[],"scores":{"U-S4":0.1}}]
        });
        let core: codex_protocol::items::AgentMessageModeration =
            serde_json::from_value(stored.clone()).unwrap();
        let decision: AgentMessageModeration =
            serde_json::from_value(serde_json::to_value(core).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(decision).unwrap(), stored);
    }
}

#[test]
fn agent_message_without_a_saved_cwd_preserves_its_workspace_roots() {
    let message: ThreadItemPayload = serde_json::from_value(json!({
        "type": "agentMessage", "id": "previous", "text": "Older reply",
        "fileEnvironment": {"environmentId": "remote", "workspaceRoots": ["/repo"]}
    }))
    .unwrap();
    let ThreadItemPayload::AgentMessage {
        file_environment, ..
    } = message
    else {
        panic!("expected an assistant message");
    };
    assert_eq!(
        file_environment,
        Some(MessageFileEnvironment {
            environment_id: String::from("remote"),
            cwd: None,
            workspace_roots: vec![LegacyAppPathString::from_string("/repo")],
        })
    );
}

#[test]
fn core_turn_item_into_thread_item_converts_supported_variants() {
    let user_item = TurnItem::UserMessage(UserMessageItem {
        id: "user-1".to_string(),
        client_id: Some("client-message-1".to_string()),
        content: vec![
            CoreUserInput::Text {
                text: "hello".to_string(),
                text_elements: Vec::new(),
            },
            CoreUserInput::Image {
                image: CoreImageReference::Inline {
                    image_url: Arc::from("https://example.com/image.png"),
                },
                detail: Some(ImageDetail::Original),
            },
            CoreUserInput::LocalImage {
                path: PathBuf::from("local/image.png"),
                detail: Some(ImageDetail::Original),
            },
            CoreUserInput::Audio {
                audio: AudioReference::Inline {
                    audio_url: "data:audio/wav;base64,AAA".to_string(),
                },
            },
            CoreUserInput::Audio {
                audio: AudioReference::File {
                    file_id: "file_audio".into(),
                },
            },
            CoreUserInput::LocalAudio {
                path: PathBuf::from("local/audio.mp3"),
            },
            CoreUserInput::Skill {
                name: "skill-creator".to_string(),
                path: PathBuf::from("/repo/.codex/skills/skill-creator/SKILL.md"),
            },
            CoreUserInput::Mention {
                name: "Demo App".to_string(),
                path: "app://demo-app".to_string(),
            },
        ],
    });

    assert_eq!(
        ThreadItemPayload::from(user_item),
        ThreadItemPayload::UserMessage {
            id: "user-1".to_string(),
            client_id: Some("client-message-1".to_string()),
            content: vec![
                UserInput::Text {
                    text: "hello".to_string(),
                    text_elements: Vec::new(),
                },
                UserInput::Image {
                    image: ImageReference::Inline {
                        url: Arc::from("https://example.com/image.png"),
                    },
                    detail: Some(ImageDetail::Original),
                },
                UserInput::LocalImage {
                    path: PathBuf::from("local/image.png"),
                    detail: Some(ImageDetail::Original),
                },
                UserInput::Audio {
                    audio: crate::AudioReference::Inline {
                        url: "data:audio/wav;base64,AAA".to_string()
                    }
                },
                UserInput::Audio {
                    audio: crate::AudioReference::File {
                        file_id: "file_audio".into(),
                    }
                },
                UserInput::LocalAudio {
                    path: PathBuf::from("local/audio.mp3"),
                },
                UserInput::Skill {
                    name: "skill-creator".to_string(),
                    path: PathBuf::from("/repo/.codex/skills/skill-creator/SKILL.md"),
                },
                UserInput::Mention {
                    name: "Demo App".to_string(),
                    path: "app://demo-app".to_string(),
                },
            ],
        }
    );

    let agent_item = TurnItem::AgentMessage(AgentMessageItem {
        moderation: None,
        id: "agent-1".to_string(),
        content: vec![
            AgentMessageContent::Text {
                text: "Hello ".to_string(),
            },
            AgentMessageContent::Text {
                text: "world".to_string(),
            },
        ],
        phase: None,
        memory_citation: None,
        delivery: None,
        questions: None,
        file_environment: None,
        content_format: None,
        rendering: None,
    });

    let agent_payload = ThreadItemPayload::from(agent_item);
    assert_eq!(
        serde_json::to_value(&agent_payload)
            .unwrap()
            .get("moderation"),
        Some(&serde_json::Value::Null),
    );
    assert_eq!(
        agent_payload,
        ThreadItemPayload::AgentMessage {
            moderation: None,
            id: "agent-1".to_string(),
            text: "Hello world".to_string(),
            phase: None,
            memory_citation: None,
            delivery: None,
            questions: None,
            file_environment: None,
            intelligent_ui: None,
        }
    );

    let agent_item_with_phase = TurnItem::AgentMessage(AgentMessageItem {
        moderation: Some(codex_protocol::items::AgentMessageModeration {
            prompt_wellbeing_results: None,
            moderated: true,
            display: None,
        }),
        id: "agent-2".to_string(),
        content: vec![AgentMessageContent::Text {
            text: "final".to_string(),
        }],
        phase: Some(MessagePhase::FinalAnswer),
        memory_citation: Some(CoreMemoryCitation {
            entries: vec![CoreMemoryCitationEntry {
                path: "MEMORY.md".to_string(),
                line_start: 1,
                line_end: 2,
                note: "summary".to_string(),
            }],
            rollout_ids: vec!["rollout-1".to_string()],
        }),
        delivery: None,
        questions: None,
        file_environment: None,
        content_format: None,
        rendering: None,
    });

    assert_eq!(
        ThreadItemPayload::from(agent_item_with_phase),
        ThreadItemPayload::AgentMessage {
            moderation: Some(AgentMessageModeration {
                prompt_wellbeing_results: None,
                moderated: true,
                display: None
            }),
            id: "agent-2".to_string(),
            text: "final".to_string(),
            phase: Some(MessagePhase::FinalAnswer),
            memory_citation: Some(MemoryCitation {
                entries: vec![MemoryCitationEntry {
                    path: "MEMORY.md".to_string(),
                    line_start: 1,
                    line_end: 2,
                    note: "summary".to_string(),
                }],
                thread_ids: vec!["rollout-1".to_string()],
            }),
            delivery: None,
            questions: None,
            file_environment: None,
            intelligent_ui: None,
        }
    );

    let async_item = ThreadItemPayload::from(TurnItem::AgentMessage(AgentMessageItem {
        moderation: None,
        id: "async-1".to_string(),
        content: vec![AgentMessageContent::Text {
            text: "Which?".to_string(),
        }],
        phase: Some(MessagePhase::FinalAnswer),
        memory_citation: None,
        delivery: Some(AgentMessageDelivery::Async),
        questions: Some(vec![AsyncUserInputQuestion {
            title: "Which?".to_string(),
            options: None,
        }]),
        file_environment: Some(MessageFileEnvironment {
            environment_id: String::from("desktop"),
            cwd: Some(LegacyAppPathString::from_string(r"C:\analysis\data")),
            workspace_roots: vec![LegacyAppPathString::from_string(r"C:\analysis")],
        }),
        content_format: None,
        rendering: None,
    }));
    let wire_item = serde_json::to_value(&async_item).unwrap();
    assert_eq!(
        wire_item,
        json!({
            "type": "agentMessage", "id": "async-1", "text": "Which?", "phase": "final_answer",
            "moderation": null,
            "memoryCitation": null, "delivery": "async", "questions": [{"title": "Which?", "options": null}],
            "fileEnvironment": {
                "environmentId": "desktop",
                "cwd": r"C:\analysis\data",
                "workspaceRoots": [r"C:\analysis"]
            }
        })
    );
    assert_eq!(
        serde_json::from_value::<ThreadItemPayload>(wire_item).unwrap(),
        async_item
    );
    let old_item: ThreadItemPayload = serde_json::from_value(json!({
        "type": "agentMessage", "id": "old-1", "text": "An old message"
    }))
    .unwrap();
    assert!(matches!(
        old_item,
        ThreadItemPayload::AgentMessage {
            questions: None,
            file_environment: None,
            ..
        }
    ));

    let reasoning_item = TurnItem::Reasoning(ReasoningItem {
        id: "reasoning-1".to_string(),
        summary_text: vec!["line one".to_string(), "line two".to_string()],
        raw_content: vec![],
    });

    assert_eq!(
        ThreadItemPayload::from(reasoning_item),
        ThreadItemPayload::Reasoning {
            id: "reasoning-1".to_string(),
            summary: vec!["line one".to_string(), "line two".to_string()],
            content: vec![],
        }
    );

    let command_item = TurnItem::CommandExecution(CommandExecutionItem {
        model_context: None,
        sandbox_type: None,
        executor_environment_id: Some("launch-environment".to_string()),
        id: "exec-1".to_string(),
        plugin_id: Some("sample@openai-curated".to_string()),
        script_path: Some("scripts/run.py".to_string()),
        process_id: Some("pid-1".to_string()),
        command: vec![
            "git".to_string(),
            "-c".to_string(),
            "http.extraHeader=Authorization: Bearer example_synthetic_bearer_token_123456"
                .to_string(),
            "-c".to_string(),
            "http.extraHeader=X-Trace:example".to_string(),
            "push".to_string(),
        ],
        cwd: PathUri::from_abs_path(&test_path_buf("/tmp").abs()),
        parsed_cmd: vec![codex_protocol::parse_command::ParsedCommand::Unknown {
            cmd: "git -c 'http.extraHeader=Authorization: Bearer example_synthetic_bearer_token_123456' -c http.extraHeader=X-Trace:example push"
                .to_string(),
        }],
        source: CoreExecCommandSource::Agent,
        interaction_input: None,
        status: CoreCommandExecutionStatus::Completed,
        aggregated_output: Some("done\n".to_string()),
        exit_code: Some(0),
        duration: Some(Duration::from_millis(5)),
    });

    let wire = serde_json::to_string(&command_item).expect("serialize core command");
    assert!(!wire.contains("launch-environment"));
    let command = ThreadItemPayload::from(command_item);
    let wire = serde_json::to_string(&command).expect("serialize app-server command");
    assert!(!wire.contains("launch-environment"));
    assert_eq!(
        command,
        ThreadItemPayload::CommandExecution {
            model_context: None,
            sandbox_type: None,
            executor_environment_id: Some("launch-environment".to_string()),
            id: "exec-1".to_string(),
            plugin_id: Some("sample@openai-curated".to_string()),
            script_path: Some("scripts/run.py".to_string()),
            command: "git -c 'http.extraHeader=Authorization: Bearer [REDACTED_SECRET]' -c 'http.extraHeader=X-Trace:example' push"
                .to_string(),
            cwd: LegacyAppPathString::from_abs_path(&test_path_buf("/tmp").abs()),
            process_id: Some("pid-1".to_string()),
            source: CommandExecutionSource::Agent,
            status: CommandExecutionStatus::Completed,
            command_actions: vec![CommandAction::Unknown {
                command: "git -c 'http.extraHeader=Authorization: Bearer [REDACTED_SECRET]' -c http.extraHeader=X-Trace:example push"
                    .to_string(),
            }],
            aggregated_output: Some("done\n".to_string()),
            exit_code: Some(0),
            duration_ms: Some(5),
        }
    );

    let dynamic_tool_call_item = TurnItem::DynamicToolCall(DynamicToolCallItem {
        id: "dynamic-1".to_string(),
        namespace: Some("apps".to_string()),
        tool: "lookup".to_string(),
        arguments: json!({"id": "123"}),
        status: CoreDynamicToolCallStatus::Completed,
        content_items: Some(vec![
            codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputText {
                text: "ok".to_string(),
            },
            codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputImage {
                image_url: Arc::from("data:image/png;base64,AAA"),
            },
            codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem::InputAudio {
                audio_url: "data:audio/wav;base64,YXVkaW8=".to_string(),
            },
        ]),
        success: Some(true),
        error: None,
        duration: Some(Duration::from_millis(5)),
    });

    assert_eq!(
        ThreadItemPayload::from(dynamic_tool_call_item),
        ThreadItemPayload::DynamicToolCall {
            id: "dynamic-1".to_string(),
            namespace: Some("apps".to_string()),
            tool: "lookup".to_string(),
            arguments: json!({"id": "123"}),
            status: DynamicToolCallStatus::Completed,
            content_items: Some(vec![
                DynamicToolCallOutputContentItem::InputText {
                    text: "ok".to_string(),
                },
                DynamicToolCallOutputContentItem::InputImage {
                    image_url: Arc::from("data:image/png;base64,AAA"),
                },
                DynamicToolCallOutputContentItem::InputAudio {
                    audio_url: "data:audio/wav;base64,YXVkaW8=".to_string(),
                },
            ]),
            success: Some(true),
            duration_ms: Some(5),
        }
    );

    let sender_thread_id = codex_protocol::ThreadId::default();
    let receiver_thread_id = codex_protocol::ThreadId::default();
    let collab_item = TurnItem::CollabAgentToolCall(CollabAgentToolCallItem {
        id: "collab-1".to_string(),
        tool: CoreCollabAgentTool::SendInput,
        status: CoreCollabAgentToolCallStatus::Completed,
        sender_thread_id,
        receiver_thread_ids: vec![receiver_thread_id],
        receiver_agents: Vec::new(),
        prompt: Some("continue".to_string()),
        model: None,
        reasoning_effort: None,
        agents_states: [(receiver_thread_id, CoreAgentStatus::Completed(None))]
            .into_iter()
            .collect(),
    });

    assert_eq!(
        ThreadItemPayload::from(collab_item),
        ThreadItemPayload::CollabAgentToolCall {
            id: "collab-1".to_string(),
            tool: CollabAgentTool::SendInput,
            status: CollabAgentToolCallStatus::Completed,
            sender_thread_id: sender_thread_id.to_string(),
            receiver_thread_ids: vec![receiver_thread_id.to_string()],
            prompt: Some("continue".to_string()),
            model: None,
            reasoning_effort: None,
            agents_states: [(
                receiver_thread_id.to_string(),
                CollabAgentState {
                    status: CollabAgentStatus::Completed,
                    message: None,
                },
            )]
            .into_iter()
            .collect(),
        }
    );

    let sub_agent_activity_item = TurnItem::SubAgentActivity(SubAgentActivityItem {
        model: Some("gpt-5".into()),
        reasoning_effort: Some(ReasoningEffort::High),
        id: "activity-1".to_string(),
        kind: CoreSubAgentActivityKind::Started,
        agent_thread_id: receiver_thread_id,
        agent_path: codex_protocol::AgentPath::root()
            .join("worker")
            .expect("worker path"),
    });

    assert_eq!(
        ThreadItemPayload::from(sub_agent_activity_item),
        ThreadItemPayload::SubAgentActivity {
            model: Some("gpt-5".into()),
            reasoning_effort: Some(ReasoningEffort::High),
            id: "activity-1".to_string(),
            kind: SubAgentActivityKind::Started,
            agent_thread_id: receiver_thread_id.to_string(),
            agent_path: "/root/worker".to_string(),
        }
    );

    let old_activity: SubAgentActivityItem = serde_json::from_value(json!({
        "id": "old-activity",
        "kind": "started",
        "agent_thread_id": receiver_thread_id,
        "agent_path": "/root/worker",
    }))
    .unwrap();
    let old_wire_activity: ThreadItemPayload = serde_json::from_value(json!({
        "type": "subAgentActivity",
        "id": "old-activity",
        "kind": "started",
        "agentThreadId": receiver_thread_id,
        "agentPath": "/root/worker",
    }))
    .unwrap();
    assert_eq!(
        ThreadItemPayload::from(TurnItem::SubAgentActivity(old_activity)),
        old_wire_activity
    );

    let search_item = TurnItem::WebSearch(CoreWebSearchItem {
        id: "search-1".to_string(),
        query: "docs".to_string(),
        action: CoreWebSearchAction::Search {
            query: Some("docs".to_string()),
            queries: None,
        },
        results: Some(vec![serde_json::json!({
            "type": "text_result",
            "ref_id": "turn0search0",
            "url": "https://example.com/docs",
        })]),
    });

    let expected_search_item = WebSearchItem {
        id: "search-1".to_string(),
        query: "docs".to_string(),
        action: Some(WebSearchAction::Search {
            query: Some("docs".to_string()),
            queries: None,
        }),
        results: Some(vec![serde_json::json!({
            "type": "text_result",
            "ref_id": "turn0search0",
            "url": "https://example.com/docs",
        })]),
    };

    assert_eq!(
        ThreadItemPayload::from(search_item),
        ThreadItemPayload::WebSearch(expected_search_item.clone())
    );
    assert_eq!(
        ThreadItemPayload::from(TurnItem::Extension(
            codex_extension_items::ExtensionItem::WebSearch(expected_search_item.clone()),
        )),
        ThreadItemPayload::WebSearch(expected_search_item)
    );

    let image_view_item = TurnItem::ImageView(ImageViewItem {
        environment_id: None,
        id: "view-image-1".to_string(),
        path: PathUri::from_abs_path(&test_path_buf("/tmp/view-image.png").abs()),
    });

    assert_eq!(
        ThreadItemPayload::from(image_view_item),
        ThreadItemPayload::ImageView {
            path_uri: None,
            id: "view-image-1".to_string(),
            path: LegacyAppPathString::from_abs_path(&test_path_buf("/tmp/view-image.png").abs()),
        }
    );

    let file_change_item = TurnItem::FileChange(FileChangeItem {
        environment_cwd: None,
        id: "patch-1".to_string(),
        changes: [(
            "README.md".into(),
            codex_protocol::protocol::FileChange::Add {
                content: "hello\n".to_string(),
            },
        )]
        .into_iter()
        .collect(),
        status: Some(codex_protocol::protocol::PatchApplyStatus::Completed),
        auto_approved: None,
        stdout: Some("Done!".to_string()),
        stderr: Some(String::new()),
    });

    assert_eq!(
        ThreadItemPayload::from(file_change_item),
        ThreadItemPayload::FileChange {
            id: "patch-1".to_string(),
            changes: vec![FileUpdateChange {
                path_uri: None,
                path: "README.md".to_string(),
                kind: PatchChangeKind::Add,
                diff: "hello\n".to_string(),
            }],
            status: PatchApplyStatus::Completed,
        }
    );

    let mcp_tool_call_item = TurnItem::McpToolCall(McpToolCallItem {
        id: "mcp-1".to_string(),
        server: "server".to_string(),
        environment_id: Some("remote".to_string()),
        tool: "tool".to_string(),
        arguments: json!({"arg": "value"}),
        connector_id: Some("calendar".to_string()),
        mcp_app_resource_uri: Some("app://connector".to_string()),
        mcp_app_ui: None,
        link_id: Some("link_calendar".to_string()),
        app_name: Some("Calendar".to_string()),
        action_name: Some("create_event".to_string()),
        plugin_id: Some("sample@test".to_string()),
        read_only_hint: Some(true),
        status: CoreMcpToolCallStatus::InProgress,
        result: None,
        error: None,
        duration: None,
    });

    assert_eq!(
        ThreadItemPayload::from(mcp_tool_call_item),
        ThreadItemPayload::McpToolCall {
            id: "mcp-1".to_string(),
            server: "server".to_string(),
            environment_id: Some("remote".to_string()),
            tool: "tool".to_string(),
            status: McpToolCallStatus::InProgress,
            arguments: json!({"arg": "value"}),
            app_context: Some(McpToolCallAppContext {
                connector_id: "calendar".to_string(),
                link_id: Some("link_calendar".to_string()),
                resource_uri: Some("app://connector".to_string()),
                app_name: Some("Calendar".to_string()),
                action_name: Some("create_event".to_string()),
            }),
            mcp_app_resource_uri: Some("app://connector".to_string()),
            mcp_app_ui: None,
            plugin_id: Some("sample@test".to_string()),
            read_only_hint: Some(true),
            result: None,
            error: None,
            duration_ms: None,
        }
    );

    let completed_mcp_tool_call_item = TurnItem::McpToolCall(McpToolCallItem {
        id: "mcp-2".to_string(),
        server: "server".to_string(),
        environment_id: None,
        tool: "tool".to_string(),
        arguments: JsonValue::Null,
        connector_id: None,
        mcp_app_resource_uri: None,
        mcp_app_ui: None,
        link_id: None,
        app_name: None,
        action_name: None,
        plugin_id: None,
        read_only_hint: Some(false),
        status: CoreMcpToolCallStatus::Completed,
        result: Some(CallToolResult {
            content: vec![json!({"type": "text", "text": "ok"})],
            structured_content: Some(json!({"ok": true})),
            is_error: Some(false),
            meta: Some(json!({"trace": "1"})),
        }),
        error: None,
        duration: Some(Duration::from_millis(42)),
    });

    assert_eq!(
        ThreadItemPayload::from(completed_mcp_tool_call_item),
        ThreadItemPayload::McpToolCall {
            id: "mcp-2".to_string(),
            server: "server".to_string(),
            environment_id: None,
            tool: "tool".to_string(),
            status: McpToolCallStatus::Completed,
            arguments: JsonValue::Null,
            app_context: None,
            mcp_app_resource_uri: None,
            mcp_app_ui: None,
            plugin_id: None,
            read_only_hint: Some(false),
            result: Some(Box::new(McpToolCallResult {
                content: vec![json!({"type": "text", "text": "ok"})],
                structured_content: Some(json!({"ok": true})),
                meta: Some(json!({"trace": "1"})),
            })),
            error: None,
            duration_ms: Some(42),
        }
    );
}

#[test]
fn unsupported_answer_display_leaves_the_answer_restricted() {
    for display in [
        json!({"version": 2, "mode": "show", "trustedContacts": "skip"}),
        json!({"version": 1, "mode": "unknown"}),
    ] {
        let parsed: AgentMessageModeration =
            serde_json::from_value(json!({"moderated": false, "display": display})).unwrap();
        assert!(parsed.moderated);
        assert!(parsed.display.is_none());
    }
}

#[test]
fn mcp_tool_call_app_context_serializes_connector_id() {
    let item = ThreadItemPayload::McpToolCall {
        id: "mcp-1".to_string(),
        server: "codex_apps".to_string(),
        environment_id: None,
        tool: "calendar.create_event".to_string(),
        status: McpToolCallStatus::InProgress,
        arguments: json!({}),
        app_context: Some(McpToolCallAppContext {
            connector_id: "calendar".to_string(),
            link_id: Some("link_calendar".to_string()),
            resource_uri: Some("app://connector".to_string()),
            app_name: Some("Calendar".to_string()),
            action_name: Some("create_event".to_string()),
        }),
        mcp_app_resource_uri: Some("app://connector".to_string()),
        mcp_app_ui: None,
        plugin_id: None,
        read_only_hint: Some(false),
        result: None,
        error: None,
        duration_ms: None,
    };

    assert_eq!(
        serde_json::to_value(item).expect("MCP tool call should serialize"),
        json!({
            "type": "mcpToolCall",
            "id": "mcp-1",
            "server": "codex_apps",
            "environmentId": null,
            "tool": "calendar.create_event",
            "status": "inProgress",
            "arguments": {},
            "appContext": {
                "connectorId": "calendar",
                "linkId": "link_calendar",
                "resourceUri": "app://connector",
                "appName": "Calendar",
                "actionName": "create_event",
            },
            "mcpAppResourceUri": "app://connector",
            "mcpAppUi": null,
            "pluginId": null,
            "readOnlyHint": false,
            "result": null,
            "error": null,
            "durationMs": null,
        })
    );
}

#[test]
fn mcp_tool_call_app_context_serializes_missing_mixed_version_fields_as_null() {
    assert_eq!(
        serde_json::to_value(McpToolCallAppContext {
            connector_id: "calendar".to_string(),
            link_id: None,
            resource_uri: None,
            app_name: None,
            action_name: None,
        })
        .expect("MCP tool call app context should serialize"),
        json!({
            "connectorId": "calendar",
            "linkId": null,
            "resourceUri": null,
            "appName": null,
            "actionName": null,
        })
    );
}

/// Keeps the existing URL form stable while exposing file-backed images as `fileId`.
#[test]
fn user_input_image_references_round_trip_with_stable_wire_shapes() {
    let cases = [
        (
            UserInput::Image {
                image: ImageReference::Inline {
                    url: Arc::from("data:image/png;base64,AAA"),
                },
                detail: Some(ImageDetail::High),
            },
            json!({
                "type": "image",
                "url": "data:image/png;base64,AAA",
                "detail": "high",
            }),
        ),
        (
            UserInput::Image {
                image: ImageReference::File {
                    file_id: "file_123".to_string(),
                },
                detail: Some(ImageDetail::Original),
            },
            json!({
                "type": "image",
                "fileId": "file_123",
                "detail": "original",
            }),
        ),
    ];

    for (input, wire_value) in cases {
        assert_eq!(
            serde_json::to_value(&input).expect("user input should serialize"),
            wire_value,
        );
        assert_eq!(
            serde_json::from_value::<UserInput>(wire_value).expect("user input should deserialize"),
            input,
        );
    }
}

/// Preserves durable file identity in both directions at the Core boundary.
#[test]
fn file_image_user_input_converts_both_directions() {
    let app_server_input = UserInput::Image {
        image: ImageReference::File {
            file_id: "file_123".to_string(),
        },
        detail: Some(ImageDetail::High),
    };
    let core_input = CoreUserInput::Image {
        image: CoreImageReference::File {
            file_id: "file_123".to_string(),
        },
        detail: Some(ImageDetail::High),
    };

    assert_eq!(app_server_input.clone().into_core(), core_input);
    assert_eq!(UserInput::from(core_input), app_server_input);
}

#[test]
fn user_input_into_core_preserves_media_fields() {
    assert_eq!(
        UserInput::Image {
            image: ImageReference::Inline {
                url: Arc::from("https://example.com/image.png"),
            },
            detail: Some(ImageDetail::Original),
        }
        .into_core(),
        CoreUserInput::Image {
            image: CoreImageReference::Inline {
                image_url: Arc::from("https://example.com/image.png"),
            },
            detail: Some(ImageDetail::Original),
        }
    );

    assert_eq!(
        UserInput::LocalImage {
            path: PathBuf::from("local/image.png"),
            detail: Some(ImageDetail::Original),
        }
        .into_core(),
        CoreUserInput::LocalImage {
            path: PathBuf::from("local/image.png"),
            detail: Some(ImageDetail::Original),
        }
    );

    assert_eq!(
        UserInput::Audio {
            audio: crate::AudioReference::Inline {
                url: "data:audio/wav;base64,AAA".to_string()
            }
        }
        .into_core(),
        CoreUserInput::Audio {
            audio: AudioReference::Inline {
                audio_url: "data:audio/wav;base64,AAA".to_string()
            }
        }
    );

    assert_eq!(
        UserInput::LocalAudio {
            path: PathBuf::from("local/audio.mp3"),
        }
        .into_core(),
        CoreUserInput::LocalAudio {
            path: PathBuf::from("local/audio.mp3"),
        }
    );
}

#[test]
fn hook_handler_metadata_only_exposes_async_for_commands() {
    assert_eq!(
        serde_json::to_value(HookHandlerMetadata::Command {
            command: "echo hello".to_string(),
            r#async: true,
        })
        .unwrap(),
        json!({
            "handlerType": "command",
            "command": "echo hello",
            "async": true,
        }),
    );
    assert_eq!(
        serde_json::from_value::<HookHandlerMetadata>(json!({
            "handlerType": "command",
            "command": "echo hello",
        }))
        .unwrap(),
        HookHandlerMetadata::Command {
            command: "echo hello".to_string(),
            r#async: false,
        },
    );
    assert_eq!(
        serde_json::to_value(HookHandlerMetadata::McpTool {
            server: "security".to_string(),
            tool: "scan".to_string(),
        })
        .unwrap(),
        json!({
            "handlerType": "mcpTool",
            "server": "security",
            "tool": "scan",
        }),
    );
}

#[test]
fn skills_list_params_serialization_uses_force_reload() {
    assert_eq!(
        serde_json::to_value(SkillsListParams {
            cwds: Vec::new(),
            force_reload: false,
        })
        .unwrap(),
        json!({}),
    );

    assert_eq!(
        serde_json::to_value(SkillsListParams {
            cwds: vec![PathBuf::from("/repo")],
            force_reload: true,
        })
        .unwrap(),
        json!({
            "cwds": ["/repo"],
            "forceReload": true,
        }),
    );
}

#[test]
fn skills_extra_roots_set_params_serialization_uses_extra_roots() {
    assert_eq!(
        serde_json::to_value(SkillsExtraRootsSetParams {
            extra_roots: vec![absolute_path("tmp/skills")],
        })
        .unwrap(),
        json!({
            "extraRoots": [absolute_path_string("tmp/skills")],
        }),
    );
}

#[test]
fn skills_extra_roots_set_params_rejects_relative_roots() {
    let result = serde_json::from_value::<SkillsExtraRootsSetParams>(json!({
        "extraRoots": ["relative/path"],
    }));
    assert!(result.is_err());
}

#[test]
fn plugin_source_serializes_local_git_npm_and_remote_variants() {
    let local_path = if cfg!(windows) {
        r"C:\plugins\linear"
    } else {
        "/plugins/linear"
    };
    let local_path = AbsolutePathBuf::try_from(PathBuf::from(local_path)).unwrap();
    let local_path_json = local_path.as_path().display().to_string();

    assert_eq!(
        serde_json::to_value(PluginSource::Local { path: local_path }).unwrap(),
        json!({
            "type": "local",
            "path": local_path_json,
        }),
    );

    assert_eq!(
        serde_json::to_value(PluginSource::Git {
            url: "https://github.com/openai/example.git".to_string(),
            path: Some("plugins/example".to_string()),
            ref_name: Some("main".to_string()),
            sha: Some("abc123".to_string()),
        })
        .unwrap(),
        json!({
            "type": "git",
            "url": "https://github.com/openai/example.git",
            "path": "plugins/example",
            "refName": "main",
            "sha": "abc123",
        }),
    );

    assert_eq!(
        serde_json::to_value(PluginSource::Npm {
            package: "@acme/plugin".to_string(),
            version: Some("^1.2.0".to_string()),
            registry: Some("https://npm.example.com".to_string()),
        })
        .unwrap(),
        json!({
            "type": "npm",
            "package": "@acme/plugin",
            "version": "^1.2.0",
            "registry": "https://npm.example.com",
        }),
    );

    assert_eq!(
        serde_json::to_value(PluginSource::Remote).unwrap(),
        json!({
            "type": "remote",
        }),
    );
}

#[test]
fn marketplace_add_params_serialization_uses_optional_ref_name_and_sparse_paths() {
    assert_eq!(
        serde_json::to_value(MarketplaceAddParams {
            source: "owner/repo".to_string(),
            ref_name: None,
            sparse_paths: None,
        })
        .unwrap(),
        json!({
            "source": "owner/repo",
            "refName": null,
            "sparsePaths": null,
        }),
    );

    assert_eq!(
        serde_json::to_value(MarketplaceAddParams {
            source: "owner/repo".to_string(),
            ref_name: Some("main".to_string()),
            sparse_paths: Some(vec!["plugins/foo".to_string()]),
        })
        .unwrap(),
        json!({
            "source": "owner/repo",
            "refName": "main",
            "sparsePaths": ["plugins/foo"],
        }),
    );
}

#[test]
fn marketplace_upgrade_params_serialization_uses_optional_marketplace_name() {
    assert_eq!(
        serde_json::to_value(MarketplaceUpgradeParams {
            marketplace_name: None,
        })
        .unwrap(),
        json!({
            "marketplaceName": null,
        }),
    );

    assert_eq!(
        serde_json::from_value::<MarketplaceUpgradeParams>(json!({})).unwrap(),
        MarketplaceUpgradeParams {
            marketplace_name: None,
        },
    );

    assert_eq!(
        serde_json::to_value(MarketplaceUpgradeParams {
            marketplace_name: Some("debug".to_string()),
        })
        .unwrap(),
        json!({
            "marketplaceName": "debug",
        }),
    );
}

#[test]
fn plugin_marketplace_entry_serializes_remote_only_path_as_null() {
    assert_eq!(
        serde_json::to_value(PluginMarketplaceEntry {
            name: "openai-curated-remote".to_string(),
            path: None,
            interface: None,
            plugins: Vec::new(),
        })
        .unwrap(),
        json!({
            "name": "openai-curated-remote",
            "path": null,
            "interface": null,
            "plugins": [],
        }),
    );
}

#[test]
fn plugin_interface_serializes_local_paths_and_remote_urls_separately() {
    let composer_icon = if cfg!(windows) {
        r"C:\plugins\linear\icon.png"
    } else {
        "/plugins/linear/icon.png"
    };
    let composer_icon = AbsolutePathBuf::try_from(PathBuf::from(composer_icon)).unwrap();
    let composer_icon_json = composer_icon.as_path().display().to_string();
    let logo_dark = if cfg!(windows) {
        r"C:\plugins\linear\logo-dark.png"
    } else {
        "/plugins/linear/logo-dark.png"
    };
    let logo_dark = AbsolutePathBuf::try_from(PathBuf::from(logo_dark)).unwrap();
    let logo_dark_json = logo_dark.as_path().display().to_string();

    let interface = PluginInterface {
        display_name: Some("Linear".to_string()),
        short_description: None,
        long_description: None,
        developer_name: None,
        category: Some("Productivity".to_string()),
        capabilities: Vec::new(),
        website_url: None,
        privacy_policy_url: None,
        terms_of_service_url: None,
        default_prompt: None,
        brand_color: None,
        composer_icon: Some(composer_icon),
        composer_icon_url: Some("https://example.com/linear/icon.png".to_string()),
        logo: None,
        logo_dark: Some(logo_dark),
        logo_url: Some("https://example.com/linear/logo.png".to_string()),
        logo_url_dark: Some("https://example.com/linear/logo-dark.png".to_string()),
        screenshots: Vec::new(),
        screenshot_urls: vec!["https://example.com/linear/screenshot.png".to_string()],
    };

    assert_eq!(
        serde_json::to_value(interface).unwrap(),
        json!({
            "displayName": "Linear",
            "shortDescription": null,
            "longDescription": null,
            "developerName": null,
            "category": "Productivity",
            "capabilities": [],
            "websiteUrl": null,
            "privacyPolicyUrl": null,
            "termsOfServiceUrl": null,
            "defaultPrompt": null,
            "brandColor": null,
            "composerIcon": composer_icon_json,
            "composerIconUrl": "https://example.com/linear/icon.png",
            "logo": null,
            "logoDark": logo_dark_json,
            "logoUrl": "https://example.com/linear/logo.png",
            "logoUrlDark": "https://example.com/linear/logo-dark.png",
            "screenshots": [],
            "screenshotUrls": ["https://example.com/linear/screenshot.png"],
        }),
    );
}

#[test]
fn plugin_list_params_ignore_removed_force_remote_sync_field() {
    assert_eq!(
        serde_json::from_value::<PluginListParams>(json!({
            "cwds": null,
            "forceRemoteSync": true,
        }))
        .unwrap(),
        PluginListParams {
            cwds: None,
            marketplace_kinds: None,
            force_refetch: false,
        },
    );
}

#[test]
fn plugin_list_params_deserializes_force_refetch() {
    assert_eq!(
        serde_json::from_value::<PluginListParams>(json!({
            "forceRefetch": true,
        }))
        .unwrap(),
        PluginListParams {
            cwds: None,
            marketplace_kinds: None,
            force_refetch: true,
        },
    );
}

#[test]
fn plugin_list_params_serializes_marketplace_kind_filter() {
    assert_eq!(
        serde_json::to_value(PluginListParams {
            cwds: None,
            marketplace_kinds: Some(vec![
                PluginListMarketplaceKind::Local,
                PluginListMarketplaceKind::Vertical,
                PluginListMarketplaceKind::WorkspaceDirectory,
                PluginListMarketplaceKind::SharedWithMe,
                PluginListMarketplaceKind::CreatedByMeRemote,
            ]),
            force_refetch: false,
        })
        .unwrap(),
        json!({
            "cwds": null,
            "marketplaceKinds": [
                "local",
                "vertical",
                "workspace-directory",
                "shared-with-me",
                "created-by-me-remote",
            ],
        }),
    );
}

#[test]
fn plugin_installed_params_serializes_install_suggestion_names() {
    assert_eq!(
        serde_json::to_value(PluginInstalledParams {
            cwds: None,
            install_suggestion_plugin_names: Some(vec![
                "computer-use".to_string(),
                "chrome".to_string(),
            ]),
        })
        .unwrap(),
        json!({
            "cwds": null,
            "installSuggestionPluginNames": [
                "computer-use",
                "chrome",
            ],
        }),
    );
}

#[test]
fn plugin_read_params_serialization_uses_install_source_fields() {
    let marketplace_path = if cfg!(windows) {
        r"C:\plugins\marketplace.json"
    } else {
        "/plugins/marketplace.json"
    };
    let marketplace_path = AbsolutePathBuf::try_from(PathBuf::from(marketplace_path)).unwrap();
    let marketplace_path_json = marketplace_path.as_path().display().to_string();
    assert_eq!(
        serde_json::to_value(PluginReadParams {
            marketplace_path: Some(marketplace_path.clone()),
            remote_marketplace_name: None,
            plugin_name: "gmail".to_string(),
        })
        .unwrap(),
        json!({
            "marketplacePath": marketplace_path_json,
            "remoteMarketplaceName": null,
            "pluginName": "gmail",
        }),
    );

    assert_eq!(
        serde_json::from_value::<PluginReadParams>(json!({
            "marketplacePath": marketplace_path_json,
            "pluginName": "gmail",
            "forceRemoteSync": true,
        }))
        .unwrap(),
        PluginReadParams {
            marketplace_path: Some(marketplace_path),
            remote_marketplace_name: None,
            plugin_name: "gmail".to_string(),
        },
    );

    assert_eq!(
        serde_json::from_value::<PluginReadParams>(json!({
            "remoteMarketplaceName": "openai-curated-remote",
            "pluginName": "gmail",
        }))
        .unwrap(),
        PluginReadParams {
            marketplace_path: None,
            remote_marketplace_name: Some("openai-curated-remote".to_string()),
            plugin_name: "gmail".to_string(),
        },
    );
}

#[test]
fn plugin_install_params_serialization_omits_force_remote_sync() {
    let marketplace_path = if cfg!(windows) {
        r"C:\plugins\marketplace.json"
    } else {
        "/plugins/marketplace.json"
    };
    let marketplace_path = AbsolutePathBuf::try_from(PathBuf::from(marketplace_path)).unwrap();
    let marketplace_path_json = marketplace_path.as_path().display().to_string();
    assert_eq!(
        serde_json::to_value(PluginInstallParams {
            marketplace_path: Some(marketplace_path.clone()),
            remote_marketplace_name: None,
            install_attempt_id: Some("94c79f7b-cceb-4415-9a3e-b51b2f718d43".to_string()),
            plugin_name: "gmail".to_string(),
        })
        .unwrap(),
        json!({
            "marketplacePath": marketplace_path_json,
            "remoteMarketplaceName": null,
            "installAttemptId": "94c79f7b-cceb-4415-9a3e-b51b2f718d43",
            "pluginName": "gmail",
        }),
    );

    assert_eq!(
        serde_json::from_value::<PluginInstallParams>(json!({
            "marketplacePath": marketplace_path_json,
            "pluginName": "gmail",
            "forceRemoteSync": true,
        }))
        .unwrap(),
        PluginInstallParams {
            marketplace_path: Some(marketplace_path),
            remote_marketplace_name: None,
            install_attempt_id: None,
            plugin_name: "gmail".to_string(),
        },
    );

    assert_eq!(
        serde_json::from_value::<PluginInstallParams>(json!({
            "remoteMarketplaceName": "openai-curated-remote",
            "pluginName": "gmail",
            "forceRemoteSync": true,
        }))
        .unwrap(),
        PluginInstallParams {
            marketplace_path: None,
            remote_marketplace_name: Some("openai-curated-remote".to_string()),
            install_attempt_id: None,
            plugin_name: "gmail".to_string(),
        },
    );
}

#[test]
fn plugin_skill_read_params_serialization_uses_remote_plugin_id() {
    assert_eq!(
        serde_json::to_value(PluginSkillReadParams {
            remote_marketplace_name: "openai-curated-remote".to_string(),
            remote_plugin_id: "plugins~Plugin_00000000000000000000000000000000".to_string(),
            skill_name: "plan-work".to_string(),
        })
        .unwrap(),
        json!({
            "remoteMarketplaceName": "openai-curated-remote",
            "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
            "skillName": "plan-work",
        }),
    );
}

#[test]
fn plugin_share_params_and_response_serialization_use_camel_case_fields() {
    let plugin_path = if cfg!(windows) {
        r"C:\plugins\gmail"
    } else {
        "/plugins/gmail"
    };
    let plugin_path = AbsolutePathBuf::try_from(PathBuf::from(plugin_path)).unwrap();
    let plugin_path_json = plugin_path.as_path().display().to_string();

    assert_eq!(
        serde_json::to_value(PluginShareSaveParams {
            plugin_path: plugin_path.clone(),
            remote_plugin_id: None,
            discoverability: None,
            share_targets: None,
        })
        .unwrap(),
        json!({
            "pluginPath": plugin_path_json,
            "remotePluginId": null,
            "discoverability": null,
            "shareTargets": null,
        }),
    );

    assert_eq!(
        serde_json::to_value(PluginShareSaveParams {
            plugin_path,
            remote_plugin_id: Some("plugins~Plugin_00000000000000000000000000000000".to_string(),),
            discoverability: Some(PluginShareDiscoverability::Private),
            share_targets: Some(vec![
                PluginShareTarget {
                    principal_type: PluginSharePrincipalType::User,
                    principal_id: "user-1".to_string(),
                    role: PluginShareTargetRole::Reader,
                },
                PluginShareTarget {
                    principal_type: PluginSharePrincipalType::Group,
                    principal_id: "group-1".to_string(),
                    role: PluginShareTargetRole::Reader,
                },
            ]),
        })
        .unwrap(),
        json!({
            "pluginPath": plugin_path_json,
            "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
            "discoverability": "PRIVATE",
            "shareTargets": [
                {
                    "principalType": "user",
                    "principalId": "user-1",
                    "role": "reader",
                },
                {
                    "principalType": "group",
                    "principalId": "group-1",
                    "role": "reader",
                },
            ],
        }),
    );

    assert_eq!(
        serde_json::to_value(PluginShareSaveResponse {
            remote_plugin_id: "plugins~Plugin_00000000000000000000000000000000".to_string(),
            share_url: String::new(),
            can_publish_to_workspace: Some(true),
        })
        .unwrap(),
        json!({
            "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
            "shareUrl": "",
            "canPublishToWorkspace": true,
        }),
    );

    assert_eq!(
        serde_json::to_value(PluginShareUpdateTargetsParams {
            remote_plugin_id: "plugins~Plugin_00000000000000000000000000000000".to_string(),
            discoverability: PluginShareUpdateDiscoverability::Unlisted,
            share_targets: vec![PluginShareTarget {
                principal_type: PluginSharePrincipalType::Group,
                principal_id: "group-1".to_string(),
                role: PluginShareTargetRole::Editor,
            }],
        })
        .unwrap(),
        json!({
            "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
            "discoverability": "UNLISTED",
            "shareTargets": [{
                "principalType": "group",
                "principalId": "group-1",
                "role": "editor",
            }],
        }),
    );

    assert_eq!(
        serde_json::to_value(PluginShareUpdateTargetsResponse {
            principals: vec![PluginSharePrincipal {
                principal_type: PluginSharePrincipalType::User,
                principal_id: "user-1".to_string(),
                role: PluginSharePrincipalRole::Owner,
                name: "Gavin".to_string(),
            }],
            discoverability: PluginShareDiscoverability::Unlisted,
        })
        .unwrap(),
        json!({
            "principals": [{
                "principalType": "user",
                "principalId": "user-1",
                "role": "owner",
                "name": "Gavin",
            }],
            "discoverability": "UNLISTED",
        }),
    );

    assert_eq!(
        serde_json::from_value::<PluginShareListParams>(json!({})).unwrap(),
        PluginShareListParams {},
    );

    assert_eq!(
        serde_json::to_value(PluginShareCheckoutParams {
            remote_plugin_id: "plugins~Plugin_00000000000000000000000000000000".to_string(),
        })
        .unwrap(),
        json!({
            "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
        }),
    );

    let plugin_path = if cfg!(windows) {
        r"C:\Users\me\plugins\gmail"
    } else {
        "/Users/me/plugins/gmail"
    };
    let plugin_path = AbsolutePathBuf::try_from(PathBuf::from(plugin_path)).unwrap();
    let plugin_path_json = plugin_path.as_path().display().to_string();
    let marketplace_path = if cfg!(windows) {
        r"C:\Users\me\.agents\plugins\marketplace.json"
    } else {
        "/Users/me/.agents/plugins/marketplace.json"
    };
    let marketplace_path = AbsolutePathBuf::try_from(PathBuf::from(marketplace_path)).unwrap();
    let marketplace_path_json = marketplace_path.as_path().display().to_string();
    assert_eq!(
        serde_json::to_value(PluginShareCheckoutResponse {
            remote_plugin_id: "plugins~Plugin_00000000000000000000000000000000".to_string(),
            plugin_id: "gmail@codex-curated".to_string(),
            plugin_name: "gmail".to_string(),
            plugin_path,
            marketplace_name: "codex-curated".to_string(),
            marketplace_path,
            remote_version: Some("1.2.3".to_string()),
        })
        .unwrap(),
        json!({
            "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
            "pluginId": "gmail@codex-curated",
            "pluginName": "gmail",
            "pluginPath": plugin_path_json,
            "marketplaceName": "codex-curated",
            "marketplacePath": marketplace_path_json,
            "remoteVersion": "1.2.3",
        }),
    );

    assert_eq!(
        serde_json::to_value(PluginShareDeleteParams {
            remote_plugin_id: "plugins~Plugin_00000000000000000000000000000000".to_string(),
        })
        .unwrap(),
        json!({
            "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
        }),
    );
}

#[test]
fn plugin_share_list_response_serializes_share_items() {
    assert_eq!(
        serde_json::to_value(PluginShareListResponse {
            data: vec![PluginShareListItem {
                plugin: PluginSummary {
                    id: "gmail@openai-curated-remote".to_string(),
                    remote_plugin_id: Some(
                        "plugins~Plugin_00000000000000000000000000000000".to_string(),
                    ),
                    version: None,
                    local_version: None,
                    installed_path: None,
                    name: "gmail".to_string(),
                    share_context: None,
                    source: PluginSource::Remote,
                    installed: false,
                    installed_at: None,
                    enabled: false,
                    install_policy: PluginInstallPolicy::Available,
                    install_policy_source: Some(PluginInstallPolicySource::WorkspaceSetting),
                    must_show_installation_interstitial: None,
                    auth_policy: PluginAuthPolicy::OnUse,
                    availability: PluginAvailability::Available,
                    disabled_reason: None,
                    eligible_plan_types: None,
                    interface: None,
                    keywords: Vec::new(),
                },
                local_plugin_path: None,
            }],
        })
        .unwrap(),
        json!({
            "data": [{
                "plugin": {
                    "id": "gmail@openai-curated-remote",
                    "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
                    "version": null,
                    "localVersion": null,
                    "installedPath": null,
                    "name": "gmail",
                    "shareContext": null,
                    "source": { "type": "remote" },
                    "installed": false,
                    "installedAt": null,
                    "enabled": false,
                    "installPolicy": "AVAILABLE",
                    "installPolicySource": "WORKSPACE_SETTING",
                    "mustShowInstallationInterstitial": null,
                    "authPolicy": "ON_USE",
                    "availability": "AVAILABLE",
                    "disabledReason": null,
                    "eligiblePlanTypes": null,
                    "interface": null,
                    "keywords": [],
                },
                "localPluginPath": null,
            }],
        }),
    );
}

#[test]
fn plugin_summary_defaults_missing_availability_to_available() {
    let summary: PluginSummary = serde_json::from_value(json!({
        "id": "plugins~Plugin_00000000000000000000000000000000",
        "name": "gmail",
        "source": { "type": "remote" },
        "installed": false,
        "enabled": false,
        "installPolicy": "AVAILABLE",
        "authPolicy": "ON_USE",
        "interface": null,
    }))
    .unwrap();

    assert_eq!(summary.availability, PluginAvailability::Available);
    assert_eq!(summary.installed_at, None);
    assert_eq!(summary.local_version, None);
    assert_eq!(summary.installed_path, None);
    assert_eq!(summary.share_context, None);
    assert_eq!(summary.must_show_installation_interstitial, None);
    assert_eq!(summary.disabled_reason, None);
    assert_eq!(summary.eligible_plan_types, None);
}

#[test]
fn plugin_summary_round_trips_server_paths_and_plan_eligibility_metadata() {
    let value = json!({
        "id": "gmail@openai-curated-remote",
        "remotePluginId": "plugins~Plugin_00000000000000000000000000000000",
        "version": null,
        "localVersion": "1.0.0",
        "installedPath": r"C:\plugins\gmail\1.0.0",
        "name": "gmail",
        "shareContext": null,
        "source": { "type": "remote" },
        "installed": true,
        "installedAt": null,
        "enabled": false,
        "installPolicy": "NOT_AVAILABLE",
        "installPolicySource": null,
        "mustShowInstallationInterstitial": null,
        "authPolicy": "ON_USE",
        "availability": "DISABLED_BY_ADMIN",
        "disabledReason": "plan_not_eligible",
        "eligiblePlanTypes": ["plus", "pro", "enterprise_cbp_automation"],
        "interface": null,
        "keywords": [],
    });
    let summary: PluginSummary =
        serde_json::from_value(value.clone()).expect("plan metadata should deserialize");

    assert_eq!(
        summary.disabled_reason,
        Some(PluginDisabledReason::PlanNotEligible)
    );
    assert_eq!(
        serde_json::to_value(summary).expect("plan metadata should serialize"),
        value
    );
}

#[test]
fn plugin_availability_deserializes_enabled_alias() {
    let availability: PluginAvailability = serde_json::from_value(json!("ENABLED")).unwrap();

    assert_eq!(availability, PluginAvailability::Available);
    assert_eq!(
        serde_json::to_value(availability).unwrap(),
        json!("AVAILABLE")
    );
}

#[test]
fn plugin_uninstall_params_serialization_omits_force_remote_sync() {
    assert_eq!(
        serde_json::to_value(PluginUninstallParams {
            plugin_id: "gmail@openai-curated".to_string(),
        })
        .unwrap(),
        json!({
            "pluginId": "gmail@openai-curated",
        }),
    );

    assert_eq!(
        serde_json::from_value::<PluginUninstallParams>(json!({
            "pluginId": "gmail@openai-curated",
            "forceRemoteSync": true,
        }))
        .unwrap(),
        PluginUninstallParams {
            plugin_id: "gmail@openai-curated".to_string(),
        },
    );

    assert_eq!(
        serde_json::to_value(PluginUninstallParams {
            plugin_id: "plugins~Plugin_gmail".to_string(),
        })
        .unwrap(),
        json!({
            "pluginId": "plugins~Plugin_gmail",
        }),
    );

    assert_eq!(
        serde_json::from_value::<PluginUninstallParams>(json!({
            "pluginId": "plugins~Plugin_gmail",
            "forceRemoteSync": true,
        }))
        .unwrap(),
        PluginUninstallParams {
            plugin_id: "plugins~Plugin_gmail".to_string(),
        },
    );
}

#[test]
fn marketplace_remove_response_serializes_nullable_installed_root() {
    let installed_root = if cfg!(windows) {
        r"C:\marketplaces\debug"
    } else {
        "/tmp/marketplaces/debug"
    };
    let installed_root = AbsolutePathBuf::try_from(PathBuf::from(installed_root)).unwrap();
    let installed_root_json = installed_root.as_path().display().to_string();
    assert_eq!(
        serde_json::to_value(MarketplaceRemoveResponse {
            marketplace_name: "debug".to_string(),
            installed_root: Some(installed_root),
        })
        .unwrap(),
        json!({
            "marketplaceName": "debug",
            "installedRoot": installed_root_json,
        }),
    );

    assert_eq!(
        serde_json::to_value(MarketplaceRemoveResponse {
            marketplace_name: "debug".to_string(),
            installed_root: None,
        })
        .unwrap(),
        json!({
            "marketplaceName": "debug",
            "installedRoot": null,
        }),
    );
}

#[test]
fn marketplace_upgrade_response_serializes_camel_case_fields() {
    let upgraded_root = if cfg!(windows) {
        r"C:\marketplaces\debug"
    } else {
        "/tmp/marketplaces/debug"
    };
    let upgraded_root = AbsolutePathBuf::try_from(PathBuf::from(upgraded_root)).unwrap();
    let upgraded_root_json = upgraded_root.as_path().display().to_string();

    assert_eq!(
        serde_json::to_value(MarketplaceUpgradeResponse {
            selected_marketplaces: vec!["debug".to_string()],
            upgraded_roots: vec![upgraded_root],
            errors: vec![MarketplaceUpgradeErrorInfo {
                marketplace_name: "broken".to_string(),
                message: "failed to clone".to_string(),
            }],
        })
        .unwrap(),
        json!({
            "selectedMarketplaces": ["debug"],
            "upgradedRoots": [upgraded_root_json],
            "errors": [{
                "marketplaceName": "broken",
                "message": "failed to clone",
            }],
        }),
    );
}

#[test]
fn codex_error_info_serializes_http_status_code_in_camel_case() {
    let value = CodexErrorInfo::ResponseTooManyFailedAttempts {
        http_status_code: Some(401),
    };

    assert_eq!(
        serde_json::to_value(value).unwrap(),
        json!({
            "responseTooManyFailedAttempts": {
                "httpStatusCode": 401
            }
        })
    );
}

#[test]
fn core_error_info_converts_to_camel_case() {
    for (core, expected) in [
        (
            CoreCodexErrorInfo::ApiKeySpendLimitExceeded,
            json!("apiKeySpendLimitExceeded"),
        ),
        (
            CoreCodexErrorInfo::ProjectSpendLimitExceeded,
            json!("projectSpendLimitExceeded"),
        ),
        (
            CoreCodexErrorInfo::OrganizationSpendLimitExceeded,
            json!("organizationSpendLimitExceeded"),
        ),
        (
            CoreCodexErrorInfo::GatewaySpendLimitExceeded,
            json!("gatewaySpendLimitExceeded"),
        ),
        (
            CoreCodexErrorInfo::UsageLimitExceeded,
            json!("usageLimitExceeded"),
        ),
        (
            CoreCodexErrorInfo::PolicyCapacityUnavailable,
            json!("policyCapacityUnavailable"),
        ),
        (CoreCodexErrorInfo::CyberPolicy, json!("cyberPolicy")),
        (
            CoreCodexErrorInfo::InferenceHookDenied,
            json!("inferenceHookDenied"),
        ),
        (CoreCodexErrorInfo::BioPolicy, json!("bioPolicy")),
        (CoreCodexErrorInfo::InvalidPrompt, json!("other")),
        (
            CoreCodexErrorInfo::FlexUnavailable,
            json!("flexUnavailable"),
        ),
        (
            CoreCodexErrorInfo::RateLimitExceeded,
            json!("rateLimitExceeded"),
        ),
    ] {
        let converted = CodexErrorInfo::from(core);
        assert_eq!(serde_json::to_value(&converted).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<CodexErrorInfo>(expected).unwrap(),
            converted
        );
    }
}

/// The catchall must keep the existing `other` string stable in both directions.
#[test]
fn codex_error_info_other_round_trips_as_string() {
    assert_eq!(
        serde_json::to_value(CodexErrorInfo::Other).unwrap(),
        json!("other")
    );
    assert_eq!(
        serde_json::from_value::<CodexErrorInfo>(json!("other")).unwrap(),
        CodexErrorInfo::Other
    );
}

/// Future unit variants must not prevent older clients from handling errors.
#[test]
fn codex_error_info_deserializes_unknown_string_as_other() {
    assert_eq!(
        serde_json::from_value::<CodexErrorInfo>(json!("futureError")).unwrap(),
        CodexErrorInfo::Other
    );
}

/// Future structured variants must fall back without retaining their unknown payload.
#[test]
fn codex_error_info_deserializes_unknown_object_as_other() {
    assert_eq!(
        serde_json::from_value::<CodexErrorInfo>(json!({
            "futureError": {
                "detail": "unknown",
                "retryAfterSeconds": 30,
            }
        }))
        .unwrap(),
        CodexErrorInfo::Other
    );
}

/// The catchall must not replace known structured variants with `Other`.
#[test]
fn codex_error_info_deserializes_known_object_without_falling_back() {
    assert_eq!(
        serde_json::from_value::<CodexErrorInfo>(json!({
            "httpConnectionFailed": {
                "httpStatusCode": 503,
            }
        }))
        .unwrap(),
        CodexErrorInfo::HttpConnectionFailed {
            http_status_code: Some(503),
        }
    );
}

/// Only the two supported error wire shapes may reach the catchall.
#[test]
fn codex_error_info_rejects_unsupported_wire_shapes() {
    for value in [json!(null), json!(true), json!(42), json!([])] {
        assert!(serde_json::from_value::<CodexErrorInfo>(value).is_err());
    }
}

#[test]
fn codex_error_info_serializes_active_turn_not_steerable_turn_kind_in_camel_case() {
    let value = CodexErrorInfo::ActiveTurnNotSteerable {
        turn_kind: NonSteerableTurnKind::Review,
    };

    assert_eq!(
        serde_json::to_value(value).unwrap(),
        json!({
            "activeTurnNotSteerable": {
                "turnKind": "review"
            }
        })
    );
}

#[test]
fn dynamic_tool_native_wire_round_trip() {
    let schema = serde_json::to_value(schemars::schema_for!(DynamicToolCallResult)).unwrap();
    for wire in [
        serde_json::json!({"success":true,"structuredContent":{"threads":[{"id":"🌿","text":"a\\n\\\"b"}]}}),
        serde_json::json!({"success":true,"structuredContent":[]}),
        serde_json::json!({"success":true,"structuredContent":{}}),
        serde_json::json!({"success":true,"structuredContent":null}),
        serde_json::json!({"success":false,"errorMessage":"History unavailable"}),
        serde_json::json!({"success":true,"contentItems":[]}),
    ] {
        let mut extended = wire.clone();
        extended["_meta"] = json!({"client": "extension"});
        let response: DynamicToolCallResult = serde_json::from_value(extended).unwrap();
        assert_eq!(serde_json::to_value(response).unwrap(), wire);
        let fields = wire.as_object().unwrap();
        assert!(
            schema["anyOf"].as_array().unwrap().iter().any(|variant| {
                let variant = match variant["$ref"].as_str() {
                    Some(reference) => schema
                        .pointer(reference.strip_prefix('#').unwrap())
                        .unwrap(),
                    None => variant,
                };
                let required = variant["required"].as_array().unwrap();
                required.len() == fields.len()
                    && required
                        .iter()
                        .all(|key| fields.contains_key(key.as_str().unwrap()))
            }),
            "schema must accept the fields in {wire}"
        );
    }
}

#[test]
fn dynamic_tool_wire_rejects_ambiguous_results_and_inconsistent_errors() {
    for wire in [
        json!({"success":true,"contentItems":[],"structuredContent":null}),
        json!({"success":true,"contentItems":[],"errorMessage":null}),
        json!({"success":false,"contentItems":null,"structuredContent":{}}),
        json!({"success":true,"_meta":{}}),
        json!({"success":true,"structuredContent":{},"errorMessage":"error"}),
        json!({"success":false,"contentItems":[],"errorMessage":"error"}),
        json!({"success":true,"errorMessage":"error"}),
    ] {
        assert!(
            serde_json::from_value::<DynamicToolCallResult>(wire.clone()).is_err(),
            "unexpectedly accepted {wire}"
        );
    }
}

#[test]
fn dynamic_tool_call_advertises_native_result_format() {
    let without_format = serde_json::json!({"threadId":"t","turnId":"u","callId":"c","namespace":null,"tool":"lookup","arguments":{}});
    let mut params: super::DynamicToolCallParams =
        serde_json::from_value(without_format.clone()).unwrap();
    assert_eq!(serde_json::to_value(&params).unwrap(), without_format);
    params.supported_result_format = Some(super::DynamicToolResultFormat::StructuredContent);
    let mut expected = without_format;
    expected["supportedResultFormat"] = serde_json::json!("structuredContent");
    assert_eq!(serde_json::to_value(params).unwrap(), expected);
}

#[test]
fn dynamic_tool_response_serializes_content_items() {
    let value = serde_json::to_value(DynamicToolCallResponse {
        content_items: vec![DynamicToolCallOutputContentItem::InputText {
            text: "dynamic-ok".to_string(),
        }],
        success: true,
    })
    .unwrap();

    assert_eq!(
        value,
        json!({
            "contentItems": [
                {
                    "type": "inputText",
                    "text": "dynamic-ok"
                }
            ],
            "success": true,
        })
    );
}

#[test]
fn dynamic_tool_response_serializes_text_image_and_audio_content_items() {
    let value = serde_json::to_value(DynamicToolCallResponse {
        content_items: vec![
            DynamicToolCallOutputContentItem::InputText {
                text: "dynamic-ok".to_string(),
            },
            DynamicToolCallOutputContentItem::InputImage {
                image_url: Arc::from("data:image/png;base64,AAA"),
            },
            DynamicToolCallOutputContentItem::InputAudio {
                audio_url: "data:audio/wav;base64,YXVkaW8=".to_string(),
            },
        ],
        success: true,
    })
    .unwrap();

    assert_eq!(
        value,
        json!({
            "contentItems": [
                {
                    "type": "inputText",
                    "text": "dynamic-ok"
                },
                {
                    "type": "inputImage",
                    "imageUrl": "data:image/png;base64,AAA"
                },
                {
                    "type": "inputAudio",
                    "audioUrl": "data:audio/wav;base64,YXVkaW8="
                }
            ],
            "success": true,
        })
    );
}

#[test]
fn thread_start_params_preserve_explicit_null_service_tier() {
    let params: ThreadStartParams =
        serde_json::from_value(json!({ "serviceTier": null })).expect("params should deserialize");
    assert_eq!(params.service_tier, Some(None));

    let serialized = serde_json::to_value(&params).expect("params should serialize");
    assert_eq!(
        serialized.get("serviceTier"),
        Some(&serde_json::Value::Null)
    );

    let serialized_without_override =
        serde_json::to_value(ThreadStartParams::default()).expect("params should serialize");
    assert_eq!(serialized_without_override.get("serviceTier"), None);
}

#[test]
fn thread_lifecycle_responses_default_missing_optional_fields() {
    let cwd = if cfg!(windows) {
        "/home/alice/repo"
    } else {
        r"D:\repo"
    };
    let response = json!({
        "thread": {
            "id": "thread-id",
            "sessionId": "thread-id",
            "forkedFromId": null,
            "preview": "",
            "ephemeral": false,
            "modelProvider": "openai",
            "createdAt": 1,
            "updatedAt": 1,
            "status": { "type": "idle" },
            "path": null,
            "cwd": cwd,
            "cliVersion": "0.0.0",
            "source": "exec",
            "agentNickname": null,
            "agentRole": null,
            "gitInfo": null,
            "name": null,
            "turns": []
        },
        "model": "gpt-5",
        "modelProvider": "openai",
        "serviceTier": null,
        "cwd": cwd,
        "approvalPolicy": "on-request",
        "approvalsReviewer": "user",
        "runtimeWorkspaceRoots": [cwd],
        "sandbox": { "type": "workspaceWrite", "writableRoots": [cwd] },
        "reasoningEffort": null
    });

    let start: ThreadStartResponse =
        serde_json::from_value(response.clone()).expect("thread/start response");
    let resume: ThreadResumeResponse =
        serde_json::from_value(response.clone()).expect("thread/resume response");
    let fork: ThreadForkResponse =
        serde_json::from_value(response.clone()).expect("thread/fork response");

    for encoded in [json!(start), json!(resume), json!(fork)] {
        assert_eq!(encoded["thread"]["cwd"], cwd);
        assert_eq!(encoded["cwd"], cwd);
        assert_eq!(encoded["runtimeWorkspaceRoots"], json!([cwd]));
        assert_eq!(encoded["sandbox"]["writableRoots"], json!([cwd]));
    }
    assert_eq!(start.instruction_sources, Vec::<LegacyAppPathString>::new());
    assert_eq!(start.thread.parent_thread_id, None);
    assert_eq!(start.thread.recency_at, None);
    assert_eq!(
        resume.instruction_sources,
        Vec::<LegacyAppPathString>::new()
    );
    assert_eq!(fork.instruction_sources, Vec::<LegacyAppPathString>::new());
    assert_eq!(start.active_permission_profile, None);
    assert_eq!(resume.active_permission_profile, None);
    assert_eq!(resume.initial_turns_page, None);
    assert_eq!(fork.active_permission_profile, None);
    assert_eq!(
        (
            start.multi_agent_mode,
            resume.multi_agent_mode,
            fork.multi_agent_mode,
        ),
        (
            MultiAgentMode::ExplicitRequestOnly,
            MultiAgentMode::ExplicitRequestOnly,
            MultiAgentMode::ExplicitRequestOnly,
        )
    );

    let foreign_source: LegacyAppPathString =
        serde_json::from_value(json!(r"C:\workspace\AGENTS.md")).expect("foreign source");
    let mut response_with_foreign_source = response;
    response_with_foreign_source["instructionSources"] = json!([foreign_source.as_str()]);
    let start: ThreadStartResponse = serde_json::from_value(response_with_foreign_source.clone())
        .expect("thread/start response with foreign source");
    let resume: ThreadResumeResponse = serde_json::from_value(response_with_foreign_source.clone())
        .expect("thread/resume response with foreign source");
    let fork: ThreadForkResponse = serde_json::from_value(response_with_foreign_source)
        .expect("thread/fork response with foreign source");
    assert_eq!(start.instruction_sources, vec![foreign_source.clone()]);
    assert_eq!(resume.instruction_sources, vec![foreign_source.clone()]);
    assert_eq!(fork.instruction_sources, vec![foreign_source]);
    let foreign_source_uri =
        PathUri::parse("file:///C:/workspace/AGENTS.md").expect("foreign source URI");
    assert_eq!(
        start.instruction_source_path_uris(),
        vec![foreign_source_uri.clone()]
    );
    assert_eq!(
        resume.instruction_source_path_uris(),
        vec![foreign_source_uri.clone()]
    );
    assert_eq!(
        fork.instruction_source_path_uris(),
        vec![foreign_source_uri]
    );
}

#[test]
fn thread_recency_sort_key_serializes_as_snake_case() {
    assert_eq!(
        serde_json::to_value(ThreadSortKey::RecencyAt).expect("sort key should serialize"),
        json!("recency_at")
    );
}

#[test]
fn turn_start_params_preserve_explicit_null_service_tier() {
    let params: TurnStartParams = serde_json::from_value(json!({
        "threadId": "thread_123",
        "input": [],
        "serviceTier": null
    }))
    .expect("params should deserialize");
    assert_eq!(params.service_tier, Some(None));

    let serialized = serde_json::to_value(&params).expect("params should serialize");
    assert_eq!(
        serialized.get("serviceTier"),
        Some(&serde_json::Value::Null)
    );

    let without_override = TurnStartParams {
        disabled_plugin_ids: None,
        thread_id: "thread_123".to_string(),
        client_user_message_id: None,
        input: vec![],
        turn_trigger: None,
        parent_turn_id: None,
        root_turn_id: None,
        tool_output: None,
        responsesapi_client_metadata: None,
        responsesapi_client_metadata_patch: None,
        additional_context: None,
        environments: None,
        cwd: None,
        runtime_workspace_roots: None,
        approval_policy: None,
        approvals_reviewer: None,
        sandbox_policy: None,
        permissions: None,
        model: None,
        service_tier: None,
        service_tier_for_turn: None,
        effort: None,
        summary: None,
        output_schema: None,
        collaboration_mode: None,
        multi_agent_mode: None,
        personality: None,
        cyber_access_program: None,
    };
    let serialized_without_override =
        serde_json::to_value(&without_override).expect("params should serialize");
    assert_eq!(serialized_without_override.get("serviceTier"), None);
}

#[test]
fn model_access_programs_preserve_availability_across_wire_formats() {
    use codex_protocol::openai_models::ModelAccessPrograms as CoreModelAccessPrograms;

    for (core_availability, app_server_availability, normalized_availability) in [
        (json!("available"), json!("available"), json!("available")),
        (
            json!("enrollment_required"),
            json!("enrollmentRequired"),
            json!("enrollmentRequired"),
        ),
        (
            json!("unavailable_for_model"),
            json!("unavailableForModel"),
            json!("unavailableForModel"),
        ),
        (json!("default"), json!("default"), json!("default")),
        (
            json!("future_status"),
            json!("futureStatus"),
            json!("default"),
        ),
    ] {
        let core: CoreModelAccessPrograms = serde_json::from_value(json!({
            "cyber": ["standard", "daybreak_blue", "daybreak_red"],
            "daybreak_availability": core_availability,
        }))
        .expect("catalog availability should deserialize");
        let app_server: ModelAccessPrograms = serde_json::from_value(json!({
            "cyber": ["standard", "daybreakBlue", "daybreakRed"],
            "daybreakAvailability": app_server_availability,
        }))
        .expect("app-server availability should deserialize");

        assert_eq!(ModelAccessPrograms::from(core.clone()), app_server);
        assert_eq!(CoreModelAccessPrograms::from(app_server.clone()), core);
        assert_eq!(
            serde_json::to_value(app_server).expect("model access programs should serialize"),
            json!({
                "cyber": ["standard", "daybreakBlue", "daybreakRed"],
                "daybreakAvailability": normalized_availability,
            }),
        );
    }

    let legacy_core: CoreModelAccessPrograms = serde_json::from_value(json!({
        "cyber": ["standard", "daybreak_blue"],
    }))
    .expect("old catalog metadata should deserialize");
    let legacy_app_server: ModelAccessPrograms = serde_json::from_value(json!({
        "cyber": ["standard", "daybreakBlue"],
    }))
    .expect("old app-server metadata should deserialize");
    assert_eq!(
        ModelAccessPrograms::from(legacy_core.clone()),
        legacy_app_server,
    );
    assert_eq!(
        CoreModelAccessPrograms::from(legacy_app_server.clone()),
        legacy_core
    );
    assert_eq!(
        serde_json::to_value(legacy_app_server).expect("legacy programs should serialize"),
        json!({
            "cyber": ["standard", "daybreakBlue"],
            "daybreakAvailability": "default",
        }),
    );
}

#[test]
fn turn_start_cyber_access_program_uses_separate_wire_formats() {
    for (app_server_value, core_value) in [
        ("standard", "standard"),
        ("daybreakBlue", "daybreak_blue"),
        ("daybreakRed", "daybreak_red"),
    ] {
        let params: TurnStartParams = serde_json::from_value(json!({
            "threadId": "thread_123",
            "input": [],
            "cyberAccessProgram": app_server_value,
        }))
        .expect("params should deserialize");
        let core_program: codex_protocol::turn_input::CyberAccessProgram = params
            .cyber_access_program
            .expect("explicit program")
            .into();

        assert_eq!(
            serde_json::to_value(params).expect("params should serialize")["cyberAccessProgram"],
            app_server_value,
        );
        assert_eq!(
            serde_json::to_value(core_program).expect("core program should serialize"),
            json!(core_value),
        );
    }
}

#[test]
fn turn_start_params_round_trip_multi_agent_mode() {
    let params: TurnStartParams = serde_json::from_value(json!({
        "threadId": "thread_123",
        "input": [],
        "multiAgentMode": "proactive"
    }))
    .expect("params should deserialize");

    assert_eq!(
        params.multi_agent_mode,
        Some(codex_protocol::config_types::MultiAgentMode::Proactive)
    );
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&params),
        Some("turn/start.multiAgentMode")
    );
    assert_eq!(
        serde_json::to_value(params).expect("params should serialize")["multiAgentMode"],
        "proactive"
    );
}

#[test]
fn thread_start_params_round_trip_multi_agent_mode() {
    let params: ThreadStartParams = serde_json::from_value(json!({
        "multiAgentMode": "proactive"
    }))
    .expect("params should deserialize");

    assert_eq!(
        params.multi_agent_mode,
        Some(codex_protocol::config_types::MultiAgentMode::Proactive)
    );
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&params),
        Some("thread/start.multiAgentMode")
    );
    assert_eq!(
        serde_json::to_value(params).expect("params should serialize")["multiAgentMode"],
        "proactive"
    );
}

#[test]
fn thread_settings_update_params_preserve_explicit_null_service_tier() {
    let params: ThreadSettingsUpdateParams = serde_json::from_value(json!({
        "threadId": "thread_123",
        "serviceTier": null
    }))
    .expect("params should deserialize");
    assert_eq!(params.service_tier, Some(None));

    let serialized = serde_json::to_value(&params).expect("params should serialize");
    assert_eq!(
        serialized.get("serviceTier"),
        Some(&serde_json::Value::Null)
    );

    let without_override = ThreadSettingsUpdateParams {
        thread_id: "thread_123".to_string(),
        service_tier: None,
        ..Default::default()
    };
    let serialized_without_override =
        serde_json::to_value(&without_override).expect("params should serialize");
    assert_eq!(serialized_without_override.get("serviceTier"), None);
}

#[test]
fn thread_start_disables_implicit_project_trust_only_when_requested() {
    for input in [json!({}), json!({ "disableImplicitProjectTrust": false })] {
        let params: ThreadStartParams = serde_json::from_value(input).unwrap();
        assert_eq!(params, ThreadStartParams::default());
        assert_eq!(
            crate::experimental_api::ExperimentalApi::experimental_reason(&params),
            None
        );
        assert!(
            serde_json::to_value(params)
                .unwrap()
                .get("disableImplicitProjectTrust")
                .is_none()
        );
    }

    let params: ThreadStartParams = serde_json::from_value(json!({
        "disableImplicitProjectTrust": true,
        "sessionStartSource": "clear",
    }))
    .unwrap();
    assert_eq!(
        params,
        ThreadStartParams {
            disable_implicit_project_trust: true,
            session_start_source: Some(ThreadStartSource::Clear),
            ..Default::default()
        }
    );
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&params),
        Some("thread/start.disableImplicitProjectTrust")
    );
}

#[test]
fn thread_settings_update_params_preserve_field_level_experimental_gates() {
    let permissions = ThreadSettingsUpdateParams {
        thread_id: "thread_123".to_string(),
        permissions: Some(":workspace".to_string()),
        ..Default::default()
    };
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&permissions),
        Some("thread/settings/update.permissions")
    );

    let granular_approval = ThreadSettingsUpdateParams {
        thread_id: "thread_123".to_string(),
        approval_policy: Some(AskForApproval::Granular {
            sandbox_approval: true,
            rules: true,
            skill_approval: false,
            request_permissions: false,
            mcp_elicitations: true,
        }),
        ..Default::default()
    };
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&granular_approval),
        Some("askForApproval.granular")
    );

    let collaboration_mode = ThreadSettingsUpdateParams {
        thread_id: "thread_123".to_string(),
        collaboration_mode: Some(codex_protocol::config_types::CollaborationMode {
            mode: codex_protocol::config_types::ModeKind::Plan,
            settings: codex_protocol::config_types::Settings {
                model: "mock-model".to_string(),
                reasoning_effort: None,
                developer_instructions: None,
            },
        }),
        ..Default::default()
    };
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&collaboration_mode),
        Some("thread/settings/update.collaborationMode")
    );
}

#[test]
fn turn_start_params_round_trip_environments() {
    // Use a path foreign to the test host so this exercises syntax preservation instead of the
    // host-native conversion performed by test_absolute_path().
    #[cfg(windows)]
    let raw_cwd = "/workspace";
    #[cfg(not(windows))]
    let raw_cwd = r"C:\workspace";
    let cwd: LegacyAppPathString =
        serde_json::from_value(json!(raw_cwd)).expect("API path should deserialize");
    let workspace_root = cwd.clone();
    let params: TurnStartParams = serde_json::from_value(json!({
        "threadId": "thread_123",
        "input": [],
        "environments": [
            {
                "environmentId": "local",
                "cwd": cwd,
                "runtimeWorkspaceRoots": [workspace_root]
            }
        ],
    }))
    .expect("params should deserialize");

    assert_eq!(
        params.environments,
        Some(vec![TurnEnvironmentParams {
            environment_id: "local".to_string(),
            cwd: cwd.clone(),
            runtime_workspace_roots: Some(vec![workspace_root.clone()]),
        }])
    );
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&params),
        Some("turn/start.environments")
    );

    let serialized = serde_json::to_value(&params).expect("params should serialize");
    assert_eq!(
        serialized.get("environments"),
        Some(&json!([
            {
                "environmentId": "local",
                "cwd": cwd,
                "runtimeWorkspaceRoots": [workspace_root]
            }
        ]))
    );
}

#[test]
fn turn_start_params_preserve_empty_environments() {
    let params: TurnStartParams = serde_json::from_value(json!({
        "threadId": "thread_123",
        "input": [],
        "environments": [],
    }))
    .expect("params should deserialize");

    assert_eq!(params.environments, Some(Vec::new()));
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&params),
        Some("turn/start.environments")
    );

    let serialized = serde_json::to_value(&params).expect("params should serialize");
    assert_eq!(serialized.get("environments"), Some(&json!([])));
}

#[test]
fn turn_start_params_treat_null_or_omitted_environments_as_default() {
    let null_environments: TurnStartParams = serde_json::from_value(json!({
        "threadId": "thread_123",
        "input": [],
        "environments": null,
    }))
    .expect("params should deserialize");
    let omitted_environments: TurnStartParams = serde_json::from_value(json!({
        "threadId": "thread_123",
        "input": [],
    }))
    .expect("params should deserialize");

    assert_eq!(null_environments.environments, None);
    assert_eq!(omitted_environments.environments, None);
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&null_environments),
        None
    );
    assert_eq!(
        crate::experimental_api::ExperimentalApi::experimental_reason(&omitted_environments),
        None
    );
}

#[test]
fn realtime_append_text_defaults_role_to_user() {
    let params = serde_json::from_value::<ThreadRealtimeAppendTextParams>(json!({
        "threadId": "thread_123",
        "text": "hello",
    }))
    .expect("params should deserialize");

    assert_eq!(
        params,
        ThreadRealtimeAppendTextParams {
            thread_id: "thread_123".to_string(),
            text: "hello".to_string(),
            role: ConversationTextRole::User,
        }
    );
}

#[test]
fn realtime_start_omitted_initial_items_remain_none() {
    let params = serde_json::from_value::<ThreadRealtimeStartParams>(json!({
        "threadId": "thread_123",
        "outputModality": "audio",
    }))
    .expect("params should deserialize");

    assert_eq!(params.initial_items, None);
}
#[test]
fn realtime_start_deserializes_client_handoff_channel_prefixes() {
    let params = serde_json::from_value::<ThreadRealtimeStartParams>(json!({
        "threadId": "thread_123",
        "outputModality": "audio",
        "codexResponseHandoffChannelPrefixes": {
            "analysis": ["[THINKING]"],
            "commentary": ["[PROGRESS]", "[UPDATE]"],
            "final": ["[DONE]"]
        }
    }))
    .expect("params should deserialize");

    assert_eq!(
        params.codex_response_handoff_channel_prefixes,
        Some(BTreeMap::from([
            ("analysis".to_string(), vec!["[THINKING]".to_string()]),
            (
                "commentary".to_string(),
                vec!["[PROGRESS]".to_string(), "[UPDATE]".to_string()],
            ),
            ("final".to_string(), vec!["[DONE]".to_string()]),
        ]))
    );
}

#[test]
fn tool_request_user_input_params_default_legacy_missing_is_blocking_to_true() {
    let params = serde_json::from_value::<ToolRequestUserInputParams>(json!({
        "threadId": "thread-1",
        "turnId": "turn-1",
        "itemId": "call-1",
        "questions": [{
            "id": "q1",
            "header": "Confirm",
            "question": "Continue?",
            "options": [{
                "label": "Yes",
                "description": "Continue."
            }]
        }],
        "autoResolutionMs": 60_000
    }))
    .expect("legacy request_user_input params should deserialize");

    assert_eq!(
        params,
        ToolRequestUserInputParams {
            thread_id: "thread-1".to_string(),
            turn_id: "turn-1".to_string(),
            item_id: "call-1".to_string(),
            questions: vec![ToolRequestUserInputQuestion {
                id: "q1".to_string(),
                header: "Confirm".to_string(),
                question: "Continue?".to_string(),
                is_other: false,
                is_secret: false,
                options: Some(vec![ToolRequestUserInputOption {
                    label: "Yes".to_string(),
                    description: "Continue.".to_string(),
                }]),
            }],
            is_blocking: true,
            auto_resolution_ms: Some(60_000),
        }
    );
}

/// Native path spelling survives serialization so the receiving host can validate it.
#[test]
fn feedback_paths_preserve_native_wire_spelling_before_host_validation() {
    for path in [
        "/tmp/feedback.zip",
        r"C:\Users\test\feedback.zip",
        r"\\server\share\feedback.zip",
        "relative.zip",
    ] {
        let request: FeedbackSaveParams = serde_json::from_value(json!({
            "classification": "bug", "savePath": path
        }))
        .expect("wire paths remain uninterpreted");
        assert_eq!(request.save_path.as_str(), path);
        assert_eq!(
            serde_json::to_value(&request).expect("serialize request")["savePath"],
            path
        );
        let response: FeedbackSaveResponse = serde_json::from_value(json!({
            "threadId": "synthetic", "savedPath": path, "promptHash": null
        }))
        .expect("wire response");
        assert_eq!(
            serde_json::to_value(response).expect("serialize response")["savedPath"],
            path
        );
    }
}

#[test]
fn an_undated_live_voice_item_preserves_its_wire_shape() {
    let wire = serde_json::json!({
        "id": "speech", "realtimeSessionId": "voice", "type": "transcriptSegment",
        "role": "assistant", "text": "hello",
    });
    let item: ThreadRealtimeItem = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(item).unwrap(), wire);
}
