#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;

#[tokio::test]
async fn dot_websocket_reconnect_resumes_the_saved_checkpoint() {
    let (tx, mut batches) = mpsc::channel::<Batch>(/*buffer*/ 4);
    let mut offsets = Offsets::default();

    for (expected, received) in [(None, "first"), (Some("first"), "second")] {
        let (client, server) = tokio::io::duplex(/*max_buf_size*/ 4096);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, /*config*/ None).await;
        let server = async {
            let mut server =
                WebSocketStream::from_raw_socket(server, Role::Server, /*config*/ None).await;
            let request = server.next().await.unwrap().unwrap().into_text().unwrap();
            let commands: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(commands[1]["command"]["offset"].as_str(), expected);
            let reply = json!([{
                "id": 2, "reply": {"topic_id": TOPIC, "recovered": expected.is_some(),
                "last_offset": received}
            }, {
                "topic_id": TOPIC, "offset": received,
                "payload": {"type": "calpico-message-add", "payload": {
                    "room_id": "room", "message": {
                        "id": received, "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z", "role": "user", "account_user_id": "viewer",
                        "content": expected.map(|_| json!({"text":"Sent on desktop"}))
                    }
                }}
            }]);
            server.send(Message::text(reply.to_string())).await.unwrap();
            server.close(/*msg*/ None).await.unwrap();
        };
        tokio::join!(
            listen_socket(
                client,
                "room",
                &mut offsets,
                &tx,
                futures::stream::pending()
            ),
            server
        );
        let batch = batches.try_recv().unwrap();
        match batch.updates.as_slice() {
            [Update::Subscribed { gap }, Update::Added(Some(message))] => {
                assert_eq!((*gap, message.id.as_str()), (expected.is_none(), received));
                assert_eq!(
                    message
                        .body
                        .as_ref()
                        .and_then(|m| m.content.text.as_deref()),
                    expected.map(|_| "Sent on desktop")
                );
            }
            _ => panic!("expected a subscription and new message"),
        }
        assert!(batches.try_recv().is_err());
    }
}

#[test]
fn dot_activity_uses_the_servers_active_signal() {
    assert_eq!(
        [
            json!({"stream_state": "attached", "turn_status": "in_progress", "is_active": false}),
            json!({"stream_state": "attached", "turn_status": "failed", "is_active": true}),
            json!({"stream_state": "attached", "turn_status": "in_progress", "is_active": null}),
        ]
        .each_ref()
        .map(Activity::from_thread),
        [Some(Activity::Idle), Some(Activity::Working), None],
    );
}

#[tokio::test]
async fn dot_activity_keeps_the_latest_state_for_each_pending_subscription() {
    let (tx, mut batches) = mpsc::channel::<Batch>(/*buffer*/ 4);
    let (leases, mut lease_updates) = mpsc::channel::<Option<String>>(/*buffer*/ 4);
    let lease_stream = futures::stream::poll_fn(move |cx| lease_updates.poll_recv(cx));
    let (client, server) = tokio::io::duplex(/*max_buf_size*/ 4096);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, /*config*/ None).await;
    let mut offsets = Offsets::default();
    let server = async {
        let mut server =
            WebSocketStream::from_raw_socket(server, Role::Server, /*config*/ None).await;
        let request = server.next().await.unwrap().unwrap().into_text().unwrap();
        let commands: Value = serde_json::from_str(&request).unwrap();
        let activity_topic = &commands[2]["command"]["topic_id"];
        let activity_state = |id, revision, is_active| {
            json!({
                "topic_id": activity_topic,
                "payload": {"type": "calpico-room-live", "payload": {
                    "version": 1, "room_id": "room", "type": "calpico-room-live-state",
                    "subscription_id": id, "revision": revision,
                    "threads": [{"stream_state": "attached", "is_active": is_active}],
                }}
            })
        };
        let frames = json!([
            {"id": 3, "reply": {"topic_id": activity_topic}},
            activity_state("tui", 2, true),
            activity_state("tui", 1, false),
            activity_state("desktop", 3, false),
            {"id": 2, "reply": {"topic_id": TOPIC, "last_offset": "first"}},
        ]);
        server
            .send(Message::text(frames.to_string()))
            .await
            .unwrap();
        assert!(matches!(
            batches.recv().await.unwrap().updates.as_slice(),
            [Update::Subscribed { gap: true }],
        ));

        leases.send(Some("tui".into())).await.unwrap();
        assert!(matches!(
            batches.recv().await.unwrap().updates.as_slice(),
            [Update::Activity(Some(Activity::Working))],
        ));
        server.close(/*msg*/ None).await.unwrap();
    };
    tokio::join!(
        listen_socket(client, "room", &mut offsets, &tx, lease_stream),
        server
    );
}
