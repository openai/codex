use core_test_support::AnswerPrompt;
use core_test_support::test_codex::local_requests;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use codex_attachment_store::UploadContent;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_core::config::Constrained;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_items::ExtensionItem;
use codex_extension_items::image_generation::GeneratedImageRef;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_http_client::DestinationPolicy;
use codex_http_client::NetworkPolicyController;
use codex_image_generation_extension::install as install_image_generation_extension;
use codex_login::CodexAuth;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::config_types::WebSearchMode;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageReference;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::EnvironmentPathUri;
use codex_utils_path_uri::PathUri;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_sandbox;
use core_test_support::skip_if_target_windows;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::json;
use test_case::test_case;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::image_rollout::RecordingFileAttachmentStore;

const TINY_PNG_BYTES: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const TINY_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

fn image_generation_extensions(
    auth: &CodexAuth,
    resolve_save_root: impl Fn(&Config) -> Option<AbsolutePathBuf> + Send + Sync + 'static,
) -> Arc<ExtensionRegistry<Config>> {
    let auth_manager = codex_core::test_support::auth_manager_from_auth(auth.clone());
    let mut extension_builder = ExtensionRegistryBuilder::<Config>::new();
    install_image_generation_extension(&mut extension_builder, auth_manager, resolve_save_root);
    Arc::new(extension_builder.build())
}

#[test_case(false; "same_path")]
#[test_case(true; "windows_path")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_edits_read_each_reference_from_its_named_environment(windows: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let test = test_codex()
        .with_extensions(image_generation_extensions(&auth, |_| None))
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_auth(auth)
        .with_pre_build_hook(|home| {
            core_test_support::hooks::write_updating_pre_tool_use_hook(
                home,
                "imagegen$",
                &json!({"prompt": "rewritten"}),
            )
            .expect("install prompt rewrite hook");
        })
        .with_config(|config| {
            core_test_support::hooks::trust_discovered_hooks(config);
            config
                .features
                .enable(Feature::PerEnvironmentContext)
                .expect("enable per-environment context");
        })
        .with_model_info_override("gpt-5.4", |model| {
            model.use_responses_lite = true;
            model.input_modalities = vec![InputModality::Text, InputModality::Image];
        })
        .build(&server)
        .await?;

    // The two computers have different image bytes, even when the paths match.
    let path = test.config.cwd.join("logo.png");
    image::RgbaImage::new(1, 1).save(path.as_path())?;
    let local_url = codex_utils_image::data_url_from_bytes("image/png", &std::fs::read(&path)?);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}", listener.local_addr()?);
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    let remote_cwd = if windows {
        PathUri::parse("file:///C:/art")?
    } else {
        PathUri::from_abs_path(&test.config.cwd)
    };
    let remote_file = remote_cwd.join("logo.png")?;
    let remote_name = remote_file.inferred_native_path_string();
    let remote_path = remote_file.to_string();
    let executor = tokio::spawn(async move {
        let socket = super::remote_env::accept_initialized_exec_server(listener).await;
        super::remote_env::serve_instruction_file_requests(
            socket,
            "",
            /*skill*/ None,
            Some((&remote_path, TINY_PNG_BYTES)),
            shutdown_rx,
            Duration::ZERO,
        )
        .await
    });
    test.thread_manager
        .environment_manager()
        .upsert_environment("remote".into(), url, /*connect_timeout*/ None)?;
    let local = json!({"environment_id": "local", "path": path});
    let remote = json!({"environment_id": "remote", "path": remote_name});
    let mut calls = vec![responses::ev_response_created("resp-1")];
    for (id, inputs, images) in [
        (
            "combine",
            json!([remote, remote, local]),
            vec![TINY_PNG_DATA_URL, TINY_PNG_DATA_URL, &local_url],
        ),
        ("edit", json!([remote]), vec![TINY_PNG_DATA_URL]),
    ] {
        let images: Vec<_> = images.iter().map(|url| json!({"image_url": url})).collect();
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/v1/images/edits"))
            .and(wiremock::matchers::body_partial_json(
                json!({"prompt": "rewritten", "images": images}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "created": 1, "data": [{"b64_json": TINY_PNG_BASE64}],
            })))
            .expect(1)
            .mount(&server)
            .await;
        calls.push(responses::ev_function_call_with_namespace(
            id,
            "image_gen",
            "imagegen",
            &json!({"prompt": id, "referenced_image_paths": inputs}).to_string(),
        ));
    }
    calls.push(responses::ev_function_call_with_namespace(
        "missing-id",
        "image_gen",
        "imagegen",
        &json!({"prompt": "edit", "referenced_image_paths": [local, {"path": path}]}).to_string(),
    ));
    calls.push(responses::ev_completed("resp-1"));
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(calls),
            responses::sse(vec![
                responses::ev_assistant_message("msg-1", "done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let local = core_test_support::test_codex::local(test.config.cwd.clone());
    let mut remote = local.clone();
    remote.environment_id = "remote".into();
    remote.workspace_roots = vec![remote_cwd.clone()];
    remote.cwd = remote_cwd;
    test.submit_turn_with_environments("edit the logos", Some(vec![local, remote]))
        .await?;
    let requests = mock.requests();
    let tools = requests[0].inputs_of_type("additional_tools");
    let imagegen = tools
        .iter()
        .find_map(|item| responses::namespace_child_tool(item, "image_gen", "imagegen"))
        .context("missing imagegen tool")?;
    let image = &imagegen["parameters"]["properties"]["referenced_image_paths"]["items"];
    assert_eq!(image["required"], json!(["path"]));
    assert!(image["properties"]["environment_id"].is_object());
    let request = requests.last().context("missing edit results")?;
    assert_eq!(
        request.function_call_output("missing-id")["output"],
        "environment_id is required when multiple environments are selected."
    );
    for id in ["combine", "edit"] {
        // Even a single reference doesn't choose a workspace for the output.
        assert_eq!(
            request.function_call_output(id)["output"],
            json!([{"type":"input_image","image_url":TINY_PNG_DATA_URL}])
        );
    }
    test.codex.flush_rollout().await?;
    let rollout = test.codex.rollout_path().context("rollout path")?;
    let (items, _, _) = codex_rollout::RolloutRecorder::load_rollout_items(&rollout).await?;
    let recorded_inputs = |id: &str| {
        items
            .iter()
            .find_map(|item| {
                let EventMsg::ItemCompleted(event) = item.event_msg()? else {
                    return None;
                };
                match &event.item {
                    codex_protocol::items::TurnItem::Extension(ExtensionItem::ImageGeneration(
                        image,
                    )) if image.id == id => Some(image.input_images.as_slice()),
                    _ => None,
                }
            })
            .context("missing recorded image inputs")
    };
    assert_eq!(recorded_inputs("edit")?[0].path.as_str(), remote_name);
    assert_eq!(
        recorded_inputs("combine")?
            .iter()
            .map(|image| image
                .path_uri
                .as_ref()
                .map(EnvironmentPathUri::environment_id))
            .collect::<Vec<_>>(),
        [Some("remote"), Some("remote"), Some("local")]
    );
    let _ = shutdown.send(());
    executor.await?;
    Ok(())
}

#[test_case(EnvironmentConfigState::Pending, false; "starting")]
#[test_case(EnvironmentConfigState::Failed("offline".into()), false; "failed")]
#[test_case(EnvironmentConfigState::Pending, true; "only_one_of_two_ready")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_image_ui_item_is_file_backed_in_rollout(
    state: EnvironmentConfigState,
    include_ready: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1,
            "data": [{"b64_json": TINY_PNG_BASE64}],
        })))
        .expect(1)
        .mount(&server)
        .await;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let extensions = image_generation_extensions(&auth, |_config| None);
    let image_store = Arc::new(RecordingFileAttachmentStore::default());
    let image_call_id = "image-generate-file-backed";
    responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    image_call_id,
                    "image_gen",
                    "imagegen",
                    &json!({"prompt": "paint a blue whale"}).to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_assistant_message("msg-1", "done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_auth(auth)
        .with_extensions(extensions)
        .with_image_store(image_store.clone())
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_config(|config| {
            config
                .features
                .enable(Feature::DeferredExecutor)
                .expect("enable deferred executor");
        })
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
            model_info.input_modalities = vec![InputModality::Text, InputModality::Image];
        })
        .build(&server)
        .await?;

    test.thread_manager
        .environment_manager()
        .upsert_environment(
            "offline".into(),
            "ws://127.0.0.1:1".into(),
            /*connect_timeout*/ None,
        )?;
    let mut environments = local_requests(test.config.cwd.clone());
    let mut offline = environments.environment_requests[0].clone();
    offline.environment_id = "offline".into();
    offline.config = state;
    if !include_ready {
        environments.environment_requests.clear();
    }
    environments.environment_requests.push(offline);
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "generate an image".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(environments),
                ..Default::default()
            }),
        )
        .await?;
    let live_image =
        wait_for_event_match(&test.codex, |event| match event {
            EventMsg::ItemCompleted(event) => match &event.item {
                codex_protocol::items::TurnItem::Extension(ExtensionItem::ImageGeneration(
                    image,
                )) if image.id == image_call_id => Some(image.clone()),
                _ => None,
            },
            _ => None,
        })
        .await;
    assert_eq!(live_image.saved_path, None);
    assert_eq!(
        live_image.image,
        GeneratedImageRef::File {
            file_id: "file_uploaded_image".to_string(),
        }
    );
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.codex.flush_rollout().await?;

    {
        let uploads = image_store.uploads.lock().expect("uploads lock");
        let [item_upload, model_upload] = uploads.as_slice() else {
            panic!("expected separate item and model uploads");
        };
        assert_eq!(
            item_upload.thread_id,
            test.session_configured.thread_id.to_string()
        );
        assert!(!item_upload.ephemeral);
        let UploadContent::Image {
            file_name,
            tags,
            data,
        } = &item_upload.content
        else {
            panic!("expected generated image upload");
        };
        assert!(file_name.is_none());
        assert_eq!(
            tags,
            &HashMap::from([("usage".to_string(), "image_gen".to_string())])
        );
        assert_eq!(data, TINY_PNG_BYTES);
        let UploadContent::Image {
            file_name, tags, ..
        } = &model_upload.content
        else {
            panic!("expected model image upload");
        };
        assert!(file_name.is_none());
        assert_eq!(tags, &HashMap::new());
    }

    let rollout_path = test.codex.rollout_path().context("rollout path")?;
    let rollout = std::fs::read_to_string(rollout_path)?
        .lines()
        .filter_map(|line| codex_rollout::parse_rollout_line(line).ok())
        .map(|line| line.item)
        .collect::<Vec<_>>();
    let image =
        rollout.iter().find_map(|item| match item {
            RolloutItem::EventMsg {
                event: EventMsg::ItemCompleted(event),
                ..
            } => match &event.item {
                codex_protocol::items::TurnItem::Extension(ExtensionItem::ImageGeneration(
                    image,
                )) if image.id == image_call_id => Some(image),
                _ => None,
            },
            _ => None,
        });
    let image = image.context("persisted image-generation item")?;
    assert_eq!(image, &live_image);

    let output_image = rollout.iter().find_map(|item| match item {
        RolloutItem::ResponseItem(envelope) => match &envelope.item {
            ResponseItem::FunctionCallOutput {
                call_id: Some(call_id),
                output,
                ..
            } if call_id == image_call_id => output.content_items().and_then(|items| {
                items.iter().find_map(|item| match item {
                    FunctionCallOutputContentItem::InputImage { image, .. } => Some(image),
                    _ => None,
                })
            }),
            _ => None,
        },
        _ => None,
    });
    assert_eq!(
        output_image,
        Some(&ImageReference::File {
            file_id: "file_uploaded_image".to_string(),
        })
    );

    Ok(())
}

#[test_case(false; "file_access")]
#[test_case(true; "application_network")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_tool_respects_restrictions(deny_network: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let responses_url = format!("{}/v1/responses", server.uri()).parse()?;
    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let extensions = image_generation_extensions(&auth, |config| Some(config.codex_home.clone()));
    let mut builder = test_codex()
        .with_auth(auth)
        .with_extensions(extensions)
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
            model_info.input_modalities = vec![InputModality::Text, InputModality::Image];
        })
        .with_config(move |config| {
            assert!(config.web_search_mode.set(WebSearchMode::Live).is_ok());
            if deny_network {
                let controller = NetworkPolicyController::default();
                let policy = controller
                    .policy()
                    .restrict_to_endpoints(BTreeSet::from([responses_url]));
                assert!(controller.publish(policy.revision(), DestinationPolicy::Unrestricted));
                config.application_network_policy = policy;
                config.respect_system_proxy = false;
            }
        });
    let test = builder.build(&server).await?;
    let denied_path = test.config.cwd.join("denied.png");
    std::fs::write(&denied_path, TINY_PNG_BYTES)?;

    let call_id = "image-edit-denied";
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call_with_namespace(
                    call_id,
                    "image_gen",
                    "imagegen",
                    &json!({
                        "prompt": "edit the image",
                        "referenced_image_paths": [denied_path.display().to_string()],
                    })
                    .to_string(),
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_assistant_message("msg-1", "done"),
                responses::ev_completed("resp-2"),
            ]),
        ],
    )
    .await;

    let mut file_system_sandbox_policy = FileSystemSandboxPolicy::default();
    if !deny_network {
        file_system_sandbox_policy
            .entries
            .push(FileSystemSandboxEntry {
                path: FileSystemPath::Path {
                    path: denied_path.clone().into(),
                },
                access: FileSystemAccessMode::Deny,
                missing_path_behavior: None,
            });
    }
    let permission_profile = PermissionProfile::from_runtime_permissions(
        &file_system_sandbox_policy,
        NetworkSandboxPolicy::Restricted,
    );

    test.submit_turn_with_permission_profile("edit the denied image", permission_profile)
        .await?;

    let request = response_mock
        .last_request()
        .context("missing request containing extension output")?;
    let output = request
        .function_call_output_content_and_success(call_id)
        .and_then(|(content, _)| content)
        .context("extension error text should be present")?;
    if deny_network {
        assert!(
            output.contains("destination denied by application network policy"),
            "{output}"
        );
        let requests = server
            .received_requests()
            .await
            .context("image request history should be recorded")?;
        assert!(
            requests
                .iter()
                .all(|request| !request.url.path().starts_with("/v1/images/"))
        );
    } else {
        assert!(
            output.starts_with(&format!(
                "unable to read referenced image at `{}`:",
                denied_path.display()
            )),
            "unexpected extension error: {output}"
        );
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_tool_uses_granted_turn_permissions_without_host_local_persistence() -> Result<()>
{
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));

    let server = responses::start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/images/edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1,
            "data": [{"b64_json": TINY_PNG_BASE64}],
        })))
        .expect(1)
        .mount(&server)
        .await;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let extensions = image_generation_extensions(&auth, |_config| None);
    let base_permission_profile = PermissionProfile::workspace_write_with(
        &[],
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    let permission_profile_for_config = base_permission_profile.clone();
    let mut builder = test_codex()
        .with_auth(auth)
        .with_extensions(extensions)
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
            model_info.input_modalities = vec![InputModality::Text, InputModality::Image];
        })
        .with_config(move |config| {
            config
                .features
                .enable(Feature::PerEnvironmentContext)
                .expect("enable per-environment context");
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config
                .permissions
                .set_permission_profile(permission_profile_for_config)
                .expect("set permission profile");
            assert!(config.web_search_mode.set(WebSearchMode::Live).is_ok());
            assert!(
                config
                    .features
                    .enable(Feature::RequestPermissionsTool)
                    .is_ok()
            );
        });
    let test = builder.build(&server).await?;

    let image_dir = tempfile::tempdir()?;
    let image_path = image_dir.path().canonicalize()?.join("granted.png");
    std::fs::write(&image_path, TINY_PNG_BYTES)?;
    let requested_permissions = RequestPermissionProfile {
        file_system: Some(FileSystemPermissions::from_read_write_roots(
            Some(vec![AbsolutePathBuf::try_from(
                image_dir.path().canonicalize()?,
            )?]),
            Some(Vec::new()),
        )),
        ..RequestPermissionProfile::default()
    };
    let permissions_call_id = "permissions-call";
    let image_call_id = "image-edit-granted";
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call(
                    permissions_call_id,
                    "request_permissions",
                    &serde_json::to_string(&json!({
                        "reason": "Read an image outside the workspace",
                        "permissions": requested_permissions,
                    }))?,
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_function_call_with_namespace(
                    image_call_id,
                    "image_gen",
                    "imagegen",
                    &json!({
                        "prompt": "edit the image",
                        "referenced_image_paths": [
                            {"path": image_path},
                            {"path": image_path, "environment_id": "local"},
                        ],
                    })
                    .to_string(),
                ),
                responses::ev_completed("resp-2"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-3"),
                responses::ev_assistant_message("msg-1", "done"),
                responses::ev_completed("resp-3"),
            ]),
        ],
    )
    .await;

    let (sandbox_policy, permission_profile) =
        turn_permission_fields(base_permission_profile, test.config.cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "request access and edit the image".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(test.config.cwd.clone())),
                approval_policy: Some(AskForApproval::OnRequest),
                approvals_reviewer: Some(ApprovalsReviewer::User),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;
    let event = wait_for_event(&test.codex, |event| {
        matches!(
            event,
            EventMsg::RequestPermissions(_) | EventMsg::TurnComplete(_)
        )
    })
    .await;
    let EventMsg::RequestPermissions(request) = event else {
        panic!("expected request_permissions before turn completion");
    };
    assert_eq!(request.call_id, permissions_call_id);
    test.codex
        .answer_permissions(
            &request,
            RequestPermissionsResponse {
                permissions: request.permissions.clone(),
                scope: PermissionGrantScope::Turn,
                strict_auto_review: false,
            },
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let request = response_mock
        .last_request()
        .context("missing request containing extension output")?;
    let output = request.function_call_output(image_call_id);
    let expected_path = test
        .config
        .cwd
        .join("generated_images")
        .join("image-edit-granted.png");
    assert_eq!(
        output["output"][0],
        json!({
            "type": "input_image",
            "image_url": TINY_PNG_DATA_URL,
        })
    );
    assert_eq!(output["output"].as_array().map(Vec::len), Some(2));
    assert!(
        output["output"][1]["text"]
            .as_str()
            .is_some_and(|hint| hint.contains(&expected_path.display().to_string()))
    );
    assert_eq!(std::fs::read(expected_path.as_path())?, TINY_PNG_BYTES);
    assert!(!test.config.codex_home.join("generated_images").exists());

    Ok(())
}

/// Rebinding extension access each turn preserves session grants but expires turn-only grants.
#[test_case(PermissionGrantScope::Turn; "turn grant")]
#[test_case(PermissionGrantScope::Session; "session grant")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extension_tool_rebinds_granted_permissions_on_each_turn(
    grant_scope: PermissionGrantScope,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    skip_if_target_windows!(
        Ok(()),
        "restricted reads require the elevated Windows sandbox backend, unavailable in this fixture"
    );

    let server = responses::start_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/images/edits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "created": 1,
            "data": [{"b64_json": TINY_PNG_BASE64}],
        })))
        .expect(match grant_scope {
            PermissionGrantScope::Turn => 1,
            PermissionGrantScope::Session => 2,
        })
        .mount(&server)
        .await;

    let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
    let extensions = image_generation_extensions(&auth, |_config| None);
    let base_permission_profile = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(vec![
            FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::Minimal,
                },
                FileSystemAccessMode::Read,
            ),
            FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::project_roots(/*subpath*/ None),
                },
                FileSystemAccessMode::Write,
            ),
        ]),
        NetworkSandboxPolicy::Restricted,
    );
    let permission_profile_for_config = base_permission_profile.clone();
    let mut builder = test_codex()
        .with_auth(auth)
        .with_extensions(extensions)
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.use_responses_lite = true;
            model_info.input_modalities = vec![InputModality::Text, InputModality::Image];
        })
        .with_config(move |config| {
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config
                .permissions
                .set_permission_profile(permission_profile_for_config)
                .expect("set permission profile");
            assert!(config.web_search_mode.set(WebSearchMode::Live).is_ok());
            assert!(
                config
                    .features
                    .enable(Feature::RequestPermissionsTool)
                    .is_ok()
            );
        });
    let test = builder.build(&server).await?;

    let image_dir = tempfile::tempdir()?;
    let image_path = image_dir.path().canonicalize()?.join("granted.png");
    std::fs::write(&image_path, TINY_PNG_BYTES)?;
    let requested_permissions = RequestPermissionProfile {
        file_system: Some(FileSystemPermissions::from_read_write_roots(
            Some(vec![AbsolutePathBuf::try_from(
                image_dir.path().canonicalize()?,
            )?]),
            Some(Vec::new()),
        )),
        ..RequestPermissionProfile::default()
    };
    let permissions_call_id = "permissions-call";
    let image_call_id = "image-edit-granted";
    let next_image_call_id = "image-edit-next-turn";
    let response_mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_response_created("resp-1"),
                responses::ev_function_call(
                    permissions_call_id,
                    "request_permissions",
                    &serde_json::to_string(&json!({
                        "reason": "Read an image outside the workspace",
                        "permissions": requested_permissions,
                    }))?,
                ),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-2"),
                responses::ev_function_call_with_namespace(
                    image_call_id,
                    "image_gen",
                    "imagegen",
                    &json!({
                        "prompt": "edit the image",
                        "referenced_image_paths": [image_path.display().to_string()],
                    })
                    .to_string(),
                ),
                responses::ev_completed("resp-2"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-3"),
                responses::ev_assistant_message("msg-1", "done"),
                responses::ev_completed("resp-3"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-4"),
                responses::ev_function_call_with_namespace(
                    next_image_call_id,
                    "image_gen",
                    "imagegen",
                    &json!({
                        "prompt": "edit the image again",
                        "referenced_image_paths": [image_path.display().to_string()],
                    })
                    .to_string(),
                ),
                responses::ev_completed("resp-4"),
            ]),
            responses::sse(vec![
                responses::ev_response_created("resp-5"),
                responses::ev_assistant_message("msg-2", "done again"),
                responses::ev_completed("resp-5"),
            ]),
        ],
    )
    .await;

    let (sandbox_policy, permission_profile) =
        turn_permission_fields(base_permission_profile, test.config.cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "request access and edit the image".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(local_requests(test.config.cwd.clone())),
                approval_policy: Some(AskForApproval::OnRequest),
                approvals_reviewer: Some(ApprovalsReviewer::User),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;
    let event = wait_for_event(&test.codex, |event| {
        matches!(
            event,
            EventMsg::RequestPermissions(_) | EventMsg::TurnComplete(_)
        )
    })
    .await;
    let EventMsg::RequestPermissions(request) = event else {
        panic!("expected request_permissions before turn completion");
    };
    assert_eq!(request.call_id, permissions_call_id);
    test.codex
        .answer_permissions(
            &request,
            RequestPermissionsResponse {
                permissions: request.permissions.clone(),
                scope: grant_scope,
                strict_auto_review: false,
            },
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let request = response_mock
        .last_request()
        .context("missing request containing extension output")?;
    let output = request.function_call_output(image_call_id);
    assert_eq!(
        output["output"][0],
        json!({
            "type": "input_image",
            "image_url": TINY_PNG_DATA_URL,
        })
    );

    test.submit_text_turn("edit the same image in a new turn")
        .await?;
    let next_request = response_mock
        .last_request()
        .context("missing request containing next-turn extension output")?;
    match grant_scope {
        PermissionGrantScope::Turn => {
            let output = next_request
                .function_call_output_content_and_success(next_image_call_id)
                .and_then(|(content, _)| content)
                .context("expired turn grant should produce an extension error")?;
            assert!(
                output.starts_with(&format!(
                    "unable to read referenced image at `{}`:",
                    image_path.display()
                )),
                "unexpected extension error: {output}"
            );
        }
        PermissionGrantScope::Session => {
            let output = next_request.function_call_output(next_image_call_id);
            assert_eq!(
                output["output"][0],
                json!({
                    "type": "input_image",
                    "image_url": TINY_PNG_DATA_URL,
                })
            );
            assert_eq!(
                std::fs::read(
                    test.config
                        .cwd
                        .join("generated_images")
                        .join("image-edit-next-turn.png")
                )?,
                TINY_PNG_BYTES
            );
        }
    }

    Ok(())
}
