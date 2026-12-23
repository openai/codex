#![cfg(test)]

//! Recovery of a daemon that disconnects while Cloud owns the selected editor.

use super::*;
use crate::app::backend_sessions::BackendSessions;
use crate::app::backend_sessions::BackendUpdate;
use crate::app::view_navigation::Direction;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::CloudClient;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn local_daemon_reconnects_while_cloud_keeps_its_draft() -> Result<()> {
    let (mut app, mut tui, _events) = make_routed_test_app().await?;
    let local_owner = app.selected_backend_id();
    let thread_id = ThreadId::new();
    let key = local_owner.thread(thread_id);
    let cwd = app.config.cwd.to_path_buf();
    let plan = ThreadItemPayload::Plan {
        id: "saved-plan".into(),
        text: "Plan saved after disconnect".into(),
    };
    let saved = test_turn("saved", TurnStatus::Completed, vec![plan]);
    let thread = json!({
        "id": thread_id, "sessionId": thread_id, "preview": "Local task", "ephemeral": false,
        "modelProvider": "test-provider", "createdAt": 1, "updatedAt": 2, "status": {"type": "idle"},
        "cwd": cwd, "cliVersion": "0.0.0", "source": "cli", "turns": [saved],
    });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    app.app_server_target = AppServerTarget::LocalDaemon {
        endpoint: crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?,
        allow_embedded_fallback: false,
    };
    let settings = app.backend_settings();
    let daemon = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        serve_reconnect_requests(tokio_tungstenite::accept_async(stream).await?, |request| {
            assert_eq!(request.method, "thread/loaded/list");
            std::future::ready(None)
        })
        .await?;
        // The first retry reaches the daemon before it is ready to initialize.
        drop(listener.accept().await?);
        let (stream, _) = listener.accept().await?;
        let policy = json!({"result": {
            "config": {"features": {"tui_extensions_statusline": false}},
            "origins": {"features.tui_extensions_statusline": {
                "name": {"type": "legacyManagedConfigTomlFromMdm"}
            }}
        }});
        serve_reconnect_requests_with_config(
            tokio_tungstenite::accept_async(stream).await?,
            policy,
            |request| {
                std::future::ready(Some(match request.method.as_str() {
                    "thread/read" => json!({"result": {"thread": thread}}),
                    "thread/resume" => {
                        assert_eq!(request.params.unwrap()["threadId"], json!(thread_id));
                        json!({"result": {
                            "thread": thread, "model": "gpt-test", "modelProvider": "test-provider",
                            "cwd": cwd, "approvalPolicy": "never", "approvalsReviewer": "user",
                            "sandbox": {"type": "readOnly"}, "reasoningEffort": null,
                        }})
                    }
                    "thread/goal/get" => json!({"result": {"goal": null}}),
                    _ => json!({"error": {"code": -32601, "message": "unsupported"}}),
                }))
            },
        )
        .await
    });
    let client = crate::app_server_connection::connect(&settings.target).await?;
    let mut local = AppServerSession::new(local_owner, client, ThreadParamsMode::Embedded);

    app.backend_registry.connect(&local);
    view_routing_tests::park_root(&mut app, &mut tui, key).await?;
    let selected = app.thread_views.current_key().unwrap();
    let cloud_owner = selected.backend_id;
    let (cloud, _cloud_commands, _cloud_events) = CloudClient::channel(/*capacity*/ 1);
    let client = AppServerClient::Cloud(cloud);
    let cloud = AppServerSession::new(cloud_owner, client, ThreadParamsMode::Cloud);
    app.app_server_target = AppServerTarget::Cloud;
    app.backend_registry.connect(&cloud);
    app.chat_widget.statusline_feature_enabled = true;
    let cloud_catalog = Arc::clone(&app.model_catalog);
    app.chat_widget.insert_str("Cloud draft");
    app.record_main_view();

    assert!(local.thread_loaded_list(Default::default()).await.is_err());
    let mut backends = BackendSessions::from_initial(cloud, vec![local]);
    backends.settings.insert(local_owner, settings);
    let paused_backend = None;
    while backends.is_listening(local_owner) {
        let (owner, _) = backends.next_event(cloud_owner, paused_backend).await;
        assert_eq!(owner, local_owner);
    }
    app.backend_disconnected(&mut backends, local_owner);
    Box::pin(app.navigate_views(&mut tui, &mut backends, Direction::Back)).await?;
    assert_eq!(app.thread_views.current_key(), Some(selected));
    app.chat_widget.insert_str(" while reconnecting");
    let update = backends.next_update(cloud_owner, paused_backend).await;
    let BackendUpdate::Reconnected(owner, result) = update else {
        panic!("expected Local recovery before navigating away from Cloud");
    };
    assert_eq!(owner, local_owner);
    let bootstrap = app
        .finish_background_reconnect(&mut backends, owner, *result?)
        .await;
    assert_eq!(bootstrap.required_statusline_enabled, Some(false));
    assert!(!app.chat_widget.statusline_blocked_by_policy);
    assert!(Arc::ptr_eq(&app.model_catalog, &cloud_catalog));
    assert!(backends.is_listening(local_owner));
    assert_eq!(app.thread_views.current_key(), Some(selected));
    let draft = app.chat_widget.composer_text_with_pending();
    assert_eq!(draft, "Cloud draft while reconnecting");

    Box::pin(app.navigate_views(&mut tui, &mut backends, Direction::Back)).await?;
    assert_eq!(app.thread_views.current_key(), Some(key));
    assert!(app.chat_widget.statusline_blocked_by_policy);
    let channel = &app.threads.thread_event_channels[&thread_id];
    assert_eq!(channel.store.lock().await.turns, vec![saved]);

    drop((app, backends));
    daemon.await??;
    Ok(())
}
