use super::*;
use crate::app_server_session::SideChatStorage;
use crate::legacy_core::config::ConfigBuilder;
use crate::legacy_core::config::ConfigOverrides;
use crate::test_support::boxed_future;
use codex_config::LoaderOverrides;
use pretty_assertions::assert_eq;
use std::fs;
use std::path::Path;
use std::process::Command;

fn git(root: &Path, args: &[&str]) {
    let result = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn value(response: DynamicToolCallResponse) -> Value {
    assert!(response.success, "{response:?}");
    let [DynamicToolCallOutputContentItem::InputText { text }] = response.content_items.as_slice()
    else {
        panic!("expected text response")
    };
    serde_json::from_str(text).unwrap()
}

async fn start_server(
    config: &Config,
) -> color_eyre::Result<crate::app_server_session::AppServerSession> {
    let mut server = crate::start_embedded_app_server_for_picker(config).await?;
    let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (status, _status_rx) = tokio::sync::broadcast::channel(16);
    server
        .start_dynamic_tool_mcp(
            config.clone(),
            /*source_config*/ Default::default(),
            /*workspace_enabled*/ false,
            crate::app_event_sender::AppEventSender::new(events),
            status,
        )
        .await?;
    Ok(server)
}

#[tokio::test]
async fn creation_attaches_to_original_task_and_survives_service_restart() -> color_eyre::Result<()>
{
    boxed_future!(creation_attaches_to_original_task_and_survives_service_restart_scenario()).await
}

async fn creation_attaches_to_original_task_and_survives_service_restart_scenario()
-> color_eyre::Result<()> {
    let home = tempfile::tempdir()?;
    let responses =
        app_test_support::create_mock_responses_server_repeating_assistant("Ready").await;
    app_test_support::MockResponsesConfig::new(&responses.uri()).write(home.path())?;
    let repository = home.path().join("project");
    fs::create_dir(&repository)?;
    git(&repository, &["init", "--initial-branch=main"]);
    git(&repository, &["config", "core.autocrlf", "false"]);
    fs::write(repository.join("tracked.txt"), "base\n")?;
    git(&repository, &["add", "."]);
    git(&repository, &["commit", "-m", "base"]);
    fs::write(repository.join("tracked.txt"), "source edits\n")?;
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .harness_overrides(ConfigOverrides {
            cwd: Some(home.path().to_path_buf()),
            ..Default::default()
        })
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .build()
        .await?;
    let mut server = Box::pin(start_server(&config)).await?;
    let config_path = home.path().join("config.toml");
    let original = fs::read_to_string(&config_path)?;
    fs::write(
        &config_path,
        format!("{original}\n[mcp_servers.codex_tui]\nurl = 'http://127.0.0.1:1/mcp'\n"),
    )?;
    let error = Box::pin(server.start_thread(&config)).await.unwrap_err();
    assert!(error.to_string().contains("owns the TUI tools namespace"));
    fs::write(config_path, original)?;
    let started = Box::pin(server.start_thread(&config)).await?;
    assert!(started.task_tools_available);
    let thread_id = started.session.thread_id.to_string();
    let _: codex_app_server_protocol::TurnStartResponse = server
        .request_handle()
        .request_typed(ClientRequest::TurnStart {
            request_id: request_id(),
            params: codex_app_server_protocol::TurnStartParams {
                thread_id: thread_id.clone(),
                cwd: Some(home.path().to_path_buf()),
                environments: Some(serde_json::from_value(json!([
                    {"environmentId":"local", "cwd":repository}
                ]))?),
                input: vec![codex_app_server_protocol::UserInput::Text {
                    text: "Prepare to work".to_owned(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if matches!(server.next_event().await, Some(event) if matches!(&event.event, codex_app_server_client::AppServerEvent::ServerNotification(notification) if matches!(notification.as_ref(), codex_app_server_protocol::ServerNotification::TurnCompleted(_)))) { break; }
        }
    }).await?;
    let mut tools = ManagedWorktreeTools::new(&config, Default::default())
        .await
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    assert!(
        !tools
            .execute(
                server.request_handle(),
                Uuid::new_v4().to_string(),
                "create_worktree",
                json!({"async":true})
            )
            .await
            .success
    );
    assert!(!tools.manager.settings().root.exists());
    let mut ephemeral_config = config.clone();
    ephemeral_config.ephemeral = true;
    let ephemeral = Box::pin(server.start_thread(&ephemeral_config)).await?;
    let saved_side = Box::pin(server.fork_side_thread(
        &crate::test_support::client_settings(&config),
        config.clone(),
        /*parent_permissions*/ None,
        started.session.thread_id,
        /*selected_profile*/ None,
        SideChatStorage::Attached,
    ))
    .await?;
    for blocked in [ephemeral, saved_side] {
        let refused = tools
            .execute(
                server.request_handle(),
                blocked.session.thread_id.to_string(),
                "create_worktree",
                json!({"allowAsync":true}),
            )
            .await;
        assert!(!refused.success, "{refused:?}");
        assert!(
            format!("{refused:?}")
                .contains("Side conversations cannot retain worktree attachments")
        );
    }
    assert!(!tools.manager.settings().root.exists());
    assert!(tools.operations.lock().await.is_empty());
    let source = &mut tools.source_config;
    source.options.loader_overrides = LoaderOverrides::without_managed_config_for_tests();
    source
        .cli_overrides
        .push(("default_permissions".into(), "server-only".into()));
    let call = |tool: &'static str, arguments| {
        tools.execute(server.request_handle(), thread_id.clone(), tool, arguments)
    };
    let key = codex_config::loader::project_trust_key(&repository);
    let mut cli = tools.source_config.clone();
    cli.cli_overrides.push((
        "projects".into(),
        toml::Value::try_from(json!({&key: {"trust_level":"untrusted"}}))?,
    ));
    let mut managed = tools.source_config.clone();
    managed.options.loader_overrides.ignore_user_config = true;
    managed.options.cloud_config_bundle =
        codex_config::test_support::CloudConfigBundleFixture::loader_with_enterprise_config(
            format!("[projects.{key:?}]\ntrust_level = \"untrusted\"\n"),
        );
    for source in [cli, managed] {
        let restricted = ManagedWorktreeTools {
            source_config: source,
            ..tools.clone()
        };
        let refused = restricted
            .execute(
                server.request_handle(),
                thread_id.clone(),
                "create_worktree",
                json!({"async":true}),
            )
            .await;
        assert!(!refused.success, "{refused:?}");
        assert!(
            format!("{refused:?}").contains("explicitly untrusted"),
            "{refused:?}"
        );
        assert!(!tools.manager.settings().root.exists());
    }
    let pending = value(call("create_worktree", json!({"async":true})).await);
    let operation_id = pending["operationId"].as_str().unwrap();
    let created = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let result = value(
                call(
                    "get_worktree_creation_status",
                    json!({"operationId":operation_id}),
                )
                .await,
            );
            if result["type"] != "pending" {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_eq!(created["type"], "created");
    let checkout = PathBuf::from(created["worktree"]["root"].as_str().unwrap());
    assert_eq!(
        (
            fs::read_to_string(repository.join("tracked.txt"))?,
            fs::read_to_string(checkout.join("tracked.txt"))?
        ),
        ("source edits\n".to_owned(), "base\n".to_owned())
    );
    let read: ThreadReadResponse = server
        .request_handle()
        .request_typed(ClientRequest::ThreadRead {
            request_id: request_id(),
            params: ThreadReadParams {
                thread_id: thread_id.clone(),
                include_turns: false,
            },
        })
        .await?;
    assert_eq!(read.thread.cwd.as_path(), dunce::canonicalize(home.path())?);
    let fresh = ManagedWorktreeTools::new(&config, Default::default())
        .await
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    assert!(
        !fresh
            .execute(
                server.request_handle(),
                thread_id.clone(),
                "get_worktree_creation_status",
                json!({"operationId":operation_id})
            )
            .await
            .success
    );
    let page = attachments(&server.request_handle(), &thread_id, /*cursor*/ None)
        .await
        .map_err(|error| color_eyre::eyre::eyre!(error))?;
    assert_eq!(
        (page.data[0].attachment_type.as_str(), &page.data[0].payload),
        ("worktree", &created["worktree"])
    );
    assert_eq!(
        fresh
            .manager
            .owner(&checkout)
            .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?,
        Some(thread_id.clone())
    );
    assert!(
        !tools
            .execute(
                server.request_handle(),
                "another-task".to_owned(),
                "get_worktree_creation_status",
                json!({"operationId":operation_id})
            )
            .await
            .success
    );
    // APFS rejects invalid UTF-8 names; exercise this serialization panic on Linux.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStringExt;
        let invalid = home
            .path()
            .join(std::ffi::OsString::from_vec(b"invalid-\xff".to_vec()));
        fs::create_dir(&invalid)?;
        let mut supervised = ManagedWorktreeTools::new(&config, Default::default())
            .await
            .unwrap();
        let mut settings = supervised.manager.settings().clone();
        settings.root = invalid;
        supervised.manager = WorktreeManager::new(settings);
        let pending = value(
            supervised
                .execute(
                    server.request_handle(),
                    thread_id.clone(),
                    "create_worktree",
                    json!({"async":true}),
                )
                .await,
        );
        let result = tokio::time::timeout(Duration::from_secs(/*secs*/ 20), async {
            loop {
                let result = supervised
                    .execute(
                        server.request_handle(),
                        thread_id.clone(),
                        "get_worktree_creation_status",
                        json!({"operationId":pending["operationId"]}),
                    )
                    .await;
                if !result.success {
                    break result;
                }
                tokio::time::sleep(Duration::from_millis(/*millis*/ 20)).await;
            }
        })
        .await?;
        assert!(
            format!("{result:?}").contains("outcome is uncertain"),
            "{result:?}"
        );
        assert!(
            supervised
                .operations
                .lock()
                .await
                .values()
                .all(|operation| operation.result.is_some())
        );
        assert_eq!(supervised.manager.list(&repository).unwrap().len(), 1);
    }
    server.shutdown().await?;
    let mut resumed_server = Box::pin(start_server(&config)).await?;
    let resumed = Box::pin(resumed_server.resume_thread(
        &crate::test_support::client_settings(&config),
        config.clone(),
        codex_protocol::ThreadId::from_string(&thread_id)?,
        crate::app_server_session::ResumeModelSettings::RestoreFromThread,
    ))
    .await?;
    assert!(resumed.task_tools_available);
    assert_eq!(
        value(
            fresh
                .execute(
                    resumed_server.request_handle(),
                    thread_id.clone(),
                    "list_worktrees",
                    json!({})
                )
                .await
        )["data"][0]["root"],
        created["worktree"]["root"]
    );
    Box::pin(model_tests::exercise(
        &mut resumed_server,
        &responses,
        &config,
        &repository,
        &thread_id,
    ))
    .await?;
    resumed_server.shutdown().await?;
    Ok(())
}

#[path = "managed_worktree_model_tests.rs"]
mod model_tests;
