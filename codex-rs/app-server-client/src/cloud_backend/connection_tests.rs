#![cfg(test)]

//! Exercises native worker progress and reply attachment.

use super::*;
use crate::AppServerRequestHandle;
use futures::stream;
use pretty_assertions::assert_eq;
use std::sync::Mutex;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_bytes;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

async fn connect_with_requirements(
    device: &str,
    initial_workspace: &str,
    selected_workspace: &str,
) -> Result<crate::AppServerClient> {
    use codex_config::test_support::CloudConfigBundleFixture;

    let home = tempfile::tempdir()?;
    let path = home.path().join("requirements.toml");
    std::fs::write(&path, device)?;
    let overrides = codex_config::LoaderOverrides {
        system_requirements_path: Some(path),
        ..codex_config::LoaderOverrides::without_managed_config_for_tests()
    };
    let bundle =
        |contents: &str| CloudConfigBundleFixture::loader_with_enterprise_requirement(contents);
    let mut config = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(home.path().to_owned())
        .fallback_cwd(Some(home.path().to_owned()))
        .loader_overrides(overrides.clone())
        .cloud_config_bundle(bundle(initial_workspace))
        .without_project_context()
        .build()
        .await?;
    config.cli_auth_credentials_store_mode = codex_login::AuthCredentialsStoreMode::File;
    // Select another account after loading the startup configuration.
    std::fs::write(
        home.path().join("auth.json"),
        r#"{
        "auth_mode": "chatgpt",
        "tokens": {
            "id_token": "e30.e30.sig", "access_token": "e30.e30.sig",
            "refresh_token": "test", "account_id": "new-workspace"
        },
        "last_refresh": "2026-01-01T00:00:00Z"
    }"#,
    )?;
    connect_cli(
        &config,
        overrides,
        /*strict_config*/ false,
        async |_, auth, _| {
            assert_eq!(auth.get_account_id().as_deref(), Some("new-workspace"));
            Ok(bundle(selected_workspace))
        },
    )
    .await
}

#[tokio::test]
async fn cli_cloud_connects_when_workspace_execution_requirements_change() -> Result<()> {
    let device = r#"
allowed_sandbox_modes = ["read-only", "workspace-write"]
[features]
[network_proxy]
enabled = true
"#;
    let client = connect_with_requirements(
        device,
        r#"
additional_developer_instructions = "Use the local toolchain."
[features]
hooks = false
"#,
        r#"
additional_developer_instructions = "Use the workspace toolchain."
allowed_web_search_modes = ["cached"]
[features]
hooks = true
"#,
    )
    .await?;
    client.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cli_cloud_ignores_local_workload_grant_routes_and_revocations() -> Result<()> {
    let route = codex_config::test_support::WORKLOAD_GRANT;
    let malformed = route.split("partner_issuer").next().unwrap();
    let clear = "workload_grants = []";
    for (device, initial, selected) in [
        (clear, "", ""),
        (route, "", clear),
        ("", clear, route),
        (malformed, "", ""),
        ("", malformed, ""),
        ("", "", malformed),
    ] {
        let client = connect_with_requirements(device, initial, selected).await?;
        client.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn cli_cloud_rejects_a_change_to_client_transport() {
    let result = connect_with_requirements(
        "",
        "[features]\nsystem_proxy_fallback = false",
        "[features]\nsystem_proxy_fallback = true",
    )
    .await;
    assert_eq!(
        result.err().expect("client transport changed").to_string(),
        "Managed Cloud login requirements changed. Reopen Codex to reload them."
    );
}

#[tokio::test]
async fn cli_cloud_rejects_device_policy_even_when_the_workspace_also_sets_it() {
    for policy in [
        "[features]\nhooks = true",
        "workload_grants = []\n[features]\nhooks = true",
        "workload_grants = 42\n[features]\nhooks = true",
        r#"additional_developer_instructions = "Use the approved toolchain.""#,
    ] {
        let result = connect_with_requirements(policy, policy, policy).await;
        assert_eq!(
            result
                .err()
                .expect("device policy cannot be delivered to Cloud")
                .to_string(),
            "Cloud cannot enforce managed execution requirements"
        );
    }
}

#[tokio::test]
async fn cli_cloud_rejects_a_disallowed_workspace() {
    let device = r#"allowed_chatgpt_workspaces = ["allowed-workspace"]"#;
    let result = connect_with_requirements(device, "", "").await;
    assert_eq!(
        result
            .err()
            .expect("selected workspace is prohibited")
            .to_string(),
        "Sign in with ChatGPT and reopen Codex to use Cloud."
    );
}

#[tokio::test]
async fn cli_cloud_checks_policy_for_the_workspace_selected_at_connect() {
    let result =
        connect_with_requirements("", "", r#"allowed_approval_policies = ["never"]"#).await;
    assert_eq!(
        result
            .err()
            .expect("Cloud must reject the new policy")
            .to_string(),
        "Cloud cannot enforce managed execution requirements"
    );
}

#[tokio::test]
async fn rejected_metadata_requests_preserve_the_loaded_cloud_thread() -> Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let config = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(home.path().to_owned())
        .fallback_cwd(Some(home.path().to_owned()))
        .without_project_context()
        .build()
        .await?;
    let mut requests = requests::Requests {
        client: std::sync::Arc::new(cloud::Client::new(
            &config.http_client_factory(),
            &server.uri(),
            cloud::Credentials::new("synthetic-bearer", "synthetic-account")?,
        )?),
        account: protocol::GetAccountResponse {
            user_id: None,
            account: None,
            requires_openai_auth: true,
            workspace_routing: None,
        },
        loaded: Some(Box::new(serde_json::from_value(serde_json::json!({
            "thread": {
                "id": "t", "sessionId": "t", "preview": "", "ephemeral": false,
                "modelProvider": "openai", "createdAt": 0, "updatedAt": 0,
                "status": {"type": "idle"}, "cwd": home.path(), "cliVersion": "",
                "source": "cli", "turns": [], "name": "Old",
                "section": {"id":"s","name":"Pinned"}, "sectionEnteredAt": 42,
            },
            "model": "test", "modelProvider": "openai", "cwd": home.path(),
            "approvalPolicy": "never", "approvalsReviewer": "user",
            "sandbox": {"type": "readOnly"},
        }))?)),
        user_config_files: vec![],
        warned_partial_history: None,
    };
    Mock::given(method("POST"))
        .and(path(
            "/oaiproto.codex_app_server_backend.ThreadService/SetThreadName",
        ))
        .and(body_bytes(b"\x00\x00\x00\x00\x08\x0a\x01t\x12\x03New"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;

    let (output, mut notifications) = mpsc::unbounded_channel();
    let mut replies = Replies::default();
    let read = protocol::ThreadReadParams {
        thread_id: "t".into(),
        include_turns: false,
    };
    let rejected = handle_request(
        protocol::ClientRequest::ThreadSetName {
            request_id: protocol::RequestId::Integer(1),
            params: protocol::ThreadSetNameParams {
                thread_id: "t".into(),
                name: " New ".into(),
            },
        },
        cloud::SubmissionMode::StartIfIdle,
        /*environment*/ None,
        /*download*/ None,
        &mut requests,
        &mut replies,
        &output,
    )
    .await;
    assert!(rejected.unwrap_err().is::<cloud::MutationError>());
    // Only the explicit feature rejection should select device-only pins.
    for (status, message, code) in [
        ("3", "thread sections are not enabled", -32601),
        ("3", "invalid cursor", -32000),
        ("14", "unavailable", -32000),
    ] {
        let _mock = Mock::given(path(
            "/oaiproto.codex_app_server_backend.ThreadService/ListThreads",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/grpc")
                .insert_header("grpc-status", status)
                .insert_header("grpc-message", message),
        )
        .expect(1)
        .mount_as_scoped(&server)
        .await;
        let request = protocol::ClientRequest::ThreadList {
            request_id: protocol::RequestId::Integer(2),
            params: serde_json::from_value(
                serde_json::json!({"sectionId": "s", "sortKey": "section_position"}),
            )?,
        };
        let result = handle_request(
            request,
            cloud::SubmissionMode::StartIfIdle,
            /*environment*/ None,
            /*download*/ None,
            &mut requests,
            &mut replies,
            &output,
        )
        .await;
        assert_eq!(request_result(result).unwrap_err().code, code);
    }
    let rejected = requests
        .handle(
            protocol::ClientRequest::ThreadSectionMove {
                request_id: protocol::RequestId::Integer(3),
                params: serde_json::from_value(
                    serde_json::json!({"threadId": "t", "sectionId": null}),
                )?,
            },
            cloud::SubmissionMode::StartIfIdle,
            /*environment*/ None,
            Vec::new(),
            &output,
        )
        .await;
    assert!(matches!(rejected, Err(error) if error.is::<cloud::MutationError>()));
    let row = &requests.loaded.as_ref().unwrap().thread;
    assert_eq!(row.section_entered_at, Some(42));
    assert_eq!(row.section.as_ref().unwrap().id, "s");
    assert_eq!(
        requests.read_thread(&read, /*status*/ None, /*parked*/ None)?["thread"]["name"],
        "Old"
    );
    assert!(notifications.try_recv().is_err());
    Ok(())
}

#[test]
fn queued_archive_rechecks_the_saved_login_before_sending() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(archive_with_blocked_login(/*shutdown*/ false))?;
    runtime.block_on(archive_with_blocked_login(/*shutdown*/ true))
}

async fn archive_with_blocked_login(shutdown: bool) -> Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let catalog = preview::tests::saved_preview_catalog(home.path(), &server.uri()).await?;
    let policy = codex_http_client::OutboundProxyPolicy::ReqwestDefault;
    let http = codex_http_client::HttpClientFactory::new(policy);
    let auth = cloud::Credentials::new(&catalog.login.token, &catalog.login.account)?;
    let client = cloud::Client::new(&http, &server.uri(), auth)?;
    let account = serde_json::from_value(serde_json::json!({"requiresOpenaiAuth": true}))?;
    let worker = start_worker(client, catalog, account, /*title_client*/ None, vec![]);
    let AppServerRequestHandle::Cloud(handle) = worker.request_handle() else {
        unreachable!()
    };
    assert!(handle.preview_login_is_current().await);
    // Hold this runtime's only blocking thread so the saved login read cannot finish.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (started, ready) = tokio::sync::oneshot::channel();
    let reader = tokio::task::spawn_blocking(move || {
        let _ = started.send(());
        let _ = held.recv();
    });
    ready.await?;
    let mut archive = Box::pin(handle.request(protocol::ClientRequest::ThreadArchive {
        request_id: protocol::RequestId::Integer(1),
        params: protocol::ThreadArchiveParams {
            thread_id: "t".into(),
        },
    }));
    // On this single-threaded runtime the worker cannot dequeue until we yield.
    assert!(futures::poll!(&mut archive).is_pending());
    std::fs::remove_file(home.path().join("auth.json"))?;
    // The mock rejects every RPC. A server rejection still proves the command reached it.
    let interrupt = handle.request(protocol::ClientRequest::TurnInterrupt {
        request_id: protocol::RequestId::Integer(2),
        params: protocol::TurnInterruptParams {
            thread_id: "other".into(),
            turn_id: "turn".into(),
        },
    });
    let timeout = std::time::Duration::from_secs(/*secs*/ 3);
    assert!(tokio::time::timeout(timeout, interrupt).await??.is_err());
    assert!(futures::poll!(&mut archive).is_pending());
    if shutdown {
        // Fill the deferred queue so shutdown cannot rely on another receive.
        let restores = (0..32).map(|n| {
            handle.request(protocol::ClientRequest::ThreadUnarchive {
                request_id: protocol::RequestId::Integer(3 + n),
                params: protocol::ThreadUnarchiveParams {
                    thread_id: n.to_string(),
                },
            })
        });
        let mut restores = Box::pin(futures::future::try_join_all(restores));
        assert!(futures::poll!(&mut restores).is_pending());
        worker.shutdown().await?;
        assert!(restores.await?.iter().all(Result::is_err));
        assert!(archive.await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 33);
        return Ok(());
    }
    drop(release);
    reader.await?;
    let error = archive.await.unwrap_err();
    worker.shutdown().await?;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(error.get_ref().unwrap().is::<CloudRecoverySignInChanged>());
    Ok(())
}

#[tokio::test]
async fn failed_archive_loaded_list_tracks_attachment_not_cached_metadata() -> Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let mut config = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(home.path().to_owned())
        .fallback_cwd(Some(home.path().to_owned()))
        .without_project_context()
        .build()
        .await?;
    config.cli_auth_credentials_store_mode = codex_login::AuthCredentialsStoreMode::File;
    let storage = config.auth_config();
    let token = "e30.e30.sig";
    let account = "synthetic-account";
    let auth = serde_json::from_value(serde_json::json!({
        "auth_mode": "chatgpt",
        "tokens": {
            "id_token": token, "access_token": token, "refresh_token": "test", "account_id": account,
        },
        "last_refresh": "2026-01-01T00:00:00Z",
    }))?;
    codex_login::save_auth(
        home.path(),
        &auth,
        storage.auth_credentials_store_mode,
        storage.keyring_backend_kind,
    )?;

    let cached = Box::new(serde_json::from_value::<protocol::ThreadResumeResponse>(
        serde_json::json!({
            "thread": {
                "id": "t", "sessionId": "t", "preview": "", "ephemeral": false,
                "modelProvider": "openai", "createdAt": 0, "updatedAt": 0,
                "status": {"type": "idle"}, "cwd": home.path(), "cliVersion": "",
                "source": "cli", "turns": [],
            },
            "model": "test", "modelProvider": "openai", "cwd": home.path(),
            "approvalPolicy": "never", "approvalsReviewer": "user",
            "sandbox": {"type": "readOnly"},
        }),
    )?);
    let mut requests = requests::Requests {
        client: std::sync::Arc::new(cloud::Client::new(
            &config.http_client_factory(),
            &server.uri(),
            cloud::Credentials::new(token, account)?,
        )?),
        account: protocol::GetAccountResponse {
            user_id: None,
            account: None,
            requires_openai_auth: true,
            workspace_routing: None,
        },
        loaded: Some(cached.clone()),
        user_config_files: vec![],
        warned_partial_history: None,
    };
    let (output, mut notifications) = mpsc::unbounded_channel();
    let (sender, stream) = futures::channel::mpsc::unbounded();
    let mut replies = Replies::default();
    replies
        .replace("t", async { Ok(stream.boxed()) }, &output)
        .await?;
    Mock::given(method("POST"))
        .and(path(
            "/oaiproto.codex_app_server_backend.ThreadService/ArchiveThread",
        ))
        .respond_with(ResponseTemplate::new(503))
        .expect(2)
        .mount(&server)
        .await;

    // A rejection before shutdown must preserve both this attachment and an
    // unrelated attachment when the rejected archive targets another thread.
    for id in ["t", "other"] {
        assert!(
            handle_request(
                protocol::ClientRequest::ThreadArchive {
                    request_id: protocol::RequestId::Integer(1),
                    params: protocol::ThreadArchiveParams {
                        thread_id: id.into(),
                    },
                },
                cloud::SubmissionMode::StartIfIdle,
                /*environment*/ None,
                /*download*/ None,
                &mut requests,
                &mut replies,
                &output,
            )
            .await
            .is_err()
        );
        let loaded = handle_request(
            protocol::ClientRequest::ThreadLoadedList {
                request_id: protocol::RequestId::Integer(2),
                params: Default::default(),
            },
            cloud::SubmissionMode::StartIfIdle,
            /*environment*/ None,
            /*download*/ None,
            &mut requests,
            &mut replies,
            &output,
        )
        .await?;
        assert_eq!(
            loaded,
            serde_json::json!({"data": ["t"], "nextCursor": null})
        );
        replies.admit_turn("t", &output)?;
        assert!(notifications.try_recv().is_err());
    }

    // Model a late archive failure winning while_listening's biased select
    // when Attach's EOF is also ready. No worker poll has observed the EOF yet.
    drop(sender);
    let failed: Result<()> = replies
        .while_listening(
            async { Err(eyre!("archive failed after shutdown")) },
            &output,
        )
        .await;
    assert!(failed.is_err());
    assert!(replies.active.is_some());
    // The first query must notice EOF itself; the second sees an already
    // observed disconnect. Neither may use the cached resume response.
    for _ in 0..2 {
        let loaded = handle_request(
            protocol::ClientRequest::ThreadLoadedList {
                request_id: protocol::RequestId::Integer(3),
                params: Default::default(),
            },
            cloud::SubmissionMode::StartIfIdle,
            /*environment*/ None,
            /*download*/ None,
            &mut requests,
            &mut replies,
            &output,
        )
        .await?;
        assert_eq!(loaded, serde_json::json!({"data": [], "nextCursor": null}));
        assert_eq!(requests.loaded.as_ref(), Some(&cached));
    }
    let AppServerEvent::ThreadStreamDisconnected(error) = notifications.try_recv()? else {
        panic!("expected the existing stream-loss recovery notification");
    };
    assert_eq!((error.thread_id.as_str(), error.will_retry), ("t", true));
    assert!(notifications.try_recv().is_err());
    let login = idle::Login {
        storage,
        mode: codex_protocol::auth::AuthMode::Chatgpt,
        token: token.into(),
        account: account.into(),
        permit: config
            .http_client_factory()
            .network_policy()
            .acquire(&server.uri().parse()?)?,
    };
    // A live replacement installs and forwards held and buffered events.
    let (ack, installed) = oneshot::channel();
    let (state, _) = tokio::sync::watch::channel(crate::cloud::IdleReconnect::Inactive);
    let mut recovery = idle::Recovery::new(state, Arc::clone(&requests.client), login.clone());
    recovery.held = Some((
        "t".into(),
        std::time::Duration::from_secs(8),
        Box::pin(async move {
            let idle: &[u8] = b"\x1a\x09\x12\x07\x0a\x02\x12\x00\x12\x01t";
            Some(idle::Opened {
                stream: stream::iter(
                    (0..12).map(move |_| Ok(cloud::Event::Notification(idle.into()))),
                )
                .chain(stream::pending())
                .boxed(),
                first: Some(cloud::Event::ServerRequest(Default::default())),
                restored_turn_id: None,
                ack,
            })
        }),
    ));
    replies.idle = Some(recovery);
    requests.warned_partial_history = Some("t".into());
    replies.next_event(&output).await;
    installed.await??;
    let AppServerEvent::ServerNotification(notification) = notifications.try_recv()? else {
        panic!("expected held first event");
    };
    assert!(matches!(
        *notification,
        protocol::ServerNotification::Warning(_)
    ));
    while replies.catching_up {
        replies.next_event(&output).await;
    }
    for _ in 0..12 {
        assert!(matches!(
            notifications.try_recv()?,
            AppServerEvent::CloudInventoryChanged(Some(_))
        ));
    }
    assert!(
        matches!(notifications.try_recv()?,AppServerEvent::ThreadStreamReconnected(id) if id=="t")
    );
    assert_eq!(replies.thread_status("t"), Some(&cloud::ThreadStatus::Idle));
    let (ack, received) = oneshot::channel();
    replies.select_loaded_thread("t", &mut requests, &output, ack);
    assert_eq!(received.await??.unwrap(), false);
    // Installation must not erase a warning already emitted by the refreshed history.
    let (commands, receiver) = mpsc::channel(1);
    drop(commands);
    run_worker(receiver, &mut requests, &mut replies, &output).await;
    assert_eq!(requests.warned_partial_history.as_deref(), Some("t"));

    // Only a terminal header accepted by the caller may retire this stream.
    replies.idle.as_mut().unwrap().attempts = 7;
    let (arrived, mut observed) = mpsc::unbounded_channel();
    // A server rejection proves the interrupt reached Cloud while ListTurns was pending.
    Mock::given(method("POST"))
        .and(path(
            "/oaiproto.codex_app_server_backend.ThreadService/InterruptTurn",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/grpc")
                .insert_header("grpc-status", "7"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let attempt = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path(
            "/oaiproto.codex_app_server_backend.ThreadService/ListTurns",
        ))
        .respond_with(move |_: &wiremock::Request| {
            let response =
                ResponseTemplate::new(200).insert_header("content-type", "application/grpc");
            match attempt.fetch_add(1, Ordering::Relaxed) {
                0 => {
                    let _ = arrived.send(());
                    response.set_delay(std::time::Duration::from_secs(60))
                }
                1 => response.insert_header("grpc-status", "14"),
                2 => response.insert_header("grpc-status", "8"),
                3 => response.insert_header("grpc-status", "7"),
                // One completed turn "u".
                _ => response.set_body_bytes(
                    b"\x00\x00\x00\x00\x09\x0a\x07\x0a\x05\x22\x01u\x40\x01".to_vec(),
                ),
            }
        })
        .expect(7)
        .mount(&server)
        .await;
    let (client, commands, _) = CloudClient::channel(/*capacity*/ 1);
    let probe = async move {
        let handle = client.request_handle();
        let check =
            |turn| handle.probe_restored_turn("t".into(), turn, std::time::Duration::from_secs(8));
        let mut pending = Box::pin(check("u"));
        tokio::select! {
            arrived = observed.recv() => assert_eq!(arrived, Some(())),
            _ = &mut pending => panic!("expected a pending header read"),
        }
        let interrupt = handle.request(protocol::ClientRequest::TurnInterrupt {
            request_id: protocol::RequestId::Integer(0),
            params: protocol::TurnInterruptParams {
                thread_id: "t".into(),
                turn_id: "u".into(),
            },
        });
        tokio::select! {
            biased;
            _ = &mut pending => panic!("header read blocked interrupt"),
            result = interrupt => assert!(result?.is_err()),
        }
        for kind in [
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::Other,
        ] {
            let Err(crate::TypedRequestError::Transport { source, .. }) = check("u").await else {
                panic!("probe lost the recovery error classification");
            };
            assert_eq!(source.kind(), kind);
        }
        let Err(crate::TypedRequestError::Transport { source, .. }) = pending.await else {
            panic!("replacement should cancel the stalled probe");
        };
        assert_eq!(source.kind(), io::ErrorKind::ConnectionAborted);
        assert!(check("other").await?.is_none());
        let canceled = check("u").await?.unwrap();
        let confirmed = check("u").await?.unwrap();
        assert!(canceled.send(()).is_err());
        assert!(notifications.try_recv().is_err());
        confirmed.send(()).unwrap();
        let Some(AppServerEvent::ThreadStreamDisconnected(error)) = notifications.recv().await
        else {
            panic!("expected ordered recovery");
        };
        assert_eq!((error.thread_id.as_str(), error.will_retry), ("t", true));
        Ok::<(), color_eyre::Report>(())
    };
    let ((), checked) = tokio::join!(
        run_worker(commands, &mut requests, &mut replies, &output),
        probe
    );
    checked?;
    assert!(replies.active.is_none());
    assert_eq!(replies.idle.as_ref().unwrap().attempts, 0);
    assert_eq!(requests.loaded.as_ref(), Some(&cached));
    server.verify().await;

    // A restored terminal header requires reconciliation while displayed,
    // including after returning to a parked stream. While away, forward it normally.
    let scenarios = [
        "prefix",
        "leaving",
        "caught up",
        "returned",
        "parked",
        "other backend",
    ];
    let attach_path = "/oaiproto.codex_app_server_backend.ThreadService/Attach";
    // Attach.notification -> turn/completed on thread "t" for turn "u".
    Mock::given(method("POST"))
        .and(path(attach_path))
        .respond_with(ResponseTemplate::new(200)
            .insert_header("content-type", "application/grpc")
            .set_body_bytes(b"\x00\x00\x00\x00\x11\x0a\x0f\xba\x01\x0c\x12\x0a\x0a\x01t\x12\x05\x22\x01u\x40\x01".to_vec()))
        .expect(scenarios.len() as u64)
        .mount(&server)
        .await;
    let (output, mut notifications) = mpsc::unbounded_channel();
    for scenario in scenarios {
        let completed = requests.client.attach("t").await?.next().await.unwrap()?;
        let (mut sender, receiver) = futures::channel::mpsc::channel(1);
        let cloud::Event::Transcript(frame) = &completed else {
            unreachable!()
        };
        let frame = frame.clone();
        let delta = |text: &str| {
            let mut frame = frame.clone();
            frame.update = cloud::TranscriptUpdate::AgentMessageDelta(cloud::ItemDelta {
                turn_id: "next".into(),
                item_id: "reply".into(),
                delta: text.into(),
            });
            Ok(cloud::Event::Transcript(frame))
        };
        if matches!(scenario, "prefix" | "leaving") {
            assert!(sender.try_send(delta("Buffered reply")).is_ok());
        }
        let mut header = Some(completed);
        let first = if matches!(scenario, "prefix" | "leaving") {
            header.take()
        } else {
            None
        };
        let (ack, installed) = oneshot::channel();
        replies.idle.as_mut().unwrap().held = Some((
            "t".into(),
            std::time::Duration::from_secs(8),
            Box::pin(async move {
                Some(idle::Opened {
                    stream: receiver.boxed(),
                    first,
                    ack,
                    restored_turn_id: Some("u".into()),
                })
            }),
        ));
        replies.next_event(&output).await;
        installed.await??;
        if let Some(header) = header {
            replies.next_event(&output).await;
            assert!(
                matches!(notifications.try_recv()?, AppServerEvent::ThreadStreamReconnected(id) if id=="t")
            );
            if matches!(scenario, "returned" | "parked") {
                replies.install_replacement("other", (stream::pending().boxed(), None), &output);
            }
            if matches!(scenario, "returned" | "parked" | "other backend") {
                let (identified, mut turn) = oneshot::channel();
                assert!(replies.retain_for_navigation("t", &output, identified));
                assert_eq!(turn.try_recv()?, "u");
            }
            if scenario == "other backend" {
                // The hidden backend still reports account inventory through this stream.
                let archived = b"\x22\x05\x12\x03\x0a\x01x";
                assert!(
                    sender
                        .try_send(Ok(cloud::Event::Notification(archived.as_slice().into())))
                        .is_ok()
                );
                replies.next_event(&output).await;
                assert!(
                    matches!(notifications.try_recv()?, AppServerEvent::CloudInventoryChanged(Some(n)) if matches!(*n, protocol::ServerNotification::ThreadArchived(ref archived) if archived.thread_id == "x"))
                );
            }
            if scenario == "returned" {
                replies.promote_parked("t", &output);
                assert!(is_release_for(&notifications.try_recv()?, "other"));
            }
            assert!(sender.try_send(Ok(header)).is_ok());
            replies.next_event(&output).await;
            if matches!(scenario, "parked" | "other backend") {
                assert!(
                    matches!(notifications.try_recv()?, AppServerEvent::ServerNotification(n)
                    if matches!(*n, protocol::ServerNotification::TurnCompleted(ref completed)
                        if completed.thread_id == "t" && completed.turn.id == "u"))
                );
                if scenario == "parked" {
                    assert!(is_release_for(&notifications.try_recv()?, "t"));
                }
                assert!(notifications.try_recv().is_err());
                if scenario == "parked" {
                    replies.admit_turn("other", &output)?;
                    replies.detach("other");
                }
                replies.detach("t");
                continue;
            }
        }
        if matches!(scenario, "prefix" | "leaving") {
            if scenario == "leaving" {
                replies.install_replacement("other", (stream::pending().boxed(), None), &output);
            } else if replies.active.is_some() {
                replies.next_event(&output).await;
            }
            assert!(
                matches!(notifications.try_recv()?, AppServerEvent::ServerNotification(n)
                if matches!(*n, protocol::ServerNotification::AgentMessageDelta(ref d)
                    if d.turn_id == "next" && d.delta == "Buffered reply"))
            );
        }
        if scenario == "leaving" {
            assert!(
                sender.try_send(delta(" while away")).is_ok(),
                "switch closed the running reply"
            );
            replies.next_event(&output).await;
            assert!(
                matches!(notifications.try_recv()?, AppServerEvent::ServerNotification(n)
                if matches!(*n, protocol::ServerNotification::AgentMessageDelta(ref d)
                    if d.turn_id == "next" && d.delta == " while away"))
            );
            replies.promote_parked("t", &output);
            assert!(is_release_for(&notifications.try_recv()?, "other"));
        }
        if replies.active.is_some() {
            replies.next_event(&output).await;
        }
        let event = notifications.try_recv()?;
        let AppServerEvent::ThreadStreamDisconnected(loss) = event else {
            panic!("a header alone must not release queued input ({scenario}): {event:?}");
        };
        assert_eq!(
            (
                loss.thread_id.as_str(),
                loss.turn_id.as_str(),
                loss.will_retry
            ),
            ("t", "u", true)
        );
        assert!(notifications.try_recv().is_err());
        assert!(replies.active.is_none());
    }

    server.verify().await;

    // A quiet Attach cannot prove that no whole turn was missed while disconnected.
    for (idle, statuses, outcome) in [
        (true, &[][..], "pat"),
        (true, &["quiet"][..], "install"),
        (true, &["7"][..], "install"),
        (false, &["14", "7"][..], "install"),
        (false, &["14", "busy"][..], "install"),
        (false, &["14", "14", "14", "busy"][..], "outage"),
        (true, &["busy"][..], "install"),
        (true, &["busy"][..], "cancel"),
        (true, &["busy", "busy"][..], "retry"),
        (true, &["busy"][..], "slow-history"),
        (true, &["busy"][..], "auth-change"),
    ] {
        server.reset().await;
        let attempt = std::sync::atomic::AtomicUsize::new(0);
        Mock::given(method("POST"))
            .and(path(attach_path))
            .and(header("authorization", format!("Bearer {token}")))
            .respond_with(move |_: &wiremock::Request| {
                let index = attempt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let response =
                    ResponseTemplate::new(200).insert_header("content-type", "application/grpc");
                match statuses[index] {
                    "quiet" => response.set_body_bytes(b"\x00\x00\x00\x00\x02\x0a\x00".to_vec()),
                    "busy" => response.set_body_bytes(vec![0, 0, 0, 0, 2, 18, 0]),
                    status => response
                        .insert_header("grpc-status", status)
                        .insert_header("grpc-message", "private backend details"),
                }
            })
            .expect(statuses.len() as u64)
            .mount(&server)
            .await;
        let (client, commands, events) = CloudClient::channel(/*capacity*/ 4);
        let mut client = AppServerClient::Cloud(client);
        let requests_handle = client.request_handle();
        let AppServerRequestHandle::Cloud(handle) = &requests_handle else {
            unreachable!();
        };
        let mut recovery = idle::Recovery::new(
            handle.reconnect.clone(),
            Arc::clone(&requests.client),
            if outcome == "pat" {
                idle::Login {
                    mode: codex_protocol::auth::AuthMode::PersonalAccessToken,
                    ..login.clone()
                }
            } else {
                login.clone()
            },
        );
        if outcome == "outage" {
            // Two replacements have already disconnected in quick succession.
            recovery.attempts = 2;
        }
        recovery.observed_idle = Some(idle);
        let mut worker_replies = Replies {
            idle: Some(recovery),
            ..Default::default()
        };
        let mut worker_requests = requests::Requests {
            client: Arc::clone(&requests.client),
            account: requests.account.clone(),
            loaded: Some(cached.clone()),
            user_config_files: vec![],
            warned_partial_history: Some("t".into()),
        };
        let worker = tokio::spawn(async move {
            run_worker(commands, &mut worker_requests, &mut worker_replies, &events).await;
        });
        let budget = std::time::Duration::from_secs(if outcome == "slow-history" { 2 } else { 8 });
        let restore = || {
            handle.resume_disconnected_thread("t".into(), /*require_history*/ false, budget)
        };
        if outcome == "outage" {
            let Err(crate::TypedRequestError::Transport { source, .. }) = restore().await else {
                panic!("expected a retryable attach failure");
            };
            assert_eq!(source.kind(), std::io::ErrorKind::ConnectionAborted);
        }
        let result = restore().await;
        if outcome == "pat" || statuses.last() == Some(&"7") {
            let Err(crate::TypedRequestError::Server { source, .. }) = result else {
                panic!("expected recovery to reject this authentication mode or access denial");
            };
            assert_eq!(
                source,
                idle::recovery_error(if outcome == "pat" {
                    "Reopen this cloud conversation to reconnect with your personal access token."
                } else {
                    "Your account no longer has access to this cloud conversation."
                })
            );
        } else {
            let (settings, release) = result?;
            assert_eq!(settings.as_ref(), Some(cached.as_ref()));
            assert!(client.next_event().now_or_never().is_none());
            let loaded: protocol::ThreadLoadedListResponse = requests_handle
                .request_typed(protocol::ClientRequest::ThreadLoadedList {
                    request_id: protocol::RequestId::Integer(4),
                    params: Default::default(),
                })
                .await?;
            assert!(loaded.data.is_empty());

            let auth_path = home.path().join("auth.json");
            Mock::given(method("POST"))
                .and(wiremock::matchers::path_regex(
                    "/oaiproto.codex_app_server_backend.ThreadService/List(Turns|Items)",
                ))
                .respond_with(move |request: &wiremock::Request| {
                    if outcome == "auth-change" {
                        std::fs::remove_file(&auth_path).unwrap();
                    }
                    let body: &[u8] = if request.url.path().ends_with("ListItems") {
                        b"\0\0\0\0\x0f\x0a\x0a\x0a\x08\x0a\x01u\x12\x03\xa2\x01\0\x12\x01x"
                    } else {
                        b"\x00\x00\x00\x00\x02\x0a\x00"
                    };
                    let response = ResponseTemplate::new(200)
                        .insert_header("content-type", "application/grpc")
                        .set_body_bytes(body);
                    if outcome == "slow-history" {
                        response.set_delay(std::time::Duration::from_secs(10))
                    } else {
                        response
                    }
                })
                .expect(if matches!(outcome, "auth-change" | "slow-history") {
                    1
                } else {
                    3
                })
                .mount(&server)
                .await;
            let history: Result<protocol::ThreadTurnsListResponse, _> = tokio::time::timeout(
                std::time::Duration::from_secs(if outcome == "slow-history" { 3 } else { 2 }),
                requests_handle.request_typed(protocol::ClientRequest::ThreadTurnsList {
                    request_id: protocol::RequestId::Integer(5),
                    params: protocol::ThreadTurnsListParams {
                        thread_id: "t".into(),
                        defer_images: false,
                        cursor: None,
                        limit: Some(5),
                        sort_direction: Some(protocol::SortDirection::Desc),
                        items_view: Some(protocol::TurnItemsView::NotLoaded),
                    },
                }),
            )
            .await?;
            if outcome == "auth-change" {
                let Err(crate::TypedRequestError::Transport { source, .. }) = history else {
                    panic!("expected changed sign-in to withhold the fetched page");
                };
                assert!(source.get_ref().unwrap().is::<CloudRecoverySignInChanged>());
                assert_eq!(source.to_string(), idle::SIGN_IN_AGAIN);
                let items = requests_handle
                    .request(protocol::ClientRequest::ThreadItemsList {
                        request_id: protocol::RequestId::Integer(7),
                        params: serde_json::from_value(serde_json::json!({"threadId":"t"}))?,
                    })
                    .await
                    .expect_err("the changed sign-in must reject the next page before RPC");
                assert!(items.get_ref().unwrap().is::<CloudRecoverySignInChanged>());
                assert!(
                    server
                        .received_requests()
                        .await
                        .unwrap()
                        .iter()
                        .all(|request| !request.url.path().ends_with("/ListItems"))
                );
            } else if outcome == "slow-history" {
                let Err(crate::TypedRequestError::Transport { source, .. }) = history else {
                    panic!("expected the request timeout to withhold the page");
                };
                assert_eq!(source.kind(), std::io::ErrorKind::TimedOut);
            } else {
                assert_eq!(
                    history?,
                    protocol::ThreadTurnsListResponse {
                        data: Vec::new(),
                        items_revision: None,
                        next_cursor: None,
                        backwards_cursor: None,
                    }
                );
                for page in 0..2 {
                    let _: protocol::ThreadItemsListResponse = requests_handle
                        .request_typed(protocol::ClientRequest::ThreadItemsList {
                            request_id: protocol::RequestId::Integer(7 + page),
                            params: serde_json::from_value(serde_json::json!({"threadId":"t"}))?,
                        })
                        .await?;
                    if page == 0 {
                        assert!(matches!(client.next_event().now_or_never().flatten(),
                            Some(AppServerEvent::ServerNotification(notification))
                                if matches!(*notification, protocol::ServerNotification::Warning(_))));
                    } else {
                        assert!(client.next_event().now_or_never().is_none());
                    }
                }
            }
            if outcome != "install" {
                drop(release);
                if outcome == "retry" {
                    // No inventory read or yield may retire the canceled hold before this retry.
                    let (settings, release) = handle
                        .resume_disconnected_thread(
                            "t".into(),
                            /*require_history*/ true,
                            std::time::Duration::from_secs(8),
                        )
                        .await?;
                    assert_eq!(settings.as_ref(), Some(cached.as_ref()));
                    drop(release);
                }
                let loaded: protocol::ThreadLoadedListResponse = requests_handle
                    .request_typed(protocol::ClientRequest::ThreadLoadedList {
                        request_id: protocol::RequestId::Integer(6),
                        params: Default::default(),
                    })
                    .await?;
                assert!(loaded.data.is_empty());
                assert!(client.next_event().now_or_never().is_none());
            } else {
                // The wiremock response is finite: it must never ACK a live installation.
                assert_eq!(
                    release
                        .install(/*restored_turn_id*/ None)
                        .await
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::ConnectionAborted,
                );
                assert!(client.next_event().now_or_never().is_none());
            }
        }
        client.shutdown().await?;
        worker.await?;
        server.verify().await;
    }
    Ok(())
}

#[tokio::test]
async fn dropping_an_in_flight_read_unblocks_the_native_worker() -> Result<()> {
    for (rpc, request) in [
        (
            "ListThreads",
            protocol::ClientRequest::ThreadList {
                request_id: protocol::RequestId::Integer(1),
                params: serde_json::from_value(serde_json::json!({"limit": 10}))?,
            },
        ),
        (
            "ListTurns",
            protocol::ClientRequest::ThreadTurnsList {
                request_id: protocol::RequestId::Integer(1),
                params: serde_json::from_value(serde_json::json!({
                    "threadId": "t",
                    "itemsView": "notLoaded",
                }))?,
            },
        ),
        (
            "ListItems",
            protocol::ClientRequest::ThreadItemsList {
                request_id: protocol::RequestId::Integer(1),
                params: serde_json::from_value(serde_json::json!({"threadId": "t"}))?,
            },
        ),
    ] {
        assert_abandoned_request_unblocks_worker(rpc, CloudOperation::Request(Box::new(request)))
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn dropping_an_in_flight_start_unblocks_the_native_worker() -> Result<()> {
    for operation in [
        CloudOperation::Request(Box::new(protocol::ClientRequest::ThreadStart {
            request_id: protocol::RequestId::Integer(1),
            params: Default::default(),
        })),
        CloudOperation::StartThreadWithEnvironment {
            request_id: protocol::RequestId::Integer(1),
            params: Box::default(),
            environment: cloud::EnvironmentSelection::Project(cloud::ProjectEnvironment {
                name: "project".into(),
                origin_urls: vec!["https://github.com/example/project.git".into()],
                cwd: None,
            }),
        },
    ] {
        assert_abandoned_request_unblocks_worker("Prewarm", operation).await?;
    }
    Ok(())
}

async fn assert_abandoned_request_unblocks_worker(
    rpc: &str,
    operation: CloudOperation,
) -> Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let config = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(home.path().to_owned())
        .fallback_cwd(Some(home.path().to_owned()))
        .without_project_context()
        .build()
        .await?;
    let native = cloud::Client::new(
        &config.http_client_factory(),
        &server.uri(),
        cloud::Credentials::new("synthetic-bearer", "synthetic-account")?,
    )?;
    let account = protocol::GetAccountResponse {
        user_id: None,
        account: None,
        requires_openai_auth: true,
        workspace_routing: None,
    };
    let (client, commands, output) = CloudClient::channel(/*capacity*/ 32);
    let handle = client.request_handle();
    let client = AppServerClient::Cloud(client);
    let mut requests = requests::Requests {
        client: Arc::new(native),
        account: account.clone(),
        loaded: None,
        user_config_files: vec![],
        warned_partial_history: None,
    };
    tokio::spawn(async move {
        run_worker(commands, &mut requests, &mut Replies::default(), &output).await;
    });
    let (request_arrived, mut arrival) = mpsc::unbounded_channel();
    let (release_request, held) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(held);
    Mock::given(method("POST"))
        .and(path(format!(
            "/oaiproto.codex_app_server_backend.ThreadService/{rpc}"
        )))
        .and(header("authorization", "Bearer synthetic-bearer"))
        .respond_with(move |_: &wiremock::Request| {
            let _ = request_arrived.send(());
            // Wiremock serves on a dedicated thread. Hold the RPC until the sender drops.
            let _ = held.lock().unwrap().recv();
            ResponseTemplate::new(503)
        })
        .expect(1)
        .mount(&server)
        .await;

    let mut pending = Box::pin(async {
        match operation {
            CloudOperation::Request(request) => client.request(*request).await,
            CloudOperation::StartThreadWithEnvironment {
                request_id,
                params,
                environment,
            } => {
                handle
                    .start_thread_with_environment(request_id, *params, environment)
                    .await
            }
            _ => unreachable!("fixture supports Cloud lists and starts"),
        }
    });
    tokio::select! {
        seen = tokio::time::timeout(crate::SHUTDOWN_TIMEOUT, arrival.recv()) => {
            assert_eq!(seen?, Some(()));
        }
        _ = &mut pending => panic!("request finished before the fixture held it"),
    }
    drop(pending);
    let account_response = tokio::time::timeout(
        crate::SHUTDOWN_TIMEOUT,
        client.request_typed::<protocol::GetAccountResponse>(protocol::ClientRequest::GetAccount {
            request_id: protocol::RequestId::Integer(2),
            params: protocol::GetAccountParams {
                refresh_token: false,
            },
        }),
    )
    .await;
    drop(release_request);
    assert_eq!(account_response??, account);
    client.shutdown().await?;
    Ok(())
}

fn is_release_for(event: &AppServerEvent, thread_id: &str) -> bool {
    matches!(event, AppServerEvent::CloudInventoryChanged(Some(n))
        if matches!(n.as_ref(), protocol::ServerNotification::ThreadClosed(c) if c.thread_id == thread_id))
}

#[tokio::test]
async fn failed_replacement_keeps_old_thread_until_new_attachment_succeeds() -> Result<()> {
    let (output, mut notifications) = mpsc::unbounded_channel();
    let mut replies = Replies::default();
    replies
        .replace("old", async { Ok(stream::pending().boxed()) }, &output)
        .await?;

    for failure in [
        Err(cloud::Error::InvalidResponse),
        Ok(stream::empty().boxed()),
        Ok(stream::iter([Err(cloud::Error::InvalidResponse)]).boxed()),
    ] {
        assert!(
            replies
                .replace("new", async { failure }, &output)
                .await
                .is_err()
        );
        replies.admit_turn("old", &output)?;
        assert!(replies.admit_turn("new", &output).is_err());
    }

    let (close, closed) = tokio::sync::oneshot::channel::<()>();
    let stream = stream::once(async move {
        let _ = closed.await;
        Err(cloud::Error::InvalidResponse)
    })
    .boxed();
    replies
        .replace("new", async { Ok(stream) }, &output)
        .await?;
    assert!(is_release_for(&notifications.try_recv()?, "old"));
    replies.detach("old");
    assert!(replies.admit_turn("old", &output).is_err());
    replies
        .replace(
            "new",
            async { panic!("an already subscribed thread must reuse its reply stream") },
            &output,
        )
        .await?;
    replies.admit_turn("new", &output)?;

    let _ = close.send(());
    let rejection = replies.admit_turn("new", &output).unwrap_err();
    let error = request_result(Err(rejection.into())).unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data,
        Some(serde_json::json!("missingReplyAttachment"))
    );
    let AppServerEvent::ThreadStreamDisconnected(notification) = notifications.try_recv()? else {
        panic!("expected a disconnect notification");
    };
    assert_eq!(
        serde_json::to_value(protocol::ServerNotification::Error(*notification))?,
        serde_json::to_value(protocol::ServerNotification::Error(cloud_error(
            "new",
            "Cloud stream ended. Reopen the conversation to reconnect."
        )))?
    );
    Ok(())
}

async fn native_reply_events() -> Result<(Box<cloud::TranscriptEvent>, cloud::Event)> {
    let server = MockServer::start().await;
    // Native Attach frames for thread t: reply i receives "d", then turn u completes.
    let frames = [
        b"\0\0\0\0\x13\x0a\x11\x82\x02\x0e\x12\x0c\x0a\x01d\x12\x01i\x1a\x01t\x22\x01u".as_slice(),
        b"\0\0\0\0\x11\x0a\x0f\xba\x01\x0c\x12\x0a\x0a\x01t\x12\x05\x22\x01u\x40\x01",
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path(
            "/oaiproto.codex_app_server_backend.ThreadService/Attach",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(frames, "application/grpc"))
        .expect(1)
        .mount(&server)
        .await;
    let native = cloud::Client::new(
        &codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        &server.uri(),
        cloud::Credentials::new("synthetic-bearer", "synthetic-account")?,
    )?;
    let mut stream = native.attach("t").await?;
    let cloud::Event::Transcript(delta) = stream.next().await.expect("native text delta")? else {
        panic!("expected native transcript");
    };
    let done = stream.next().await.expect("native turn completion")?;
    Ok((delta, done))
}

#[tokio::test]
async fn initial_voice_event_preserves_the_running_coding_snapshot() -> Result<()> {
    let (mut event, _) = native_reply_events().await?;
    event.update = cloud::TranscriptUpdate::Voice(cloud::VoiceEvent::Started {
        session_id: Some("call".into()),
        version: 3,
    });
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let mut requests = requests::Requests {
        client: Arc::new(cloud::Client::new(
            &codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::ReqwestDefault,
            ),
            &server.uri(),
            cloud::Credentials::new("synthetic-bearer", "synthetic-account")?,
        )?),
        account: serde_json::from_value(serde_json::json!({"requiresOpenaiAuth": true}))?,
        user_config_files: vec![],
        loaded: None,
        warned_partial_history: None,
    };
    let settings = serde_json::from_value(serde_json::json!({
        "thread": {
            "id": "t", "sessionId": "t", "preview": "", "ephemeral": false,
            "modelProvider": "openai", "createdAt": 0, "updatedAt": 0,
            "status": {"type": "active", "activeFlags": []}, "cwd": home.path(),
            "cliVersion": "", "source": "cli", "turns": [],
        },
        "model": "test", "modelProvider": "openai", "cwd": home.path(),
        "approvalPolicy": "never", "approvalsReviewer": "user", "sandbox": {"type": "readOnly"},
    }))?;
    let (output, _events) = mpsc::unbounded_channel();
    let mut replies = Replies::default();
    replies.install(
        "t",
        futures::stream::pending().boxed(),
        Some(cloud::Event::Transcript(event)),
        /*restored_turn_id*/ None,
        &output,
    );
    replies.set_loaded(&mut requests, settings);
    replies.install_replacement("next", (futures::stream::pending().boxed(), None), &output);
    assert_eq!(replies.parked.len(), 1);
    assert_eq!(replies.parked[0].attachment.thread_id, "t");
    assert!(replies.parked[0].attachment.turn.is_some());
    Ok(())
}

#[tokio::test]
async fn outgoing_burst_retains_only_live_native_replies() -> Result<()> {
    let (delta, _) = native_reply_events().await?;
    let idle = b"\x1a\x09\x12\x07\x0a\x02\x12\x00\x12\x01t";
    for same_backend in [true, false] {
        for live in [true, false] {
            let (output, mut events) = mpsc::unbounded_channel();
            let mut replies = Replies::default();
            let (input, receiver) = futures::channel::mpsc::unbounded();
            replies.install_replacement("t", (receiver.boxed(), None), &output);
            // These frames are ready when navigation commits. The producer stays open.
            for _ in 0..PREPARED_EVENT_LIMIT {
                input.unbounded_send(Ok(cloud::Event::Notification(idle.as_slice().into())))?;
            }
            if live {
                input.unbounded_send(Ok(cloud::Event::Transcript(delta.clone())))?;
            }
            if same_backend {
                replies.install_replacement("other", (stream::pending().boxed(), None), &output);
            }
            let (identified, observer) = oneshot::channel();
            replies.retain_for_navigation("t", &output, identified);
            while replies.next_event(&output).now_or_never().is_some() {}

            let turn = observer.now_or_never().expect("probe settled").ok();
            let mut text = String::new();
            let mut released = false;
            while let Ok(event) = events.try_recv() {
                released |= is_release_for(&event, "t");
                if let AppServerEvent::ServerNotification(notification) = event
                    && let protocol::ServerNotification::AgentMessageDelta(delta) = *notification
                {
                    text.push_str(&delta.delta);
                }
            }
            assert_eq!(released, !live);
            let expected = if live {
                (Some("u"), true, "d")
            } else {
                (None, false, "")
            };
            assert_eq!(
                (turn.as_deref(), !input.is_closed(), text.as_str()),
                expected,
                "same_backend={same_backend}, live={live}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn retained_native_reply_continues_across_selection_until_its_turn_finishes() -> Result<()> {
    let (delta, done) = native_reply_events().await?;
    let (mut client, _, output) = CloudClient::channel(/*capacity*/ 1);
    let mut replies = Replies::default();
    client.stream_losses = replies.stream_losses.clone();
    let (input, receiver) = futures::channel::mpsc::unbounded();
    replies
        .replace("t", async { Ok(receiver.boxed()) }, &output)
        .await?;
    // Navigation sees the pending active status before any transcript frame.
    let active = b"\x1a\x0d\x12\x0b\x0a\x06\x22\x04\x0a\x02\x08\x01\x12\x01t";
    input.unbounded_send(Ok(cloud::Event::Notification(active.as_slice().into())))?;
    assert!(replies.retain_for_navigation("t", &output, oneshot::channel().0));
    let _ = client.next_event().await;
    replies
        .replace("other", async { Ok(stream::pending().boxed()) }, &output)
        .await?;
    assert!(replies.retain_for_navigation("t", &output, oneshot::channel().0));
    input.unbounded_send(Ok(cloud::Event::Transcript(delta)))?;
    replies.next_event(&output).await;
    let Some(AppServerEvent::ServerNotification(notification)) = client.next_event().await else {
        panic!("expected the retained thread's delta");
    };
    let protocol::ServerNotification::AgentMessageDelta(delta) = *notification else {
        panic!("expected retained delta");
    };
    assert_eq!(
        delta,
        protocol::AgentMessageDeltaNotification {
            thread_id: "t".into(),
            turn_id: "u".into(),
            item_id: "i".into(),
            delta: "d".into(),
            delta_encoded: None,
        }
    );
    replies.admit_turn("other", &output)?;
    assert!(replies.admit_turn("t", &output).is_err());
    let idle = b"\x1a\x09\x12\x07\x0a\x02\x12\x00\x12\x01t";
    input.unbounded_send(Ok(cloud::Event::Notification(idle.as_slice().into())))?;
    replies.next_event(&output).await;
    let _ = client.next_event().await;
    replies
        .replace(
            "t",
            async { panic!("return must reuse the retained stream") },
            &output,
        )
        .await?;
    replies.admit_turn("t", &output)?;
    replies
        .replace("other", async { Ok(stream::pending().boxed()) }, &output)
        .await?;
    input.unbounded_send(Ok(done))?;
    drop(input);
    assert!(
        replies
            .replace(
                "t",
                async { panic!("probe must inspect the retained stream") },
                &output
            )
            .await
            .is_err()
    );
    // The failed promotion must not discard the parked turn's completion.
    replies.next_event(&output).await;
    assert!(
        matches!(client.next_event().await, Some(AppServerEvent::ServerNotification(n))
        if matches!(*n, protocol::ServerNotification::TurnCompleted(ref turn) if turn.thread_id == "t" && turn.turn.id == "u"))
    );
    assert!(!replies.retain_for_navigation("t", &output, oneshot::channel().0));
    assert!(is_release_for(&client.next_event().await.unwrap(), "t"));
    replies.admit_turn("other", &output)?;

    // Repeat with both rows visible. Now the idle stream survives completion as well.
    let (delta, done) = native_reply_events().await?;
    let visible = replies.visible.clone();
    visible.send_replace(["t".into(), "other".into()].into());
    let (input, receiver) = futures::channel::mpsc::unbounded();
    replies.install_replacement("t", (receiver.boxed(), None), &output);
    assert!(replies.retain_for_navigation("t", &output, oneshot::channel().0));
    // No foreground stream is carrying inventory yet.
    let archive = b"\x22\x05\x12\x03\x0a\x01t";
    input.unbounded_send(Ok(cloud::Event::Notification(archive.as_slice().into())))?;
    replies.next_event(&output).await;
    assert!(
        matches!(client.next_event().now_or_never(), Some(Some(AppServerEvent::CloudInventoryChanged(Some(n))))
        if matches!(n.as_ref(), protocol::ServerNotification::ThreadArchived(t) if t.thread_id == "t"))
    );
    replies.install_replacement("foreground", (stream::pending().boxed(), None), &output);
    input.unbounded_send(Ok(cloud::Event::Transcript(delta)))?;
    input.unbounded_send(Ok(done))?;
    while replies.next_event(&output).now_or_never().is_some() {}
    assert_eq!(replies.parked.len(), 2);
    while let Some(Some(event)) = client.next_event().now_or_never() {
        assert!(!is_release_for(&event, "t"));
    }

    visible.send_replace(["t".into()].into());
    replies.next_event(&output).await;
    assert!(is_release_for(&client.next_event().await.unwrap(), "other"));
    drop(input);
    replies.next_event(&output).await;
    assert!(is_release_for(&client.next_event().await.unwrap(), "t"));
    assert!(replies.parked.is_empty());
    Ok(())
}

#[tokio::test]
async fn prepared_resume_classifies_only_the_requested_archived_thread() -> Result<()> {
    let server = MockServer::start().await;
    // ProtocolError.data contains {"errorType":"thread_archived","threadId":"a"}.
    Mock::given(method("POST"))
        .and(path(
            "/oaiproto.codex_app_server_backend.ThreadService/UpdateConfig",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/grpc")
                .insert_header("grpc-status", "9")
                .insert_header("grpc-message", "private diagnostic")
                .insert_header(
                    "grpc-status-details-bin",
                    "EjMqMQoeCgllcnJvclR5cGUSERoPdGhyZWFkX2FyY2hpdmVkCg8KCHRocmVhZElkEgMaAWE",
                ),
        )
        .expect(2)
        .mount(&server)
        .await;
    let mut requests = requests::Requests {
        client: Arc::new(cloud::Client::new(
            &codex_http_client::HttpClientFactory::new(
                codex_http_client::OutboundProxyPolicy::ReqwestDefault,
            ),
            &server.uri(),
            cloud::Credentials::new("synthetic-bearer", "synthetic-account")?,
        )?),
        account: serde_json::from_value(serde_json::json!({"requiresOpenaiAuth": true}))?,
        user_config_files: vec![],
        loaded: None,
        warned_partial_history: None,
    };
    let mut replies = Replies::default();
    let (output, _events) = mpsc::unbounded_channel();
    for (id, expected) in [
        (
            "a",
            protocol::JSONRPCErrorError {
                code: -32600,
                message: "Cloud conversation a is archived.".into(),
                data: Some(serde_json::json!({"errorType": "thread_archived", "threadId": "a"})),
            },
        ),
        (
            "b",
            protocol::JSONRPCErrorError {
                code: -32000,
                message:
                    "Cloud may have resumed this conversation. Check its status before retrying."
                        .into(),
                data: None,
            },
        ),
    ] {
        let request = protocol::ClientRequest::ThreadResume {
            request_id: protocol::RequestId::Integer(1),
            params: protocol::ThreadResumeParams {
                thread_id: id.into(),
                exclude_turns: true,
                ..Default::default()
            },
        };
        let (_scoped, history) = mpsc::channel(1);
        let (ready, response) = oneshot::channel();
        assert!(
            prepare_thread_resume(
                request,
                history,
                ready,
                &mut requests,
                &mut replies,
                &output
            )
            .await
            .is_none()
        );
        assert_eq!(response.await??, Err(expected));
    }
    Ok(())
}

#[tokio::test]
async fn busy_selection_stops_after_one_inline_or_32_background_batches() -> Result<()> {
    let (client, mut commands, _) = CloudClient::channel(/*capacity*/ 1);
    let handle = client.request_handle();
    let worker = async move {
        for _ in 0..33 {
            let command = commands.recv().await.unwrap();
            command.response.send(Ok(Ok(Value::Null))).unwrap();
        }
    };
    let select = async {
        assert!(!handle.select_loaded_thread("busy".into()).await?);
        handle.select_visible_thread("busy".into()).await
    };
    let (selected, ()) = tokio::join!(select, worker);
    assert!(!selected?);
    Ok(())
}

#[tokio::test]
async fn selecting_a_parked_cloud_thread_restores_command_admission() -> Result<()> {
    use crate::CloudUserMessageReceipt::Started;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (observed, mut paths) = mpsc::unbounded_channel();
    let (waiting, stalled) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut waiting = Some(waiting);
        let mut refusals = ["Attach", "UpdateConfig"].into_iter().peekable();
        let (socket, _) = listener.accept().await?;
        let mut connection = h2::server::handshake(socket).await?;
        let mut attachments = Vec::new();
        while let Some(request) = connection.accept().await {
            let (request, mut reply) = request?;
            let rpc = request.uri().path().rsplit('/').next().unwrap();
            if rpc == "Attach"
                && let Some(waiting) = waiting.take()
            {
                let _ = waiting.send(reply);
                continue;
            }
            if refusals.next_if_eq(&rpc).is_some() {
                let denied = http::Response::builder()
                    .header("content-type", "application/grpc")
                    .header("grpc-status", "16")
                    .body(())?;
                reply.send_response(denied, /*end_of_stream*/ true)?;
                continue;
            }
            observed.send(rpc.to_owned())?;
            let response = http::Response::builder()
                .header("content-type", "application/grpc")
                .body(())?;
            let mut stream = reply.send_response(response, /*end_of_stream*/ false)?;
            let frame: &[u8] = match rpc {
                "Attach" => {
                    attachments.push(stream);
                    continue;
                }
                "MoveThreadToSection" => b"\0\0\0\0\0",
                // Authoritative model, cwd, sandbox, approval settings and an idle thread b.
                "UpdateConfig" => b"\0\0\0\0\x40\x12\x02\x08\x02\x18\x01\x2a\x01/\x52\x01m\x5a\x01p\x7a\x04\x12\x02\x08\x01\x8a\x01\x28\x22\x01v\x28\x01\x32\x01/\x48\x00\x72\x01b\x82\x01\x01p\xaa\x01\x00\xda\x01\x01s\xe2\x01\x02\x08\x01\xea\x01\x02\x12\x00\xfa\x01\x00\x80\x02\x02",
                "AddUserMessage" => b"\0\0\0\0\x0c\x0a\x05\x22\x01u\x40\x04\x10\x01\x1a\x01m",
                _ => panic!("unexpected RPC {rpc}"),
            };
            stream.send_data(frame.into(), /*end_of_stream*/ false)?;
            let mut trailers = http::HeaderMap::new();
            trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
            stream.send_trailers(trailers)?;
        }
        Ok::<(), color_eyre::Report>(())
    });
    let policy = codex_http_client::OutboundProxyPolicy::ReqwestDefault;
    let http = codex_http_client::HttpClientFactory::new(policy);
    let home = tempfile::tempdir()?;
    let auth_path = home.path().join("auth.json");
    let login = preview::tests::saved_preview_catalog(home.path(), &endpoint)
        .await?
        .login;
    let auth = cloud::Credentials::new(&login.token, &login.account)?;
    let mut requests = requests::Requests {
        client: Arc::new(cloud::Client::new(&http, &endpoint, auth)?),
        account: serde_json::from_value(serde_json::json!({"requiresOpenaiAuth": true}))?,
        user_config_files: vec![],
        loaded: None,
        warned_partial_history: None,
    };
    let (mut client, commands, output) = CloudClient::channel(/*capacity*/ 1);
    let handle = client.request_handle();
    let rpc = Arc::clone(&requests.client);
    let mut replies = Replies {
        visible: handle.visible.clone().unwrap(),
        stream_losses: client.stream_losses.clone(),
        idle: Some(idle::Recovery::new(handle.reconnect.clone(), rpc, login)),
        ..Default::default()
    };
    let saved: protocol::ThreadResumeResponse =
        serde_json::from_value(serde_json::to_value(requests.client.activate("b").await?)?)?;
    assert_eq!(paths.try_recv()?, "UpdateConfig");
    let (a, first) = futures::channel::mpsc::unbounded();
    let (b, second) = futures::channel::mpsc::unbounded();
    for (id, stream) in [("a", first.boxed()), ("b", second.boxed())] {
        replies.install_replacement(id, (stream, None), &output);
        let active = replies.active.as_mut().unwrap();
        active.identify(format!("{id}-turn"));
        // These fixtures already have settings read under stream observation.
        active.settings_changed_at = None;
        let mut settings = Box::new(saved.clone());
        settings.thread.id = id.into();
        settings.thread.section = Some(serde_json::from_value(
            serde_json::json!({"id": "s", "name": "Pinned"}),
        )?);
        settings.thread.section_entered_at = Some(42);
        settings.model = id.into();
        replies.set_loaded(&mut requests, settings);
    }
    // A caller that leaves during handoff cannot take the current stream.
    let (response, _) = oneshot::channel();
    replies.select_loaded_thread("a", &mut requests, &output, response);
    assert_eq!(requests.loaded.as_ref().unwrap().thread.id, "b");

    // This attachment can still be selected on the worker after a backend switch.
    replies.probe_suspended = true;
    let (ack, received) = oneshot::channel();
    replies.select_loaded_thread("b", &mut requests, &output, ack);
    assert_eq!(received.await??.unwrap(), true);
    assert!(!replies.probe_suspended);

    // Rejecting a stale settings snapshot leaves the source's probe available.
    replies.active.as_mut().unwrap().settings_changed_at = Some(tokio::time::Instant::now());
    let (ack, received) = oneshot::channel();
    replies.select_loaded_thread("b", &mut requests, &output, ack);
    assert_eq!(received.await??.unwrap(), false);
    assert!(!replies.probe_suspended);
    replies.active.as_mut().unwrap().settings_changed_at = None;

    // ASB Notification 19 -> params 2 -> thread_id 1, settings 2 -> model 8.
    let updated = |id| {
        cloud::Event::Notification(vec![0x9a, 1, 10, 18, 8, 10, 1, id, 18, 3, 66, 1, b'm'].into())
    };
    let ids = |n| std::iter::repeat_n(b'x', n).chain(std::iter::once(b'b'));
    let select = async {
        // Acknowledge a move for the parked thread before bringing it back.
        let unpin = protocol::ClientRequest::ThreadSectionMove {
            request_id: protocol::RequestId::Integer(3),
            params: serde_json::from_value(
                serde_json::json!({"threadId": "a", "sectionId": null}),
            )?,
        };
        assert!(handle.request(unpin).await?.is_ok());
        assert_eq!(paths.try_recv()?, "MoveThreadToSection");
        assert!(
            matches!(client.next_event().now_or_never().flatten(), Some(AppServerEvent::ServerNotification(n))
            if matches!(n.as_ref(), protocol::ServerNotification::ThreadSectionChanged(change) if change.thread_id == "a" && change.section_id.is_none()))
        );
        let resume = protocol::ThreadResumeParams {
            thread_id: "b".into(),
            exclude_turns: true,
            ..Default::default()
        };
        let id = protocol::RequestId::Integer(1);
        handle.set_visible_threads(["b".into()].into());
        let prepare = || handle.prepare_visible_thread(id.clone(), resume.clone());
        // A canceled selection may already own the active stream. Rehydrate
        // it in place, holding incoming changes until the handoff.
        let (_, orphan) = prepare().await?;
        b.unbounded_send(Ok(updated(b'b')))?;
        let idle = b"\x1a\x09\x12\x07\x0a\x02\x12\x00\x12\x01b";
        b.unbounded_send(Ok(cloud::Event::Notification(idle.as_slice().into())))?;
        b.unbounded_send(Ok(cloud::Event::Notification(
            b"\x22\x05\x12\x03\x0a\x01x".as_slice().into(),
        )))?;
        let event = client.next_event().await.unwrap();
        assert!(
            matches!(event, AppServerEvent::CloudInventoryChanged(Some(n))
            if matches!(n.as_ref(), protocol::ServerNotification::ThreadArchived(a) if a.thread_id == "x"))
        );
        assert!(orphan.commit_prepared_resume().await?);
        assert!(is_release_for(&client.next_event().await.unwrap(), "b"));
        assert!(!handle.select_loaded_thread("b".into()).await?);
        let event = client.next_event().await.unwrap();
        assert!(
            matches!(event, AppServerEvent::CloudInventoryChanged(Some(n))
            if matches!(n.as_ref(), protocol::ServerNotification::ThreadStatusChanged(s) if s.thread_id == "b"))
        );
        let (_, repair) = prepare().await?;
        assert!(repair.commit_prepared_resume().await?);
        assert!(handle.select_loaded_thread("b".into()).await?);
        assert!(handle.select_loaded_thread("a".into()).await?);
        // A busy but continuously observed stream needs no history read.
        for _ in 0..PREPARED_EVENT_LIMIT * 2 {
            b.unbounded_send(Ok(updated(b'x')))?;
        }
        assert!(handle.select_visible_thread("b".into()).await?);
        assert!(handle.select_loaded_thread("a".into()).await?);
        assert!(!handle.select_loaded_thread("missing".into()).await?);
        let submit = |id: &str| {
            let mut params = super::submission_tests::submission("m");
            params.thread_id = id.into();
            handle.submit_user_message(params)
        };
        assert!(matches!(submit("b").await,
            Err(crate::TypedRequestError::Server { source, .. }) if source.code == -32602));
        assert!(matches!(submit("a").await?, Started(turn) if turn.id == "u"));
        a.unbounded_send(Ok(updated(b'a')))?;
        for id in ids(PREPARED_EVENT_LIMIT) {
            b.unbounded_send(Ok(updated(id)))?;
        }
        assert!(!handle.select_loaded_thread("a".into()).await?);
        assert!(!handle.select_loaded_thread("b".into()).await?);
        assert!(is_release_for(&client.next_event().await.unwrap(), "b"));
        drop(b);
        assert!(!handle.select_loaded_thread("b".into()).await?);
        handle.set_visible_threads(["b".into(), "slow".into()].into());
        let mut other = resume.clone();
        other.thread_id = "slow".into();
        let slow = handle.prepare_visible_thread(protocol::RequestId::Integer(2), other);
        tokio::pin!(slow);
        let _held_reply = tokio::select! {
            _ = &mut slow => panic!("first attachment should still be opening"),
            result = stalled => result?,
        };
        let sign_in_changed = |err| {
            matches!(err, crate::TypedRequestError::Transport { source, .. }
            if matches!(source.get_ref(), Some(cause) if cause.is::<CloudRecoverySignInChanged>()))
        };
        // Cloud can reject a credential that still matches the local login.
        for rpc in ["Attach", "UpdateConfig"] {
            let error = prepare().await.err().expect("refused login");
            assert!(sign_in_changed(error), "login refusal during {rpc}");
        }
        // Neither another visible row nor foreground selection waits for the stalled Attach.
        let (_, prepared) = prepare().await?;
        assert!(!handle.select_loaded_thread("b".into()).await?);
        assert!(!prepared.commit_prepared_resume().await?);
        // Loading an idle row neither selects it nor permits writes.
        assert!(matches!(submit("b").await,
            Err(crate::TypedRequestError::Server { source, .. }) if source.code == -32602));
        let (_, refresh) = prepare().await?;
        assert!(!handle.select_loaded_thread("b".into()).await?);
        assert!(refresh.commit_prepared_resume().await?);
        // Another process can sign out after the committed stream becomes idle.
        let signed_out = home.path().join("signed-out");
        std::fs::rename(&auth_path, &signed_out)?;
        let attempt = handle.select_loaded_thread("b".into()).await;
        assert!(attempt.is_err_and(sign_in_changed));
        let fork = handle.fork_thread("b".into(), /*last_turn_id*/ None);
        assert!(fork.await.is_err_and(sign_in_changed));
        let resume_attempt = handle.prepare_thread_resume(id.clone(), resume.clone());
        assert!(resume_attempt.await.is_err_and(sign_in_changed));
        assert!(matches!(submit("b").await,
            Err(crate::TypedRequestError::Server { source, .. }) if source.code == -32602));
        std::fs::rename(signed_out, &auth_path)?;
        assert!(handle.select_loaded_thread("b".into()).await?);
        handle.set_visible_threads(["b".into()].into());
        assert!(slow.await.is_err());
        let (_, stale) = prepare().await?;
        assert!(matches!(submit("b").await?, Started(_)));
        assert!(stale.commit_prepared_resume().await.is_err());
        let (_, expired) = prepare().await?;
        std::fs::remove_file(&auth_path)?;
        let rejected = expired.commit_prepared_resume().await.unwrap_err();
        assert!(sign_in_changed(rejected));
        client.shutdown().await?;
        Ok::<(), color_eyre::Report>(())
    };
    let worker = run_worker(commands, &mut requests, &mut replies, &output);
    tokio::join!(select, worker).0?;
    assert_eq!(requests.loaded.as_ref().unwrap().model, "m");
    assert_eq!(replies.parked[0].settings.as_ref().unwrap().model, "a");
    let parked = &replies.parked[0].settings.as_ref().unwrap().thread;
    assert_eq!((&parked.section, parked.section_entered_at), (&None, None));
    // B learns about A's archive before A's stream reports it.
    let archive = cloud::Event::Notification(b"\x22\x05\x12\x03\x0a\x01a".as_slice().into());
    replies.forward_active(archive, &output);
    assert!(replies.parked[0].settings.is_none());
    for count in [1, PREPARED_EVENT_LIMIT] {
        let frames = stream::iter(ids(count).map(move |id| Ok(updated(id)))).boxed();
        replies.install(
            "b", frames, /*first_event*/ None, /*restored_turn_id*/ None, &output,
        );
        replies.active.as_mut().unwrap().settings_changed_at = None;
        let (ack, received) = oneshot::channel();
        replies.select_loaded_thread("b", &mut requests, &output, ack);
        let mut result = received.await??.unwrap();
        if count == PREPARED_EVENT_LIMIT {
            assert!(result.is_null());
            let (ack, received) = oneshot::channel();
            replies.select_loaded_thread("b", &mut requests, &output, ack);
            result = received.await??.unwrap();
        }
        assert_eq!(result, false);
        assert!(!replies.poll_outgoing_turn(&output));
        assert!(replies.admit_turn("b", &output).is_err());
    }
    server.abort();
    let calls = std::iter::from_fn(|| paths.try_recv().ok()).collect::<Vec<_>>();
    // A known disconnect must reject a write even behind buffered changes.
    let reservation = Arc::new(());
    for poll_first in [true, false] {
        replies.install_replacement("b", (stream::empty().boxed(), None), &output);
        replies.active_reservation = Arc::downgrade(&reservation);
        replies.reserved_frames.push(updated(b'b'));
        if poll_first {
            replies.forward_next(&output).await;
        }
        assert!(replies.admit_turn("b", &output).is_err());
    }

    // A quiet attachment can still resume into an active turn.
    replies.install_replacement("q", (stream::pending().boxed(), None), &output);
    replies.park_outgoing(/*checking*/ true);
    replies.promote_parked("q", &output);
    let mut resumed = saved;
    resumed.thread.id = "q".into();
    resumed.thread.status = protocol::ThreadStatus::Active {
        active_flags: vec![],
    };
    replies.set_loaded(&mut requests, Box::new(resumed));
    assert_eq!(replies.idle.as_ref().unwrap().observed_idle, Some(false));

    let (load, send, attach) = ("UpdateConfig", "AddUserMessage", "Attach");
    let expected = [
        load, load, send, attach, attach, load, load, load, send, load,
    ];
    assert_eq!(calls, expected);
    Ok(())
}

#[tokio::test]
async fn prepared_resume_keeps_the_previous_stream_until_handoff() -> Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let settings = |id: &str| {
        serde_json::from_value(serde_json::json!({
            "thread": {
                "id": id, "sessionId": id, "preview": "", "ephemeral": false,
                "modelProvider": "openai", "createdAt": 0, "updatedAt": 0,
                "status": {"type": "idle"}, "cwd": home.path(), "cliVersion": "",
                "source": "cli", "turns": [],
            },
            "model": "test", "modelProvider": "openai", "cwd": home.path(),
            "approvalPolicy": "never", "approvalsReviewer": "user", "sandbox": {"type": "readOnly"},
        }))
    };
    let native = Arc::new(cloud::Client::new(
        &codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        &server.uri(),
        cloud::Credentials::new("synthetic-bearer", "synthetic-account")?,
    )?);
    // One opaque history item with a continuation. A's mutation deliberately loses its receipt.
    let partial_page: &[u8] = b"\0\0\0\0\x0f\x0a\x0a\x0a\x08\x0a\x01u\x12\x03\xa2\x01\0\x12\x01x";
    let list = ResponseTemplate::new(200)
        .insert_header("grpc-status", "0")
        .set_body_raw(partial_page, "application/grpc");
    let add = ResponseTemplate::new(503);
    for (rpc, response, count) in [("ListItems", list, 12), ("AddUserMessage", add, 6)] {
        let path_name = format!("/oaiproto.codex_app_server_backend.ThreadService/{rpc}");
        Mock::given(method("POST"))
            .and(path(path_name))
            .respond_with(response)
            .expect(count)
            .mount(&server)
            .await;
    }
    let waiting = b"\x1a\x0d\x12\x0b\x0a\x06\x22\x04\x0a\x02\x08\x01\x12\x01b";
    let idle = b"\x1a\x09\x12\x07\x0a\x02\x12\x00\x12\x01b";
    for outcome in [
        "eof",
        "burst",
        "shutdown",
        "abandon",
        "reused",
        "stale",
        "parked",
        "parked_eof",
    ] {
        let (mut client, commands, output) = CloudClient::channel(/*capacity*/ 1);
        let (scoped, history, _) = CloudClient::channel(/*capacity*/ 1);
        let mut requests = requests::Requests {
            client: Arc::clone(&native),
            account: serde_json::from_value(serde_json::json!({"requiresOpenaiAuth": true}))?,
            loaded: Some(settings("a")?),
            user_config_files: vec![],
            warned_partial_history: Some("a".into()),
        };
        let mut replies = Replies::default();
        replies
            .replace("a", async { Ok(stream::pending().boxed()) }, &output)
            .await?;
        let (incoming, stream) = mpsc::unbounded_channel();
        incoming.send(Ok(cloud::Event::Notification(idle.as_slice().into())))?;
        if outcome == "burst" {
            incoming.send(Ok(cloud::Event::Notification(waiting.as_slice().into())))?;
            incoming.send(Ok(cloud::Event::Notification(idle.as_slice().into())))?;
            for _ in 0..PREPARED_EVENT_LIMIT {
                incoming.send(Ok(cloud::Event::ServerRequest(Default::default())))?;
            }
        }
        let stream = stream::unfold(stream, |mut rx| async {
            rx.recv().await.map(|event| (event, rx))
        });
        let reused = matches!(outcome, "reused" | "stale");
        let reservation = Arc::new(());
        let opened = if matches!(outcome, "parked" | "parked_eof") {
            // The stream already belongs to b when the history read starts.
            replies.parked.push_back(parked::Reply {
                restored_turn: None,
                attachment: Attachment {
                    turn: Some(RunningTurn {
                        turn_id: Some("u".into()),
                    }),
                    settings_changed_at: None,
                    identified: Vec::new(),
                    thread_id: "b".into(),
                    stream: stream.boxed(),
                },
                reservation: Arc::downgrade(&reservation),
                checking: false,
                settings: None,
                status: None,
            });
            None
        } else {
            (!reused).then(|| {
                (
                    stream.boxed(),
                    Some(cloud::Event::ServerRequest(Default::default())),
                )
            })
        };
        let candidate = PreparedResume {
            settings: settings(if reused { "a" } else { "b" })?,
            opened,
            history,
            generation: replies.generation - u64::from(outcome == "stale"),
            reservation,
            canceled_recovery: None,
            warning: None,
        };
        replies.settings_read_at = Some(tokio::time::Instant::now());
        // The EOF case closes after a second, distinguishable buffered event.
        let incoming = (!matches!(outcome, "eof" | "parked_eof")).then_some(incoming);
        let drive = async {
            let handle = scoped.request_handle();
            let page = |cursor: Option<&str>| {
                handle.request(protocol::ClientRequest::ThreadItemsList {
                    request_id: protocol::RequestId::Integer(1),
                    params: serde_json::from_value(
                        serde_json::json!({"threadId": "b", "cursor": cursor}),
                    )
                    .unwrap(),
                })
            };
            if !reused {
                assert_eq!(page(None).await?.unwrap()["nextCursor"], "x");
                let params = serde_json::from_value(serde_json::json!({
                    "threadId": "a", "clientUserMessageId": "send",
                    "input": [{"type": "text", "text": "hello"}],
                }))?;
                let sent = client.request_handle().submit_user_message(params).await;
                assert!(
                    matches!(sent, Err(crate::TypedRequestError::Server { source, .. })
                    if source.code == -32000 && source.message.contains("mutation outcome unknown"))
                );
                assert!(page(Some("x")).await?.is_ok());
                assert!(client.next_event().now_or_never().is_none());
            }
            if outcome == "abandon" {
                drop((scoped, handle));
                incoming.as_ref().unwrap().closed().await;
            } else if outcome != "shutdown" {
                let commit = handle.commit_prepared_resume().await;
                assert_eq!(
                    commit.ok(),
                    match outcome {
                        "burst" => Some(false),
                        "reused" | "parked" => Some(true),
                        _ => None,
                    }
                );
                if outcome == "eof" {
                    assert!(client.next_event().now_or_never().is_none());
                }
            }
            if outcome == "parked" {
                // The parked stream's idle event follows the committed history boundary.
                while !matches!(
                    client.next_event().await,
                    Some(AppServerEvent::CloudInventoryChanged(Some(_)))
                ) {}
            }
            if outcome == "burst" {
                // One partial-history warning plus the entire live burst, including its unread tail.
                for _ in 0..PREPARED_EVENT_LIMIT + 2 {
                    let mut event = client.next_event().await;
                    while matches!(event, Some(AppServerEvent::CloudInventoryChanged(Some(_)))) {
                        event = client.next_event().await;
                    }
                    assert!(
                        matches!(event, Some(AppServerEvent::ServerNotification(notification))
                        if matches!(*notification, protocol::ServerNotification::Warning(_)))
                    );
                }
            }
            client.shutdown().await?;
            Ok::<(), color_eyre::Report>(())
        };
        let worker = run_worker_with_prepared(
            commands,
            &mut requests,
            &mut replies,
            &output,
            Some(candidate),
        );
        let ((), observed) = tokio::time::timeout(crate::SHUTDOWN_TIMEOUT, async {
            tokio::join!(worker, drive)
        })
        .await?;
        observed?;
        let committed = matches!(outcome, "burst" | "parked");
        assert_eq!(
            requests.loaded.unwrap().thread.id,
            if committed { "b" } else { "a" }
        );
        if committed {
            assert_eq!(replies.thread_status("b"), Some(&cloud::ThreadStatus::Idle));
            // The same settings are reusable when a parked stream covered the read.
            // A stream opened afterward cannot prove it saw updates in the gap.
            assert_eq!(
                replies
                    .active
                    .as_ref()
                    .unwrap()
                    .settings_changed_at
                    .is_some(),
                outcome == "burst"
            );
        }
        assert_eq!(replies.generation, if committed { 2 } else { 1 });
        assert_eq!(
            requests.warned_partial_history.as_deref(),
            match outcome {
                "burst" | "parked" => Some("b"),
                "reused" => None,
                _ => Some("a"),
            }
        );
    }
    Ok(())
}

#[tokio::test]
async fn successful_reopen_supersedes_only_earlier_losses_for_that_thread() -> Result<()> {
    let (mut client, _commands, output) = CloudClient::channel(/*capacity*/ 1);
    let mut replies = Replies {
        stream_losses: client.stream_losses.clone(),
        ..Default::default()
    };

    for id in ["reopened", "different", "reopened"] {
        let (sender, stream) = futures::channel::mpsc::unbounded();
        replies
            .replace(id, async { Ok(stream.boxed()) }, &output)
            .await?;
        drop(sender);
        replies.forward_next(&output).await;
    }
    assert!(
        replies
            .replace("reopened", async { Ok(stream::empty().boxed()) }, &output)
            .await
            .is_err()
    );

    // The first EOF was followed by a successful reopen. A different thread's
    // EOF and the reopened thread's newer EOF must still be delivered, in order.
    drop(output);
    for expected in ["different", "reopened"] {
        let Some(AppServerEvent::ThreadStreamDisconnected(error)) = client.next_event().await
        else {
            panic!("expected a thread stream disconnect");
        };
        assert_eq!(
            (error.thread_id.as_str(), error.will_retry),
            (expected, true)
        );
    }
    assert!(client.next_event().await.is_none());
    Ok(())
}

#[test]
fn a_cloud_send_blocked_by_policy_is_a_preflight_rejection() {
    let error = send_rejection(eyre!(CLOUD_RECOVERY_NETWORK_BLOCKED));
    let rejected = request_result(Err(error.into())).unwrap_err();
    assert_eq!(rejected.code, -32602);
    assert_eq!(rejected.message, CLOUD_RECOVERY_NETWORK_BLOCKED);
}

#[tokio::test]
async fn accepted_idle_reconnect_reports_changed_login() -> Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let config = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(home.path().to_owned())
        .fallback_cwd(Some(home.path().to_owned()))
        .without_project_context()
        .build()
        .await?;
    let factory = config.http_client_factory();
    let (mut client, _commands, output) = CloudClient::channel(/*capacity*/ 1);
    let handle = client.request_handle();
    let mut recovery = idle::Recovery::new(
        handle.reconnect.clone(),
        Arc::new(cloud::Client::new(
            &factory,
            &server.uri(),
            cloud::Credentials::new("synthetic-bearer", "synthetic-account")?,
        )?),
        idle::Login {
            storage: config.auth_config(),
            mode: codex_protocol::auth::AuthMode::Chatgpt,
            token: "synthetic-bearer".into(),
            account: "synthetic-account".into(),
            permit: factory.network_policy().acquire(&server.uri().parse()?)?,
        },
    );
    recovery.observed_idle = Some(true);
    let mut replies = Replies {
        idle: Some(recovery),
        active: Some(Attachment {
            turn: None,
            settings_changed_at: None,
            identified: Vec::new(),
            thread_id: "t".into(),
            stream: stream::empty().boxed(),
        }),
        stream_losses: client.stream_losses.clone(),
        ..Default::default()
    };
    // The attachment is still live, but the saved login disappeared before a queued send.
    let mut requests = requests::Requests {
        client: Arc::clone(&replies.idle.as_ref().unwrap().client),
        account: serde_json::from_value(serde_json::json!({"requiresOpenaiAuth": true}))?,
        user_config_files: vec![],
        loaded: None,
        warned_partial_history: None,
    };
    replies.active.as_mut().unwrap().stream = stream::pending().boxed();
    for mode in [
        cloud::SubmissionMode::Steer,
        cloud::SubmissionMode::StartIfIdle,
    ] {
        let send = protocol::ClientRequest::TurnStart {
            request_id: protocol::RequestId::Integer(0),
            params: serde_json::from_value(serde_json::json!({
                "threadId": "t", "clientUserMessageId": "queued",
                "input": [{"type": "text", "text": "Hello"}]
            }))?,
        };
        let denied = handle_request(
            send,
            mode,
            /*environment*/ None,
            /*download*/ None,
            &mut requests,
            &mut replies,
            &output,
        )
        .await
        .unwrap_err();
        assert_eq!(
            denied.to_string(),
            "Not sent. Check your Cloud login. If it changed, save your draft and restart Codex."
        );
        assert!(denied.is::<PreflightRejection>());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    replies.active.as_mut().unwrap().stream = stream::empty().boxed();
    replies.forward_next(&output).await;
    assert!(matches!(
        client.next_event().await,
        Some(AppServerEvent::ThreadStreamDisconnected(_))
    ));
    assert!(handle.reconnect_idle_thread("t"));

    replies.forward_next(&output).await;
    let Some(AppServerEvent::ThreadStreamDisconnected(error)) = client.next_event().await else {
        panic!("expected a disconnect notification after the accepted reconnect failed");
    };
    assert_eq!(
        *error,
        cloud_error(
            "t",
            "Your cloud sign-in changed or expired. Sign in again to access this conversation."
        )
    );

    Arc::make_mut(&mut replies.idle.as_mut().unwrap().login).mode =
        codex_protocol::auth::AuthMode::PersonalAccessToken;
    replies.active = Some(Attachment {
        turn: None,
        settings_changed_at: None,
        identified: Vec::new(),
        thread_id: "t".into(),
        stream: stream::empty().boxed(),
    });
    replies.forward_next(&output).await;
    let Some(AppServerEvent::ThreadStreamDisconnected(error)) = client.next_event().await else {
        panic!("expected the PAT stream loss");
    };
    assert_eq!(
        *error,
        cloud_error(
            "t",
            "Cloud stream ended. Reopen the conversation to reconnect."
        )
    );
    assert!(!handle.reconnect_idle_thread("t"));
    Ok(())
}

#[tokio::test]
async fn idle_releases_reply_parked_on_status_alone() -> Result<()> {
    let (output, _events) = mpsc::unbounded_channel();
    let mut replies = Replies::default();
    let (input, receiver) = futures::channel::mpsc::unbounded();
    let active = b"\x1a\x0d\x12\x0b\x0a\x06\x22\x04\x0a\x02\x08\x01\x12\x01t";
    input.unbounded_send(Ok(cloud::Event::Notification(active.as_slice().into())))?;
    replies
        .replace("t", async { Ok(receiver.boxed()) }, &output)
        .await?;
    replies
        .replace("other", async { Ok(stream::pending().boxed()) }, &output)
        .await?;
    let idle = b"\x1a\x09\x12\x07\x0a\x02\x12\x00\x12\x01t";
    input.unbounded_send(Ok(cloud::Event::Notification(idle.as_slice().into())))?;
    replies.next_event(&output).await;
    assert!(input.is_closed());
    Ok(())
}

#[tokio::test]
async fn attachment_tracks_its_status_and_reports_account_inventory_changes() -> Result<()> {
    let (output, mut events) = mpsc::unbounded_channel();
    let (client, _commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let handle = client.request_handle();
    let mut replies = Replies {
        attached: handle.attached.clone(),
        ..Default::default()
    };
    let notifications: [&[u8]; 6] = [
        b"\x1a\x0d\x12\x0b\x0a\x06\x22\x04\x0a\x02\x08\x01\x12\x01t", // t is waiting
        b"\xaa\x01\x0c\x12\x0a\x0a\x01x\x12\x05\x22\x01u\x40\x04",    // x starts a turn
        b"\x1a\x09\x12\x07\x0a\x02\x12\x00\x12\x01x",                 // x is idle
        b"\x22\x05\x12\x03\x0a\x01x",                                 // x is archived
        b"\x32\x05\x12\x03\x0a\x01x",                                 // x is unarchived
        b"\x1a\x09\x12\x07\x0a\x02\x12\x00\x12\x01t",                 // t is idle
    ];
    let stream = stream::iter(
        notifications
            .map(|bytes| Ok(cloud::Event::Notification(bytes.into())))
            .into_iter()
            .chain([Err(cloud::Error::Rpc(cloud::RpcStatus {
                code: 7,
                message: "private backend details".into(),
                details: Default::default(),
            }))]),
    );
    replies
        .replace("t", async { Ok(stream.boxed()) }, &output)
        .await?;

    // The receiver wakes synchronously on publication, including the final loss.
    struct AttachedOnWake(Arc<AtomicBool>);
    impl std::task::Wake for AttachedOnWake {
        fn wake(self: Arc<Self>) {
            assert!(
                self.0.load(Ordering::Relaxed),
                "loss published after detaching"
            );
        }
    }
    let waker = std::task::Waker::from(Arc::new(AttachedOnWake(handle.attached.clone())));

    let waiting = cloud::ThreadStatus::Active {
        active_flags: vec![cloud::ThreadActiveFlag::WaitingOnApproval],
    };
    let waiting = serde_json::json!(waiting);
    let status_change = |status: &Value| serde_json::json!({"method": "thread/status/changed", "params": {"threadId": "t", "status": status}});
    for expected in [
        status_change(&waiting),
        Value::Null,
        Value::Null,
        serde_json::json!({"method": "thread/archived", "params": {"threadId": "x"}}),
        serde_json::json!({"method": "thread/unarchived", "params": {"threadId": "x"}}),
        status_change(&serde_json::json!(cloud::ThreadStatus::Idle)),
    ] {
        let AppServerEvent::CloudInventoryChanged(lifecycle) = events.try_recv()? else {
            panic!("expected inventory change");
        };
        assert_eq!(serde_json::to_value(lifecycle)?, expected);
        let status = expected.pointer("/params/status").unwrap_or(&waiting);
        assert_eq!(&serde_json::to_value(replies.thread_status("t"))?, status);
        assert_eq!(
            replies
                .active
                .as_ref()
                .is_some_and(|active| active.turn.is_some()),
            status == &waiting
        );
        assert!(handle.has_attachment());
        assert!(
            events
                .poll_recv(&mut std::task::Context::from_waker(&waker))
                .is_pending()
        );
        replies.forward_next(&output).await;
    }

    assert!(!handle.has_attachment());
    assert_eq!(replies.thread_status("t"), Some(&cloud::ThreadStatus::Idle));
    let AppServerEvent::ThreadStreamDisconnected(error) = events.try_recv()? else {
        panic!("expected a Cloud stream loss");
    };
    assert_eq!(
        *error,
        cloud_error(
            "t",
            "Your account no longer has access to this cloud conversation."
        )
    );

    replies
        .replace("t", async { Ok(stream::pending().boxed()) }, &output)
        .await?;
    assert_eq!(replies.thread_status("t"), None);
    assert!(handle.has_attachment());
    replies.detach("t");
    assert!(!handle.has_attachment());
    Ok(())
}

#[tokio::test]
async fn new_cloud_threads_reload_and_validate_device_model_defaults() -> Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let base = home.path().join("config.toml");
    let profile = home.path().join("work.config.toml");
    let client = cloud::Client::new(
        &codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        &server.uri(),
        cloud::Credentials::new("synthetic-bearer", "account")?,
    )?;
    let mut requests = requests::Requests {
        client: Arc::new(client),
        account: serde_json::from_value(serde_json::json!({"requiresOpenaiAuth": true}))?,
        user_config_files: vec![base.clone(), profile.clone()],
        loaded: None,
        warned_partial_history: None,
    };
    let (output, _events) = mpsc::unbounded_channel();
    Mock::given(method("POST"))
        .and(path(
            "/oaiproto.codex_app_server_backend.ThreadService/Prewarm",
        ))
        .respond_with(ResponseTemplate::new(503))
        .expect(10)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id":"cloud-model", "model":"cloud-model", "displayName":"Cloud model",
                "description":"fixture", "hidden":false, "supportedReasoningEfforts":[],
                "defaultReasoningEffort":"high", "isDefault":true},
                {"id":"ultra-model", "model":"ultra-model", "displayName":"Ultra model",
                "description":"fixture", "hidden":false, "supportedReasoningEfforts":[],
                "defaultReasoningEffort":"ultra", "isDefault":false}], "nextCursor":null
        })))
        .up_to_n_times(6)
        .expect(6)
        .mount(&server)
        .await;

    let model = "model = 'cloud-model'";
    let effort = "model_reasoning_effort = 'high'";
    let ultra = "model_reasoning_effort = 'ultra'";
    let both = format!("{model}\n{effort}\nmodel_provider = 'private-provider'");
    for (config, overrides, explicit) in [
        ("", "", None),
        (both.as_str(), "", Some("cloud-model")),
        (both.as_str(), "", None),
        (model, effort, None),
        (effort, "", None),
        (both.as_str(), "model_reasoning_effort = 'low'", None),
        (both.as_str(), "model = 'private-alias'", None),
        ("model = 'ultra-model'", ultra, None),
        ("model = 'private-alias", "", None),
        // Catalog unavailable: even a previously verified model must not be sent.
        (both.as_str(), "", None),
    ] {
        tokio::fs::write(&base, config).await?;
        tokio::fs::write(&profile, overrides).await?;
        let start = protocol::ClientRequest::ThreadStart {
            request_id: protocol::RequestId::Integer(1),
            params: protocol::ThreadStartParams {
                model: explicit.map(str::to_owned),
                service_name: Some("codex_cloud".into()),
                ..Default::default()
            },
        };
        assert!(
            requests
                .handle(
                    start,
                    cloud::SubmissionMode::StartIfIdle,
                    Some(cloud::EnvironmentSelection::Saved("environment".into())),
                    Vec::new(),
                    &output
                )
                .await
                .is_err()
        );
    }
    let posts = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|req| req.method == "POST")
        // Compare protobuf payloads after the gRPC compression flag and length.
        .map(|req| req.body[5..].to_vec())
        .collect::<Vec<_>>();
    let native = &posts[0];
    let explicit = &posts[1];
    let slug = b"cloud-model";
    assert!(explicit.windows(slug.len()).any(|bytes| bytes == slug));
    // Only the reasoning effort is added to the explicit-model Prewarm payload.
    let saved = [b"\x2a\x06\x52\x04high".as_slice(), explicit].concat();
    assert_eq!(
        posts.iter().collect::<Vec<_>>(),
        [
            native, explicit, &saved, &saved, &saved, explicit, native, native, native, native,
        ]
    );
    Ok(())
}
