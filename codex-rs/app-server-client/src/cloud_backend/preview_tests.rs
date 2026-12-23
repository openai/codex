#![cfg(test)]

use crate::CloudClient;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::TurnItemsView;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::RegisteredPath;
use pretty_assertions::assert_eq;

pub(in crate::cloud_backend) async fn saved_preview_catalog(
    home: &std::path::Path,
    endpoint: &str,
) -> color_eyre::Result<super::super::CloudPluginCatalog> {
    let mut config = crate::legacy_core::config::ConfigBuilder::default()
        .codex_home(home.to_owned())
        .fallback_cwd(Some(home.to_owned()))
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
            "id_token": token, "access_token": token, "refresh_token": "test", "account_id": account
        },
        "last_refresh": "2026-01-01T00:00:00Z"
    }))?;
    codex_login::save_auth(
        home,
        &auth,
        storage.auth_credentials_store_mode,
        storage.keyring_backend_kind,
    )?;
    let auth = storage
        .load_auth(/*enable_codex_api_key_env*/ false)
        .await?
        .expect("stored fixture credentials");
    let login = super::super::idle::Login {
        storage,
        mode: codex_protocol::auth::AuthMode::Chatgpt,
        token: token.into(),
        account: account.into(),
        permit: config
            .http_client_factory()
            .network_policy()
            .acquire(&endpoint.parse()?)?,
    };
    Ok(super::super::auth::tests::preview_catalog(login, auth))
}

#[tokio::test]
async fn preview_reads_recent_items_while_the_conversation_worker_is_busy() -> color_eyre::Result<()>
{
    let server = wiremock::MockServer::start().await;
    // The newer reply has a saved computer and roots but no working directory.
    let entries: [&[u8]; 2] = [
        b"\x0a\x01u\x12\x15\x1a\x13\x12\x01b\x32\x01B\x4a\x0b\x0a\x02vm\x12\x05\x0a\x03/ws\x18\x65\x20\x67",
        b"\x0a\x01u\x12\x08\x1a\x06\x12\x01a\x32\x01A\x18\x61\x20\x63",
    ];
    let mut rows = Vec::new();
    for entry in entries {
        rows.extend([0x0a, entry.len() as u8]);
        rows.extend(entry);
    }
    let mut payload = vec![0x0a, rows.len() as u8];
    payload.extend(rows);
    let mut body = vec![0];
    body.extend((payload.len() as u32).to_be_bytes());
    body.extend(payload);
    wiremock::Mock::given(wiremock::matchers::path(
        "/oaiproto.codex_app_server_backend.ThreadService/ListItems",
    ))
    .and(wiremock::matchers::body_bytes(
        b"\x00\x00\x00\x00\x07\x0a\x01t\x20\x18\x28\x02".as_slice(),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200)
            .insert_header("grpc-status", "0")
            .set_body_raw(body, "application/grpc"),
    )
    .expect(1)
    .mount(&server)
    .await;
    let native = codex_cloud_client::Client::new(
        &codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        &server.uri(),
        codex_cloud_client::Credentials::new("e30.e30.sig", "synthetic-account")?,
    )?;
    let home = tempfile::tempdir()?;
    let plugins = saved_preview_catalog(home.path(), &server.uri()).await?;
    let (client, mut commands, _events) = CloudClient::channel_with_native(
        /*capacity*/ 1,
        Some(native),
        /*viewer*/ None,
        /*title_client*/ None,
        Some(plugins),
    );
    let handle = client.request_handle();
    let mut busy = Box::pin(handle.request(ClientRequest::ThreadRead {
        request_id: RequestId::Integer(1),
        params: ThreadReadParams {
            thread_id: "busy".into(),
            include_turns: false,
        },
    }));
    assert!(futures::poll!(&mut busy).is_pending());
    let _held = commands.try_recv()?;
    let items = tokio::time::timeout(
        crate::SHUTDOWN_TIMEOUT,
        handle.read_native_thread_preview("t"),
    )
    .await?
    .expect("native preview")?;
    assert_eq!(
        items,
        serde_json::from_value::<Vec<codex_app_server_protocol::ThreadItem>>(serde_json::json!([
            {"type":"agentMessage", "id":"a", "text":"A", "startedAtMs":97, "completedAtMs":99},
            {
                "type":"agentMessage", "id":"b", "text":"B", "startedAtMs":101, "completedAtMs":103,
                "fileEnvironment": {"environmentId":"vm", "workspaceRoots":["/ws"]}
            }
        ]))?
    );
    // File links in that history use the same login and do not queue behind the live chat.
    wiremock::Mock::given(wiremock::matchers::path("/v1/environments/vm/file"))
        .and(wiremock::matchers::query_param("root", "file:///ws"))
        .and(wiremock::matchers::query_param(
            "path",
            "file:///ws/a%20b.md",
        ))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(b"# Guide"))
        .expect(1)
        .mount(&server)
        .await;
    let root = RegisteredPath::new("vm".into(), PathUri::parse("file:///ws")?);
    let path = PathUri::parse("file:///ws/a%20b.md")?;
    let read = || handle.read_file_preview(&root, &path, /*max_bytes*/ 128);
    assert_eq!(
        tokio::time::timeout(crate::SHUTDOWN_TIMEOUT, read()).await??,
        b"# Guide"
    );
    let outside = PathUri::parse("file:///ws2/other")?;
    let rejected = handle.read_file_preview(&root, &outside, /*max_bytes*/ 128);
    assert!(rejected.await.is_err());
    assert!(commands.try_recv().is_err());
    let denied = PathUri::parse("file:///ws/denied")?;
    let denied_read = || handle.read_file_preview(&root, &denied, /*max_bytes*/ 128);
    let error = denied_read().await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<codex_cloud_client::Error>(),
        Some(codex_cloud_client::Error::FilePreviewUnavailable)
    ));
    // The request was authorized when it started, but the saved login changed before the error.
    let auth_path = home.path().join("auth.json");
    wiremock::Mock::given(wiremock::matchers::path("/v1/environments/vm/file"))
        .and(wiremock::matchers::query_param("path", "file:///ws/denied"))
        .respond_with(move |_: &wiremock::Request| {
            std::fs::remove_file(&auth_path).unwrap();
            wiremock::ResponseTemplate::new(403)
        })
        .expect(1)
        .mount(&server)
        .await;
    let error = denied_read().await.unwrap_err();
    assert!(error.is::<crate::CloudRecoverySignInChanged>());
    assert!(!handle.preview_login_is_current().await);
    let error = read().await.unwrap_err();
    assert!(error.is::<crate::CloudRecoverySignInChanged>());
    assert!(
        handle
            .read_native_thread_preview("t")
            .await
            .unwrap()
            .is_err()
    );
    drop(commands);
    assert!(!handle.preview_login_is_current().await);
    assert!(
        handle
            .read_native_thread_preview("t")
            .await
            .unwrap()
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn saved_login_changes_while_loading_do_not_publish_history() -> color_eyre::Result<()> {
    let server = wiremock::MockServer::start().await;
    let home = tempfile::tempdir()?;
    let plugins = saved_preview_catalog(home.path(), &server.uri()).await?;
    let auth_path = home.path().join("auth.json");
    wiremock::Mock::given(wiremock::matchers::path(
        "/oaiproto.codex_app_server_backend.ThreadService/ListItems",
    ))
    .respond_with(move |_: &wiremock::Request| {
        let mut auth: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&auth_path).unwrap()).unwrap();
        auth["tokens"]["account_id"] = serde_json::json!("another-account");
        std::fs::write(&auth_path, serde_json::to_vec(&auth).unwrap()).unwrap();
        item_page(&[], Some("n"))
    })
    .expect(1)
    .mount(&server)
    .await;
    let native = codex_cloud_client::Client::new(
        &codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        &server.uri(),
        codex_cloud_client::Credentials::new("e30.e30.sig", "synthetic-account")?,
    )?;
    let (client, _commands, _events) = CloudClient::channel_with_native(
        /*capacity*/ 1,
        Some(native),
        /*viewer*/ None,
        /*title_client*/ None,
        Some(plugins),
    );
    assert!(
        client
            .request_handle()
            .read_native_thread_preview("t")
            .await
            .unwrap()
            .is_err()
    );
    Ok(())
}

fn item_page(entries: &[&[u8]], cursor: Option<&str>) -> wiremock::ResponseTemplate {
    let mut rows = Vec::new();
    for entry in entries {
        rows.extend([0x0a, entry.len() as u8]);
        rows.extend(*entry);
    }
    let mut payload = vec![0x0a, rows.len() as u8];
    payload.extend(rows);
    if let Some(cursor) = cursor {
        payload.extend([0x12, cursor.len() as u8]);
        payload.extend(cursor.bytes());
    }
    let mut body = vec![0];
    body.extend((payload.len() as u32).to_be_bytes());
    body.extend(payload);
    wiremock::ResponseTemplate::new(200)
        .insert_header("grpc-status", "0")
        .set_body_raw(body, "application/grpc")
}

#[tokio::test]
async fn a_stalled_reference_does_not_block_interrupting_another_chat() -> color_eyre::Result<()> {
    use codex_app_server_protocol::TurnInterruptParams;
    use std::time::Duration;
    use wiremock::Mock;
    use wiremock::matchers::body_bytes;
    use wiremock::matchers::path;

    let server = wiremock::MockServer::start().await;
    let (arrived, mut observed) = tokio::sync::mpsc::unbounded_channel();
    for (rpc, body, response, calls) in [
        (
            "ListTurns",
            b"\x00\x00\x00\x00\x0a\x0a\x01t\x12\x01q\x18\x02\x20\x02",
            item_page(&[b"\x22\x01u\x40\x01"], Some("n")),
            3,
        ),
        (
            "ListItems",
            b"\x00\x00\x00\x00\x0a\x0a\x01t\x12\x01u\x20\x14\x28\x02",
            item_page(
                &[
                    b"\x0a\x01u\x12\x08\x1a\x06\x12\x01b\x32\x01B",
                    b"\x0a\x01u\x12\x08\x1a\x06\x12\x01a\x32\x01A",
                ],
                /*cursor*/ None,
            ),
            2,
        ),
    ] {
        let arrived = arrived.clone();
        let first = std::sync::atomic::AtomicBool::new(true);
        Mock::given(path(format!(
            "/oaiproto.codex_app_server_backend.ThreadService/{rpc}"
        )))
        .and(body_bytes(body.as_slice()))
        .respond_with(move |_: &wiremock::Request| {
            if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                let _ = arrived.send(rpc);
                response.clone().set_delay(Duration::from_secs(60))
            } else {
                response.clone()
            }
        })
        .expect(calls)
        .mount(&server)
        .await;
    }
    // Wiremock can send a gRPC rejection in headers. A successful mutation
    // would require trailers. Observe the RPC itself before dropping the read.
    Mock::given(path(
        "/oaiproto.codex_app_server_backend.ThreadService/InterruptTurn",
    ))
    .respond_with(move |_: &wiremock::Request| {
        let _ = arrived.send("InterruptTurn");
        wiremock::ResponseTemplate::new(200)
            .insert_header("content-type", "application/grpc")
            .insert_header("grpc-status", "7")
    })
    .expect(2)
    .mount(&server)
    .await;
    let native = codex_cloud_client::Client::new(
        &codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        &server.uri(),
        codex_cloud_client::Credentials::new("e30.e30.sig", "synthetic-account")?,
    )?;
    let home = tempfile::tempdir()?;
    let plugins = saved_preview_catalog(home.path(), &server.uri()).await?;
    let client = super::super::start_worker(
        native,
        plugins,
        codex_app_server_protocol::GetAccountResponse {
            user_id: Some("me".into()),
            account: None,
            requires_openai_auth: true,
            workspace_routing: None,
        },
        /*title_client*/ None,
        Vec::new(),
    );
    let crate::AppServerRequestHandle::Cloud(handle) = client.request_handle() else {
        unreachable!()
    };
    let read = || {
        handle.read_native_thread_turns(
            "t",
            Some("q".into()),
            /*turn_limit*/ 2,
            /*items_per_turn*/ 20,
        )
    };
    for rpc in ["ListTurns", "ListItems"] {
        let pending = read();
        tokio::pin!(pending);
        tokio::select! {
            arrival = tokio::time::timeout(crate::SHUTDOWN_TIMEOUT, observed.recv()) => assert_eq!(arrival?, Some(rpc)),
            result = &mut pending => panic!("expected a pending {rpc} read, got {result:?}"),
        }
        let interrupt = handle.request(ClientRequest::TurnInterrupt {
            request_id: RequestId::Integer(1),
            params: TurnInterruptParams {
                thread_id: "active".into(),
                turn_id: "running".into(),
            },
        });
        tokio::select! {
            result = &mut pending => panic!("{rpc} blocked interrupt, got {result:?}"),
            result = tokio::time::timeout(crate::SHUTDOWN_TIMEOUT, interrupt) => assert!(result??.is_err()),
        }
        assert_eq!(observed.try_recv()?, "InterruptTurn");
    }
    let page = read().await?;
    assert_eq!(page.next_cursor.as_deref(), Some("n"));
    assert_eq!(page.data[0].items_view, TurnItemsView::Summary);
    assert_eq!(
        page.data[0]
            .items
            .iter()
            .map(codex_app_server_protocol::ThreadItem::id)
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    client.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn preview_scans_past_items_that_cannot_be_displayed() -> color_eyre::Result<()> {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::body_bytes(
        b"\x00\x00\x00\x00\x07\x0a\x01t\x20\x18\x28\x02".as_slice(),
    ))
    .respond_with(item_page(&[b"\x0a\x01u\x12\x03\xa2\x01\x00"], Some("n")))
    .expect(1)
    .mount(&server)
    .await;
    wiremock::Mock::given(wiremock::matchers::body_bytes(
        b"\x00\x00\x00\x00\x0a\x0a\x01t\x1a\x01n\x20\x18\x28\x02".as_slice(),
    ))
    .respond_with(item_page(
        &[b"\x0a\x01u\x12\x08\x1a\x06\x12\x01a\x32\x01A"],
        /*cursor*/ None,
    ))
    .expect(1)
    .mount(&server)
    .await;
    let client = codex_cloud_client::Client::new(
        &codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        &server.uri(),
        codex_cloud_client::Credentials::new("e30.e30.sig", "synthetic-account")?,
    )?;
    let home = tempfile::tempdir()?;
    let plugins = saved_preview_catalog(home.path(), &server.uri()).await?;
    let (transport, _commands, _events) = CloudClient::channel_with_native(
        /*capacity*/ 1,
        Some(client.clone()),
        /*viewer*/ None,
        /*title_client*/ None,
        Some(plugins),
    );
    assert_eq!(
        super::read_preview(&client, &transport.request_handle(), "t").await?,
        serde_json::from_value::<Vec<codex_app_server_protocol::ThreadItem>>(serde_json::json!([
            {"type":"agentMessage", "id":"a", "text":"A"}
        ]))?
    );
    Ok(())
}

#[tokio::test]
async fn preview_scan_is_bounded_when_every_page_is_unrenderable() -> color_eyre::Result<()> {
    let server = wiremock::MockServer::start().await;
    for index in 0..4 {
        let mut request = b"\x0a\x01t".to_vec();
        if index > 0 {
            request.extend([0x1a, 1, b'a' + index - 1]);
        }
        request.extend(b"\x20\x18\x28\x02");
        let mut body = vec![0];
        body.extend((request.len() as u32).to_be_bytes());
        body.extend(request);
        wiremock::Mock::given(wiremock::matchers::body_bytes(body))
            .respond_with(item_page(
                &[b"\x0a\x01u\x12\x03\xa2\x01\x00"],
                Some(&char::from(b'a' + index).to_string()),
            ))
            .expect(1)
            .mount(&server)
            .await;
    }
    let client = codex_cloud_client::Client::new(
        &codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
        &server.uri(),
        codex_cloud_client::Credentials::new("e30.e30.sig", "synthetic-account")?,
    )?;
    let home = tempfile::tempdir()?;
    let plugins = saved_preview_catalog(home.path(), &server.uri()).await?;
    let (transport, _commands, _events) = CloudClient::channel_with_native(
        /*capacity*/ 1,
        Some(client.clone()),
        /*viewer*/ None,
        /*title_client*/ None,
        Some(plugins),
    );
    assert_eq!(
        super::read_preview(&client, &transport.request_handle(), "t")
            .await
            .unwrap_err()
            .to_string(),
        "Recent Cloud history contains no displayable messages."
    );
    Ok(())
}
