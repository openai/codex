use anyhow::Result;
use app_test_support::ChatGptAuthFixture;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_fake_paginated_rollout;
use app_test_support::create_fake_rollout;
use app_test_support::create_mock_responses_server_repeating_assistant;
use app_test_support::create_mock_responses_server_sequence;
use app_test_support::write_chatgpt_auth;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCError;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadArchiveParams;
use codex_app_server_protocol::ThreadArchiveResponse;
use codex_app_server_protocol::ThreadDeleteParams;
use codex_app_server_protocol::ThreadDeleteResponse;
use codex_app_server_protocol::ThreadDeletedNotification;
use codex_app_server_protocol::ThreadLoadedListParams;
use codex_app_server_protocol::ThreadLoadedListResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_config::types::AuthCredentialsStoreMode;
use codex_core::find_thread_path_by_id_str;
use codex_features::Feature;
use codex_guardian_v3::local_board_options as guardian_board_options;
use codex_message_board::LocalBoardOptions;
use codex_message_board::configure_local_board;
use codex_model_provider::DEFAULT_CHATGPT_BASE_URL;
use codex_protocol::ThreadId;
use codex_protocol::protocol::HistoryPosition;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSource;
use codex_state::DirectionalThreadSpawnEdgeStatus;
use codex_state::SqliteConfig;
use codex_state::StateRuntime;
use codex_state::ThreadMetadataBuilder;
use codex_utils_absolute_path::test_support::PathExt;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::path::Path;
use tempfile::TempDir;
use tokio::time::timeout;

const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[tokio::test]
async fn thread_delete_rejects_paginated_writer_owned_by_another_process() -> Result<()> {
    let server = create_mock_responses_server_repeating_assistant("Done").await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    let thread_id = create_fake_paginated_rollout(
        codex_home.path(),
        "2025-01-01T00-00-00",
        "2025-01-01T00:00:00Z",
        "owned",
        Some("mock_provider"),
        /*git_info*/ None,
    )?;
    let mut owner = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let _: ThreadResumeResponse = owner
        .request(|request_id| ClientRequest::ThreadResume {
            request_id,
            params: ThreadResumeParams {
                thread_id: thread_id.clone(),
                exclude_turns: true,
                ..Default::default()
            },
        })
        .await?;

    let mut other = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let error = delete_error(&mut other, delete_params(&thread_id)).await?;
    assert_eq!(error.error.code, -32600);
    assert_eq!(
        error.error.message,
        format!("thread {thread_id} already has an active writer")
    );
    timeout(DEFAULT_READ_TIMEOUT, owner.shutdown_gracefully()).await??;
    let _: ThreadDeleteResponse = other
        .request(|request_id| ClientRequest::ThreadDelete {
            request_id,
            params: ThreadDeleteParams {
                thread_id,
                saved_side_chat_ids: None,
            },
        })
        .await?;
    Ok(())
}

const RECEIPT_ERROR: &str =
    "-32603: Could not record the deletion with ChatGPT. Reconnect and try deleting again.";
const ENABLE_RECEIPTS: &str = "features.backend_first_thread_delete = true";
const DELETE_USER: &str = "user-delete-fixture";
const DELETE_ACCOUNT: &str = "eb8d010d-1f8a-40ab-9f4a-e57332893795";

fn configure_delete(home: &Path, features: &str) -> Result<()> {
    use base64::Engine;
    let claims = json!({
        "exp": chrono::Utc::now().timestamp() + 3600,
        "session_id": "session-a", "iss": "https://auth.openai.com",
        "https://api.openai.com/auth": {"chatgpt_user_id": DELETE_USER, "chatgpt_account_id": DELETE_ACCOUNT},
    });
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    write_chatgpt_auth(
        home,
        ChatGptAuthFixture::new(format!("e30.{payload}.c2ln"))
            .account_id(DELETE_ACCOUNT)
            .chatgpt_user_id(DELETE_USER)
            .chatgpt_account_id(DELETE_ACCOUNT)
            .plan_type("plus"),
        AuthCredentialsStoreMode::File,
    )?;
    std::fs::write(
        home.join("config.toml"),
        format!(
            "chatgpt_base_url = {DEFAULT_CHATGPT_BASE_URL:?}\ncli_auth_credentials_store = \"file\"\n{features}"
        ),
    )?;
    Ok(())
}

fn set_rollout_creator(path: &Path, user_id: &str) -> Result<()> {
    let rollout = std::fs::read_to_string(path)?;
    let (header, rest) = rollout.split_once('\n').expect("session metadata");
    let mut meta: serde_json::Value = serde_json::from_str(header)?;
    meta["payload"]["creator_user_id"] = json!(user_id);
    meta["payload"]["creator_account_id"] = json!(DELETE_ACCOUNT);
    std::fs::write(path, format!("{meta}\n{rest}"))?;
    Ok(())
}

async fn start_delete_server(
    home: &Path,
    features: &str,
) -> Result<(TestAppServer, std::sync::Arc<StateRuntime>)> {
    configure_delete(home, features)?;
    let state = StateRuntime::init(
        SqliteConfig::new_for_testing(home.abs()),
        "mock_provider".into(),
    )
    .await?;
    let app = TestAppServer::builder()
        .with_codex_home(home)
        .without_auto_env()
        .build_initialized()
        .await?;
    Ok((app, state))
}

async fn delete_fixture(
    home: &Path,
    minute: u8,
    user_id: &str,
    index: Option<&StateRuntime>,
) -> Result<(ThreadId, std::path::PathBuf)> {
    let thread_id = create_delete_test_rollout(home, minute, user_id)?;
    let id = ThreadId::from_string(&thread_id)?;
    let path = find_thread_path_by_id_str(home, &thread_id, /*state_db_ctx*/ None)
        .await?
        .expect("rollout fixture exists");
    if let Some(state) = index {
        let metadata =
            ThreadMetadataBuilder::new(id, path.clone(), chrono::Utc::now(), SessionSource::Cli)
                .with_creator_user_id(Some(user_id.to_string()))
                .with_creator_account_id(Some(DELETE_ACCOUNT.to_string()))
                .build("mock_provider");
        state.upsert_thread(&metadata).await?;
    } else {
        set_rollout_creator(&path, user_id)?;
    }
    Ok((id, path))
}

async fn delete_thread(app: &mut TestAppServer, id: ThreadId) -> Result<ThreadDeleteResponse> {
    app.request(|request_id| ClientRequest::ThreadDelete {
        request_id,
        params: delete_params(&id.to_string()),
    })
    .await
}

#[test_case::test_case(false; "default_off")]
#[test_case::test_case(true; "enabled")]
#[tokio::test]
async fn thread_delete_requires_backend_acknowledgment_only_when_enabled(
    enabled: bool,
) -> Result<()> {
    let codex_home = TempDir::new()?;
    let home = codex_home.path();
    std::fs::write(home.join("requirements.toml"), "[application.network]")?;
    let features = if enabled { ENABLE_RECEIPTS } else { "" };
    let (mut app, state) = start_delete_server(home, features).await?;
    let (id, rollout_path) = delete_fixture(home, /*minute*/ 0, DELETE_USER, Some(&state)).await?;
    let result = delete_thread(&mut app, id).await;
    if enabled {
        assert_eq!(
            result.expect_err("offline deletion").to_string(),
            RECEIPT_ERROR
        );
    } else {
        result?;
    }
    assert_eq!(rollout_path.exists(), enabled);
    assert_eq!(state.get_thread(id).await?.is_some(), enabled);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_delete_shares_one_deadline_across_signed_receipts() -> Result<()> {
    use core_test_support::runtime_auth::PROBE_SERVER;
    use core_test_support::runtime_auth::run_harness_through_proxy_with_env;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::path;

    const EXPECTED_IDS: &str = "CODEX_TEST_DELETE_EXPECTED_IDS";
    if std::env::var_os(PROBE_SERVER).is_none() {
        let server = MockServer::start().await;
        Mock::given(path("/agent/register"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "runtime_agent_instance_id": "runtime-delete", "agent_host_id": "host-a",
                "actor": {"kind": "chatgpt", "user_id": DELETE_USER, "account_id": DELETE_ACCOUNT},
            })))
            .mount(&server)
            .await;
        const EVENTS: &str = "/backend-api/codex/analytics-events/events";
        // The first acknowledgment misses the deadline. The retry succeeds immediately.
        for delay in [6, 0] {
            Mock::given(path(EVENTS))
                .and(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::header_regex(
                    "authorization",
                    "^AgentAssertion .+",
                ))
                .respond_with(
                    ResponseTemplate::new(204).set_delay(std::time::Duration::from_secs(delay)),
                )
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }
        let expected = tempfile::NamedTempFile::new()?;
        run_harness_through_proxy_with_env(
            &server,
            "suite::v2::thread_delete::thread_delete_shares_one_deadline_across_signed_receipts",
            /*realtime_target*/ None,
            &[(EXPECTED_IDS, expected.path().to_str())],
        )
        .await?;

        // Check both attempts here, where an assertion failure fails the test.
        let eligible: Vec<String> = serde_json::from_reader(expected.as_file())?;
        let requests = server.received_requests().await.unwrap();
        let batches: Vec<_> = requests.iter().filter(|r| r.url.path() == EVENTS).collect();
        assert_eq!(batches.len(), 2);
        for request in batches {
            let body: serde_json::Value = request.body_json()?;
            let mut ids: Vec<_> = body["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["event_params"]["thread_id"].as_str().unwrap())
                .collect();
            ids.sort_unstable();
            assert_eq!(ids, eligible);
        }
        return Ok(());
    }

    let codex_home = TempDir::new()?;
    let home = codex_home.path();
    let features = format!(
        "{ENABLE_RECEIPTS}\nanalytics.enabled = false\n\
         features.runtime_agent_instances = {{ enabled = true, mode = 'assertion_only' }}"
    );
    let (mut app, state) = start_delete_server(home, &features).await?;
    let indexed = Some(state.as_ref());
    let (parent, path) = delete_fixture(home, /*minute*/ 0, DELETE_USER, indexed).await?;
    let mut threads = vec![(parent, path, true)];
    let mut eligible = vec![parent.to_string()];
    // The last two children have ownership metadata only in their rollout files.
    for (minute, owner, index) in [
        (1, DELETE_USER, indexed),
        (2, DELETE_USER, indexed),
        (3, DELETE_USER, indexed),
        (4, DELETE_USER, None),
        (5, "other-user", None),
    ] {
        let (id, path) = delete_fixture(home, minute, owner, index).await?;
        state
            .upsert_thread_spawn_edge(parent, id, DirectionalThreadSpawnEdgeStatus::Closed)
            .await?;
        threads.push((id, path, index.is_some()));
        if owner == DELETE_USER {
            eligible.push(id.to_string());
        }
    }
    eligible.sort_unstable();
    std::fs::write(std::env::var(EXPECTED_IDS)?, serde_json::to_vec(&eligible)?)?;

    let error = delete_thread(&mut app, parent)
        .await
        .expect_err("receipt deadline");
    assert_eq!(error.to_string(), RECEIPT_ERROR);
    for (id, path, was_indexed) in &threads {
        assert!(path.exists());
        assert_eq!(state.get_thread(*id).await?.is_some(), *was_indexed);
    }

    delete_thread(&mut app, parent).await?;
    // Siblings are listed by ID and deleted in reverse order, parent last.
    threads[1..].sort_by_key(|(id, _, _)| id.to_string());
    for (id, path, _) in threads.into_iter().rev() {
        assert!(!path.exists());
        assert!(state.get_thread(id).await?.is_none());
        let event: ThreadDeletedNotification = timeout(
            DEFAULT_READ_TIMEOUT,
            app.read_notification("thread/deleted"),
        )
        .await??;
        assert_eq!(event.thread_id, id.to_string());
    }
    Ok(())
}

fn delete_params(thread_id: &str) -> ThreadDeleteParams {
    ThreadDeleteParams {
        thread_id: thread_id.to_owned(),
        saved_side_chat_ids: None,
    }
}

async fn delete_error(app: &mut TestAppServer, params: ThreadDeleteParams) -> Result<JSONRPCError> {
    let request = app.send_thread_delete_request(params).await?;
    timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_error_message(RequestId::Integer(request)),
    )
    .await?
}

async fn loaded_thread_ids(app: &mut TestAppServer) -> Result<Vec<String>> {
    let loaded: ThreadLoadedListResponse = app
        .request(|request_id| ClientRequest::ThreadLoadedList {
            request_id,
            params: ThreadLoadedListParams::default(),
        })
        .await?;
    Ok(loaded.data)
}

#[tokio::test]
async fn thread_delete_image_preflight_failure_preserves_loaded_thread() -> Result<()> {
    let home = TempDir::new()?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let thread = app.start_thread(ThreadStartParams::default()).await?.thread;
    std::fs::write(home.path().join("rollout-images"), b"not a directory")?;
    let error = delete_error(&mut app, delete_params(&thread.id)).await?;
    assert!(error.error.message.contains("image"));
    assert_eq!(loaded_thread_ids(&mut app).await?, vec![thread.id]);
    Ok(())
}

#[tokio::test]
async fn thread_delete_retries_saved_side_chat_cleanup_only_for_its_parent() -> Result<()> {
    let home = TempDir::new()?;
    let home = home.path();
    let mut app = TestAppServer::builder()
        .with_codex_home(home)
        .build_initialized()
        .await?;
    let sqlite = SqliteConfig::new_for_testing(home.abs());
    let state = StateRuntime::init(sqlite.clone(), "mock_provider".into()).await?;
    let parent = ThreadId::new();
    let child = ThreadId::new();
    let filename = format!("rollout-2026-10-01T12-00-00-{child}.jsonl");
    let mut metadata = codex_state::ThreadMetadataBuilder::new(
        child,
        home.join(&filename),
        chrono::Utc::now(),
        codex_protocol::protocol::SessionSource::Cli,
    )
    .build("mock_provider");
    metadata.attached_thread_parent_id = Some(parent);
    metadata.thread_source = Some(ThreadSource::Feature(ThreadSource::TUI_SIDE_CHAT.into()));
    state.upsert_thread(&metadata).await?;
    let item =
        codex_rollout::RolloutItem::EventMsg(codex_protocol::protocol::EventMsg::UserMessage(
            codex_protocol::protocol::UserMessageEvent {
                images: Some(vec!["data:image/png;base64,YQ==".into()]),
                ..Default::default()
            },
        ));
    codex_rollout::externalize_rollout_images(
        home,
        codex_rollout::RolloutImageOwner::new(parent.into(), parent),
        &mut [item],
    )
    .await?;
    let params = ThreadDeleteParams {
        thread_id: parent.to_string(),
        saved_side_chat_ids: Some(vec![child.to_string()]),
    };

    // A moved rollout with a different fork parent overrides the stale attachment.
    let archive = home.join(codex_rollout::ARCHIVED_SESSIONS_SUBDIR);
    std::fs::create_dir_all(&archive)?;
    let moved = archive.join(filename);
    let meta = codex_protocol::protocol::SessionMeta {
        id: child,
        session_id: child.into(),
        forked_from_id: Some(ThreadId::new()),
        ..Default::default()
    };
    let line = json!({"timestamp":"2026-10-01T12:00:00Z", "type":"session_meta", "payload": meta});
    std::fs::write(&moved, format!("{line}\n"))?;
    let error = delete_error(&mut app, params.clone()).await?.error.message;
    assert!(error.contains("outside the TUI sidebar"), "{error}");
    std::fs::remove_file(moved)?;

    // Only the parent's image owner remains. If SQLite cleanup fails after
    // releasing it, the child attachment still proves the retry is valid.
    let pool = sqlite.open_read_write_pool(&sqlite.state_db_path()).await?;
    sqlx::query(
        "CREATE TRIGGER fail_delete BEFORE DELETE ON threads BEGIN SELECT RAISE(ABORT, 'cleanup failed'); END",
    )
    .execute(&pool)
    .await?;
    let error = delete_error(&mut app, params.clone()).await?.error.message;
    assert!(error.contains("failed to delete thread state"), "{error}");
    assert!(!codex_rollout::has_thread_images(home, &[parent]).await?);
    assert!(state.get_thread(child).await?.is_some());
    sqlx::query("DROP TRIGGER fail_delete")
        .execute(&pool)
        .await?;
    let _: ThreadDeleteResponse = app
        .request(|request_id| ClientRequest::ThreadDelete { request_id, params })
        .await?;
    assert!(state.get_thread(child).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn thread_delete_deletes_spawned_descendants() -> Result<()> {
    let codex_home = TempDir::new()?;
    // Guardian is disabled by default, so even an invalid storage path must be untouched.
    let guardian_database = codex_home.path().join("message_board_guardian_1.sqlite");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&guardian_database, &guardian_database)?;
    #[cfg(not(unix))]
    std::fs::create_dir(&guardian_database)?;

    let parent_id = create_delete_test_rollout(codex_home.path(), /*minute*/ 0, "parent")?;
    let child_id = create_delete_test_rollout(codex_home.path(), /*minute*/ 1, "child")?;
    let grandchild_id =
        create_delete_test_rollout(codex_home.path(), /*minute*/ 2, "grandchild")?;

    let state_db = StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(codex_home.path().abs()),
        "mock_provider".into(),
    )
    .await?;
    let parent_thread_id = ThreadId::from_string(&parent_id)?;
    let child_thread_id = ThreadId::from_string(&child_id)?;
    let grandchild_thread_id = ThreadId::from_string(&grandchild_id)?;
    for (parent, child, status) in [
        (
            parent_thread_id,
            child_thread_id,
            DirectionalThreadSpawnEdgeStatus::Closed,
        ),
        (
            child_thread_id,
            grandchild_thread_id,
            DirectionalThreadSpawnEdgeStatus::Open,
        ),
    ] {
        state_db
            .upsert_thread_spawn_edge(parent, child, status)
            .await?;
    }

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;

    let _: ThreadDeleteResponse = mcp
        .request(|request_id| ClientRequest::ThreadDelete {
            request_id,
            params: delete_params(&parent_id),
        })
        .await?;

    let mut deleted_ids = Vec::new();
    for _ in 0..3 {
        let deleted_notification: ThreadDeletedNotification = timeout(
            DEFAULT_READ_TIMEOUT,
            mcp.read_notification("thread/deleted"),
        )
        .await??;
        deleted_ids.push(deleted_notification.thread_id);
    }
    assert_eq!(deleted_ids, vec![grandchild_id, child_id, parent_id]);

    for thread_id in [parent_thread_id, child_thread_id, grandchild_thread_id] {
        assert_eq!(state_db.get_thread(thread_id).await?, None);
        let rollout_path = find_thread_path_by_id_str(
            codex_home.path(),
            &thread_id.to_string(),
            /*state_db_ctx*/ None,
        )
        .await?;
        assert!(
            rollout_path.is_none(),
            "expected active rollout for {thread_id} to be deleted"
        );
    }
    assert_eq!(
        state_db
            .list_thread_spawn_descendants(parent_thread_id)
            .await?,
        Vec::<ThreadId>::new()
    );
    #[cfg(unix)]
    assert_eq!(std::fs::read_link(&guardian_database)?, guardian_database);
    #[cfg(not(unix))]
    assert!(guardian_database.is_dir());
    Ok(())
}

#[tokio::test]
async fn thread_delete_preflights_external_fork_references_for_spawned_subtrees() -> Result<()> {
    let codex_home = TempDir::new()?;

    let parent_id = create_delete_test_rollout(codex_home.path(), /*minute*/ 0, "parent")?;
    let child_id = create_delete_test_rollout(codex_home.path(), /*minute*/ 1, "child")?;
    let external_id = create_delete_test_rollout(codex_home.path(), /*minute*/ 2, "external")?;
    let parent_thread_id = ThreadId::from_string(&parent_id)?;
    let child_thread_id = ThreadId::from_string(&child_id)?;
    let external_thread_id = ThreadId::from_string(&external_id)?;
    let parent_path = find_thread_path_by_id_str(
        codex_home.path(),
        &parent_thread_id.to_string(),
        /*state_db_ctx*/ None,
    )
    .await?
    .expect("parent rollout path");
    // With outbound requests denied, fork validation must win over the receipt error.
    let home = codex_home.path();
    std::fs::write(home.join("requirements.toml"), "[application.network]")?;
    configure_delete(home, ENABLE_RECEIPTS)?;
    set_rollout_creator(&parent_path, DELETE_USER)?;
    let external_path = find_thread_path_by_id_str(
        codex_home.path(),
        &external_thread_id.to_string(),
        /*state_db_ctx*/ None,
    )
    .await?
    .expect("external rollout path");
    let mut external_meta: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(external_path.as_path())?
            .lines()
            .next()
            .expect("external session metadata"),
    )?;
    external_meta["payload"]["history_base"] = serde_json::to_value(HistoryPosition {
        thread_id: parent_thread_id,
        end_ordinal_exclusive: 1,
        end_byte_offset: std::fs::metadata(parent_path.as_path())?.len(),
    })?;
    std::fs::write(external_path.as_path(), format!("{external_meta}\n"))?;

    let state_db = StateRuntime::init(
        SqliteConfig::new_for_testing(codex_home.path().abs()),
        "mock_provider".into(),
    )
    .await?;
    state_db
        .upsert_thread_spawn_edge(
            parent_thread_id,
            child_thread_id,
            DirectionalThreadSpawnEdgeStatus::Closed,
        )
        .await?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;

    let delete_err = delete_error(&mut mcp, delete_params(&parent_id)).await?;
    assert_eq!(
        delete_err.error.message,
        format!("cannot delete thread {parent_thread_id}: forked history still references it")
    );

    for thread_id in [parent_thread_id, child_thread_id, external_thread_id] {
        assert!(
            find_thread_path_by_id_str(
                codex_home.path(),
                &thread_id.to_string(),
                /*state_db_ctx*/ None,
            )
            .await?
            .is_some(),
            "expected rollout for {thread_id} to remain"
        );
    }
    assert_eq!(
        state_db
            .list_thread_spawn_descendants(parent_thread_id)
            .await?,
        vec![child_thread_id]
    );
    Ok(())
}

fn create_delete_test_rollout(codex_home: &Path, minute: u8, preview: &str) -> Result<String> {
    create_fake_rollout(
        codex_home,
        &format!("2025-01-01T00-{minute:02}-00"),
        &format!("2025-01-01T00:{minute:02}:00Z"),
        preview,
        Some("mock_provider"),
        /*git_info*/ None,
    )
}

#[tokio::test]
async fn thread_delete_handles_live_threads_before_rollout_exists() -> Result<()> {
    let codex_home = TempDir::new()?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let persisted_thread = mcp.start_thread(ThreadStartParams::default()).await?.thread;
    let rollout_path = find_thread_path_by_id_str(
        codex_home.path(),
        &persisted_thread.id,
        /*state_db_ctx*/ None,
    )
    .await?;
    assert_eq!(rollout_path, None);

    let _: ThreadDeleteResponse = mcp
        .request(|request_id| ClientRequest::ThreadDelete {
            request_id,
            params: ThreadDeleteParams {
                thread_id: persisted_thread.id,
                saved_side_chat_ids: None,
            },
        })
        .await?;

    let ThreadStartResponse { thread, .. } = mcp
        .start_thread(ThreadStartParams {
            ephemeral: Some(true),
            ..Default::default()
        })
        .await?;

    let delete_err = delete_error(&mut mcp, delete_params(&thread.id)).await?;
    let expected_message = format!(
        "thread is not persisted and cannot be deleted: {}",
        thread.id
    );
    assert_eq!(delete_err.error.message, expected_message);

    let mut data = loaded_thread_ids(&mut mcp).await?;
    data.sort();
    assert_eq!(data, vec![thread.id]);

    Ok(())
}

#[test_case::test_case(false; "guardian_disabled")]
#[test_case::test_case(true; "guardian_enabled")]
#[tokio::test]
async fn thread_delete_removes_persisted_boards_even_with_agent_feature_disabled(
    guardian_v3_enabled: bool,
) -> Result<()> {
    let server = create_mock_responses_server_sequence(vec![
        responses::sse(vec![
            responses::ev_function_call_with_namespace(
                "post",
                "collaboration",
                "post",
                &json!({"new_channel_name":"design", "text":"Persist this decision"}).to_string(),
            ),
            responses::ev_completed("post"),
        ]),
        responses::sse(vec![
            responses::ev_assistant_message("done", "Done"),
            responses::ev_completed("done"),
        ]),
    ])
    .await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .enable_feature(Feature::AgentMessageBoard)
        .enable_feature(Feature::MultiAgentV2)
        .with_extra_config("[features.guardianv3]\nenabled = false")
        .write(home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            history_mode: Some(codex_app_server_protocol::ThreadHistoryMode::Paginated),
            config: Some([("features.guardianv3.enabled".into(), json!(true))].into()),
            ..Default::default()
        })
        .await?
        .thread;
    let completed = app
        .start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread.id.clone(),
            input: vec![UserInput::Text {
                text: "Post the decision".into(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    assert_eq!(completed.turn.status, TurnStatus::Completed);

    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let pool = sqlite
        .open_read_only_pool(
            &sqlite.home().join("agent_message_board_1.sqlite"),
            /*busy_timeout*/ None,
        )
        .await?;
    assert_eq!(board_counts(&pool).await?, (1, 1, 2));
    let guardian_options = guardian_board_options();
    // A thread override cannot create a Guardian board on a server with GV3 disabled.
    assert!(
        !sqlite
            .home()
            .join("message_board_guardian_1.sqlite")
            .exists()
    );
    let retained_id = create_delete_test_rollout(home.path(), /*minute*/ 1, "Keep me")?;
    for owner in [&thread.id, &retained_id] {
        configure_local_board(
            &sqlite,
            &guardian_options,
            ThreadId::from_string(owner)?.into(),
            serde_json::from_value(json!({
                "template": {"version": 1, "channels": {"evidence": {}}}
            }))?,
        )
        .await?;
    }
    let guardian_pool = sqlite
        .open_read_only_pool(
            &sqlite.home().join(format!(
                "message_board_{}_1.sqlite",
                guardian_options.storage_namespace
            )),
            /*busy_timeout*/ None,
        )
        .await?;
    // Deleting a child must not delete the board owned by its surviving main thread.
    let child_id = create_delete_test_rollout(home.path(), /*minute*/ 2, "Child")?;
    StateRuntime::init(sqlite.clone(), "mock_provider".into())
        .await?
        .upsert_thread_spawn_edge(
            ThreadId::from_string(&thread.id)?,
            ThreadId::from_string(&child_id)?,
            DirectionalThreadSpawnEdgeStatus::Closed,
        )
        .await?;
    let _: ThreadDeleteResponse = app
        .request(|request_id| ClientRequest::ThreadDelete {
            request_id,
            params: ThreadDeleteParams {
                thread_id: child_id,
                saved_side_chat_ids: None,
            },
        })
        .await?;
    assert_eq!(board_counts(&guardian_pool).await?, (2, 0, 0));
    let _: ThreadArchiveResponse = app
        .request(|request_id| ClientRequest::ThreadArchive {
            request_id,
            params: ThreadArchiveParams {
                thread_id: thread.id.clone(),
            },
        })
        .await?;
    app.shutdown_gracefully().await?;

    MockResponsesConfig::new(&server.uri())
        .disable_feature(Feature::AgentMessageBoard)
        .with_extra_config(&format!(
            "[features.guardianv3]\nenabled = {guardian_v3_enabled}"
        ))
        .write(home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;
    assert_eq!(board_counts(&pool).await?, (1, 1, 2));
    assert_eq!(board_counts(&guardian_pool).await?, (2, 0, 0));
    let _: ThreadDeleteResponse = app
        .request(|request_id| ClientRequest::ThreadDelete {
            request_id,
            params: delete_params(&thread.id),
        })
        .await?;
    assert_eq!(board_counts(&pool).await?, (0, 0, 0));
    let mut expected_guardian_boards = vec![retained_id];
    if !guardian_v3_enabled {
        expected_guardian_boards.push(thread.id);
    }
    expected_guardian_boards.sort();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT board FROM channels ORDER BY board")
            .fetch_all(&guardian_pool)
            .await?,
        expected_guardian_boards
    );
    app.shutdown_gracefully().await?;
    Ok(())
}

#[test_case::test_case("agent_message_board_1.sqlite", false; "agent_board_guardian_disabled")]
#[test_case::test_case("agent_message_board_1.sqlite", true; "agent_board_guardian_enabled")]
#[test_case::test_case("message_board_guardian_1.sqlite", true; "guardian_board")]
#[tokio::test]
async fn thread_delete_recovers_only_corrupt_board_with_agent_feature_disabled(
    database_file: &str,
    guardian_v3_enabled: bool,
) -> Result<()> {
    let server = create_mock_responses_server_repeating_assistant("Done").await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri())
        .disable_feature(Feature::AgentMessageBoard)
        .with_extra_config(&format!(
            "[features.guardianv3]\nenabled = {guardian_v3_enabled}"
        ))
        .write(home.path())?;
    let thread_id = create_delete_test_rollout(home.path(), /*minute*/ 0, "Delete me")?;
    let retained_id = create_delete_test_rollout(home.path(), /*minute*/ 1, "Keep me")?;
    let corrupt = b"not a SQLite database";
    let database = home.path().join(database_file);
    std::fs::create_dir(&database)?;
    let (other_options, other_database_file, expected_other_counts_after_failure) =
        if database_file == "agent_message_board_1.sqlite" {
            (
                guardian_board_options(),
                "message_board_guardian_1.sqlite",
                (1, 0, 0),
            )
        } else {
            (
                LocalBoardOptions {
                    storage_namespace: "agent_message_board".into(),
                },
                "agent_message_board_1.sqlite",
                (0, 0, 0),
            )
        };
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    configure_local_board(
        &sqlite,
        &other_options,
        ThreadId::from_string(&thread_id)?.into(),
        serde_json::from_value(json!({
            "template": {"version": 1, "channels": {"evidence": {}}}
        }))?,
    )
    .await?;
    let other_pool = sqlite
        .open_read_only_pool(
            &home.path().join(other_database_file),
            /*busy_timeout*/ None,
        )
        .await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized()
        .await?;

    // An ordinary open failure must leave both storage and the thread intact.
    let error = delete_error(&mut app, delete_params(&thread_id)).await?;
    assert_eq!(error.error.code, -32603);
    assert!(database.is_dir());
    assert!(!home.path().join("db-backups").exists());
    // Agent cleanup runs first; its failure must leave Guardian evidence untouched.
    assert_eq!(
        board_counts(&other_pool).await?,
        expected_other_counts_after_failure
    );
    assert!(
        find_thread_path_by_id_str(home.path(), &thread_id, /*state_db_ctx*/ None)
            .await?
            .is_some()
    );
    std::fs::remove_dir(&database)?;
    std::fs::write(&database, corrupt)?;

    let _: ThreadDeleteResponse = app
        .request(|request_id| ClientRequest::ThreadDelete {
            request_id,
            params: delete_params(&thread_id),
        })
        .await?;
    assert_eq!(
        find_thread_path_by_id_str(home.path(), &thread_id, /*state_db_ctx*/ None).await?,
        None
    );
    assert!(
        find_thread_path_by_id_str(home.path(), &retained_id, /*state_db_ctx*/ None)
            .await?
            .is_some()
    );
    let backups =
        std::fs::read_dir(home.path().join("db-backups"))?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(backups.len(), 1);
    assert_eq!(
        std::fs::read(backups[0].path().join(database_file))?,
        corrupt
    );
    let pool = sqlite
        .open_read_only_pool(&database, /*busy_timeout*/ None)
        .await?;
    assert_eq!(board_counts(&pool).await?, (0, 0, 0));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT board FROM deleted_boards")
            .fetch_all(&pool)
            .await?,
        vec![thread_id]
    );
    assert_eq!(
        board_counts(&other_pool).await?,
        if guardian_v3_enabled {
            (0, 0, 0)
        } else {
            (1, 0, 0)
        }
    );
    other_pool.close().await;
    pool.close().await;
    app.shutdown_gracefully().await?;
    Ok(())
}

async fn board_counts(pool: &sqlx::SqlitePool) -> Result<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM channels),
                (SELECT COUNT(*) FROM posts),
                (SELECT COUNT(*) FROM subscriptions)",
    )
    .fetch_one(pool)
    .await?)
}
