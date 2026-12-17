#![cfg(test)]

//! Exercise the consumer queue with next_event paused, as when stdout is blocked.

use super::*;
use codex_app_server_protocol::McpToolCallProgressNotification;
use pretty_assertions::assert_eq;

fn progress(
    thread: &str,
    turn: &str,
    item: &str,
    message: &str,
) -> McpToolCallProgressNotification {
    McpToolCallProgressNotification {
        thread_id: thread.into(),
        turn_id: turn.into(),
        item_id: item.into(),
        message: message.into(),
    }
}

async fn next_progress(client: &mut InProcessAppServerClient) -> McpToolCallProgressNotification {
    if let Some(InProcessServerEvent::ServerNotification(notification)) = client.next_event().await
        && let ServerNotification::McpToolCallProgress(update) = *notification
    {
        return update;
    }
    panic!("expected MCP progress");
}

#[tokio::test]
async fn mcp_tool_call_progress_coalesces_while_next_event_is_paused() {
    let (command_tx, _) = mpsc::channel(1);
    let (tx, event_rx) = event_queue::channel(/*progress_capacity*/ 4);
    let mut client = InProcessAppServerClient {
        command_tx,
        thread_permissions_reader: ThreadPermissionsReader::default(),
        event_rx,
        worker_handle: tokio::spawn(async {}),
    };
    let send = |update| {
        tx.send(InProcessServerEvent::ServerNotification(Box::new(
            ServerNotification::McpToolCallProgress(update),
        )))
        .unwrap();
    };

    send(progress("a", "turn", "query", "Queued"));
    send(progress("b", "turn", "query", "Other thread"));
    send(progress("a", "other", "query", "Other turn"));
    send(progress("a", "turn", "scan", "Other item"));
    for n in 1..=1_000 {
        send(progress("a", "turn", "query", &format!("Page {n}")));
    }
    send(progress("a", "turn", "new", "At capacity"));
    let prompt = ServerRequest::ToolRequestUserInput {
        request_id: RequestId::Integer(1),
        params: ToolRequestUserInputParams {
            thread_id: "a".into(),
            turn_id: "turn".into(),
            item_id: "query".into(),
            questions: Vec::new(),
            is_blocking: true,
            auto_resolution_ms: None,
        },
    };
    tx.send(InProcessServerEvent::ServerRequest(Box::new(
        prompt.clone(),
    )))
    .unwrap();
    assert_eq!(
        next_progress(&mut client).await,
        progress("a", "turn", "query", "Page 1000")
    );
    send(progress("a", "turn", "new", "Resumed"));
    drop(tx);

    for expected in [
        progress("b", "turn", "query", "Other thread"),
        progress("a", "other", "query", "Other turn"),
        progress("a", "turn", "scan", "Other item"),
    ] {
        assert_eq!(next_progress(&mut client).await, expected);
    }
    let Some(InProcessServerEvent::ServerRequest(request)) = client.next_event().await else {
        panic!("expected the input prompt");
    };
    assert_eq!(*request, prompt);
    assert_eq!(
        next_progress(&mut client).await,
        progress("a", "turn", "new", "Resumed")
    );
    assert!(client.next_event().await.is_none());
}

#[tokio::test]
async fn remote_progress_coalesces_across_initialize_while_next_event_is_paused() {
    let update = |item: &str, message: &str| {
        ServerNotification::McpToolCallProgress(progress("thread", "turn", item, message))
    };
    let websocket_url = start_test_remote_server(move |mut websocket| async move {
        let wire = |notification: ServerNotification| {
            serde_json::from_value(serde_json::to_value(notification).unwrap()).unwrap()
        };
        // The first unread update arrives before the initialize response.
        write_websocket_message(&mut websocket, wire(update("query", "Queued"))).await;
        expect_remote_initialize(&mut websocket).await;
        let JSONRPCMessage::Request(request) = read_websocket_message(&mut websocket).await else {
            panic!("expected the client request");
        };
        for notification in [
            update("scan", "Scanning"),
            update("query", "Page 1"),
            update("extra", "At capacity"),
            update("query", "Page 2"),
            turn_completed_notification(),
        ] {
            write_websocket_message(&mut websocket, wire(notification)).await;
        }
        write_websocket_message(
            &mut websocket,
            JSONRPCMessage::Response(JSONRPCResponse {
                id: request.id,
                result: serde_json::json!({}),
            }),
        )
        .await;
        websocket.close(None).await.unwrap();
    })
    .await;
    let mut client = RemoteAppServerClient::connect(RemoteAppServerConnectArgs {
        channel_capacity: 2,
        ..test_remote_connect_args(websocket_url)
    })
    .await
    .unwrap();

    // The reply proves the worker queued all preceding frames without a reader.
    timeout(
        Duration::from_secs(/*secs*/ 5),
        client.request_typed::<serde_json::Value>(ClientRequest::ConfigRequirementsRead {
            request_id: RequestId::Integer(1),
            params: None,
        }),
    )
    .await
    .expect("stalled event consumption must not block replies")
    .unwrap();
    for expected in [
        update("query", "Page 2"),
        update("scan", "Scanning"),
        turn_completed_notification(),
    ] {
        let Some(AppServerEvent::ServerNotification(actual)) = client.next_event().await else {
            panic!("expected {expected:?}");
        };
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }
    assert!(matches!(
        client.next_event().await,
        Some(AppServerEvent::Disconnected { .. })
    ));
    client.shutdown().await.unwrap();
}
