#![cfg(test)]
//! Exercise stream admission with a stalled executor and a paused clock.

use super::*;
use crate::file_handle::MAX_OPEN_FILES;
use crate::protocol::ENVIRONMENT_STATUS_METHOD;
use pretty_assertions::assert_eq;

/// Cancelled opens leave RPC capacity for other work. Only a failed open or a
/// completed close frees a slot for the next reader after cancellation.
#[tokio::test(start_paused = true)]
async fn cancelled_stream_opens_leave_room_for_other_rpcs() -> anyhow::Result<()> {
    let (client_stdin, server_reader) = duplex(4096);
    let (mut server_writer, client_stdout) = duplex(4096);
    let mut lines = BufReader::new(server_reader).lines();
    let connect = ExecServerClient::connect(
        JsonRpcConnection::from_stdio(client_stdout, client_stdin, "file-open".to_string()),
        ExecServerClientConnectOptions::default(),
    );
    tokio::pin!(connect);
    assert!(futures::poll!(&mut connect).is_pending());
    let JSONRPCMessage::Request(initialize) = read_jsonrpc_line(&mut lines).await else {
        panic!("expected initialize");
    };
    write_jsonrpc_line(
        &mut server_writer,
        JSONRPCMessage::Response(JSONRPCResponse {
            id: initialize.id,
            result: serde_json::to_value(InitializeResponse {
                session_id: "file-open".to_string(),
                checked_binary_file_read: false,
                environment_info: Some(EnvironmentInfo::local()),
            })?,
        }),
    )
    .await;
    let client = connect.await?;
    assert!(matches!(
        read_jsonrpc_line(&mut lines).await,
        JSONRPCMessage::Notification(notification) if notification.method == INITIALIZED_METHOD
    ));
    let remote = LazyRemoteExecServerClient::from_connected(
        client.clone(),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    );
    let fs = RemoteFileSystem::new(remote.clone());
    let path = PathUri::parse("file:///tmp/stalled.bin")?;

    let mut last_open = None;
    for _ in 0..MAX_OPEN_FILES {
        let mut read = fs.read_file_stream(&path, /*sandbox*/ None);
        assert!(futures::poll!(&mut read).is_pending());
        let JSONRPCMessage::Request(open) = read_jsonrpc_line(&mut lines).await else {
            panic!("expected fs/open");
        };
        assert_eq!(open.method, FS_OPEN_METHOD);
        last_open = Some(open.id);
        drop(read);
    }

    let other_fs = RemoteFileSystem::new(remote);
    let mut write = other_fs.write_file_stream(
        &path,
        futures::stream::empty().boxed(),
        /*sandbox*/ None,
    );
    assert!(futures::poll!(&mut write).is_pending());
    drop(write);
    assert!(
        timeout(Duration::from_secs(1), lines.next_line())
            .await
            .is_err(),
        "a replacement escaped the shared open limit"
    );

    let status = client.environment_status();
    tokio::pin!(status);
    assert!(futures::poll!(&mut status).is_pending());
    let JSONRPCMessage::Request(probe) = read_jsonrpc_line(&mut lines).await else {
        panic!("expected environment/status");
    };
    assert_eq!(probe.method, ENVIRONMENT_STATUS_METHOD);
    write_jsonrpc_line(
        &mut server_writer,
        JSONRPCMessage::Response(JSONRPCResponse {
            id: probe.id,
            result: serde_json::json!({"status": "ready"}),
        }),
    )
    .await;
    status.await?;

    // Only the live reader can use the slot released by a late open failure.
    let mut next = fs.read_file_stream(&path, /*sandbox*/ None);
    assert!(futures::poll!(&mut next).is_pending());
    write_jsonrpc_line(
        &mut server_writer,
        JSONRPCMessage::Error(JSONRPCError {
            id: last_open.expect("pending open"),
            error: JSONRPCErrorError {
                code: -32004,
                message: "file missing".to_string(),
                data: None,
            },
        }),
    )
    .await;
    let message = tokio::select! {
        message = read_jsonrpc_line(&mut lines) => message,
        _ = &mut next => panic!("reader completed without an open response"),
    };
    let JSONRPCMessage::Request(open) = message else {
        panic!("expected fs/open");
    };
    assert_eq!(open.method, FS_OPEN_METHOD);
    let params: FsOpenParams = serde_json::from_value(open.params.expect("fs/open params"))?;
    assert_eq!(params.mode, FsOpenMode::Read);

    // A late success still occupies the executor's last handle until close completes.
    drop(next);
    let handle = serde_json::json!({"handleId": params.handle_id});
    write_jsonrpc_line(
        &mut server_writer,
        JSONRPCMessage::Response(JSONRPCResponse {
            id: open.id,
            result: handle.clone(),
        }),
    )
    .await;
    let JSONRPCMessage::Request(close) = read_jsonrpc_line(&mut lines).await else {
        panic!("expected fs/close");
    };
    assert_eq!(close.method, FS_CLOSE_METHOD);
    assert_eq!(close.params, Some(handle));

    let mut waiting = fs.read_file_stream(&path, /*sandbox*/ None);
    tokio::select! {
        _ = &mut waiting => panic!("reader completed before close"),
        result = timeout(Duration::from_secs(1), lines.next_line()) => {
            assert!(result.is_err(), "reader opened before close was acknowledged");
        }
    }
    write_jsonrpc_line(
        &mut server_writer,
        JSONRPCMessage::Response(JSONRPCResponse {
            id: close.id,
            result: serde_json::json!({}),
        }),
    )
    .await;
    let message = tokio::select! {
        _ = waiting => panic!("reader completed without an open response"),
        message = read_jsonrpc_line(&mut lines) => message,
    };
    assert!(
        matches!(message, JSONRPCMessage::Request(request) if request.method == FS_OPEN_METHOD)
    );
    Ok(())
}
