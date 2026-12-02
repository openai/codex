use anyhow::Result;
use codex_config::ConfigLayerStack;
use codex_core::ForkSnapshot;
use codex_core::TurnInputRequest;
use codex_core::config::Constrained;
use codex_exec_server::CreateDirectoryOptions;
use codex_features::Feature;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ApprovalMessages;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::PermissionMessages;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::executor_path_uri;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::HashSet;
use tempfile::TempDir;
use test_case::test_case;

const REQUEST_TOOL_BODY: &str = "The built-in `request_permissions` tool is available in this session. Invoke it when you need to request additional `network` or `file_system` permissions before later shell-like commands need them. Request only the specific permissions required for the task.";
const AUTO_REVIEW_BODY: &str = "`approvals_reviewer` is `auto_review`: Sandbox escalations with require_escalated will be reviewed for compliance with the policy. If a rejection happens, you should proceed only with a materially safer alternative, or inform the user of the risk and send a final message to ask for approval.";

fn permissions_texts(request: &ResponsesRequest) -> Vec<String> {
    request
        .message_input_texts("developer")
        .into_iter()
        .filter(|text| text.contains("<permissions instructions>"))
        .map(|text| text.replace("\r\n", "\n"))
        .collect()
}

fn permissions_annotations(
    request: &ResponsesRequest,
) -> Vec<(serde_json::Value, serde_json::Value, serde_json::Value)> {
    request
        .input()
        .into_iter()
        .flat_map(|item| {
            item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter(|(_, content)| {
                    content["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("<permissions instructions>"))
                })
                .map(|(index, _)| {
                    (
                        item["role"].clone(),
                        item["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
                            [index]
                            .clone(),
                        item["internal_chat_message_metadata_passthrough"]["content_item_metadata"]
                            [index]
                            .clone(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
}

fn model_with_approval_messages(
    slug: &str,
    on_request: &str,
    on_request_auto_review: &str,
) -> codex_protocol::openai_models::ModelInfo {
    let mut model = model_info_from_slug(slug);
    model.model_messages = Some(ModelMessages {
        approvals: Some(ApprovalMessages {
            on_request: Some(on_request.into()),
            on_request_auto_review: Some(on_request_auto_review.into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    model
}

fn model_with_permission_messages(
    slug: &str,
    permissions: PermissionMessages,
) -> codex_protocol::openai_models::ModelInfo {
    let mut model = model_info_from_slug(slug);
    model.model_messages = Some(ModelMessages {
        permissions: Some(permissions),
        ..Default::default()
    });
    model
}

async fn submit_text_turn(
    test: &core_test_support::test_codex::TestCodex,
    text: &str,
) -> Result<()> {
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_approval_message_is_sent_in_initial_permissions() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let req = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let model_slug = "catalog-approvals-model";
    let override_instructions = "literal {{ personality }} override";
    let model = model_with_approval_messages(
        model_slug,
        "catalog user approval instructions",
        "catalog auto-review approval instructions",
    );
    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            config.base_instructions = Some(override_instructions.to_string());
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.model_catalog = Some(ModelsResponse {
                models: vec![model],
            });
        });
    let test = builder.build_with_auto_env(&server).await?;

    submit_text_turn(&test, "hello").await?;

    let request = req.single_request();
    assert_eq!(request.instructions_text(), override_instructions);
    let permissions = permissions_texts(&request);
    assert_eq!(permissions.len(), 1);
    assert!(permissions[0].contains("catalog user approval instructions"));
    assert!(permissions[0].contains("Filesystem sandboxing defines"));
    assert!(!permissions[0].contains("How to request escalation"));
    Ok(())
}

#[derive(Clone, Copy)]
enum ApprovalInstructionCase {
    Present,
    Absent,
    Complete,
}

#[test_case(ApprovalInstructionCase::Present; "present_fields_use_model_wording")]
#[test_case(ApprovalInstructionCase::Absent; "absent_fields_preserve_bundled_instructions")]
#[test_case(ApprovalInstructionCase::Complete; "complete_approval_message_takes_precedence")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_approval_instruction_parts_are_sent_in_initial_permissions(
    case: ApprovalInstructionCase,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let req = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let model_slug = "catalog-approvals-model";
    let heading =
        |value: &str| (!matches!(case, ApprovalInstructionCase::Absent)).then(|| value.into());
    let sandbox = PermissionMessages {
        read_only: Some("".into()),
        ..Default::default()
    };
    let mut model = model_info_from_slug(model_slug);
    model.use_responses_lite = true;
    model.model_messages = Some(ModelMessages {
        approvals: Some(ApprovalMessages {
            on_request_auto_review: matches!(case, ApprovalInstructionCase::Complete)
                .then(|| "Complete catalog approval instructions".into()),
            request_permissions: heading("Catalog permission tool"),
            auto_review_suffix: heading("Catalog automatic review"),
            ..Default::default()
        }),
        permissions: Some(sandbox.clone()),
        ..Default::default()
    });
    let fallback_slug = "catalog-approvals-fallback-model";
    let mut fallback_model = model_with_permission_messages(fallback_slug, sandbox);
    fallback_model.use_responses_lite = true;
    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config
                .permissions
                .set_permission_profile(PermissionProfile::read_only())
                .expect("read-only permissions should be allowed");
            config.config_layer_stack = ConfigLayerStack::default();
            for (feature, value) in [
                (Feature::ExecPermissionApprovals, true),
                (Feature::RequestPermissionsTool, true),
            ] {
                config
                    .features
                    .set_enabled(feature, value)
                    .expect("test feature setting should be allowed");
            }
            config.model_catalog = Some(ModelsResponse {
                models: vec![model, fallback_model],
            });
        });
    let test = builder.build_with_auto_env(&server).await?;
    submit_text_turn(&test, "hello").await?;

    let request = req.single_request();
    let bundled_rule = include_str!("../../../prompts/templates/permissions/approval_policy/on_request_rule_request_permission.md").replace("\r\n", "\n");
    let bundled_approval = format!(
        "{bundled_rule}\n\n# request_permissions Tool\n\n{REQUEST_TOOL_BODY}\n\n{AUTO_REVIEW_BODY}"
    );
    let expected = match case {
        ApprovalInstructionCase::Complete => "Complete catalog approval instructions".to_string(),
        ApprovalInstructionCase::Present => {
            format!(
                "{bundled_rule}\n\nCatalog permission tool\n\n{REQUEST_TOOL_BODY}\n\nCatalog automatic review\n\n{AUTO_REVIEW_BODY}"
            )
        }
        ApprovalInstructionCase::Absent => bundled_approval.clone(),
    };
    let first = format!("<permissions instructions>\n{expected}\n</permissions instructions>");
    let annotation = (
        json!("developer"),
        json!("permissions.instructions"),
        json!({"provenance": {"type": "harness", "hook": false}}),
    );
    assert_eq!(permissions_texts(&request), vec![first.clone()]);
    assert_eq!(permissions_annotations(&request), vec![annotation.clone()]);

    if matches!(case, ApprovalInstructionCase::Present) {
        let next = mount_sse_once(
            &server,
            sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        )
        .await;
        core_test_support::submit_thread_settings(
            &test.codex,
            ThreadSettingsOverrides {
                model: Some(fallback_slug.to_string()),
                ..Default::default()
            },
        )
        .await?;
        submit_text_turn(&test, "Continue with the fallback model.").await?;
        let next = next.single_request();
        let fallback =
            format!("<permissions instructions>\n{bundled_approval}\n</permissions instructions>");
        assert!(next.input().starts_with(&request.input()));
        assert_eq!(permissions_texts(&next), vec![first, fallback]);
        assert_eq!(permissions_annotations(&next), vec![annotation; 2]);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_change_appends_new_catalog_approval_message() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let _req1 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let req2 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;
    let first_slug = "catalog-approvals-model-a";
    let second_slug = "catalog-approvals-model-b";
    let first = model_with_approval_messages(first_slug, "model A approvals", "model A auto");
    let second = model_with_approval_messages(second_slug, "model B approvals", "model B auto");
    let mut builder = test_codex()
        .with_model(first_slug)
        .with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config.model_catalog = Some(ModelsResponse {
                models: vec![first, second],
            });
        });
    let test = builder.build(&server).await?;
    submit_text_turn(&test, "first").await?;

    core_test_support::submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            model: Some(second_slug.to_string()),
            ..Default::default()
        },
    )
    .await?;
    submit_text_turn(&test, "second").await?;

    let permissions = permissions_texts(&req2.single_request());
    assert_eq!(permissions.len(), 2);
    assert!(
        permissions
            .last()
            .is_some_and(|text| text.contains("model B approvals"))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_non_on_request_approval_messages_are_sent_in_initial_permissions() -> Result<()> {
    skip_if_no_network!(Ok(()));

    for (approval_policy, approvals, expected, unexpected) in [
        (
            AskForApproval::Never,
            ApprovalMessages {
                never: Some("catalog never approval instructions".into()),
                ..Default::default()
            },
            "catalog never approval instructions",
            "Approval policy is currently never",
        ),
        (
            AskForApproval::UnlessTrusted,
            ApprovalMessages {
                unless_trusted: Some("catalog unless-trusted approval instructions".into()),
                ..Default::default()
            },
            "catalog unless-trusted approval instructions",
            "`approval_policy` is `unless-trusted`",
        ),
    ] {
        let server = start_mock_server().await;
        let req = mount_sse_once(
            &server,
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
        )
        .await;
        let model_slug = "catalog-non-on-request-approvals-model";
        let mut model = model_info_from_slug(model_slug);
        model.model_messages = Some(ModelMessages {
            approvals: Some(approvals),
            ..Default::default()
        });
        let mut builder = test_codex()
            .with_model(model_slug)
            .with_config(move |config| {
                config.permissions.approval_policy = Constrained::allow_any(approval_policy);
                config.model_catalog = Some(ModelsResponse {
                    models: vec![model],
                });
            });
        let test = builder.build(&server).await?;

        submit_text_turn(&test, "hello").await?;

        let permissions = permissions_texts(&req.single_request());
        assert_eq!(permissions.len(), 1);
        assert!(permissions[0].contains(expected));
        assert!(!permissions[0].contains(unexpected));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_permission_message_is_sent_initially_and_after_model_change() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let _req1 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let req2 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;
    let first_slug = "catalog-permissions-model-a";
    let second_slug = "catalog-permissions-model-b";
    let first = model_with_permission_messages(
        first_slug,
        PermissionMessages {
            danger_full_access: None,
            workspace_write: None,
            read_only: Some("model A permissions: {{ network_access }}".into()),
            approved_prefixes: None,
            writable_root: None,
            writable_roots: None,
            ..Default::default()
        },
    );
    let second = model_with_permission_messages(
        second_slug,
        PermissionMessages {
            danger_full_access: None,
            workspace_write: None,
            read_only: Some("model B permissions: {{ network_access }}".into()),
            approved_prefixes: None,
            writable_root: None,
            writable_roots: None,
            ..Default::default()
        },
    );
    let mut builder = test_codex()
        .with_model(first_slug)
        .with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::Never);
            config
                .permissions
                .set_permission_profile(PermissionProfile::read_only())
                .expect("read-only permission profile should be allowed");
            config.model_catalog = Some(ModelsResponse {
                models: vec![first, second],
            });
        });
    let test = builder.build(&server).await?;
    submit_text_turn(&test, "first").await?;

    core_test_support::submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            model: Some(second_slug.to_string()),
            ..Default::default()
        },
    )
    .await?;
    submit_text_turn(&test, "second").await?;

    let permissions = permissions_texts(&req2.single_request());
    assert_eq!(permissions.len(), 2);
    assert!(permissions[0].contains("model A permissions: restricted"));
    assert!(
        permissions
            .last()
            .is_some_and(|text| text.contains("model B permissions: restricted"))
    );
    assert!(
        permissions
            .last()
            .is_some_and(|text| text.contains("Approval policy is currently never"))
    );
    assert!(
        !permissions
            .iter()
            .any(|text| text.contains("`sandbox_mode`"))
    );
    Ok(())
}

#[test_case(None, /*scoped*/ false; "keeps_bundled_unscoped_guidance")]
#[test_case(None, /*scoped*/ true; "keeps_bundled_scoped_guidance")]
#[test_case(Some(""), /*scoped*/ false; "omits_blank_unscoped_guidance")]
#[test_case(Some(""), /*scoped*/ true; "omits_blank_scoped_guidance")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_catalog_permission_message_with_never_approval(
    never_approval: Option<&str>,
    scoped: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let req = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let model_slug = "empty-catalog-permissions-model";
    let mut model = model_info_from_slug(model_slug);
    model.model_messages = Some(ModelMessages {
        permissions: Some(PermissionMessages {
            read_only: Some("".into()),
            ..Default::default()
        }),
        approvals: Some(ApprovalMessages {
            never: never_approval.map(Into::into),
            ..Default::default()
        }),
        ..Default::default()
    });
    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            if scoped {
                config
                    .features
                    .enable(Feature::PerEnvironmentContext)
                    .expect("per-environment context should be available");
            }
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::Never);
            config
                .permissions
                .set_permission_profile(PermissionProfile::read_only())
                .expect("read-only permission profile should be allowed");
            config.model_catalog = Some(ModelsResponse {
                models: vec![model],
            });
        });
    let test = builder.build_with_auto_env(&server).await?;

    submit_text_turn(&test, "hello").await?;

    let permissions = permissions_texts(&req.single_request());
    if never_approval == Some("") {
        assert_eq!(permissions, Vec::<String>::new());
    } else {
        assert_eq!(permissions.len(), 1);
        assert_eq!(
            permissions[0].starts_with("<permissions instructions><"),
            scoped,
        );
        assert!(permissions[0].contains("Approval policy is currently never"));
        assert!(!permissions[0].contains("Filesystem sandboxing defines"));
        assert!(!permissions[0].contains("`sandbox_mode`"));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permissions_message_sent_once_on_start() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let req = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let mut builder = test_codex().with_config(move |config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
    });
    let test = builder.build(&server).await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    assert_eq!(permissions_texts(&req.single_request()).len(), 1);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permissions_message_added_on_override_change() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let req1 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let req2 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;

    let mut builder = test_codex().with_config(move |config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
    });
    let test = builder.build(&server).await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 1".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    core_test_support::submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            ..Default::default()
        },
    )
    .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 2".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let permissions_1 = permissions_texts(&req1.single_request());
    let permissions_2 = permissions_texts(&req2.single_request());

    assert_eq!(permissions_1.len(), 1);
    assert_eq!(permissions_2.len(), 2);
    let unique = permissions_2.into_iter().collect::<HashSet<String>>();
    assert_eq!(unique.len(), 2);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permissions_message_not_added_when_no_change() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let req1 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let req2 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;

    let mut builder = test_codex().with_config(move |config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
    });
    let test = builder.build(&server).await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 1".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 2".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let permissions_1 = permissions_texts(&req1.single_request());
    let permissions_2 = permissions_texts(&req2.single_request());

    assert_eq!(permissions_1.len(), 1);
    assert_eq!(permissions_2.len(), 1);
    assert_eq!(permissions_1, permissions_2);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permissions_message_omitted_when_disabled() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let req1 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let req2 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;

    let mut builder = test_codex().with_config(move |config| {
        config.include_permissions_instructions = false;
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
    });
    let test = builder.build(&server).await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 1".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    core_test_support::submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            ..Default::default()
        },
    )
    .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 2".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    assert_eq!(
        permissions_texts(&req1.single_request()),
        Vec::<String>::new()
    );
    assert_eq!(
        permissions_texts(&req2.single_request()),
        Vec::<String>::new()
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_replays_permissions_messages() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let _req1 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let _req2 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;
    let req3 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-3"), ev_completed("resp-3")]),
    )
    .await;

    let mut builder = test_codex().with_config(|config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
    });
    let initial = builder.build(&server).await?;

    initial
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 1".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&initial.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    core_test_support::submit_thread_settings(
        &initial.codex,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            ..Default::default()
        },
    )
    .await?;

    initial
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 2".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&initial.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let resumed = builder.restart(&server, &initial).await?;
    resumed
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "after resume".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&resumed.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let permissions = permissions_texts(&req3.single_request());
    assert_eq!(permissions.len(), 3);
    let unique = permissions.into_iter().collect::<HashSet<String>>();
    assert_eq!(unique.len(), 2);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_and_fork_append_permissions_messages() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let _req1 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let req2 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;
    let req3 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-3"), ev_completed("resp-3")]),
    )
    .await;
    let req4 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-4"), ev_completed("resp-4")]),
    )
    .await;

    let mut builder = test_codex().with_config(|config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
    });
    let initial = builder.build(&server).await?;
    let rollout_path = initial
        .session_configured
        .rollout_path
        .clone()
        .expect("rollout path");

    initial
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 1".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&initial.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    core_test_support::submit_thread_settings(
        &initial.codex,
        ThreadSettingsOverrides {
            approval_policy: Some(AskForApproval::Never),
            ..Default::default()
        },
    )
    .await?;

    initial
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello 2".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&initial.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let permissions_base = permissions_texts(&req2.single_request());
    assert_eq!(permissions_base.len(), 2);

    builder = builder.with_config(|config| {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::UnlessTrusted);
    });
    let resumed = builder.restart(&server, &initial).await?;
    resumed
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "after resume".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&resumed.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let permissions_resume = permissions_texts(&req3.single_request());
    assert_eq!(permissions_resume.len(), permissions_base.len() + 1);
    assert_eq!(
        &permissions_resume[..permissions_base.len()],
        permissions_base.as_slice()
    );
    assert!(!permissions_base.contains(permissions_resume.last().expect("new permissions")));

    let mut fork_config = initial.config.clone();
    fork_config.permissions.approval_policy = Constrained::allow_any(AskForApproval::UnlessTrusted);
    let forked = initial
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            codex_core::StartThreadOptions::new(fork_config.clone()),
            rollout_path,
        )
        .await?;
    forked
        .thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "after fork".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&forked.thread, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let permissions_fork = permissions_texts(&req4.single_request());
    assert_eq!(permissions_fork.len(), permissions_base.len() + 1);
    assert_eq!(
        &permissions_fork[..permissions_base.len()],
        permissions_base.as_slice()
    );
    let new_permissions = &permissions_fork[permissions_base.len()..];
    assert_eq!(new_permissions.len(), 1);
    assert_eq!(permissions_fork, permissions_resume);
    assert!(!permissions_base.contains(&new_permissions[0]));

    Ok(())
}

const WORKSPACE_PERMISSIONS_PREFIX: &str = concat!(
    "<permissions instructions>\n",
    "Filesystem sandboxing defines which files can be read or written. `sandbox_mode` is `workspace-write`: The sandbox permits reading files, and editing files in `cwd` and `writable_roots`. Editing files in other directories requires approval. Network access is restricted.\n",
    "Approval policy is currently never. Do not provide the `sandbox_permissions` for any reason, commands will be rejected.\n",
);

#[test_case(
    1,
    PermissionMessages {
        denied_reads: Some("## Catalog denied reads\n{{ denied_reads }}\nCatalog footer.".into()),
        ..Default::default()
    },
    " The writable root is {roots}.",
    "## Catalog denied reads\n{facts}\nCatalog footer.";
    "default singular"
)]
#[test_case(
    2,
    PermissionMessages::default(),
    " The writable roots are {roots}.",
    "## Denied filesystem reads\n{facts}";
    "default plural"
)]
#[test_case(
    1,
    PermissionMessages {
        writable_root: Some("Catalog single: {{ roots }}!".into()),
        writable_roots: Some("Catalog plural: {{ roots }}!".into()),
        denied_reads: Some("## Catalog denied reads\n{{ denied_reads }}\nCatalog footer.".into()),
        ..Default::default()
    },
    "Catalog single: {roots}!",
    "## Catalog denied reads\n{facts}\nCatalog footer.";
    "override singular"
)]
#[test_case(
    2,
    PermissionMessages {
        writable_root: Some("Catalog single: {{ roots }}!".into()),
        writable_roots: Some("Catalog plural: {{ roots }}!".into()),
        denied_reads: Some("## Catalog denied reads\n{{ denied_reads }}\nCatalog footer.".into()),
        ..Default::default()
    },
    "Catalog plural: {roots}!",
    "## Catalog denied reads\n{facts}\nCatalog footer.";
    "override plural"
)]
#[test_case(
    1,
    PermissionMessages {
        writable_root: Some("".into()),
        writable_roots: Some("Catalog plural: {{ roots }}!".into()),
        ..Default::default()
    },
    "",
    "## Denied filesystem reads\n{facts}";
    "empty singular"
)]
#[test_case(
    2,
    PermissionMessages {
        writable_root: Some("Catalog single: {{ roots }}!".into()),
        writable_roots: Some("".into()),
        ..Default::default()
    },
    "",
    "## Denied filesystem reads\n{facts}";
    "empty plural"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permissions_message_includes_writable_roots(
    root_count: usize,
    permissions: PermissionMessages,
    expected_root_sentence: &str,
    expected_denied_read_section: &str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let req = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let writable = TempDir::new()?;
    let writable_root = AbsolutePathBuf::try_from(writable.path().canonicalize()?)?;
    let extra_roots = if root_count == 2 {
        vec![writable_root.clone()]
    } else {
        vec![]
    };
    let denied_root = writable_root.join("blocked");
    let mut file_system = PermissionProfile::workspace_write_with(
        &extra_roots,
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    )
    .file_system_sandbox_policy();
    // Windows restricted-token sandboxes cannot enforce deny-read policies.
    // Keep the writable-root cases enabled there without the extra denial.
    let denied_reads = if cfg!(windows) {
        String::new()
    } else {
        file_system.entries.push(FileSystemSandboxEntry::new(
            denied_root.clone().into(),
            FileSystemAccessMode::Deny,
        ));
        let denied_glob = writable_root
            .join("**/secrets/*.key")
            .to_string_lossy()
            .into_owned();
        file_system.entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::GlobPattern {
                pattern: denied_glob.clone(),
            },
            FileSystemAccessMode::Deny,
        ));
        let denied_root = denied_root.to_string_lossy();
        let facts = format!(
            "The active permission profile denies reading these paths/globs. Do not request escalation or additional permissions to read them; these denials are policy restrictions.\n- path `{denied_root}`\n- glob `{denied_glob}`"
        );
        format!(
            "\n{}",
            expected_denied_read_section.replace("{facts}", &facts)
        )
    };
    let permission_profile =
        PermissionProfile::from_runtime_permissions(&file_system, NetworkSandboxPolicy::Restricted);
    let model_slug = "catalog-writable-roots-model";
    let mut model = model_with_permission_messages(model_slug, permissions);
    model.use_responses_lite = true;
    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::Never);
            config
                .permissions
                .set_permission_profile(permission_profile)
                .expect("test permission profile should be allowed");
            let mut workspace_roots = vec![config.cwd.clone()];
            workspace_roots.extend(extra_roots);
            config.workspace_roots = workspace_roots.clone();
            config.permissions.set_workspace_roots(workspace_roots);
            config.config_layer_stack = ConfigLayerStack::default();
            config.model_catalog = Some(ModelsResponse {
                models: vec![model],
            });
        });
    // This case intentionally exercises host-local workspace and extra roots.
    let test = builder.build(&server).await?;
    submit_text_turn(&test, "hello").await?;

    let mut roots = vec![AbsolutePathBuf::try_from(
        test.config.cwd.as_path().canonicalize()?,
    )?];
    if root_count == 2 {
        roots.push(writable_root);
    }
    roots.sort();
    let roots = roots
        .iter()
        .map(|root| format!("`{}`", root.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(", ");
    let root_sentence = expected_root_sentence.replace("{roots}", &roots);
    let request = req.single_request();
    let expected_body = [
        WORKSPACE_PERMISSIONS_PREFIX.trim_end_matches('\n'),
        root_sentence.as_str(),
        denied_reads.trim_start_matches('\n'),
    ]
    .into_iter()
    .filter(|section| !section.is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    let expected = format!("{expected_body}\n</permissions instructions>");
    assert_eq!(permissions_texts(&request), vec![expected]);
    assert_eq!(
        permissions_annotations(&request),
        vec![(
            json!("developer"),
            json!("permissions.instructions"),
            json!({"provenance": {"type": "harness", "hook": false}}),
        )]
    );
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum PermissionPathScenario {
    OmittedPaths,
    DeniedReads,
    EmptyWritableRoots,
}

pub(super) async fn catalog_permission_paths_model_change_requests(
    scenario: PermissionPathScenario,
) -> Result<Vec<ResponsesRequest>> {
    let server = start_mock_server().await;
    let req1 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let first_slug = "catalog-writable-roots-a";
    let second_slug = "catalog-writable-roots-b";
    let models = [(first_slug, "Model A"), (second_slug, "Model B")]
        .into_iter()
        .map(|(slug, label)| {
            let mut permissions = serde_json::from_value::<PermissionMessages>(json!({
                "writable_root": format!("Wrong {label} single: {{{{ roots }}}}."),
                "writable_roots": format!("{label} roots: {{{{ roots }}}}."),
                "omitted_paths": format!("{label} omitted paths:"),
                "denied_reads": format!("{label} denied reads:\n{{{{ denied_reads }}}}"),
            }))
            .expect("valid catalog permission messages");
            if matches!(scenario, PermissionPathScenario::EmptyWritableRoots) && slug == second_slug
            {
                permissions.writable_root = Some("".into());
                permissions.writable_roots = Some("".into());
            }
            let mut model = model_with_permission_messages(slug, permissions);
            model.use_responses_lite = true;
            model
        })
        .collect();
    let include_denied_reads = matches!(scenario, PermissionPathScenario::DeniedReads);
    let mut builder = super::current_time_reminder::test_codex_with_fixed_clock()
        .with_model(first_slug)
        .with_workspace_setup(move |cwd, fs| async move {
            if include_denied_reads {
                for path in [
                    "catalog-root-000/writable",
                    "catalog-root-001/writable",
                    "catalog-denied",
                    "catalog-secrets",
                ] {
                    fs.create_directory(
                        &executor_path_uri(cwd.join(path))?,
                        CreateDirectoryOptions {
                            recursive: true,
                            follow_symlinks: true,
                        },
                        /*sandbox*/ None,
                    )
                    .await?;
                }
            }
            Ok(())
        })
        .with_config(move |config| {
            config.base_instructions = Some("Help with the workspace.".to_string());
            // Match the canonical writable root so snapshot normalization recognizes the cwd.
            if !core_test_support::is_remote_test_environment() {
                config.cwd = dunce::canonicalize(config.cwd.as_path())
                    .expect("test workspace should be canonicalizable")
                    .try_into()
                    .expect("canonical workspace path should be absolute");
            }
            config.permissions.approval_policy = Constrained::allow_any(match scenario {
                PermissionPathScenario::EmptyWritableRoots => AskForApproval::OnRequest,
                PermissionPathScenario::DeniedReads | PermissionPathScenario::OmittedPaths => {
                    AskForApproval::Never
                }
            });
            if matches!(scenario, PermissionPathScenario::EmptyWritableRoots) {
                config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            }
            // Keep oversized presentation facts out of the denied-read case: filesystem
            // helpers enforce those policies, and Seatbelt expands every denied ancestor.
            let suffix = match scenario {
                PermissionPathScenario::DeniedReads
                | PermissionPathScenario::EmptyWritableRoots => "writable".to_string(),
                PermissionPathScenario::OmittedPaths => vec!["x".repeat(175); 105].join("/"),
            };
            let cwd = executor_path_uri(&config.cwd).expect("executor cwd URI");
            // Nine additional roots plus cwd reproduce a ten-root workspace profile.
            let extra_root_count = match scenario {
                PermissionPathScenario::EmptyWritableRoots => 9,
                PermissionPathScenario::DeniedReads | PermissionPathScenario::OmittedPaths => 2,
            };
            let roots = (0..extra_root_count)
                .map(|index| {
                    cwd.join(&format!("catalog-root-{index:03}/{suffix}"))
                        .expect("executor writable root URI")
                })
                .collect::<Vec<_>>();
            let network = match scenario {
                PermissionPathScenario::EmptyWritableRoots => NetworkSandboxPolicy::Enabled,
                PermissionPathScenario::DeniedReads | PermissionPathScenario::OmittedPaths => {
                    NetworkSandboxPolicy::Restricted
                }
            };
            let mut file_system = PermissionProfile::workspace_write_with_path_uris(
                &roots, network, /*exclude_tmpdir_env_var*/ true,
                /*exclude_slash_tmp*/ true,
            )
            .file_system_sandbox_policy();
            if include_denied_reads {
                file_system.entries.extend([
                    FileSystemSandboxEntry::new(
                        cwd.join("catalog-denied")
                            .expect("executor denied path URI")
                            .into(),
                        FileSystemAccessMode::Deny,
                    ),
                    FileSystemSandboxEntry::new(
                        FileSystemPath::GlobPattern {
                            pattern: cwd
                                .join("catalog-secrets/*.key")
                                .expect("executor denied glob URI")
                                .inferred_native_path_string(),
                        },
                        FileSystemAccessMode::Deny,
                    ),
                ]);
            }
            config
                .permissions
                .set_permission_profile(PermissionProfile::from_runtime_permissions(
                    &file_system,
                    network,
                ))
                .expect("workspace-write profile should be allowed");
            config.workspace_roots = vec![config.cwd.clone()];
            config
                .permissions
                .set_workspace_roots(config.workspace_roots.clone());
            config.config_layer_stack = ConfigLayerStack::default();
            config.model_catalog = Some(ModelsResponse { models });
        });
    let test = builder.build_with_auto_env(&server).await?;
    submit_text_turn(&test, "Inspect the writable workspace.").await?;
    let initial_settings = test.codex.config_snapshot().await;
    core_test_support::submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            model: Some(second_slug.to_string()),
            ..Default::default()
        },
    )
    .await?;
    let req2 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;
    submit_text_turn(&test, "Continue with the selected model.").await?;
    let switched_settings = test.codex.config_snapshot().await;
    let req3 = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-3"), ev_completed("resp-3")]),
    )
    .await;
    submit_text_turn(&test, "Continue without changing permissions.").await?;
    let final_settings = test.codex.config_snapshot().await;
    for settings in [switched_settings, final_settings] {
        assert_eq!(settings.model, second_slug);
        assert_eq!(
            settings.permission_profile,
            initial_settings.permission_profile
        );
        assert_eq!(settings.workspace_roots, initial_settings.workspace_roots);
        assert_eq!(settings.approval_policy, initial_settings.approval_policy);
        assert_eq!(
            settings.approvals_reviewer,
            initial_settings.approvals_reviewer
        );
    }
    let requests = vec![
        req1.single_request(),
        req2.single_request(),
        req3.single_request(),
    ];
    let first = permissions_texts(&requests[0]);
    assert_eq!(first.len(), 1);
    let first = first[0].clone();
    assert!(first.contains("\nModel A roots: "));
    assert!(first.contains("catalog-root-000"));
    assert_eq!(
        first.contains("catalog-root-001"),
        !matches!(scenario, PermissionPathScenario::OmittedPaths)
    );
    if include_denied_reads {
        let cwd = executor_path_uri(&test.config.cwd)?;
        let denied_path = cwd.join("catalog-denied")?.inferred_native_path_string();
        let denied_glob = cwd
            .join("catalog-secrets/*.key")?
            .inferred_native_path_string();
        assert!(first.ends_with(&format!(
            "\nModel A denied reads:\nThe active permission profile denies reading these paths/globs. Do not request escalation or additional permissions to read them; these denials are policy restrictions.\n- path `{denied_path}`\n- glob `{denied_glob}`\n</permissions instructions>"
        )));
    } else if matches!(scenario, PermissionPathScenario::OmittedPaths) {
        assert!(first.ends_with(concat!(
            "Model A omitted paths:\n",
            "Additional permission paths/globs are omitted. All restrictions still apply; do not use escalation or additional permissions to bypass omitted read denials.\n",
            "</permissions instructions>",
        )));
    }
    let second = if matches!(scenario, PermissionPathScenario::EmptyWritableRoots) {
        assert_eq!(initial_settings.approval_policy, AskForApproval::OnRequest);
        assert_eq!(
            initial_settings.approvals_reviewer,
            ApprovalsReviewer::AutoReview
        );
        assert_eq!(
            initial_settings.permission_profile.network_sandbox_policy(),
            NetworkSandboxPolicy::Enabled
        );
        assert!(first.contains(AUTO_REVIEW_BODY));
        let root_line = first
            .lines()
            .find(|line| line.starts_with("Model A roots: "))
            .expect("root sentence");
        assert_eq!(root_line.matches('`').count(), 20);
        let environment = requests[0].message_input_texts("user").join("\n");
        assert_eq!(environment.matches(r#"<entry access="write">"#).count(), 10);
        first.replace(&format!("{root_line}\n"), "")
    } else {
        first.replace("Model A", "Model B")
    };
    assert_eq!(permissions_texts(&requests[1]), vec![first, second]);
    assert_eq!(
        permissions_texts(&requests[2]),
        permissions_texts(&requests[1])
    );
    for (request, count) in requests.iter().zip([1, 2, 2]) {
        let user_text = request.message_input_texts("user").join("\n");
        assert_eq!(user_text.matches("<filesystem>").count(), 1);
        assert_eq!(
            permissions_annotations(request),
            vec![
                (
                    json!("developer"),
                    json!("permissions.instructions"),
                    json!({"provenance": {"type": "harness", "hook": false}}),
                );
                count
            ],
        );
    }
    for pair in requests.windows(2) {
        assert!(pair[1].input().starts_with(&pair[0].input()));
    }
    Ok(requests)
}
