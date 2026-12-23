#![cfg(test)]

//! Exercise the production mailbox across widget binding, replacement and recovery.

use super::*;
use crate::app::thread_attachment::ChannelMode;
use crate::app::thread_attachment::PreparedAttachment;
use crate::app::thread_views::ThreadView;
use crate::backend_id::ThreadKey;
use crate::bottom_pane::QueuedInputAction;
use crate::tui::test_support::make_test_tui;
use codex_app_server_client::AppServerEvent;
use codex_core_plugins::remote::AccountSkill;
use codex_core_plugins::remote::AccountSkillCatalog;
use pretty_assertions::assert_eq;

pub(super) fn widget(app: &App, tui: &mut tui::Tui) -> ChatWidget {
    ChatWidget::new_with_app_event(app.chatwidget_init_for_forked_or_resumed_thread(
        tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    ))
}

pub(in crate::app) async fn make_routed_test_app()
-> Result<(Box<App>, tui::Tui, mpsc::UnboundedReceiver<AppEvent>)> {
    let mut app = make_test_app().await;
    let mut tui = make_test_tui()?;
    let (tx, events) = mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::for_app(tx);
    app.chat_widget = widget(&app, &mut tui);
    Ok((app, tui, events))
}

pub(super) async fn live_app() -> Result<(
    Box<App>,
    tui::Tui,
    AppServerSession,
    mpsc::UnboundedReceiver<AppEvent>,
)> {
    let (mut app, tui, events) = make_routed_test_app().await?;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(server.backend_id());
    Ok((app, tui, server, events))
}

pub(super) async fn park_root(
    app: &mut App,
    tui: &mut tui::Tui,
    key: ThreadKey,
) -> Result<ThreadId> {
    app.bind_test_backend(key.backend_id);
    let session = test_thread_session(key.thread_id, app.config.cwd.to_path_buf());
    app.enqueue_primary_thread_session(session, Vec::new())
        .await?;
    app.record_main_view();
    // A running child can keep its idle parent subscribed before it has a channel.
    let child = ThreadId::new();
    app.agents_mut().upsert(
        child, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    app.agents_mut().mark_running(child);
    app.capture_root_for_navigation().await;
    let requests = &app.threads.overview.dispatched_requests;
    assert!(requests.contains_key(&child));
    let next = crate::backend_id::BackendId::new().thread(ThreadId::new());
    assert!(app.reset_thread_event_state_for(Some(next)).await);
    app.insert_attached_widget(next, widget(app, tui), /*task_root*/ None);
    app.select_loaded_view(next);
    Ok(child)
}

#[tokio::test]
async fn navigation_releases_older_idle_roots_but_keeps_working_roots() -> Result<()> {
    check_idle_root_eviction(/*retain_current*/ false).await
}

#[tokio::test]
async fn cold_open_releases_idle_roots_while_retaining_the_current_task() -> Result<()> {
    check_idle_root_eviction(/*retain_current*/ true).await
}

async fn check_idle_root_eviction(retain_current: bool) -> Result<()> {
    let (mut receiver, _tui, mut server, _events) = Box::pin(live_app()).await?;
    let owner = server.backend_id();
    let oldest = owner.thread(ThreadId::new());
    let newest = owner.thread(ThreadId::new());
    let running = owner.thread(ThreadId::new());
    let finished = owner.thread(
        server
            .start_thread(&receiver.config)
            .await?
            .session
            .thread_id,
    );
    let warm_agent = owner.thread(ThreadId::new());
    let drafting = owner.thread(ThreadId::new());
    let orphan = owner.thread(ThreadId::new());
    let next = crate::backend_id::BackendId::new().thread(ThreadId::new());

    for (key, completed, root) in [
        (oldest, true, None),
        (newest, true, None),
        (running, false, None),
        (finished, true, Some(oldest)),
        (warm_agent, true, Some(newest)),
        (drafting, true, Some(oldest)),
        (orphan, false, Some(owner.thread(ThreadId::new()))),
    ] {
        // Collect views with independent turn state under the same backend.
        let mut app = make_test_app().await;
        let mut tui = make_test_tui()?;
        app.bind_test_backend(owner);
        let session = test_thread_session(key.thread_id, app.config.cwd.to_path_buf());
        app.enqueue_primary_thread_session(session, Vec::new())
            .await?;
        app.enqueue_thread_notification(
            key.thread_id,
            turn_started_notification(key.thread_id, "turn"),
        )
        .await?;
        while let Some(event) = app.pop_active_thread_event() {
            app.handle_thread_event_now(event);
        }
        app.capture_root_for_navigation().await;
        app.detach_idle_threads_for_navigation(&mut server, next)
            .await;
        assert!(app.reset_thread_event_state_for(Some(next)).await);
        app.insert_attached_widget(next, widget(&app, &mut tui), /*task_root*/ None);
        app.select_loaded_view(next);

        if completed {
            let event = AppServerEvent::ServerNotification(Box::new(turn_completed_notification(
                key.thread_id,
                "turn",
                TurnStatus::Completed,
            )));
            app.observe_parked_root_event(owner, &event).await;
        }
        let parked = app
            .threads
            .parked_stores
            .remove(&key)
            .expect("parked store");
        assert_eq!(parked.store.lock().await.has_parked_turn(), !completed);
        let mut view = app.thread_views.remove(key).expect("parked view");
        assert_eq!(
            view.chat_widget.is_user_turn_pending_or_running(),
            !completed
        );
        if let Some(root) = root {
            view.task_root = Some(root);
            view.parked = Some(ParkedView::Agent);
        }
        if root.is_none() {
            let tree = app.threads.agents.roots.remove(&key).expect("parked tree");
            receiver.threads.agents.roots.insert(key, tree);
        }
        if key == drafting {
            view.chat_widget.insert_str("keep my draft");
        }
        receiver.thread_views.insert(key, *view);
        receiver.threads.parked_stores.insert(key, parked);
    }

    let older = receiver
        .thread_views
        .get_mut(oldest)
        .expect("older idle view");
    let Some(ParkedView::Root(root)) = older.parked.as_mut() else {
        panic!("expected parked root");
    };
    root.parked_at -= std::time::Duration::from_secs(1);
    let target = owner.thread(ThreadId::new());
    if retain_current {
        // Losing the editor must not lose the subscription before cleanup.
        receiver.note_thread_stream_gap(finished);
        receiver
            .threads
            .prune_parked_stores(&receiver.thread_views)
            .await;
        receiver
            .release_idle_threads(&mut server, target, /*detach_current*/ false)
            .await;
    } else {
        receiver
            .detach_idle_threads_for_navigation(&mut server, target)
            .await;
    }

    assert_unsubscribed(&mut server, finished.thread_id).await?;
    assert_eq!(
        receiver
            .threads
            .agents
            .roots
            .keys()
            .copied()
            .collect::<std::collections::HashSet<_>>(),
        std::collections::HashSet::from([newest, running])
    );
    for key in [oldest, finished] {
        assert!(!receiver.threads.parked_stores.contains_key(&key));
        assert!(receiver.thread_views.get(key).is_none());
    }
    for key in [newest, running, warm_agent, drafting, orphan] {
        assert!(
            receiver
                .thread_views
                .owns_parked_view(key, &receiver.threads.parked_stores[&key].store)
        );
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn connector_changes_invalidate_parked_views_on_their_backend() -> Result<()> {
    use crate::backend_id::BackendId;
    let mut app = make_test_app().await;
    let mut tui = make_test_tui()?;
    let key = BackendId::new().thread(ThreadId::new());
    let child = park_root(&mut app, &mut tui, key).await?;
    app.threads
        .side_threads
        .insert(ThreadId::new(), SideThreadState::new(key.thread_id));
    app.handle_background_notification(key, turn_started_notification(key.thread_id, "running"));
    let store = Arc::clone(&app.threads.parked_stores[&key].store);
    let update = AppServerEvent::ServerNotification(Box::new(ServerNotification::AppListUpdated(
        codex_app_server_protocol::AppListUpdatedNotification { data: Vec::new() },
    )));
    for (owner, retained) in [(BackendId::new(), true), (key.backend_id, false)] {
        app.observe_parked_root_event(owner, &update).await;
        let view = app.thread_views.get(key).unwrap();
        assert_eq!(view.parked.is_some(), retained);
        assert_eq!(view.chat_widget.is_agent_turn_running(), retained);
        assert!(Arc::ptr_eq(&app.threads.parked_stores[&key].store, &store));
    }
    // Cold-open the same task before discovery. Its known children must
    // still be available when buffered requests are replayed.
    app.bind_test_backend(key.backend_id);
    app.mark_primary_thread_parent_owned(key.thread_id);
    let session = test_thread_session(key.thread_id, app.config.cwd.to_path_buf());
    app.enqueue_primary_thread_session(session, Vec::new())
        .await?;
    assert!(app.agents().is_parent_owned(key.thread_id));
    assert!(app.agents().get(&child).unwrap().is_running);
    Ok(())
}

#[tokio::test]
async fn invalidated_root_unsubscribes_only_after_its_child_and_request_finish() -> Result<()> {
    use super::session_lifecycle_requests::recorded_params;
    use super::session_lifecycle_requests::start_recording_app_server;

    core_test_support::skip_if_no_network!(Ok(()));
    let (mut app, mut tui, _events) = make_routed_test_app().await?;
    let (mut server, requests, proxy) = start_recording_app_server(
        &app.config,
        /*blocked_thread_list*/ None,
        /*failed_thread_name*/ None,
    )
    .await?;
    let owner = server.backend_id();
    let key = owner.thread(ThreadId::new());
    let child = park_root(&mut app, &mut tui, key).await?;
    let target = owner.thread(ThreadId::new());
    let update =
        ServerNotification::AppListUpdated(codex_app_server_protocol::AppListUpdatedNotification {
            data: Vec::new(),
        });
    app.observe_parked_root_event(owner, &AppServerEvent::ServerNotification(Box::new(update)))
        .await;
    assert!(app.thread_views.get(key).is_none());
    app.threads.prune_parked_stores(&app.thread_views).await;
    app.detach_idle_threads_for_navigation(&mut server, target)
        .await;
    assert!(recorded_params(&requests, "thread/unsubscribe").is_empty());

    let request = exec_approval_request(key.thread_id, "turn", "item", /*approval_id*/ None);
    app.handle_app_server_event(
        &server,
        AppServerEvent::ServerRequest(Box::new(request.clone())),
    )
    .await;
    let done = turn_completed_notification(child, "work", TurnStatus::Completed);
    app.observe_parked_root_event(owner, &AppServerEvent::ServerNotification(Box::new(done)))
        .await;
    app.detach_idle_threads_for_navigation(&mut server, target)
        .await;
    assert!(recorded_params(&requests, "thread/unsubscribe").is_empty());

    // The retired tree can still discover a worker while handling the request.
    let worker = ThreadId::new();
    let thread = crate::app::agents_overview::tests::overview_thread(
        worker,
        Some(key.thread_id),
        "Worker",
        codex_app_server_protocol::ThreadStatus::Active {
            active_flags: Vec::new(),
        },
    );
    let started = ServerNotification::ThreadStarted(ThreadStartedNotification { thread });
    app.observe_parked_root_event(
        owner,
        &AppServerEvent::ServerNotification(Box::new(started)),
    )
    .await;
    let resolved = ServerNotification::ServerRequestResolved(
        codex_app_server_protocol::ServerRequestResolvedNotification {
            thread_id: key.thread_id.to_string(),
            request_id: request.id().clone(),
        },
    );
    app.handle_app_server_event(
        &server,
        AppServerEvent::ServerNotification(Box::new(resolved)),
    )
    .await;
    app.detach_idle_threads_for_navigation(&mut server, target)
        .await;
    assert!(recorded_params(&requests, "thread/unsubscribe").is_empty());

    let done = turn_completed_notification(worker, "new work", TurnStatus::Completed);
    app.observe_parked_root_event(owner, &AppServerEvent::ServerNotification(Box::new(done)))
        .await;
    app.detach_idle_threads_for_navigation(&mut server, target)
        .await;
    assert_eq!(
        recorded_params(&requests, "thread/unsubscribe"),
        [serde_json::json!({"threadId": key.thread_id.to_string()})]
    );
    assert!(!app.threads.parked_stores.contains_key(&key));
    server.shutdown().await?;
    proxy.await??;
    Ok(())
}

fn add_parked_widget(app: &mut App, tui: &mut tui::Tui) -> (ThreadKey, AppEventSender) {
    let key = app.thread_view_key(ThreadId::new());
    let widget = widget(app, tui);
    let sender = widget.event_sender().clone();
    app.insert_attached_widget(key, widget, app.task_root);
    (key, sender)
}

fn queued_updates(app: &App, key: ThreadKey, include: fn(&AppEvent) -> bool) -> Vec<&AppEvent> {
    let updates = &app.thread_views.get(key).unwrap().focus_updates;
    updates.iter().filter(|event| include(event)).collect()
}

fn row(text: &str) -> AppEvent {
    let line = Line::from(text.to_owned());
    AppEvent::InsertHistoryCell(Box::new(PlainHistoryCell::new(vec![line])))
}

fn rows(view: &ThreadView) -> Vec<String> {
    view.transcript_cells
        .iter()
        .flat_map(|cell| cell.raw_lines())
        .map(|line| line.to_string())
        .collect()
}

#[tokio::test]
async fn callbacks_follow_the_original_widget_until_replaced() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let original = app.chat_widget.event_sender().clone();
    original.send(row("before binding"));

    let first = app.thread_view_key(ThreadId::new());
    app.bind_thread_view(Some(first.thread_id));
    let (second, _) = add_parked_widget(&mut app, &mut tui);
    assert!(app.thread_views.switch(second).is_some());
    original.send(row("after parking"));
    app.chat_widget.event_sender().send(row("foreground"));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(
        rows(app.thread_views.get(first).expect("parked")),
        ["before binding", "after parking"]
    );
    assert_eq!(rows(app.thread_views.current()), ["foreground"]);

    let replacement = ThreadView::new(widget(&app, &mut tui));
    let fresh = replacement.chat_widget.event_sender().clone();
    app.thread_views.insert(first, replacement);
    original.send(row("obsolete"));
    fresh.send(row("new subscription"));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(
        rows(app.thread_views.get(first).expect("replacement")),
        ["new subscription"]
    );
    assert_eq!(rows(app.thread_views.current()), ["foreground"]);
    assert!(app.thread_views.switch(first).is_some());
    assert_eq!(app.current_displayed_thread_id(), Some(first.thread_id));
    assert_eq!(app.active_thread_id(), None);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parked_editors_apply_account_updates_only_to_compatible_providers() -> Result<()> {
    use codex_app_server_protocol::AccountUpdatedNotification;
    use codex_protocol::account::PlanType;

    let (mut app, mut tui, server, _events) = Box::pin(live_app()).await?;
    let compatible = server.backend_id().thread(ThreadId::new());
    let external = server.backend_id().thread(ThreadId::new());
    let provider = app.config.model_providers["openai"].clone();
    app.config.model_providers.insert("alias".into(), provider);
    for (key, provider, requires_openai_auth) in [
        (compatible, "alias", true),
        (external, "amazon-bedrock", false),
    ] {
        let mut widget = widget(&app, &mut tui);
        let mut session = test_thread_session(key.thread_id, app.config.cwd.to_path_buf());
        session.model_provider_id = provider.into();
        widget.handle_thread_session(session);
        widget.requires_openai_auth = requires_openai_auth;
        widget.update_account_state(
            /*status_account_display*/ None, /*plan_type*/ None,
            /*has_chatgpt_account*/ false, /*has_codex_backend_auth*/ false,
        );
        app.thread_views.insert(key, ThreadView::new(widget));
    }
    let generation = |app: &App| {
        app.thread_views
            .get(external)
            .unwrap()
            .chat_widget
            .connector_scope_generation()
    };
    let before = generation(&app);
    let notification = ServerNotification::AccountUpdated(AccountUpdatedNotification {
        reason: None,
        auth_mode: Some(codex_app_server_protocol::AuthMode::Chatgpt),
        plan_type: Some(PlanType::Plus),
    });
    app.handle_app_server_event(
        &server,
        AppServerEvent::ServerNotification(Box::new(notification)),
    )
    .await;
    assert_ne!(generation(&app), before);
    let account = |key| {
        let widget = &app.thread_views.get(key).unwrap().chat_widget;
        (
            widget.current_plan_type(),
            widget.has_chatgpt_account(),
            widget.has_codex_backend_auth(),
        )
    };
    assert_eq!(account(compatible), (Some(PlanType::Plus), true, true));
    assert_eq!(account(external), (None, false, false));
    for (key, provider) in [(external, "amazon-bedrock"), (compatible, "alias")] {
        app.switch_resident_view(&mut tui, key, /*retain_previous*/ true);
        assert_eq!(app.chat_widget.model_catalog().provider(), Some(provider));
        assert_eq!(app.model_catalog.provider(), Some(provider));
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parked_tool_preserves_native_output_order() -> Result<()> {
    use codex_app_server_protocol::DynamicToolCallOutputContentItem;
    use codex_app_server_protocol::DynamicToolCallStatus;

    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    assert!(!tui.is_owned_screen());
    let (main, agent) =
        agents_navigation_tests::start_agent_thread_pair(&mut app, &mut server).await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let sender = app.chat_widget.event_sender().clone();
    let before = app.render_transcript_lines_for_reflow(/*width*/ 80).lines;
    let initial_cells = app.transcript_cells.len();
    app.select_agent_thread(&mut tui, &mut server, agent)
        .await?;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.current_displayed_thread_id(), Some(agent));
    let agent_lines = tui.pending_history_lines_for_test();

    let item = |status, result: Option<&str>| ThreadItemPayload::DynamicToolCall {
        id: "search".into(),
        namespace: None,
        tool: "search".into(),
        arguments: serde_json::json!({}),
        status,
        success: None,
        duration_ms: None,
        content_items: result
            .map(|text| vec![DynamicToolCallOutputContentItem::InputText { text: text.into() }]),
    };
    let tool = history_cell::DynamicToolCallCell::from_item(item(
        DynamicToolCallStatus::InProgress,
        /*result*/ None,
    ))
    .unwrap();
    sender.send(AppEvent::InsertHistoryCell(Box::new(tool.clone())));
    sender.send(row("after search"));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(tui.pending_history_lines_for_test(), agent_lines);

    app.select_agent_thread(&mut tui, &mut server, main).await?;
    assert_eq!(app.chat_widget.view_id(), sender.view_id());
    assert_eq!(app.transcript_cells.len(), initial_cells + 2);
    let rendered = app.render_transcript_lines_for_reflow(/*width*/ 80);
    assert_eq!(rendered.lines, before);
    app.flush_native_history(&mut tui);
    assert!(tui.pending_history_lines_for_test().is_empty());

    assert!(tool.update_from_item(item(
        DynamicToolCallStatus::Completed,
        Some("search result")
    )));
    app.flush_native_history(&mut tui);
    app.flush_native_history(&mut tui);
    let output = tui
        .pending_history_lines_for_test()
        .iter()
        .map(rendered_line_text)
        .filter_map(|line| {
            ["search result", "after search"]
                .into_iter()
                .find(|marker| line.contains(*marker))
        })
        .collect::<Vec<_>>();
    assert_eq!(output, ["search result", "after search"]);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parked_view_coalesces_refreshes_and_expires_navigation() -> Result<()> {
    use AppEvent::RefreshStatusLineWorkspaceHeadline;
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let owner = server.backend_id();
    let (key, sender) = add_parked_widget(&mut app, &mut tui);
    let widget = &mut app.thread_views.get_mut(key).unwrap().chat_widget;
    widget.update_account_state(
        Some(crate::status::StatusAccountDisplay::ApiKey),
        /*plan_type*/ None,
        /*has_chatgpt_account*/ false,
        /*has_codex_backend_auth*/ false,
    );
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let fetch = queued_updates(&app, key, |_| true);
    let [AppEvent::FetchModels { request_id }] = fetch.as_slice() else {
        panic!("expected one deferred account model refresh");
    };
    let current = *request_id;
    let stale = Uuid::new_v4();
    sender.send(AppEvent::FetchModels { request_id: stale });
    for request_id in [current, stale] {
        sender.send(AppEvent::ModelsLoaded {
            request_id,
            result: Ok(Vec::new()),
        });
        sender.send(AppEvent::ApiKeyCompatModelsLoaded {
            request_id,
            result: Ok(Vec::new()),
        });
    }

    for _ in 0..2 {
        let notification = ServerNotification::SkillsChanged(
            codex_app_server_protocol::SkillsChangedNotification {},
        );
        let event = crate::app_server_session::AppServerSessionEvent {
            backend_id: owner,
            event: AppServerEvent::ServerNotification(Box::new(notification)),
        };
        app.handle_polled_backend_event(&server, event).await;
    }
    sender.send(RefreshStatusLineWorkspaceHeadline {
        request_id: Uuid::new_v4(),
    });
    sender.send(AppEvent::NewSession { name: None });
    let latest = Uuid::new_v4();
    sender.send(RefreshStatusLineWorkspaceHeadline { request_id: latest });
    let widget = &mut app.thread_views.get_mut(key).unwrap().chat_widget;
    let old_scope = widget.connector_scope_generation();
    widget.invalidate_connector_scope();
    let current_scope = widget.connector_scope_generation();
    for generation in [current_scope, old_scope] {
        sender.send(AppEvent::InstalledConnectorMentionsLoaded {
            thread_id: Some(key.thread_id),
            cwd: app.config.cwd.to_path_buf(),
            generation,
            result: Ok(crate::app_event::ConnectorsSnapshot {
                connectors: Vec::new(),
            }),
        });
    }
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    let updates = queued_updates(&app, key, |_| true);
    assert_matches!(updates.as_slice(), [
        AppEvent::FetchModels { request_id: fetch },
        AppEvent::ModelsLoaded { request_id: loaded, .. },
        AppEvent::ApiKeyCompatModelsLoaded { request_id: checked, .. },
        AppEvent::CodexOp(AppCommand::ListSkills { cwd, force_reload: true }),
        RefreshStatusLineWorkspaceHeadline { request_id },
        AppEvent::InstalledConnectorMentionsLoaded { generation, .. },
    ] if *fetch == current && *loaded == current && *checked == current
        && cwd == app.thread_views.get(key).unwrap().chat_widget.session_cwd()
        && *request_id == latest && *generation == current_scope);
    server.shutdown().await?;
    Ok(())
}

fn cloud_catalog(name: &str) -> AccountSkillCatalog {
    let skill = AccountSkill {
        name: name.into(),
        uri: Some(format!("skill://user/demo/{name}")),
        description: None,
        plugin_name: None,
    };
    AccountSkillCatalog {
        linked: Some((vec![skill], Default::default())),
        chatgpt: Some(Vec::new()),
    }
}

#[tokio::test]
async fn warm_cloud_editors_keep_their_own_plugin_picker_refresh() -> Result<()> {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudCommand;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ClientRequest;
    use std::time::Duration;
    use tokio::time::timeout;

    async fn catalog(commands: &mut mpsc::Receiver<CloudCommand>) -> Result<CloudCommand> {
        let command = timeout(Duration::from_secs(5), commands.recv())
            .await?
            .expect("catalog request");
        assert!(
            matches!(&command.operation, CloudOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::PluginInstalled { params, .. } if params.cwds.is_none())),
            "expected a Cloud plugin/installed catalog request"
        );
        Ok(command)
    }

    let (mut app, mut tui, mut events) = Box::pin(make_routed_test_app()).await?;
    app.config.features.enable(Feature::Plugins)?;
    let owner = crate::backend_id::BackendId::new();
    let (client, mut commands, _notifications) = CloudClient::channel(/*capacity*/ 4);
    let mut server = AppServerSession::new(
        owner,
        AppServerClient::Cloud(client),
        crate::ThreadParamsMode::Cloud,
    );
    app.bind_test_backend(owner);
    app.backend_registry.connect(&server);
    app.backend_event_generations.insert(owner, Uuid::new_v4());
    let first = owner.thread(ThreadId::new());
    app.bind_thread_view(Some(first.thread_id));
    let first_sender = app.chat_widget.event_sender().clone();
    let (second, second_sender) = add_parked_widget(&mut app, &mut tui);
    while events.try_recv().is_ok() {}

    first_sender.send(AppEvent::RefreshCloudPluginPicker);
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let older = catalog(&mut commands).await?;
    first_sender.send(AppEvent::RefreshPluginMentions);
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let newer = catalog(&mut commands).await?;

    app.select_loaded_view(second);
    app.bind_backend_workspace(&server, app.config.cwd.to_path_buf());
    let warm = app.backend_registry.begin_skill_lookup(owner).unwrap();
    app.finish_cloud_account_skills(owner, warm, Ok(cloud_catalog("release-notes")));
    app.chat_widget.insert_str("$");
    let visible =
        |app: &App| render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("[Cloud skill]");
    assert!(visible(&app));
    let pending = app.backend_registry.begin_skill_lookup(owner).unwrap();
    while events.try_recv().is_ok() {}
    for (request, result) in [
        (newer, Ok(Ok(serde_json::json!({"marketplaces": []})))),
        (
            older,
            Err(std::io::Error::other(
                codex_app_server_client::CloudRecoverySignInChanged,
            )),
        ),
    ] {
        request.response.send(result).unwrap();
        let event = timeout(Duration::from_secs(5), events.recv())
            .await?
            .expect("catalog result");
        app.handle_event(&mut tui, &mut server, event).await?;
    }

    // The superseded request still reports account loss before its editor returns.
    let event = timeout(
        Duration::from_secs(5),
        app.saved_openings.next_event(&mut events),
    )
    .await?
    .unwrap();
    let event = app.accept_backend_completion(event).unwrap();
    assert_matches!(event, AppEvent::CloudAccountAccessLost { backend } if backend == owner);
    app.handle_event(&mut tui, &mut server, event).await?;
    assert!(!visible(&app));
    app.finish_cloud_account_skills(owner, pending, Ok(cloud_catalog("release-notes")));
    assert!(!visible(&app));

    // Both queries belong to the parked editor. One refresh can serve them on return.
    first_sender.send(AppEvent::RefreshCloudPluginPicker);
    first_sender.send(AppEvent::RefreshCloudPluginPicker);
    second_sender.send(AppEvent::RefreshCloudPluginPicker);
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let pending = queued_updates(&app, first, |event| {
        matches!(
            event,
            AppEvent::PluginMentionsLoaded { .. } | AppEvent::RefreshCloudPluginPicker
        )
    });
    assert_matches!(
        pending.as_slice(),
        [
            AppEvent::PluginMentionsLoaded {
                result: Ok(Some(_)),
                ..
            },
            AppEvent::RefreshCloudPluginPicker
        ]
    );
    let _second_query = catalog(&mut commands).await?;
    app.select_loaded_view(first);
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let _first_query = catalog(&mut commands).await?;
    Ok(())
}

#[tokio::test]
async fn parked_inventory_keeps_every_request_and_result() -> Result<()> {
    use codex_app_server_protocol::McpServerStatusDetail::Full;
    use codex_app_server_protocol::McpServerStatusDetail::ToolsAndAuthOnly;

    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let (key, sender) = add_parked_widget(&mut app, &mut tui);
    let thread_id = Some(key.thread_id);
    let cwd = app.config.cwd.to_path_buf();
    for detail in [ToolsAndAuthOnly, Full] {
        sender.send(AppEvent::FetchMcpInventory { detail, thread_id });
    }
    for detail in [Full, ToolsAndAuthOnly] {
        sender.send(AppEvent::McpInventoryLoaded {
            detail,
            thread_id,
            result: Ok(vec![]),
        });
    }
    let widget = &app.thread_views.get(key).unwrap().chat_widget;
    let generation = widget.plugin_account_generation;
    sender.send(AppEvent::FetchPluginsList { cwd: cwd.clone() });
    sender.send(AppEvent::PluginsLoaded {
        generation,
        cwd: cwd.clone(),
        result: Err("offline".into()),
    });
    sender.send(AppEvent::PluginRemoteSectionsLoaded {
        generation,
        cwd,
        marketplaces: vec![],
        section_errors: vec![],
    });
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;

    let updates = queued_updates(&app, key, |_| true);
    assert_matches!(updates.as_slice(), [
        AppEvent::FetchMcpInventory { detail: ToolsAndAuthOnly, thread_id: a },
        AppEvent::FetchMcpInventory { detail: Full, thread_id: b },
        AppEvent::McpInventoryLoaded { detail: Full, thread_id: c, .. },
        AppEvent::McpInventoryLoaded { detail: ToolsAndAuthOnly, thread_id: d, .. },
        AppEvent::FetchPluginsList { .. },
        AppEvent::PluginsLoaded { result: Err(_), .. },
        AppEvent::PluginRemoteSectionsLoaded { .. },
    ] if [*a, *b, *c, *d] == [thread_id; 4]);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn slow_cloud_login_hides_rows_until_the_same_check_finishes() -> Result<()> {
    use crate::app::agents_overview::tests::overview_session_stub;
    let (mut app, mut tui, mut events) = make_routed_test_app().await?;
    let owner = crate::backend_id::BackendId::new();
    let (mut server, _commands, _inbox) =
        overview_session_stub(owner, crate::ThreadParamsMode::Cloud);
    app.bind_test_backend(owner);
    app.backend_registry.connect(&server);
    app.bind_backend_workspace(&server, app.config.cwd.to_path_buf());
    app.chat_widget.insert_str("$");
    let visible =
        |app: &App| render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("[Cloud skill]");
    for current in [true, false] {
        let warm = app.backend_registry.begin_skill_lookup(owner).unwrap();
        app.finish_cloud_account_skills(owner, warm, Ok(cloud_catalog("warm")));
        assert!(visible(&app));
        let pending = app.backend_registry.begin_skill_lookup(owner).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.check_cloud_login(owner, async move { rx.await.unwrap() })
            .await;
        assert!(!visible(&app));
        app.finish_cloud_account_skills(owner, pending, Ok(cloud_catalog("updated")));
        app.bind_cloud_account_skills(owner);
        assert!(!visible(&app));
        while events.try_recv().is_ok() {}
        tx.send(current).unwrap();
        let event = events.recv().await.unwrap();
        assert_matches!(event, AppEvent::CloudAccountLoginChecked { .. });
        app.handle_event(&mut tui, &mut server, event).await?;
        assert_eq!(visible(&app), current);
        assert_eq!(
            render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("updated"),
            current
        );
    }
    Ok(())
}

#[tokio::test]
async fn cloud_skill_lookup_survives_editor_replacement_and_stays_with_its_account() -> Result<()> {
    use crate::app::agents_overview::tests::overview_session_stub;
    use crate::app::agents_overview_pins::PinError;
    use crate::app::backend_sessions::BackendSessions;
    use crate::backend_id::BackendId;
    use codex_app_server_protocol::AccountUpdatedNotification;

    let (mut app, mut tui, mut events) = make_routed_test_app().await?;
    let owner = BackendId::new();
    let (mut cloud, _commands, _inbox) =
        overview_session_stub(owner, crate::ThreadParamsMode::Cloud);
    let (mut local, _local_commands, _local_inbox) =
        overview_session_stub(BackendId::new(), crate::ThreadParamsMode::Embedded);
    let cwd = app.config.cwd.to_path_buf();
    app.bind_test_backend(owner);
    app.backend_registry.connect(&cloud);
    app.bind_backend_workspace(&cloud, cwd.clone());
    app.bind_thread_view(Some(ThreadId::new()));
    let request = |app: &App| app.backend_registry.skill_lookup(owner).unwrap();
    app.preload_cloud_account_skills(&cloud);
    let request_id = request(&app);
    let loaded = |request_id, name: &str| AppEvent::CloudAccountSkillsLoaded {
        backend: owner,
        request_id,
        result: Ok(cloud_catalog(name)),
    };
    let visible =
        |app: &App| render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("[Cloud skill]");

    // Retire the requesting editor. The next editor joins the same lookup.
    let second = ThreadId::new();
    let next = widget(&app, &mut tui);
    app.replace_chat_widget_for_session(next, /*session*/ None, Some(second));
    app.preload_cloud_account_skills(&cloud);
    assert_eq!(request(&app), request_id);
    // Enter queues the draft until admission, so a late result must not show a selectable row.
    app.chat_widget
        .begin_cloud_connection(second, /*thread_name*/ None);
    app.chat_widget.handle_paste("$".into());
    app.handle_event(&mut tui, &mut cloud, loaded(request_id, "release-notes"))
        .await?;
    app.configure_test_session(test_thread_session(second, cwd.clone()));
    app.chat_widget.pre_draw_tick();
    assert!(!visible(&app));
    app.chat_widget.finish_cloud_connection(second);
    app.chat_widget.pre_draw_tick();
    let requests = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| app.route_thread_view_event(&tui, &cloud, event))
        .filter(|event| matches!(event, AppEvent::RefreshCloudSkillPicker))
        .count();
    assert_eq!(requests, 1);
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    let row = popup
        .lines()
        .find(|line| line.contains("[Cloud skill]"))
        .unwrap();
    insta::assert_snapshot!(row.split_whitespace().collect::<Vec<_>>().join(" "), @"› release-notes [Cloud skill]");

    // A fresh editor can open the picker immediately after replay, before any app events run.
    let third = ThreadId::new();
    let next = widget(&app, &mut tui);
    app.replace_chat_widget_for_session(next, /*session*/ None, Some(third));
    app.configure_test_session(test_thread_session(third, cwd.clone()));
    app.chat_widget.insert_str("$");
    assert!(visible(&app));
    app.refresh_cloud_account_skills(&cloud);
    let partial = AccountSkillCatalog {
        linked: None,
        chatgpt: Some(Vec::new()),
    };
    app.finish_cloud_account_skills(owner, request(&app), Ok(partial));
    assert!(visible(&app));

    // The partial refresh leaves discovery eligible for retry on the next activation.
    // Reconnecting another backend retires the local mailbox. The Cloud lookup still completes.
    app.backend_event_generations.insert(owner, Uuid::new_v4());
    app.preload_cloud_account_skills(&cloud);
    app.bind_test_backend(local.backend_id());
    app.bind_backend_workspace(&local, cwd.clone());
    app.rotate_event_receiver(&mut events);
    let event = app.saved_openings.next_event(&mut events).await.unwrap();
    let background = request(&app);
    assert_matches!(app.accept_backend_completion(event),
        Some(AppEvent::CloudAccountSkillsLoaded { request_id, .. }) if request_id == background);
    app.handle_event(&mut tui, &mut local, loaded(background, "copy-edit"))
        .await?;
    assert_eq!(app.backend_registry.skill_lookup(owner), None);
    assert!(!visible(&app));
    app.bind_test_backend(owner);
    app.bind_backend_workspace(&cloud, cwd);
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("copy-edit"));

    // Discovery can time out even though a pending Cloud read still has a valid login.
    let login = std::sync::Arc::downgrade(&app.backend_registry.cloud_task_epoch);
    app.refresh_cloud_account_skills(&cloud);
    app.finish_cloud_account_skills(owner, request(&app), Err("timed out".into()));
    assert!(!visible(&app));
    assert!(login.upgrade().is_some());

    app.preload_cloud_account_skills(&cloud);
    let stale = request(&app);
    let ready = ServerNotification::AccountUpdated(AccountUpdatedNotification {
        reason: Some(codex_app_server_protocol::AccountUpdateReason::WorkspaceRoutingReady),
        auth_mode: Some(codex_app_server_protocol::AuthMode::Chatgpt),
        plan_type: None,
    });
    app.observe_parked_root_event(
        local.backend_id(),
        &AppServerEvent::ServerNotification(Box::new(ready.clone())),
    )
    .await;
    assert!(login.upgrade().is_some());
    app.handle_app_server_event(&cloud, AppServerEvent::ServerNotification(Box::new(ready)))
        .await;
    assert!(login.upgrade().is_some());
    assert_eq!(request(&app), stale);

    let changed = ServerNotification::AccountUpdated(AccountUpdatedNotification {
        reason: None,
        auth_mode: None,
        plan_type: None,
    });
    app.handle_app_server_event(
        &cloud,
        AppServerEvent::ServerNotification(Box::new(changed)),
    )
    .await;
    assert!(login.upgrade().is_none());
    app.handle_event(&mut tui, &mut cloud, loaded(stale, "stale"))
        .await?;
    assert!(!visible(&app));

    let warm = |app: &mut App, server: &AppServerSession| {
        app.preload_cloud_account_skills(server);
        app.finish_cloud_account_skills(owner, request(app), Ok(cloud_catalog("warm")));
        assert!(visible(app));
        app.refresh_cloud_account_skills(server);
    };

    // Fresh starts, accounts without subscriptions and rejected pins must also revoke the list.
    warm(&mut app, &cloud);
    app.claim_started_thread(&mut cloud, ThreadId::new())
        .await?;
    assert!(!visible(&app));
    warm(&mut app, &cloud);
    app.backend_registry.disconnect(owner);
    app.update_cloud_rows(&tui, &BackendSessions::new(local));
    assert!(!visible(&app));

    app.backend_registry.connect(&cloud);
    warm(&mut app, &cloud);
    // A superseded pin still reports loss of access without completing the newer pin.
    let current = (Uuid::new_v4(), owner);
    app.agents_overview.pending_pin_change = Some(current);
    let error = Err(PinError::SignIn);
    app.complete_agents_overview_pin(
        &cloud,
        owner,
        Uuid::new_v4(),
        third,
        /*pinned*/ true,
        error,
    );
    assert_eq!(app.agents_overview.pending_pin_change, Some(current));
    assert!(!app.backend_registry.cloud_skills_ready(owner));
    assert_eq!(app.backend_registry.skill_lookup(owner), None);
    Ok(())
}

#[tokio::test]
async fn widget_callbacks_preserve_connection_and_view_addresses() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = make_test_tui()?;
    let owner = crate::backend_id::BackendId::new();
    let generation = Uuid::new_v4();
    app.backend_event_generations.insert(owner, generation);
    let (tx, mut events) = mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::for_app(tx).for_connection(owner, generation);
    let (key, sender) = add_parked_widget(&mut app, &mut tui);
    let widget = &app.thread_views.get(key).unwrap().chat_widget;
    let (release, reply) = tokio::sync::oneshot::channel();
    sender.send_when_ready(async move { reply.await.unwrap() });
    sender.send(AppEvent::FollowTranscript);
    assert_matches!(app.accept_backend_completion(events.try_recv()?), Some(AppEvent::ThreadViewEvent { view_id, .. }) if &view_id == widget.view_id());
    app.backend_event_generations.insert(owner, Uuid::new_v4());
    release.send(AppEvent::FollowTranscript).unwrap();
    let stale = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await?
        .expect("worker completion");
    assert!(app.accept_backend_completion(stale).is_none());
    Ok(())
}

#[tokio::test]
async fn parked_editors_revalidate_account_and_app_changes_on_their_backend() -> Result<()> {
    use crate::app_event::ConnectorsSnapshot;
    use codex_app_server_protocol::AccountUpdatedNotification;
    use codex_app_server_protocol::AppListUpdatedNotification;

    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let own = server.backend_id().thread(ThreadId::new());
    let other = crate::backend_id::BackendId::new().thread(own.thread_id);
    let event = |notification| AppServerEvent::ServerNotification(Box::new(notification));
    let account = ServerNotification::AccountUpdated(AccountUpdatedNotification {
        reason: None,
        auth_mode: Some(codex_app_server_protocol::AuthMode::Chatgpt),
        plan_type: Some(codex_protocol::account::PlanType::Plus),
    });
    app.handle_app_server_event(&server, event(account.clone()))
        .await;
    let docs = r#"{"id":"docs","name":"Docs","isAccessible":true}"#;
    let installed = ConnectorsSnapshot {
        connectors: vec![serde_json::from_str(docs)?],
    };
    let plugins = || serde_json::from_str(r#"{"marketplaces":[]}"#).unwrap();
    let mut session = test_thread_session(own.thread_id, app.config.cwd.to_path_buf());
    for key in [own, other] {
        let mut widget = widget(&app, &mut tui);
        widget.handle_thread_session(session.clone());
        widget.on_plugins_loaded(app.config.cwd.to_path_buf(), Ok(plugins()));
        widget.on_connector_mentions_loaded(
            widget.connector_scope_generation(),
            Ok(installed.clone()),
        );
        widget.insert_str("$");
        assert!(render_bottom_popup(&widget, /*width*/ 80).contains("Docs"));
        app.thread_views.insert(key, ThreadView::new(widget));
    }
    fn parked(app: &App, key: ThreadKey) -> &ChatWidget {
        &app.thread_views.get(key).unwrap().chat_widget
    }
    let scope = |app: &App, key| {
        let widget = parked(app, key);
        (
            widget.security_setup_request_id,
            widget.connector_scope_generation(),
        )
    };
    let previous = parked(&app, own).plugin_account_generation;
    let late_list = AppEvent::PluginsLoaded {
        generation: previous,
        cwd: app.config.cwd.to_path_buf(),
        result: Ok(plugins()),
    };
    let (old_request, old_generation) = scope(&app, own);
    let other_scope = scope(&app, other);
    // Another account can report the same display and plan.
    app.handle_app_server_event(&server, event(account)).await;
    assert_eq!(scope(&app, other), other_scope);
    let (request, generation) = scope(&app, own);
    assert_ne!(request, old_request);
    assert_ne!(generation, old_generation);

    let identity = AppEvent::AccountEmailLoaded {
        chatgpt_identity: None,
        request_id: app.account_email_request_id.as_ref().unwrap().id,
        email: Some("account@example.test".into()),
        workspace: None,
        plan_type: codex_protocol::account::PlanType::Plus,
    };
    // The selected provider changes before the original account read completes.
    session.thread_id = ThreadId::new();
    session.model_provider_id = "custom".into();
    app.chat_widget.handle_thread_session(session);
    app.handle_event(&mut tui, &mut server, identity).await?;
    let display = |key| parked(&app, key).status_account_display();
    assert_eq!(display(other), app.chat_widget.status_account_display());
    assert_ne!(display(other), display(own));

    let widget = &mut app.thread_views.get_mut(own).unwrap().chat_widget;
    widget.on_connector_mentions_loaded(old_generation, Ok(installed.clone()));
    assert!(!render_bottom_popup(widget, /*width*/ 80).contains("Docs"));
    widget.on_connector_mentions_loaded(generation, Ok(installed));
    assert!(render_bottom_popup(widget, /*width*/ 80).contains("Docs"));
    assert!(render_bottom_popup(parked(&app, other), /*width*/ 80).contains("Docs"));

    while events.try_recv().is_ok() {}
    let apps = ServerNotification::AppListUpdated(AppListUpdatedNotification { data: vec![] });
    app.bind_test_backend(other.backend_id);
    app.handle_polled_backend_event(
        &server,
        crate::app_server_session::AppServerSessionEvent {
            backend_id: own.backend_id,
            event: event(apps),
        },
    )
    .await;
    let request_id = uuid::Uuid::new_v4();
    app.thread_views
        .get_mut(own)
        .unwrap()
        .chat_widget
        .pending_plugin_mentions_refresh = Some(request_id);
    let sender = parked(&app, own).event_sender();
    for generation in [generation, previous] {
        sender.send(AppEvent::PluginMentionsLoaded {
            generation,
            backend: server.backend_id(),
            request_id,
            cwd: app.config.cwd.to_path_buf(),
            result: Ok(None),
        });
    }
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let foreign = &app.thread_views.get(other).unwrap().focus_updates;
    assert!(foreign.is_empty());
    activate_view(&mut app, own).await;
    let event = app.pop_deferred_view_event().expect("connector request");
    assert_matches!(app.route_thread_view_event(&tui, &server, event),
        Some(AppEvent::FetchInstalledConnectorMentions { force_refresh: true, generation: active }) if active == generation);
    assert_matches!(app.focus_updates.back(),
        Some(AppEvent::PluginMentionsLoaded { generation: active, .. }) if *active == generation);
    app.handle_event(&mut tui, &mut server, late_list).await?;
    app.chat_widget.add_plugins_output();
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Loading plugins"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn restoring_or_replacing_an_editor_recovers_undispatched_input_once() -> Result<()> {
    for (prompt, replace) in [("!local prompt", true), ("/status", true), ("steer", false)] {
        Box::pin(check_input_recovery(prompt, replace)).await?;
    }
    Ok(())
}

async fn check_input_recovery(prompt: &str, replace: bool) -> Result<()> {
    let mode = crate::chatwidget::ThreadInputStateRestoreMode {
        preserve_in_flight_turn: false,
    };
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let source = server.start_thread(&app.config).await?;
    let id = source.session.thread_id;
    app.enqueue_primary_thread_session(source.session, source.turns)
        .await?;
    assert!(!app.threads.overview.blank_sessions.contains_key(&id));
    if !replace {
        app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
            turn_started_notification(id, "turn"),
        )));
    }
    app.chat_widget
        .submit_user_message_as_plain_user_turn(prompt.into())
        .expect("queued input");
    assert!(app.chat_widget.has_undispatched_input());
    if replace {
        let mut replay = app.snapshot_for_replay(id).await.unwrap();
        replay
            .turns
            .push(test_turn("old", TurnStatus::Interrupted, Vec::new()));
        Box::pin(app.handle_event(&mut tui, &mut server, AppEvent::ClearUi { name: None })).await?;
        assert_ne!(app.current_displayed_thread_id().unwrap(), id);
        app.chat_widget = widget(&app, &mut tui);
        app.bind_thread_view(Some(id));
        replay.input_state = app.threads.input_states.remove(&app.thread_view_key(id));
        app.replay_thread_snapshot(replay, /*resume_restored_queue*/ true);
    } else {
        let saved = app.chat_widget.capture_thread_input_state();
        app.chat_widget.restore_thread_input_state(saved, mode);
    }
    assert_eq!(app.chat_widget.queued_user_message_texts(), [prompt]);
    assert!(!app.chat_widget.maybe_send_next_queued_input());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(app.chat_widget.composer_text_with_pending(), prompt);
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Home));
    app.chat_widget.handle_paste("é ".into());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        format!("é {prompt}")
    );
    let recalled = app.chat_widget.capture_thread_input_state();
    app.chat_widget.restore_thread_input_state(recalled, mode);
    for key in [KeyCode::Home, KeyCode::Delete, KeyCode::Delete] {
        app.chat_widget.handle_key_event(KeyEvent::from(key));
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), prompt);
    app.chat_widget
        .handle_key_event(KeyEvent::from(KeyCode::Enter));
    app.chat_widget.queue_user_message_with_options(
        "next".into(),
        QueuedInputAction::Plain,
        Vec::new(),
    );
    let mut snapshot = app.chat_widget.capture_thread_input_state().unwrap();
    let mut submitted = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Some(AppEvent::CodexOp(AppCommand::UserTurn {
            items,
            client_user_message_id,
            ..
        })) = app.route_thread_view_event(&tui, &server, event)
        {
            assert_matches!(items.as_slice(), [UserInput::Text { text, .. }] if text == prompt);
            submitted.push(client_user_message_id);
        }
    }
    assert_eq!(submitted.len(), 1);
    assert!(snapshot.has_unconfirmed_messages());
    app.chat_widget
        .restore_thread_input_state(Some(snapshot.clone()), mode);
    assert!(!app.chat_widget.maybe_send_next_queued_input());
    snapshot.reconcile_confirmed_messages(&submitted);
    app.chat_widget
        .restore_thread_input_state(Some(snapshot), mode);
    assert_eq!(app.chat_widget.queued_user_message_texts(), ["next"]);
    assert!(app.chat_widget.maybe_send_next_queued_input());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn switching_as_a_turn_finishes_keeps_its_queued_side_command() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let source = server.start_thread(&app.config).await?;
    let parent = source.session.thread_id;
    app.enqueue_primary_thread_session(source.session, source.turns)
        .await?;
    let session = server.start_thread(&app.config).await?.session;
    let destination = session.thread_id;
    let channel = app.ensure_thread_channel(destination);
    channel.store.lock().await.session = Some(session);

    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        turn_started_notification(parent, "turn"),
    )));
    app.chat_widget.queue_user_message_with_options(
        "/side investigate this".into(),
        QueuedInputAction::ParseSlash,
        Vec::new(),
    );
    app.enqueue_thread_notification(
        parent,
        turn_completed_notification(parent, "turn", TurnStatus::Completed),
    )
    .await?;
    for id in [destination, parent] {
        // A StartSide issued by the previous view will expire while it lacks focus.
        while events.try_recv().is_ok() {}
        Box::pin(app.select_agent_thread(&mut tui, &mut server, id)).await?;
        assert_eq!(app.active_thread_id(), Some(id));
    }

    let mut side_prompts = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AppEvent::ThreadViewEvent { view_id, event } = event
            && let AppEvent::StartSide {
                parent_thread_id,
                user_message: Some(message),
                ..
            } = *event
        {
            assert_eq!(&view_id, app.chat_widget.view_id());
            side_prompts.push((parent_thread_id, message.text));
        }
    }
    assert_eq!(side_prompts, [(parent, "investigate this".to_string())]);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn detached_peer_keeps_callbacks_pages_and_the_active_command() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let parent = ThreadId::new();
    let child = ThreadId::new();
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(parent));
    app.bind_thread_view(Some(parent));
    let sender = app.chat_widget.event_sender().clone();
    let mut later =
        history_cell::AgentMarkdownCell::new("later reply".into(), app.config.cwd.as_path());
    later.completed_item_id = Some("later".into());
    app.transcript_cells.push(Arc::new(later));
    let mut recovered =
        history_cell::AgentMarkdownCell::new("recovered reply".into(), app.config.cwd.as_path());
    recovered.completed_item_id = Some("recovered".into());
    // A SavedChatPrepared completion can win before the ordinary app mailbox drains.
    // Recovery must splice into the outgoing view before its capture barrier.
    sender.send(AppEvent::InsertRecoveredHistoryCell {
        cell: Box::new(recovered),
        order: Arc::new(crate::thread_transcript::RecoveryOrder {
            replies: HashMap::from([("recovered".into(), 0), ("later".into(), 1)]),
            ..Default::default()
        }),
    });
    sender.send(row("earlier callback"));
    let mut command = crate::exec_cell::new_active_exec_command(
        "shell".into(),
        vec!["pwd".into()],
        Vec::new(),
        codex_app_server_protocol::CommandExecutionSource::UserShell,
        /*interaction_input*/ None,
        /*animations_enabled*/ false,
    );
    command.complete_call(
        "shell",
        crate::exec_cell::CommandOutput::new(/*exit_code*/ 0, "/project".into()),
        Duration::ZERO,
    );
    crate::chatwidget::tests::helpers::set_active_cell(&mut app.chat_widget, Box::new(command));
    app.thread_views.current_mut().detach();
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.install_thread_widget(
        child,
        init,
        /*session*/ None,
        app.task_root,
        /*retain_previous*/ true,
    );
    sender.send(row("late callback"));
    app.chat_widget.event_sender().send(row("child"));

    let Some((view, None)) = app.history_page_target(parent) else {
        panic!("the retiring parent still owns its history page");
    };
    view.transcript_cells
        .insert(0, plain_line_cell("older page"));
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let peer = app.view_for_thread(parent).unwrap();
    assert_eq!(
        rows(peer),
        [
            "older page",
            "recovered reply",
            "later reply",
            "earlier callback",
            "late callback"
        ]
    );
    let command = peer
        .chat_widget
        .active_cell_transcript_lines(/*width*/ 80)
        .unwrap();
    assert!(command.iter().any(|line| line.to_string().contains("pwd")));
    assert_eq!(rows(app.thread_views.current()), ["child"]);

    for close in [true, false] {
        app.enqueue_thread_notification(parent, turn_started_notification(parent, "last-turn"))
            .await?;
        let peer = app.view_for_thread(parent).unwrap();
        assert!(peer.chat_widget.side_work().is_some());
        if close {
            app.enqueue_thread_notification(parent, thread_closed_notification(parent))
                .await?;
        } else {
            app.reset_thread_event_state().await;
        }
        let peer = app.view_for_thread(parent).unwrap();
        assert!(peer.chat_widget.side_work().is_none());
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stream_loss_stops_passive_turns_only_on_the_affected_backend() -> Result<()> {
    let (mut app, mut tui, server, _events) = Box::pin(live_app()).await?;
    app.bind_test_backend(server.backend_id());
    app.app_server_target = crate::AppServerTarget::Cloud;
    let child = ThreadId::new();
    app.bind_thread_view(Some(child));
    let disconnected = app.thread_view_key(ThreadId::new());
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(disconnected.thread_id));
    let connected = crate::backend_id::BackendId::new().thread(ThreadId::new());
    let peers = [disconnected, connected];
    for key in peers {
        app.insert_attached_widget(key, widget(&app, &mut tui), app.task_root);
        app.handle_background_notification(key, turn_started_notification(key.thread_id, "turn"));
    }
    let working = |app: &App| {
        peers.map(|key| {
            let peer = app.thread_views.get(key).expect("retained peer");
            peer.chat_widget.side_work().is_some()
        })
    };
    assert_eq!(working(&app), [true, true]);
    app.handle_app_server_event(&server, AppServerEvent::Lagged { skipped: 1 })
        .await;
    assert_eq!(working(&app), [false, true]);
    app.handle_background_notification(
        disconnected,
        turn_started_notification(disconnected.thread_id, "next-turn"),
    );
    assert_eq!(working(&app), [true, true]);
    assert!(app.begin_reconnect());
    assert_eq!(working(&app), [false, true]);
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn local_history_reads_keep_their_address_after_switching_backends() -> Result<()> {
    let (mut app, tui, server, mut events) = Box::pin(live_app()).await?;
    let origin = crate::backend_id::BackendId::new();
    let sender = app.app_event_tx.for_widget(Some(origin));
    while events.try_recv().is_ok() {}
    let mut route = |event| {
        sender.send(event);
        app.route_thread_view_event(&tui, &server, events.try_recv().unwrap())
    };
    let id = ThreadId::new();
    let entry = AppEvent::LookupMessageHistoryEntry {
        thread_id: id,
        offset: 3,
        log_id: 7,
    };
    let batch = AppEvent::LookupMessageHistoryBatch {
        thread_id: id,
        cursor: codex_message_history::HistoryBatchCursor::new(/*end_offset*/ 3),
        log_id: 7,
    };
    assert_matches!(route(entry), Some(AppEvent::LookupMessageHistoryEntry {thread_id, ..}) if thread_id == id);
    assert_matches!(route(batch), Some(AppEvent::LookupMessageHistoryBatch {thread_id, ..}) if thread_id == id);
    let interrupt = AppEvent::SubmitThreadOp {
        thread_id: id,
        op: AppCommand::Interrupt,
    };
    assert!(route(interrupt).is_none());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parked_command_requires_full_history_when_its_completion_is_missing() -> Result<()> {
    use crate::chatwidget::tests::helpers;
    use codex_app_server_protocol::CommandExecutionStatus;

    for (turn_status, full, deferred) in [
        (TurnStatus::Completed, false, false),
        (TurnStatus::Completed, true, false),
        (TurnStatus::Completed, true, true),
        (TurnStatus::Interrupted, false, false),
        (TurnStatus::Interrupted, true, false),
        (TurnStatus::Interrupted, true, true),
        (TurnStatus::Failed, false, false),
        (TurnStatus::Failed, true, false),
        (TurnStatus::Failed, true, true),
    ] {
        let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
        let thread_id = ThreadId::new();
        let key = app.thread_view_key(thread_id);
        app.ensure_thread_channel(thread_id);
        let mut chat = widget(&app, &mut tui);
        chat.handle_thread_session(test_thread_session(thread_id, app.config.cwd.to_path_buf()));
        chat.apply_parked_notification(turn_started_notification(thread_id, "turn"));
        helpers::begin_unified_exec_startup(&mut chat, "slow", "1", "sleep 1");
        let mut command = helpers::begin_exec(&mut chat, "cmd", "pwd");
        let ThreadItemPayload::CommandExecution { status, .. } = &mut command else {
            unreachable!()
        };
        *status = CommandExecutionStatus::Completed;
        if deferred {
            let delta = agent_message_delta_notification(thread_id, "turn", "reply", "Streaming");
            chat.apply_parked_notification(delta);
            let completed = codex_app_server_protocol::ItemCompletedNotification::new(
                thread_id.to_string(),
                "turn".into(),
                command.clone(),
                /*started_at_ms*/ None,
                /*completed_at_ms*/ 0,
            );
            chat.apply_parked_notification(ServerNotification::ItemCompleted(completed));
        }
        app.insert_attached_widget(key, chat, app.task_root);
        let mut turn = test_turn("turn", turn_status, Vec::new());
        if full {
            turn.items.push(ThreadItem::untimed(command));
        } else {
            turn.items_view = codex_app_server_protocol::TurnItemsView::Summary;
        }
        let completed = ServerNotification::TurnCompleted(TurnCompletedNotification {
            thread_id: thread_id.to_string(),
            turn,
        });
        app.enqueue_thread_notification(thread_id, completed)
            .await?;
        let reattach = app.should_attach_live_thread_for_selection(thread_id);
        assert_eq!(reattach, !full);
        assert_eq!(app.thread_views.get(key).is_some(), full);
        if full {
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            let text = rows(app.thread_views.get(key).unwrap()).join("\n");
            assert_eq!(text.matches("pwd").count(), 1, "{text}");
        }
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn activation_presents_only_requests_still_pending_in_the_ledger() -> Result<()> {
    for (resolved, reattach) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut app, mut tui, mut server, _events) = Box::pin(live_app()).await?;
        let mut started = server.start_thread(&app.config).await?;
        let id = started.session.thread_id;
        app.enqueue_primary_thread_session(started.session.clone(), started.turns.clone())
            .await?;
        let first = app.thread_view_key(id);
        let (second, _) = add_parked_widget(&mut app, &mut tui);
        assert!(app.thread_views.switch(second).is_some());
        let request = exec_approval_request(id, "turn", "item", /*approval_id*/ None);
        let ledger = &mut app.threads.pending_app_server_requests;
        assert!(ledger.note_server_request(&request).is_none());
        app.enqueue_thread_request(id, request).await?;
        if resolved && reattach {
            started.turns = vec![test_turn("turn", TurnStatus::Completed, Vec::new())];
        } else if resolved {
            let completed = turn_completed_notification(id, "turn", TurnStatus::Completed);
            app.enqueue_thread_notification(id, completed).await?;
        }
        assert!(app.thread_views.switch(first).is_some());
        if reattach {
            let replacement = PreparedAttachment::Live(Box::new(started));
            app.install_thread_attachment(&mut server, id, replacement, ChannelMode::ReplaceLive)
                .await;
        }
        app.chat_widget.handle_key_event(KeyCode::Char('x').into());
        app.startup_protected_input_boundary = false;
        app.finish_resident_selection(&mut tui, &mut server, id)
            .await;
        assert!(app.startup_protected_input_boundary);
        assert_eq!(app.startup_pending_protected_request, !resolved);
        let visible =
            app.chat_widget.has_active_modal() || app.chat_widget.has_pending_protected_request();
        assert_eq!(visible, !resolved);
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn gap_recovery_revalidates_requests_in_a_running_turn() -> Result<()> {
    let (mut app, _tui, mut server, _events) = Box::pin(live_app()).await?;
    app.bind_test_backend(server.backend_id());
    start_primary(&mut app, &mut server).await?;
    let mut started = server.start_thread(&app.config).await?;
    let id = started.session.thread_id;
    started.turns = vec![test_turn("turn", TurnStatus::InProgress, Vec::new())];

    let waiting = request_user_input_request(id, "turn", "question");
    let answered = exec_approval_request(id, "turn", "item", /*approval_id*/ None);
    let verification =
        user_verification_routes::user_verification_server_request(id, /*request_id*/ 3);
    // The reply handle of the first question outlives its entry in bounded history.
    app.ensure_thread_channel(id).store.lock().await.capacity = 2;
    let event = |request| AppServerEvent::ServerRequest(Box::new(request));
    for request in [&waiting, &answered, &verification] {
        app.handle_app_server_event(&server, event(request.clone()))
            .await;
    }
    let ledger = &app.threads.pending_app_server_requests;
    assert!(ledger.contains_server_request(&waiting));
    let staged = ledger.buffered_request(answered.clone()).unwrap();
    app.threads
        .overview
        .dispatched_requests
        .insert(id, vec![staged]);

    // The approval was answered elsewhere during the gap. Its turn is still running.
    app.handle_app_server_event(&server, AppServerEvent::Lagged { skipped: 1 })
        .await;
    let replacement = PreparedAttachment::Live(Box::new(started));
    app.install_thread_attachment(&mut server, id, replacement, ChannelMode::ReplaceLive)
        .await;
    app.replay_agents_overview_requests(&server, id).await;
    // After its response, thread/resume reissues the unanswered question with its original ID.
    app.handle_app_server_event(&server, event(waiting.clone()))
        .await;
    let store = &app.threads.thread_event_channels[&id].store;
    let requests = store.lock().await.pending_replay_requests();
    assert_eq!(requests, [verification, waiting]);
    let ledger = &app.threads.pending_app_server_requests;
    assert!(!ledger.contains_server_request(&answered));
    server.shutdown().await?;
    Ok(())
}

async fn activate_view(app: &mut App, key: ThreadKey) {
    assert!(app.thread_views.switch(key).is_some());
    app.bind_thread_view(Some(key.thread_id));
    app.resume_thread_view_events().await;
}

async fn assert_one_submission(
    app: &mut App,
    tui: &mut tui::Tui,
    server: &mut AppServerSession,
    events: &mut mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    let mut submissions = 0;
    while let Some(event) = next_app_event(app, events) {
        match app.route_thread_view_event(tui, server, event) {
            Some(AppEvent::CodexOp(AppCommand::UserTurn { .. })) => submissions += 1,
            Some(event) => {
                Box::pin(app.handle_event(tui, server, event)).await?;
            }
            None => {}
        }
    }
    assert_eq!(submissions, 1);
    assert!(app.chat_widget.queued_user_message_texts().is_empty());
    Ok(())
}

#[tokio::test]
async fn closing_settings_before_switching_settles_only_the_original_queue() -> Result<()> {
    for command in ["/model", "/permissions"] {
        let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
        let first = start_primary(&mut app, &mut server).await?;
        let (second, _) = add_parked_widget(&mut app, &mut tui);
        let prompt = "after settings";
        let chat = &mut app.chat_widget;
        chat.queue_user_message_with_options(command.into(), QueuedInputAction::ParseSlash, vec![]);
        chat.queue_user_message_with_options(prompt.into(), QueuedInputAction::Plain, vec![]);
        if command == "/permissions" {
            assert!(app.chat_widget.permission_popup_pending);
            assert!(app.thread_views.switch(second).is_some());
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
            activate_view(&mut app, first).await;
            assert!(app.chat_widget.permission_popup_pending);
            assert!(!app.chat_widget.maybe_send_next_queued_input());
            drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        }
        assert!(!app.chat_widget.no_modal_or_popup_active());
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        assert!(app.chat_widget.no_modal_or_popup_active());
        assert!(app.thread_views.switch(second).is_some());
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        let closed = |event: &AppEvent| matches!(event, AppEvent::SettingsSelectionClosed);
        assert_eq!(queued_updates(&app, first, closed).len(), 1);

        activate_view(&mut app, first).await;
        loop {
            let event = next_app_event(&mut app, &mut events).expect("settings closed");
            if let Some(event) = app.route_thread_view_event(&tui, &server, event)
                && matches!(event, AppEvent::SettingsSelectionClosed)
            {
                Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
                break;
            }
        }
        // Another switch can intervene between the close and its settlement.
        assert!(app.thread_views.switch(second).is_some());
        drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
        let settled = |event: &AppEvent| matches!(event, AppEvent::SettingsSelectionSettled);
        assert_eq!(queued_updates(&app, first, settled).len(), 1);
        assert!(app.chat_widget.queued_user_message_texts().is_empty());
        assert!(app.thread_views.switch(first).is_some());
        app.bind_thread_view(Some(first.thread_id));
        assert_eq!(app.chat_widget.queued_user_message_texts(), [prompt]);
        app.resume_thread_view_events().await;
        assert_one_submission(&mut app, &mut tui, &mut server, &mut events).await?;
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn server_permission_confirmation_settles_its_editor_after_switching() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let first = start_primary(&mut app, &mut server).await?;
    let destination = server.start_thread(&app.config).await?;
    let second = app.thread_view_key(destination.session.thread_id);
    let mut other = widget(&app, &mut tui);
    other.handle_thread_session(destination.session);
    app.insert_attached_widget(second, other, app.task_root);
    let prompt = "after confirmation";
    for key in [first, second] {
        let chat = &mut app.thread_views.get_mut(key).unwrap().chat_widget;
        chat.set_queue_autosend_suppressed(/*suppressed*/ true);
        chat.queue_user_message_with_options(prompt.into(), QueuedInputAction::Plain, Vec::new());
    }
    let params = ThreadSettingsUpdateParams {
        thread_id: first.thread_id.to_string(),
        permissions: Some(":read-only".into()),
        approval_policy: Some(AskForApproval::UnlessTrusted),
        ..Default::default()
    };
    assert!(app.send_model_settings_update(&mut server, params).await);
    let settings = next_thread_settings_updated(&mut server, first.thread_id).await;
    let pending = &app.threads.pending_server_profiles;
    assert!(pending.contains_key(&first.thread_id));
    while events.try_recv().is_ok() {}
    let confirmed = ServerNotification::ThreadSettingsUpdated(settings);
    app.enqueue_thread_notification(first.thread_id, confirmed)
        .await?;
    let pending = &app.threads.pending_server_profiles;
    assert!(!pending.contains_key(&first.thread_id));
    assert!(app.thread_views.switch(second).is_some());
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    assert_eq!(app.chat_widget.queued_user_message_texts(), [prompt]);
    assert!(!app.chat_widget.maybe_send_next_queued_input());
    activate_view(&mut app, first).await;
    assert_one_submission(&mut app, &mut tui, &mut server, &mut events).await?;
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parked_editor_keeps_accepted_permission_actions_in_order() -> Result<()> {
    let (mut app, mut tui, mut server, mut events) = Box::pin(live_app()).await?;
    let first = start_primary(&mut app, &mut server).await?;
    let (second, _) = add_parked_widget(&mut app, &mut tui);
    app.chat_widget.request_permission_profiles();
    let request_id = loop {
        if let Some(AppEvent::FetchPermissionProfiles { request_id, .. }) =
            app.route_thread_view_event(&tui, &server, events.try_recv()?)
        {
            break request_id;
        }
    };
    let sender = app.chat_widget.event_sender().clone();
    let discovery = crate::permission_discovery::PermissionDiscovery::local(&app.config);
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    sender.send(AppEvent::PermissionProfilesLoaded {
        request_id,
        result: Ok(discovery),
    });
    sender.send(AppEvent::PermissionProfilesLoaded {
        request_id: uuid::Uuid::new_v4(),
        result: Err("obsolete".into()),
    });
    assert!(app.thread_views.switch(second).is_some());
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let loaded = queued_updates(&app, first, |_| true);
    assert_matches!(
        loaded.as_slice(),
        [AppEvent::PermissionProfilesLoaded { .. }]
    );
    activate_view(&mut app, first).await;
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    let keys = toml::from_str("[chat]\nnext_permission_mode = 'f8'")?;
    let runtime = crate::keymap::RuntimeKeymap::from_config(&keys).unwrap();
    app.chat_widget.apply_keymap_update(keys, &runtime);
    #[cfg(target_os = "windows")]
    {
        app.chat_widget.windows_sandbox_host = WindowsSandboxHost::Local;
        app.chat_widget.set_windows_sandbox_mode(Some(
            codex_app_server_protocol::WindowsSandboxSetupMode::Unelevated,
        ));
    }
    app.chat_widget.handle_key_event(KeyCode::F(8).into());
    let writable = ":workspace";
    let read_only = ":read-only";
    for profile in [writable, read_only] {
        app.chat_widget.select_permission_profile(profile);
    }
    sender.send(AppEvent::CodexOp(AppCommand::Compact));
    sender.send(AppEvent::CodexOp(AppCommand::list_skills(
        app.chat_widget.session_cwd().clone(),
        /*force_reload*/ true,
    )));
    assert!(app.thread_views.switch(second).is_some());
    drain_app_events(&mut app, &mut tui, &mut server, &mut events).await?;
    let view = app.thread_views.get_mut(first).unwrap();
    view.chat_widget.select_permission_profile(writable);
    activate_view(&mut app, first).await;
    let mut actions = Vec::new();
    while let Some(event) = next_app_event(&mut app, &mut events) {
        match app.route_thread_view_event(&tui, &server, event) {
            Some(event @ AppEvent::ApplyPermissionShortcut { .. }) => {
                actions.push("shortcut".into());
                Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
            }
            Some(AppEvent::SelectPermissionProfile(profile)) => actions.push(profile.profile_id),
            Some(AppEvent::CodexOp(AppCommand::Compact)) => actions.push("compact".into()),
            Some(AppEvent::CodexOp(AppCommand::ListSkills { .. })) => actions.push("skills".into()),
            _ => {}
        }
    }
    let expected = [
        "shortcut", writable, read_only, "compact", "skills", writable,
    ];
    assert_eq!(actions, expected);
    app.chat_widget.handle_key_event(KeyCode::F(8).into());
    loop {
        let event = next_app_event(&mut app, &mut events).expect("shortcut is available again");
        let next = app.route_thread_view_event(&tui, &server, event);
        if matches!(next, Some(AppEvent::ApplyPermissionShortcut { .. })) {
            break;
        }
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn history_search_uses_the_retained_editors_store_without_its_channel() -> Result<()> {
    for replace_channel in [false, true] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        let mut tui = make_test_tui()?;
        let id = ThreadId::new();
        let mut session = test_thread_session(id, app.config.cwd.to_path_buf());
        session.message_history = Some(crate::session_state::MessageHistoryMetadata {
            log_id: 1,
            entry_count: 1,
        });
        app.enqueue_primary_thread_session(session, Vec::new())
            .await?;
        let key = app.thread_view_key(id);
        let store = Arc::clone(&app.ensure_thread_channel(id).store);
        app.chat_widget
            .handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.chat_widget.handle_key_event(KeyCode::Char('n').into());
        let (offset, log_id) = std::iter::from_fn(|| events.try_recv().ok())
            .find_map(|event| match event {
                AppEvent::LookupMessageHistoryEntry { offset, log_id, .. } => {
                    Some((offset, log_id))
                }
                _ => None,
            })
            .expect("composer search requested history");
        let (other, _) = add_parked_widget(&mut app, &mut tui);
        assert!(app.thread_views.switch(other).is_some());
        app.threads.thread_event_channels.remove(&id);
        if replace_channel {
            app.ensure_thread_channel(id);
        }
        app.enqueue_thread_history_entry_response(
            id,
            HistoryLookupResponse::Entry {
                offset,
                log_id,
                entry: Some("needle from history".into()),
            },
        )
        .await?;
        assert_eq!(
            app.threads.thread_event_channels.contains_key(&id),
            replace_channel
        );
        assert_eq!(store.lock().await.buffer.len(), 1);
        if let Some(channel) = app.threads.thread_event_channels.get(&id) {
            assert!(channel.store.lock().await.buffer.is_empty());
            assert!(channel.pending_events.is_empty());
        }
        assert!(
            !render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("needle from history")
        );
        let view = app.thread_views.get_mut(key).unwrap();
        assert!(
            render_bottom_popup(&view.chat_widget, /*width*/ 80).contains("needle from history")
        );
        view.chat_widget.handle_key_event(KeyCode::Enter.into());
        assert_eq!(
            view.chat_widget.composer_text_with_pending(),
            "needle from history"
        );
    }
    Ok(())
}

#[tokio::test]
async fn invalidated_root_unsubscribes_after_its_child_finishes() -> Result<()> {
    let (mut app, mut tui, mut server, _events) = Box::pin(live_app()).await?;
    let thread_id = server.start_thread(&app.config).await?.session.thread_id;
    let owner = server.backend_id();
    let key = owner.thread(thread_id);
    let child = park_root(&mut app, &mut tui, key).await?;
    let target = owner.thread(ThreadId::new());
    let update =
        ServerNotification::AppListUpdated(codex_app_server_protocol::AppListUpdatedNotification {
            data: Vec::new(),
        });
    app.observe_parked_root_event(owner, &AppServerEvent::ServerNotification(Box::new(update)))
        .await;
    app.release_idle_threads(&mut server, target, /*detach_current*/ false)
        .await;
    assert!(app.threads.parked_stores.contains_key(&key));
    let approval = exec_approval_request(child, "child", "item", /*approval_id*/ None);
    let request = crate::app::app_server_requests::BufferedServerRequest::new(
        approval,
        &server.request_handle(),
    );
    app.threads
        .overview
        .dispatched_requests
        .get_mut(&child)
        .unwrap()
        .push(request);
    let done = turn_completed_notification(child, "child", TurnStatus::Completed);
    app.observe_parked_root_event(owner, &AppServerEvent::ServerNotification(Box::new(done)))
        .await;
    app.release_idle_threads(&mut server, target, /*detach_current*/ false)
        .await;
    assert!(app.threads.parked_stores.contains_key(&key));
    app.threads.overview.dispatched_requests.remove(&child);
    app.threads.prune_parked_stores(&app.thread_views).await;
    app.release_idle_threads(&mut server, target, /*detach_current*/ false)
        .await;

    assert_unsubscribed(&mut server, thread_id).await?;
    assert!(!app.threads.parked_stores.contains_key(&key));
    server.shutdown().await?;
    Ok(())
}

// A second unsubscribe reports whether the first one reached the server.
async fn assert_unsubscribed(server: &mut AppServerSession, thread_id: ThreadId) -> Result<()> {
    use codex_app_server_protocol::ClientRequest;
    use codex_app_server_protocol::ThreadUnsubscribeParams;
    use codex_app_server_protocol::ThreadUnsubscribeResponse;
    use codex_app_server_protocol::ThreadUnsubscribeStatus;

    let request = ClientRequest::ThreadUnsubscribe {
        request_id: server.next_request_id(),
        params: ThreadUnsubscribeParams {
            thread_id: thread_id.to_string(),
        },
    };
    let response: ThreadUnsubscribeResponse =
        server.request_handle().request_typed(request).await?;
    assert_ne!(response.status, ThreadUnsubscribeStatus::Unsubscribed);
    Ok(())
}

#[tokio::test]
async fn invalidated_root_survives_failed_unsubscribe_until_stream_replacement() -> Result<()> {
    let (mut app, mut tui, mut server, _events) = Box::pin(live_app()).await?;
    let id = server.start_thread(&app.config).await?.session.thread_id;
    let owner = server.backend_id();
    let key = owner.thread(id);
    let child = park_root(&mut app, &mut tui, key).await?;
    app.note_thread_stream_gap(key);
    let original = Arc::clone(&app.threads.parked_stores[&key].store);
    for notification in [
        turn_started_notification(id, "missing-completion"),
        turn_started_notification(id, "turn"),
        turn_completed_notification(child, "child", TurnStatus::Completed),
        turn_completed_notification(id, "turn", TurnStatus::Completed),
    ] {
        let event = AppServerEvent::ServerNotification(Box::new(notification));
        app.observe_parked_root_event(owner, &event).await;
    }
    assert!(Arc::ptr_eq(
        &original,
        &app.threads.parked_stores[&key].store
    ));
    assert!(original.lock().await.buffer_truncated);
    let mut disconnected = server.request_view();
    server.shutdown().await?;
    assert!(disconnected.thread_unsubscribe(id).await.is_err());
    let next = owner.thread(ThreadId::new());
    app.release_idle_threads(&mut disconnected, next, /*detach_current*/ false)
        .await;
    assert!(app.threads.parked_stores.contains_key(&key));
    app.observe_parked_root_event(
        owner,
        &AppServerEvent::ThreadStreamReconnected(id.to_string()),
    )
    .await;
    assert!(!app.threads.parked_stores.contains_key(&key));
    Ok(())
}

#[tokio::test]
async fn parked_image_links_use_the_originating_workspace() -> Result<()> {
    use codex_utils_path_uri::LegacyAppPathString;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("local.png");
    image::RgbaImage::new(1, 1).save(&path)?;
    for (origin, foreground, as_agent) in [
        (AppServerTarget::Embedded, AppServerTarget::Cloud, false),
        (AppServerTarget::Cloud, AppServerTarget::Embedded, false),
        (AppServerTarget::Embedded, AppServerTarget::Cloud, true),
        (AppServerTarget::Cloud, AppServerTarget::Embedded, true),
    ] {
        let (mut app, mut tui, server, _events) = Box::pin(live_app()).await?;
        let key = crate::backend_id::BackendId::new().thread(ThreadId::new());
        let expect_link =
            !origin.uses_remote_workspace() && !crate::terminal_capabilities::is_ssh_session();
        let origin_mode = origin.thread_params_mode();
        app.app_server_target = origin;
        park_root(&mut app, &mut tui, key).await?;
        if as_agent {
            let view = app.thread_views.get_mut(key).unwrap();
            view.chat_widget.thread_params_mode = origin_mode;
            view.task_root = Some(key.backend_id.thread(ThreadId::new()));
            view.parked = Some(ParkedView::Agent);
        }
        app.app_server_target = foreground;
        let image = history_cell::new_view_image_tool_call(
            "view".into(),
            LegacyAppPathString::from_path(&path),
            Some(&crate::test_support::local_image_uri(&path)),
        );
        let view = app.thread_views.get(key).unwrap();
        let event = view
            .chat_widget
            .event_sender()
            .scope_event(AppEvent::InsertHistoryCell(Box::new(image)));
        assert!(app.route_thread_view_event(&tui, &server, event).is_none());
        let view = app.thread_views.get(key).unwrap();
        let cell = view.transcript_cells.last().unwrap();
        let rows = cell.compact_hyperlink_lines(/*width*/ 80);
        assert_eq!(
            rows.iter().any(|row| !row.hyperlinks.is_empty()),
            expect_link
        );
        server.shutdown().await?;
    }
    Ok(())
}
