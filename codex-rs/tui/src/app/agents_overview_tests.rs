#[path = "agents_overview_discovery_tests.rs"]
mod discovery;

use crate::app::agents_overview_pins::OverviewPins;
use crate::app::agents_overview_pins::PinTarget;
use crate::app::app_server_requests::BufferedServerRequest;
#[path = "agent_center_tests.rs"]
mod command_center;

use super::super::agents_overview_view::AgentsOverviewGroup;
use super::super::agents_overview_view::AgentsOverviewGrouping;
use super::*;
use crate::app::owned_transcript::tests::attach_thread;
use crate::app::tests::make_test_app_with_channels;
use crate::app_server_session::ThreadParamsMode;
use crate::backend_id::BackendId;
use crate::chatwidget::tests::helpers::normalize_agent_center_snapshot;
use codex_config::types::AgentsOverviewGrouping as PersistedAgentsOverviewGrouping;
use futures::FutureExt;

async fn make_test_app_with_chat() -> Box<App> {
    let mut app = make_test_app().await;
    attach_thread(&mut app, ThreadId::new());
    app
}

#[tokio::test]
async fn overview_worktree_creation_busy_state() {
    let mut app = make_test_app().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    app.agents_overview
        .view_state
        .lock()
        .unwrap()
        .creating_worktree = true;
    {
        let mut state = app.agents_overview.view_state.lock().unwrap();
        state.server_version_notice = Some("Older server".into());
    }
    let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    for key in ['n', 'w', 'o', 'r', 'x', 'h', 'a'] {
        view.handle_key_event(KeyCode::Char(key).into());
    }
    assert!(rx.try_recv().is_err());
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    insta::assert_snapshot!(normalize_agent_center_snapshot(render_bottom_popup(
        &app.chat_widget,
        /*width*/ 80,
    )));
}

#[tokio::test]
async fn overview_thread_colors_match_footer_and_respect_color_suppression() {
    let mut app = make_test_app().await;
    let id = ThreadId::from_u128(/*value*/ 42);
    let selected_id = ThreadId::from_u128(/*value*/ 43);
    app.threads.overview.unread.extend([id, selected_id]);
    let mut snapshot = Vec::new();
    for enabled in [true, false] {
        app.local_settings.tui.status_line_use_colors = enabled;
        let mut thread = overview_thread(
            id,
            /*parent_thread_id*/ None,
            "Original prompt",
            ThreadStatus::Idle,
        );
        thread.name = Some("Named task".into());
        let mut selected = thread.clone();
        selected.id = selected_id.to_string();
        selected.name = Some("Selected task".into());
        let view = app.agents_overview_view(vec![thread, selected], Some(selected_id));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| view.render(frame.area(), frame.buffer_mut()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        for row in buffer.content.chunks(100) {
            let text: String = row.iter().map(ratatui::buffer::Cell::symbol).collect();
            if let Some(x) = text.find("● Selected task") {
                let x = text[..x].chars().count();
                snapshot.push(format!(
                    "selected dot {:?} | title {:?}",
                    row[x].style(),
                    row[x + 2].style(),
                ));
            }
            if let Some(x) = text.find("Named task") {
                let x = text[..x].chars().count();
                snapshot.push(format!(
                    "{} | unread: {:?} | title style: {:?}",
                    normalize_agent_center_snapshot(&text),
                    row[x - 2].fg,
                    row[x].style()
                ));
            }
        }
    }
    insta::assert_snapshot!(snapshot.join("\n"));
}

#[tokio::test]
async fn older_server_notice_is_visible_in_agents_overview() {
    let mut app = make_test_app().await;
    app.update_server_version_overview_notice("0.153.0", Some("0.152.1"));
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    insta::assert_snapshot!(rendered.lines().last().unwrap());
}

#[tokio::test]
async fn server_version_overview_notice_updates_and_clears() {
    let mut app = make_test_app().await;
    app.update_server_version_overview_notice("0.153.0", Some("0.152.1"));
    app.update_server_version_overview_notice("0.153.0", Some("0.151.0"));
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    insta::assert_snapshot!(rendered.lines().last().unwrap(), @"  Service v0.151.0 < Codex CLI v0.153.0");

    app.update_server_version_overview_notice("0.153.0", /*server_version*/ None);
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 80);
    assert!(!rendered.contains("Service v"));
}

#[tokio::test]
async fn older_server_notice_truncates_in_narrow_overview() {
    let mut app = make_test_app().await;
    app.update_server_version_overview_notice("0.153.0", Some("0.152.1"));
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    insta::assert_snapshot!(
        "older_server_narrow_overview",
        render_bottom_popup(&app.chat_widget, /*width*/ 12)
    );
}

use crate::app::test_support::make_test_app;
use crate::app_event::AgentsOverviewThreadRefresh;
use crate::bottom_pane::BottomPaneView;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::render::renderable::Renderable;
use crate::test_support::PathBufExt;
use crate::test_support::test_path_buf;
use crate::test_support::test_path_display;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::AppServerEvent;
use codex_app_server_client::CloudClient;
use codex_app_server_client::CloudCommand;
use codex_app_server_protocol::DynamicToolCallParams;
use codex_app_server_protocol::ReasoningSummaryTextDeltaNotification;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::SessionSource;
use codex_app_server_protocol::ThreadActiveFlag;
use codex_app_server_protocol::ThreadArchivedNotification;
use codex_app_server_protocol::ThreadClosedNotification;
use codex_app_server_protocol::ThreadDeletedNotification;
use codex_app_server_protocol::ThreadNameUpdatedNotification;
use codex_app_server_protocol::ThreadSource;
use codex_app_server_protocol::ThreadStartedNotification;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::ThreadUnsubscribeParams;
use codex_app_server_protocol::ThreadUnsubscribeResponse;
use codex_app_server_protocol::ThreadUnsubscribeStatus;
use codex_app_server_protocol::ToolRequestUserInputParams;
use codex_app_server_protocol::ToolRequestUserInputQuestion;
use codex_config::types::KeybindingSpec;
use codex_config::types::KeybindingsSpec;
use codex_config::types::TuiKeymap;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::SubAgentSource;
use pretty_assertions::assert_eq;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;

static OVERVIEW_TIMESTAMP: std::sync::LazyLock<i64> =
    std::sync::LazyLock::new(|| chrono::Utc::now().timestamp() - 120);

pub(in crate::app) fn overview_session_stub(
    owner: BackendId,
    mode: ThreadParamsMode,
) -> (
    AppServerSession,
    tokio::sync::mpsc::Receiver<CloudCommand>,
    tokio::sync::mpsc::UnboundedSender<AppServerEvent>,
) {
    let (client, commands, events) = CloudClient::channel(/*capacity*/ 1);
    let session = AppServerSession::new(owner, AppServerClient::Cloud(client), mode);
    (session, commands, events)
}

#[tokio::test]
async fn pin_only_refresh_restores_the_released_startup_task() {
    let mut app = make_test_app().await;
    let owner = BackendId::new();
    let (session, _commands, _events) = overview_session_stub(owner, ThreadParamsMode::Embedded);
    let id = ThreadId::new();
    app.threads.overview.unused_startup_thread = Some((owner, id));
    app.remove_agents_overview_thread(id);
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));

    let thread = overview_thread(
        id,
        /*parent_thread_id*/ None,
        "Pinned launch task",
        ThreadStatus::Idle,
    );
    let request = Uuid::new_v4();
    app.agents_overview.active_refresh = Some((request, owner));
    app.apply_agents_overview_thread_refresh(
        &session,
        request,
        Ok(AgentsOverviewThreadRefresh {
            cleared_unread: Vec::new(),
            last_messages: HashMap::new(),
            threads: HashMap::from([(id, Some((thread, false, None)))]),
            recent_seed_complete: true,
            discovery: None,
            pinned_thread_ids: Some(OverviewPins::shared(vec![id])),
        }),
    );
    let titles = app
        .agents_overview
        .visible_thread_ids
        .iter()
        .map(|id| {
            app.threads.overview.threads[id]
                .as_ref()
                .unwrap()
                .preview
                .as_str()
        })
        .collect::<Vec<_>>();
    insta::assert_snapshot!(format!("{titles:?}"), @r#"["Pinned launch task"]"#);
}

#[tokio::test]
async fn refreshing_one_backends_pins_preserves_cross_backend_rank() {
    let mut app = make_test_app().await;
    let local = BackendId::new();
    let cloud = BackendId::new();
    let (client, _commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let session = AppServerSession::new(
        local,
        AppServerClient::Cloud(client),
        ThreadParamsMode::Cloud,
    );
    let local_pin = ThreadId::new();
    let cloud_pin = ThreadId::new();
    let mut previous = None;
    for (owner, pin) in [(local, local_pin), (cloud, cloud_pin), (local, local_pin)] {
        let request = Uuid::new_v4();
        app.agents_overview.active_refresh = Some((request, owner));
        app.apply_agents_overview_thread_refresh(
            &session,
            request,
            Ok(AgentsOverviewThreadRefresh {
                cleared_unread: Vec::new(),
                last_messages: HashMap::new(),
                threads: HashMap::new(),
                recent_seed_complete: true,
                discovery: None,
                pinned_thread_ids: Some(OverviewPins::shared(vec![pin])),
            }),
        );
        let ranks = app
            .agents_overview_view(Vec::new(), /*selected_thread_id*/ None)
            .pinned_thread_ranks;
        if owner == cloud {
            assert_eq!(ranks.len(), 2);
            previous = Some(ranks);
        } else if let Some(expected) = previous.as_ref() {
            assert_eq!(&ranks, expected);
        }
    }
}

#[tokio::test]
async fn overview_opens_a_search_only_task_on_the_search_backend() -> Result<()> {
    let mut app = make_test_app().await;
    let (client, _commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let mut displayed = AppServerSession::new(
        BackendId::new(),
        AppServerClient::Cloud(client),
        ThreadParamsMode::Cloud,
    );
    let source = BackendId::new();
    let [hit, collision] = std::array::from_fn(|_| ThreadId::new());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    app.bind_test_backend(displayed.backend_id());
    assert!(
        app.backend_registry
            .observe(displayed.backend_id(), collision)
    );

    let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Older task".into());
    let AppEvent::SearchAgentsOverview(search_id, _) = rx.try_recv()? else {
        panic!("expected an older-history search");
    };
    app.agents_overview.search_id = search_id;
    let row = |id| {
        overview_thread(
            id,
            /*parent_thread_id*/ None,
            "Older task",
            ThreadStatus::NotLoaded,
        )
    };
    let found = row(hit);
    app.apply_agents_overview_search_page(
        search_id,
        source,
        vec![(found.clone(), false), (row(collision), false)],
        Default::default(),
        /*ok*/ true,
    );
    assert_eq!(
        app.backend_registry.owner(collision),
        Some(displayed.backend_id())
    );
    assert!(!app.threads.overview.search_matches.contains_key(&collision));
    assert!(!app.threads.overview.threads.contains_key(&hit));

    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.select_agents_overview_thread(&mut tui, &mut displayed, hit)
        .await?;
    let AppEvent::ResumeBackendSession(target) = rx.try_recv()? else {
        panic!("expected the search-only task to resume");
    };
    assert_eq!(
        (
            target.backend_id,
            target.thread_id,
            target.path,
            target.cwd,
            target.history_mode
        ),
        (
            source,
            hit,
            found.path,
            Some(found.cwd.to_path_buf()),
            Some(found.history_mode)
        )
    );
    Ok(())
}

#[tokio::test]
async fn late_overview_page_only_refills_its_own_backend() {
    let mut app = make_test_app().await;
    let displayed = BackendId::new();
    let other = BackendId::new();
    let (client, _commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let session = AppServerSession::new(
        displayed,
        AppServerClient::Cloud(client),
        ThreadParamsMode::Cloud,
    );
    app.bind_test_backend(displayed);
    let id = ThreadId::new();
    assert!(app.backend_registry.observe(displayed, id));
    app.threads.overview.threads.insert(
        id,
        Some(overview_thread(
            id,
            /*parent_thread_id*/ None,
            "Removed",
            ThreadStatus::Idle,
        )),
    );
    app.remove_agents_overview_thread(id);

    // The displayed backend's next history page contains the restored task.
    for (owner, replacement) in [(other, ThreadId::new()), (displayed, id)] {
        let request_id = Uuid::new_v4();
        let mut discovery =
            crate::app::agents_overview_discovery::AgentsOverviewDiscovery::default();
        discovery.fresh_cloud_page_ids.push(replacement);
        let row = overview_thread(
            replacement,
            /*parent_thread_id*/ None,
            "Replacement",
            ThreadStatus::Idle,
        );
        app.agents_overview.active_refresh = Some((request_id, owner));
        app.apply_agents_overview_thread_refresh(
            &session,
            request_id,
            Ok(AgentsOverviewThreadRefresh {
                cleared_unread: Vec::new(),
                threads: HashMap::from([(replacement, Some((row, false, None)))]),
                last_messages: HashMap::new(),
                recent_seed_complete: true,
                discovery: Some(discovery),
                pinned_thread_ids: None,
            }),
        );
        assert_eq!(app.agents_overview.refill_count(other), 0);
        assert_eq!(
            app.agents_overview.refill_count(displayed),
            usize::from(owner != displayed)
        );
    }
}

#[tokio::test]
async fn queued_overview_page_survives_a_focus_change() -> Result<()> {
    let mut app = make_test_app().await;
    app.config.features.enable(Feature::TuiWorkspace)?;
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
    let owner = BackendId::new();
    let other = BackendId::new();
    let (client, _commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let session = AppServerSession::new(
        owner,
        AppServerClient::Cloud(client),
        ThreadParamsMode::Cloud,
    );
    app.backend_registry.connect(&session);
    app.bind_test_backend(owner);
    app.agents_overview.initialized.insert(owner);
    app.agents_overview
        .discovery
        .insert(owner, Default::default());
    app.agents_overview.active_refresh = Some((Uuid::new_v4(), other));
    app.open_agents_overview(&session);
    app.show_more_agents_overview(&session);

    app.bind_test_backend(other);
    app.agents_overview.active_refresh = None;
    app.handle_polled_backend_event(
        &session,
        crate::app_server_session::AppServerSessionEvent {
            backend_id: owner,
            event: AppServerEvent::CloudInventoryChanged(None),
        },
    )
    .await;
    // The dock stays visible, so the parked backend starts its queued page.
    let (page, page_owner) = app.agents_overview.active_refresh.unwrap();
    assert_eq!(page_owner, owner);

    app.bind_test_backend(owner);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.focus_workspace_composer(&mut tui);
    app.drain_agents_overview_refresh_queue();
    assert_eq!(app.agents_overview.active_refresh, Some((page, owner)));
    assert_eq!(
        app.agents_overview.pending_refresh_backends.front(),
        Some(&owner)
    );
    assert!(app.agents_overview.refresh_show_more);
    assert!(!app.agents_overview.active_refresh_recent);
    assert!(app.agents_overview.refresh_recent_backends.contains(&owner));
    app.agents_overview.refresh_task.take().unwrap().abort();
    app.agents_overview.show_more_backends.insert(owner);
    app.agents_overview.refill_by_backend.insert(owner, 1);
    app.apply_agents_overview_thread_refresh(&session, page, Err("temporary page failure".into()));
    let (recent, recent_owner) = app.agents_overview.active_refresh.unwrap();
    assert_eq!(recent_owner, owner);
    assert!(app.agents_overview.active_refresh_recent);
    assert!(app.agents_overview.show_more_backends.contains(&owner));
    let id = ThreadId::new();
    for (method, archived) in [("thread/archived", true), ("thread/unarchived", false)] {
        let lifecycle = serde_json::from_value(
            serde_json::json!({"method": method, "params": {"threadId": id.to_string()}}),
        )
        .unwrap();
        app.handle_app_server_event(
            &session,
            AppServerEvent::CloudInventoryChanged(Some(Box::new(lifecycle))),
        )
        .await;
        assert_eq!(app.threads.overview.removed_threads.contains(&id), archived);
    }
    app.poll_cloud_inventory(&session, /*attached*/ true);
    assert_eq!(app.agents_overview.active_refresh, Some((recent, owner)));
    assert!(app.agents_overview.cloud_inventory_dirty.contains(&owner));
    app.cancel_agents_overview_refresh(owner);
    Ok(())
}

#[tokio::test]
async fn cloud_inventory_polls_when_visible_and_detached() {
    let mut app = make_test_app().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let owner = BackendId::new();
    let (session, _commands, _events) = overview_session_stub(owner, ThreadParamsMode::Cloud);
    app.backend_registry.connect(&session);
    app.bind_test_backend(BackendId::new());
    app.agents_overview.initialized.insert(owner);
    app.poll_cloud_inventory(&session, /*attached*/ false);
    assert!(app.agents_overview.active_refresh.is_none());

    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    app.poll_cloud_inventory(&session, /*attached*/ true);
    assert!(app.agents_overview.active_refresh.is_none());

    // A failed initial list must recover even on a quiet, attached connection.
    app.agents_overview
        .pins_by_backend
        .entry(owner)
        .or_default();
    app.poll_cloud_inventory(&session, /*attached*/ true);
    assert!(app.agents_overview.active_refresh_recent);
    app.cancel_agents_overview_refresh(owner);
    app.agents_overview.refresh_recent_backends.clear();
    app.agents_overview.pins_by_backend.clear();
    app.poll_cloud_inventory(&session, /*attached*/ false);
    assert!(app.agents_overview.active_refresh_recent);
    app.agents_overview.view_state.lock().unwrap().has_more = true;
    app.chat_widget.handle_key_event(KeyCode::Down.into());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::ShowMoreAgentsOverview))
    );
    app.cancel_agents_overview_refresh(owner);
}

#[tokio::test]
async fn overview_keeps_rows_and_routes_actions_to_the_owner() -> Result<()> {
    let mut app = make_test_app().await;
    crate::app::test_support::use_modal_agents_overview(&mut app);
    let (mut displayed, mut commands, _events) =
        overview_session_stub(BackendId::new(), ThreadParamsMode::Cloud);
    let remote_owner = BackendId::new();
    let [local_id, remote_id, colliding_id] = std::array::from_fn(|_| ThreadId::new());
    let [local, mut remote, colliding] = [
        (local_id, "Local task"),
        (remote_id, "Remote task"),
        (colliding_id, "Colliding task"),
    ]
    .map(|(id, name)| {
        overview_thread(id, /*parent_thread_id*/ None, name, ThreadStatus::Idle)
    });
    remote.source = codex_app_server_protocol::SessionSource::Custom("codex-cloud-agent".into());
    remote.originator = Some("codex_cloud".into());
    app.backend_registry =
        crate::app::backend_registry::BackendRegistry::new([remote_owner].into());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    app.bind_test_backend(displayed.backend_id());
    app.backend_registry.connect(&displayed);
    let local_reads = HashMap::from([(local_id, Some((local, false, None))), (remote_id, None)]);
    let remote_reads = HashMap::from([
        (remote_id, Some((remote.clone(), false, None))),
        (colliding_id, Some((colliding, false, None))),
    ]);
    let name_updated = |id: ThreadId, thread_name| {
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ThreadNameUpdated(
            ThreadNameUpdatedNotification {
                thread_id: id.to_string(),
                thread_name,
            },
        )))
    };
    for (owner, reads, pins) in [
        (displayed.backend_id(), local_reads, OverviewPins::default()),
        (remote_owner, remote_reads, OverviewPins::shared(Vec::new())),
    ] {
        let request_id = Uuid::new_v4();
        app.agents_overview.active_refresh = Some((request_id, owner));
        if owner == remote_owner {
            let event = name_updated(colliding_id, Some("Name from the displayed backend".into()));
            app.handle_app_server_event(&displayed, event).await;
            app.open_agents_overview(&displayed);
        }
        app.apply_agents_overview_thread_refresh(
            &displayed,
            request_id,
            Ok(AgentsOverviewThreadRefresh {
                cleared_unread: Vec::new(),
                threads: reads,
                last_messages: HashMap::new(),
                recent_seed_complete: owner == remote_owner,
                discovery: (owner == remote_owner).then(Default::default),
                pinned_thread_ids: Some(pins),
            }),
        );
        if owner == displayed.backend_id() {
            assert_eq!(app.backend_registry.owner(remote_id), None);
            assert_eq!(
                app.agents_overview
                    .pins_by_backend
                    .get(&displayed.backend_id())
                    .map(|pins| &pins.shared),
                Some(&SharedPins::Unknown)
            );
        }
    }
    assert_eq!(
        app.agents_overview.active_refresh.map(|(_, owner)| owner),
        Some(displayed.backend_id())
    );
    app.agents_overview.refresh_task.take().unwrap().abort();
    app.agents_overview.active_refresh = None;
    assert_eq!(
        app.agents_overview.pins_by_backend[&remote_owner].shared,
        SharedPins::Listed(Vec::new())
    );
    assert!(!app.agents_overview.view_state.lock().unwrap().has_more);
    assert_eq!(app.threads.overview.threads.len(), 2);
    assert_eq!(app.backend_registry.owner(remote_id), Some(remote_owner));
    assert_eq!(
        app.backend_registry.owner(colliding_id),
        Some(displayed.backend_id())
    );
    assert!(!app.threads.overview.threads.contains_key(&colliding_id));

    app.handle_app_server_event(&displayed, name_updated(remote_id, /*thread_name*/ None))
        .await;
    assert_eq!(
        app.threads.overview.threads[&remote_id].as_ref(),
        Some(&remote)
    );

    app.bind_thread_view(Some(ThreadId::new()));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    for (owner, thread_id) in [
        (remote_owner, remote_id),
        (displayed.backend_id(), local_id),
    ] {
        let result = tokio::select! {
            result = app.select_agents_overview_thread(&mut tui, &mut displayed, thread_id) => result?,
            _ = commands.recv() => panic!("selecting a listed task must resume before reading it"),
        };
        assert!(matches!(result, AppRunControl::Continue));
        assert!(matches!(
            rx.try_recv()?,
            AppEvent::ResumeBackendSession(target)
                if target.backend_id == owner && target.thread_id == thread_id
        ));
    }
    assert!(commands.try_recv().is_err());
    assert!(app.threads.overview.threads.contains_key(&local_id));
    let mut view = app.agents_overview_view(vec![remote.clone()], Some(remote_id));
    view.handle_key_event(KeyCode::Char('n').into());
    let new_session = std::iter::from_fn(|| rx.try_recv().ok())
        .find(|event| matches!(event, AppEvent::NewAgentsOverviewSession { .. }))
        .expect("selected foreign row emitted a new-session action");
    // A refresh replaces the visible row before its action reaches dispatch.
    app.agents_overview.visible_thread_ids = vec![local_id];
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    app.handle_event(&mut tui, &mut displayed, new_session)
        .await?;
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 72);
    let feedback = [
        "Unable to complete action",
        "Open this task before using that action.",
        "Return to command center",
    ]
    .into_iter()
    .filter(|line| rendered.contains(line))
    .collect::<Vec<_>>()
    .join("\n");
    insta::assert_snapshot!(feedback, @"
    Unable to complete action
    Open this task before using that action.
    Return to command center
    ");

    // The stale-dispatch check replaced the map, not the one-row Remote view.
    app.agents_overview.visible_thread_ids = vec![remote_id];

    // Pinning works on the selected Cloud row without opening it.
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let (cloud, mut cloud_commands, _events) =
        overview_session_stub(remote_owner, ThreadParamsMode::Cloud);
    app.backend_registry.connect(&cloud);
    app.repaint_agents_overview();
    // The aborted initial refresh left detail reads queued. This refresh is pins only.
    app.threads.overview.refresh_thread_ids.clear();
    // A device-only key queued before shared support arrived must not become a Cloud write.
    let signed_in = async |_| true;
    let device = PinTarget::Device;
    app.toggle_agents_overview_pin(remote_id, /*pinned*/ true, device, signed_in);
    assert_eq!(app.agents_overview.pending_pin_change, None);
    // No saved login on this channel. Neither a write nor a refresh may reach Cloud.
    app.chat_widget.handle_key_event(KeyCode::Char('p').into());
    app.handle_event(&mut tui, &mut displayed, rx.try_recv()?)
        .await?;
    let denied = rx.recv().await.unwrap();
    app.handle_event(&mut tui, &mut displayed, denied).await?;
    assert_eq!(app.agents_overview.active_refresh, None);
    assert!(cloud_commands.try_recv().is_err());
    app.chat_widget.handle_key_event(KeyCode::Enter.into());
    let rows = &mut app.threads.overview;
    rows.threads.remove(&remote_id);
    rows.search_matches.insert(remote_id, remote.clone());
    app.backend_event_generations
        .insert(remote_owner, Uuid::new_v4());
    let mut pinned_row = String::new();
    for pinned in [true, false, true, false] {
        assert_eq!(app.overview_selected_thread_id(), Some(remote_id));
        app.chat_widget.handle_key_event(KeyCode::Char('p').into());
        let action = rx.try_recv()?;
        let target = PinTarget::Shared;
        assert!(
            matches!(action, AppEvent::ToggleAgentsOverviewPin { thread_id, pinned: value, target: scope }
            if thread_id == remote_id && value == pinned && scope == target)
        );
        app.toggle_agents_overview_pin(remote_id, pinned, target, signed_in);
        let rows = &app.threads.overview;
        assert_eq!(rows.threads[&remote_id].as_ref(), Some(&remote));
        let command = cloud_commands.recv().await.unwrap();
        let section = codex_state::PINNED_THREAD_SECTION_ID;
        assert!(
            matches!(command.operation, codex_app_server_client::CloudOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::ThreadSectionMove { params, .. }
                if params.thread_id == remote.id && params.section_id.as_deref() == pinned.then_some(section)))
        );
        if !app.reconnect.offline {
            app.app_server_target = AppServerTarget::Cloud;
            assert!(app.begin_reconnect());
            assert!(app.agents_overview.view().connection_notice.is_some());
            assert!(app.agents_overview.pending_pin_change.is_some());
            app.rotate_event_receiver(&mut rx);
        }
        let moved = serde_json::json!({});
        command.response.send(Ok(Ok(moved))).unwrap();
        let event = app.saved_openings.next_event(&mut rx).await.unwrap();
        let completed = app.accept_backend_completion(event).unwrap();
        app.handle_event(&mut tui, &mut displayed, completed)
            .await?;
        let list = cloud_commands.recv().await.unwrap();
        assert!(
            matches!(list.operation, codex_app_server_client::CloudOperation::Request(request)
            if matches!(request.as_ref(), ClientRequest::ThreadList { params, .. }
                if params.section_id.as_ref().and_then(Option::as_deref) == Some(section)))
        );
        let response = serde_json::json!({"data": pinned.then_some(&remote).as_slice()});
        let reply = if pinned && pinned_row.is_empty() {
            Err(std::io::ErrorKind::TimedOut.into())
        } else {
            Ok(Ok(response))
        };
        list.response.send(reply).unwrap();
        finish_overview_refresh(&mut app, &displayed, &mut rx).await;
        let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 88);
        let mut lines = rendered.lines().map(str::trim);
        let group = lines.find(|line| line.starts_with("Pinned"));
        assert_eq!(group.is_some(), pinned);
        if let Some(group) = group {
            pinned_row = format!("{group}\n{}", lines.next().unwrap());
        }
    }
    insta::assert_snapshot!(pinned_row, @"
    Pinned  1
    › ○ ☁️  Remote task                                                  Ready    2m ago
    ");
    Ok(())
}

#[tokio::test]
async fn overview_show_more_schedules_both_backends() {
    let mut app = make_test_app().await;
    let [
        (first, _first_commands, _first_events),
        (second, _second_commands, _second_events),
    ] = [(); 2].map(|()| overview_session_stub(BackendId::new(), ThreadParamsMode::Cloud));
    for session in [&first, &second] {
        let owner = session.backend_id();
        app.backend_registry.connect(session);
        app.agents_overview.initialized.insert(owner);
        app.agents_overview
            .discovery
            .insert(owner, Default::default());
    }
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));

    app.show_more_agents_overview(&first);

    assert!(app.agents_overview.active_refresh.is_some());
    assert_eq!(app.agents_overview.pending_refresh_backends.len(), 1);
    assert_eq!(app.agents_overview.show_more_backends.len(), 1);
    let owner = app.agents_overview.active_refresh.unwrap().1;
    let original_request = app.agents_overview.active_refresh;
    let removed = ThreadId::new();
    app.backend_registry.observe(owner, removed);
    app.threads.overview.removed_threads.insert(removed);
    app.agents_overview
        .active_refresh_thread_ids
        .insert(removed);
    let (active, waiting) = if first.backend_id() == owner {
        (&first, &second)
    } else {
        (&second, &first)
    };
    // A pin on the waiting backend preserves the active read. A pin on the active
    // backend restarts its read without requeueing an already removed thread.
    for displayed in [waiting, active] {
        let pin = Uuid::new_v4();
        app.agents_overview.pending_pin_change = Some((pin, displayed.backend_id()));
        app.complete_agents_overview_pin(
            displayed,
            displayed.backend_id(),
            pin,
            ThreadId::new(),
            /*pinned*/ true,
            Ok(PinTarget::Shared),
        );
        let overview = &app.agents_overview;
        if displayed.backend_id() != owner {
            assert_eq!(overview.active_refresh, original_request);
        } else {
            assert_ne!(overview.active_refresh, original_request);
            assert!(!overview.active_refresh_thread_ids.contains(&removed));
        }
        assert!(!app.threads.overview.refresh_thread_ids.contains(&removed));
        assert!(overview.refresh_show_more);
        let waiting = &overview.show_more_backends;
        assert_eq!(waiting.len(), 1);
        let queued = &overview.pending_refresh_backends;
        assert!(waiting.iter().all(|id| queued.contains(id)));
    }
}

#[tokio::test]
async fn overview_hides_show_more_when_only_paginated_backend_disconnects() {
    let mut app = make_test_app().await;
    let (client, _commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let session = AppServerSession::new(
        BackendId::new(),
        AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Cloud,
    );
    let owner = session.backend_id();
    app.backend_registry.connect(&session);
    app.agents_overview
        .discovery
        .insert(owner, Default::default());
    app.agents_overview.view_state.lock().unwrap().has_more = true;

    app.backend_registry.disconnect(owner);
    app.cancel_agents_overview_refresh(owner);
    app.reconnect.offline = true;
    app.open_agents_overview(&session);

    assert!(app.backend_registry.request_handle(owner).is_none());
    assert!(!app.agents_overview.has_more(&app.backend_registry));
    assert!(!app.agents_overview.view_state.lock().unwrap().has_more);
    app.show_more_agents_overview(&session);
    assert!(app.agents_overview.active_refresh.is_none());
}

#[tokio::test]
async fn overview_right_opens_current_or_highlighted_task() {
    let mut app = make_test_app().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let current = ThreadId::new();
    let other = ThreadId::new();
    app.bind_task_root(current);
    let threads = vec![
        overview_thread(
            current,
            /*parent_thread_id*/ None,
            "Current",
            ThreadStatus::Idle,
        ),
        overview_thread(
            other,
            /*parent_thread_id*/ None,
            "Other",
            ThreadStatus::Idle,
        ),
    ];

    let view = app.agents_overview_view(threads.clone(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    app.chat_widget.handle_key_event(KeyCode::Right.into());
    assert!(
        matches!(rx.try_recv(), Ok(AppEvent::SelectAgentsOverviewThread { thread_id }) if thread_id == current)
    );
    assert!(!app.chat_widget.no_modal_or_popup_active());

    let mut view = app.agents_overview_view(threads, /*selected_thread_id*/ None);
    view.handle_key_event(KeyCode::Down.into());
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    app.chat_widget.handle_key_event(KeyCode::Right.into());
    assert!(
        matches!(rx.try_recv(), Ok(AppEvent::SelectAgentsOverviewThread { thread_id }) if thread_id == other)
    );
    assert!(!app.chat_widget.no_modal_or_popup_active());
}

fn assert_docked_vim_open_guard(app: &mut App, view: &mut AgentsOverviewView) {
    use crossterm::event::KeyEventKind;

    view.dock_id = Some(Uuid::new_v4());
    let key = KeyCode::Char('l');
    crate::app::conversation_workspace::dispatch_docked_key(
        view,
        &mut app.chat_widget,
        key.into(),
        /*activation*/ None,
    );
    let held = KeyEvent::new_with_kind(key, KeyModifiers::NONE, KeyEventKind::Repeat);
    assert!(app.chat_widget.consume_view_transition_key_event(held));
    let other = KeyCode::Char('a').into();
    assert!(!app.chat_widget.consume_view_transition_key_event(other));
}

fn single_task_overview(app: &App, id: ThreadId) -> AgentsOverviewView {
    let task = overview_thread(
        id,
        /*parent_thread_id*/ None,
        "Task",
        ThreadStatus::Idle,
    );
    app.agents_overview_view(vec![task], Some(id))
}

#[tokio::test]
async fn overview_vim_l_opens_highlighted_task() {
    for vim in [false, true] {
        let mut app = make_test_app().await;
        if vim {
            app.chat_widget.toggle_vim_mode_and_notify();
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        let thread_id = ThreadId::new();
        let view = single_task_overview(&app, thread_id);
        app.chat_widget.show_bottom_pane_view(Box::new(view));
        if vim {
            app.chat_widget.handle_key_event(KeyCode::Char('?').into());
            let help = render_bottom_popup(&app.chat_widget, /*width*/ 96);
            let shortcuts = help
                .lines()
                .filter(|line| line.contains("Open") || line.contains("Hide"))
                .collect::<Vec<_>>()
                .join("\n");
            insta::assert_snapshot!("overview_vim_open_hint", shortcuts);
            app.chat_widget.handle_key_event(KeyCode::Char('?').into());
        }
        app.chat_widget.handle_key_event(KeyCode::Char('l').into());
        if vim {
            assert!(
                matches!(rx.try_recv(), Ok(AppEvent::GuardAgentsTaskKey(key)) if key == crate::key_hint::plain(KeyCode::Char('l')))
            );
            assert!(
                matches!(rx.try_recv(), Ok(AppEvent::SelectAgentsOverviewThread { thread_id: selected }) if selected == thread_id)
            );
        } else {
            assert!(rx.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn overview_hide_preserves_vim_navigation_and_explicit_bindings() {
    for (vim, hide, rename, pressed, expected) in [
        (true, None, None, 'h', true),
        (true, None, None, 'H', false),
        (false, None, None, 'h', true),
        (true, Some("h"), None, 'h', true),
        (true, Some("l"), None, 'l', true),
        (true, None, Some("shift-h"), 'h', true),
        (true, None, Some("shift-h r"), 'H', false),
    ] {
        let mut app = make_test_app().await;
        if vim {
            app.chat_widget.toggle_vim_mode_and_notify();
        }
        let config = &mut app.local_settings.tui.keymap;
        config.agents.hide = hide.map(|key| KeybindingsSpec::One(KeybindingSpec(key.into())));
        config.agents.rename = rename.map(|key| KeybindingsSpec::One(KeybindingSpec(key.into())));
        app.keymap = crate::keymap::RuntimeKeymap::from_config(config).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        let thread_id = ThreadId::new();
        let mut view = single_task_overview(&app, thread_id);
        view.handle_key_event(KeyEvent::new_with_kind(
            KeyCode::Char(pressed),
            KeyModifiers::NONE,
            crossterm::event::KeyEventKind::Repeat,
        ));
        assert_eq!(
            matches!(rx.try_recv(), Ok(AppEvent::HideAgentsOverviewThread { thread_id: hidden }) if hidden == thread_id),
            !vim && expected
        );
        for _ in 0..2 {
            view.handle_key_event(KeyCode::Char(pressed).into());
            assert_eq!(
                matches!(rx.try_recv(), Ok(AppEvent::HideAgentsOverviewThread { thread_id: hidden }) if hidden == thread_id),
                expected
            );
        }
    }
}

#[tokio::test]
async fn overview_vim_l_preserves_rename_and_offline_state() {
    let mut app = make_test_app().await;
    app.chat_widget.toggle_vim_mode_and_notify();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let mut view = single_task_overview(&app, ThreadId::new());
    view.handle_key_event(KeyCode::Char('r').into());
    view.handle_key_event(KeyCode::Char('l').into());
    assert_eq!(app.agents_overview.view().input.text(), "Taskl");
    view.handle_key_event(KeyCode::Esc.into());
    view.handle_key_event(KeyCode::Esc.into());
    app.agents_overview.view().connection_notice = Some("Offline");
    view.handle_key_event(KeyCode::Char('l').into());
    assert!(rx.try_recv().is_err());

    app.agents_overview.view().connection_notice = None;
    assert_docked_vim_open_guard(&mut app, &mut view);
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::SelectAgentsOverviewThread { .. })
    ));
}

#[tokio::test]
async fn overview_vim_l_respects_list_and_vim_remaps() {
    for remap in [
        "[list]\nmove_right = 'f6'",
        "[vim_normal]\nmove_right = 'right'",
    ] {
        let mut app = make_test_app().await;
        app.chat_widget.toggle_vim_mode_and_notify();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        let config = toml::from_str(remap).unwrap();
        app.keymap = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
        let mut view = single_task_overview(&app, ThreadId::new());
        view.handle_key_event(KeyCode::Char('l').into());
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn overview_right_preserves_editors_and_offline_state() {
    let mut app = make_test_app().await;
    app.config.disable_paste_burst = true;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let thread_id = ThreadId::new();
    let mut view = app.agents_overview_view(
        vec![overview_thread(
            thread_id,
            /*parent_thread_id*/ None,
            "Task",
            ThreadStatus::Idle,
        )],
        Some(thread_id),
    );
    view.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    view.handle_key_event(KeyCode::Right.into());
    assert!(
        app.agents_overview
            .view_state
            .lock()
            .unwrap()
            .rename_target
            .is_some()
    );
    view.handle_key_event(KeyCode::Esc.into());
    app.agents_overview
        .view_state
        .lock()
        .unwrap()
        .connection_notice = Some("Offline");
    view.handle_key_event(KeyCode::Right.into());
    view.handle_key_event(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    view.on_ctrl_c();
    view.handle_key_event(KeyCode::Right.into());
    assert!(!view.is_complete());
    assert!(rx.try_recv().is_err());
}

pub(in crate::app) fn overview_thread(
    thread_id: ThreadId,
    parent_thread_id: Option<ThreadId>,
    name: &str,
    status: ThreadStatus,
) -> Thread {
    Thread {
        originator: None,
        environments: None,
        id: thread_id.to_string(),
        extra: None,
        project_id: None,
        daybreak_enabled: None,
        daybreak_program_propagation_enrolled: None,
        session_id: parent_thread_id.unwrap_or(thread_id).to_string(),
        forked_from_id: None,
        attached_to_thread_id: None,
        parent_thread_id: None,
        preview: name.to_string(),
        ephemeral: false,
        section: None,
        section_entered_at: None,
        history_mode: Default::default(),
        model_provider: "openai".to_string(),
        model: None,
        reasoning_effort: None,
        created_at: *OVERVIEW_TIMESTAMP,
        updated_at: *OVERVIEW_TIMESTAMP,
        recency_at: Some(*OVERVIEW_TIMESTAMP),
        status,
        path: None,
        cwd: test_path_buf("/tmp/project").abs().into(),
        cli_version: "0.0.0".to_string(),
        source: parent_thread_id.map_or(SessionSource::Cli, |parent_thread_id| {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth: 1,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
            })
        }),
        can_accept_direct_input: Some(parent_thread_id.is_none()),
        thread_source: None,
        agent_nickname: None,
        agent_role: None,
        git_info: None,
        name: Some(name.to_string()),
        turns: Vec::new(),
    }
}

#[tokio::test]
async fn shared_overview_keeps_rows_and_replays_changes_over_stale_reads() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let [retained, archived, deleted, created] = std::array::from_fn(|_| ThreadId::new());
    let [
        mut retained_thread,
        archived_thread,
        deleted_thread,
        created_thread,
    ] = [
        (retained, "Old name"),
        (archived, "Archived"),
        (deleted, "Deleted"),
        (created, "Created in another client"),
    ]
    .map(|(id, name)| {
        overview_thread(id, /*parent_thread_id*/ None, name, ThreadStatus::Idle)
    });
    let request_id = Uuid::new_v4();
    app.agents_overview.active_refresh = Some((request_id, app_server.backend_id()));
    // The seed is still in flight and the command center has never been opened.
    for notification in [
        ServerNotification::ThreadNameUpdated(ThreadNameUpdatedNotification {
            thread_id: retained.to_string(),
            thread_name: Some("New name".to_string()),
        }),
        ServerNotification::ThreadClosed(ThreadClosedNotification {
            thread_id: retained.to_string(),
        }),
        ServerNotification::ThreadArchived(ThreadArchivedNotification {
            thread_id: archived.to_string(),
        }),
        ServerNotification::ThreadDeleted(ThreadDeletedNotification {
            thread_id: deleted.to_string(),
        }),
    ] {
        app.handle_app_server_event(
            &app_server,
            AppServerEvent::ServerNotification(Box::new(notification)),
        )
        .await;
    }
    // Tool responses can arrive without thread/started or after newer updates/removals.
    for thread in [
        retained_thread.clone(),
        created_thread.clone(),
        archived_thread.clone(),
        deleted_thread.clone(),
    ] {
        let (registered, registration) = tokio::sync::oneshot::channel();
        Box::pin(app.handle_event(
            &mut tui,
            &mut app_server,
            AppEvent::DynamicToolThreadStarted {
                backend_id: None,
                thread,
                task_tools_available: false,
                registered,
            },
        ))
        .await?;
        registration.await?;
    }
    assert_eq!(
        app.threads.overview.threads,
        HashMap::from([
            (retained, Some(retained_thread.clone())),
            (created, Some(created_thread.clone())),
        ])
    );
    // A successful read supersedes registration; queued notifications supersede the read.
    retained_thread.preview = "Fresh preview from the read".to_string();
    let mut discovery = crate::app::agents_overview_discovery::AgentsOverviewDiscovery::default();
    discovery.fresh_cloud_page_ids = vec![archived, deleted];
    app.agents_overview.active_refresh_recent = true;
    app.apply_agents_overview_thread_refresh(
        &app_server,
        request_id,
        Ok(AgentsOverviewThreadRefresh {
            cleared_unread: Vec::new(),
            last_messages: HashMap::new(),
            threads: HashMap::from([
                (retained, Some((retained_thread.clone(), false, None))),
                (archived, Some((archived_thread, false, None))),
                (deleted, Some((deleted_thread, false, None))),
            ]),
            recent_seed_complete: true,
            discovery: Some(discovery),
            pinned_thread_ids: None,
        }),
    );
    retained_thread.name = Some("New name".to_string());
    retained_thread.status = ThreadStatus::NotLoaded;
    let expected = HashMap::from([
        (retained, Some(retained_thread.clone())),
        (created, Some(created_thread)),
    ]);
    assert_eq!(app.threads.overview.threads, expected);
    assert_eq!(app.agents_overview.refill_count(app_server.backend_id()), 0);

    let request_id = Uuid::new_v4();
    app.agents_overview.active_refresh = Some((request_id, app_server.backend_id()));
    let follow_up = ServerNotification::ItemCompleted(
        codex_app_server_protocol::ItemCompletedNotification::new(
            retained.to_string(),
            "turn".into(),
            ThreadItemPayload::UserMessage {
                id: "prompt".into(),
                client_id: None,
                content: vec![codex_app_server_protocol::UserInput::Text {
                    text: "Current request".into(),
                    text_elements: Vec::new(),
                }],
            },
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        ),
    );
    app.track_agents_overview_notification(&follow_up);
    app.apply_agents_overview_thread_refresh(
        &app_server,
        request_id,
        Ok(AgentsOverviewThreadRefresh {
            cleared_unread: Vec::new(),
            last_messages: HashMap::new(),
            threads: HashMap::from([
                (retained, Some((retained_thread, false, None))),
                (created, None),
            ]),
            recent_seed_complete: true,
            discovery: None,
            pinned_thread_ids: None,
        }),
    );
    assert_eq!(app.threads.overview.threads, expected);
    assert_eq!(
        app.threads.overview.activity[&retained]
            .latest_prompt
            .as_deref(),
        Some("Current request")
    );

    let request_id = Uuid::new_v4();
    app.agents_overview.active_refresh = Some((request_id, app_server.backend_id()));
    app.apply_agents_overview_thread_refresh(
        &app_server,
        request_id,
        Err("temporarily unavailable".to_string()),
    );
    assert_eq!(app.threads.overview.threads, expected);

    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let stale_messages = HashMap::from([(retained, "Removed answer".into())]);
    for event in [
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ThreadReverted(
            codex_app_server_protocol::ThreadRevertedNotification {
                thread_id: retained.to_string(),
            },
        ))),
        AppServerEvent::Lagged { skipped: 1 },
    ] {
        let old_request = Uuid::new_v4();
        app.agents_overview.active_refresh = Some((old_request, app_server.backend_id()));
        app.threads.overview.activity.entry(retained).or_default();
        app.threads.overview.last_messages = stale_messages.clone();
        app.handle_app_server_event(&app_server, event).await;
        assert!(!app.threads.overview.activity.contains_key(&retained));
        assert!(app.threads.overview.last_messages.is_empty());
        // Fresh activity must survive an older read arriving after invalidation.
        app.track_agents_overview_notification(&reasoning_delta(
            retained,
            "new-reasoning",
            "**Checking the revised task**",
        ));
        app.track_agents_overview_notification(&follow_up);
        let current_request = app.agents_overview.active_refresh.unwrap().0;
        for (request_id, last_messages) in [
            (old_request, stale_messages.clone()),
            (current_request, HashMap::new()),
        ] {
            app.apply_agents_overview_thread_refresh(
                &app_server,
                request_id,
                Ok(AgentsOverviewThreadRefresh {
                    cleared_unread: Vec::new(),
                    threads: HashMap::new(),
                    last_messages,
                    recent_seed_complete: true,
                    discovery: None,
                    pinned_thread_ids: None,
                }),
            );
            assert!(app.threads.overview.last_messages.is_empty());
        }
        assert!(app.threads.overview.activity.contains_key(&retained));
        assert_eq!(
            app.threads.overview.activity[&retained]
                .latest_prompt
                .as_deref(),
            Some("Current request")
        );
        assert!(app.agents_overview.active_refresh.is_none());
    }

    // Archive a retained task while its metadata refresh is in flight, then lose events.
    app.backend_registry.connect(&app_server);
    app.refresh_agents_overview_threads(&app_server);
    let interrupted_request = app.agents_overview.active_refresh.unwrap().0;
    app.handle_app_server_event(
        &app_server,
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ThreadArchived(
            ThreadArchivedNotification {
                thread_id: retained.to_string(),
            },
        ))),
    )
    .await;
    assert_eq!(
        app.agents_overview.active_refresh.map(|(id, _)| id),
        Some(interrupted_request)
    );
    assert!(app.threads.overview.removed_threads.contains(&retained));
    assert!(
        app.agents_overview
            .active_refresh_thread_ids
            .contains(&retained)
    );

    app.handle_app_server_event(&app_server, AppServerEvent::Lagged { skipped: 1 })
        .await;
    let restarted_request = app
        .agents_overview
        .active_refresh
        .expect("lag starts a replacement refresh")
        .0;
    assert_ne!(restarted_request, interrupted_request);
    // Check the replacement read targets before applying any results.
    assert_eq!(
        app.agents_overview.active_refresh_thread_ids,
        HashSet::from([created])
    );
    finish_overview_refresh(&mut app, &app_server, &mut events).await;
    assert!(!app.threads.overview.threads.contains_key(&retained));
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_overview_seeds_once_and_retains_locally_resumed_history() -> Result<()> {
    let mut app = make_test_app().await;
    crate::app::test_support::use_modal_agents_overview(&mut app);
    trust_fixture_folders(&mut app);
    let mut ids = Vec::new();
    for day in 1..=12 {
        let source = match day {
            3 => codex_protocol::protocol::SessionSource::Custom("atlas".to_string()),
            4 => codex_protocol::protocol::SessionSource::Custom("chatgpt".to_string()),
            5 => codex_protocol::protocol::SessionSource::Exec,
            6 => codex_protocol::protocol::SessionSource::Mcp,
            _ => codex_protocol::protocol::SessionSource::Cli,
        };
        ids.push(ThreadId::from_string(
            &app_test_support::create_fake_rollout_with_source(
                &app.config.codex_home,
                &format!("2025-01-{day:02}T12-00-00"),
                &format!("2025-01-{day:02}T12:00:00Z"),
                &format!("Task {day}"),
                Some(if day == 10 {
                    "other-provider"
                } else {
                    &app.config.model_provider_id
                }),
                /*git_info*/ None,
                source,
            )
            .expect("materialize historical session"),
        )?);
    }
    let message_path = app_test_support::rollout_path(
        &app.config.codex_home,
        "2025-01-11T12-00-00",
        &ids[10].to_string(),
    );
    let mut history = std::fs::read_to_string(&message_path)?;
    history.push_str(
        &serde_json::json!({
            "timestamp": "2025-01-11T12:00:01Z",
            "type": "event_msg",
            "payload": { "type": "agent_message", "message": "Found the regression in the parser." }
        })
        .to_string(),
    );
    history.push('\n');
    std::fs::write(message_path, history)?;
    let config = app.config.clone();
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(&config)).await?;
    for thread_id in [ids[0], ids[11]] {
        app_server
            .resume_thread(
                &app.local_settings,
                config.clone(),
                thread_id,
                crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
            )
            .await?;
    }
    // A newer rollout missing from the index must not trigger a startup filesystem scan.
    app_test_support::create_fake_rollout_with_source(
        &app.config.codex_home,
        "2025-01-13T12-00-00",
        "2025-01-13T12:00:00Z",
        "Unindexed task",
        Some(&app.config.model_provider_id),
        /*git_info*/ None,
        codex_protocol::protocol::SessionSource::Cli,
    )
    .expect("materialize unindexed session");
    app.app_server_target = AppServerTarget::LocalDaemon {
        allow_embedded_fallback: true,
        endpoint: crate::RemoteAppServerEndpoint::UnixSocket {
            socket_path: test_path_buf("/tmp/unused.sock").abs(),
        },
    };
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(event_tx);
    app.backend_registry.connect(&app_server);
    app_server.start_thread(&config).await?;
    app.refresh_agents_overview_threads(&app_server);
    finish_overview_refresh(&mut app, &app_server, &mut event_rx).await;
    let recent_ids: HashSet<_> = ids[2..].iter().copied().collect();
    let mut expected = recent_ids.clone();
    expected.insert(ids[0]);
    let retained: HashSet<_> = app.threads.overview.threads.keys().copied().collect();
    assert_eq!(retained, expected);
    assert!(app.threads.overview.last_messages.is_empty());
    let thread = app.threads.overview.threads[&ids[10]].as_ref().unwrap();
    assert_eq!(thread.status, ThreadStatus::NotLoaded);

    let created = app_server.start_thread(&config).await?.session.thread_id;
    // Closing the view must not cancel a metadata refresh or forget unloaded entries.
    app.bind_task_root(ids[0]);
    app.open_agents_overview(&app_server);
    let visible: HashSet<_> = app
        .agents_overview
        .visible_thread_ids
        .iter()
        .copied()
        .collect();
    assert_eq!(visible, expected);
    app.agents_overview.view_state.lock().unwrap().completion =
        Some(crate::bottom_pane::ViewCompletion::Accepted);
    app.chat_widget.pre_draw_tick();
    finish_overview_refresh(&mut app, &app_server, &mut event_rx).await;
    let retained: HashSet<_> = app.threads.overview.threads.keys().copied().collect();
    assert_eq!(retained, expected);

    // Neither initial discovery nor another window's start notification retains its blank.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = app_server.next_event().await.expect("server notification");
            let is_created = matches!(&event.event, AppServerEvent::ServerNotification(notification)
                if matches!(notification.as_ref(), ServerNotification::ThreadStarted(started) if started.thread.id == created.to_string()));
            app.handle_backend_event(&app_server, event).await;
            if is_created { break; }
        }
    }).await.expect("creation notification received");
    let retained: HashSet<_> = app.threads.overview.threads.keys().copied().collect();
    assert_eq!(retained, expected);

    // Opening older history is a local addition, even without starting a turn.
    let resumed = app_server
        .resume_thread(
            &app.local_settings,
            config.clone(),
            ids[1],
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        )
        .await?;
    app.enqueue_primary_thread_session(resumed.session, resumed.turns)
        .await?;
    app.open_agents_overview(&app_server);
    finish_overview_refresh(&mut app, &app_server, &mut event_rx).await;
    expected.insert(ids[1]);
    let visible: HashSet<_> = app
        .agents_overview
        .visible_thread_ids
        .iter()
        .copied()
        .collect();
    assert_eq!(visible, expected);

    // An unloaded row can be selected through the same flow as a loaded row.
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        "[tui]\nresume_cwd = \"session\"\n",
    )?;
    crate::legacy_core::config::set_project_trust_level(
        app.config.codex_home.as_path(),
        &test_path_buf("/"),
        codex_protocol::config_types::TrustLevel::Trusted,
    )
    .map_err(std::io::Error::other)?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    Box::pin(app.select_agents_overview_thread(&mut tui, &mut app_server, ids[2])).await?;
    assert_eq!(app.root_thread_id(), Some(ids[2]));
    app_server.shutdown().await?;

    // A fresh TUI/server has no in-memory additions; read-only resumes did not promote history.
    let mut restarted = make_test_app().await;
    crate::app::test_support::use_modal_agents_overview(&mut restarted);
    restarted.app_server_target = app.app_server_target.clone();
    let app_server = Box::pin(crate::start_embedded_app_server_for_picker(&config)).await?;
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    restarted.app_event_tx = crate::app_event_sender::AppEventSender::new(event_tx);
    restarted.backend_registry.connect(&app_server);
    restarted.refresh_agents_overview_threads(&app_server);
    finish_overview_refresh(&mut restarted, &app_server, &mut event_rx).await;
    let retained: HashSet<_> = restarted.threads.overview.threads.keys().copied().collect();
    assert_eq!(retained, recent_ids);
    restarted.open_agents_overview(&app_server);
    let rendered = render_bottom_popup(&restarted.chat_widget, /*width*/ 80)
        .replace(&test_path_display("/"), "/");
    let age = regex_lite::Regex::new(r" +[0-9]+d ago").unwrap();
    insta::assert_snapshot!(
        "agents_overview_recent_sessions",
        age.replace_all(&rendered, " [age]")
    );
    assert!(
        restarted
            .agents_overview
            .has_more(&restarted.backend_registry)
    );
    // Opening starts a metadata refresh; Show more queues behind it.
    restarted.show_more_agents_overview(&app_server);
    finish_overview_refresh(&mut restarted, &app_server, &mut event_rx).await;
    finish_overview_refresh(&mut restarted, &app_server, &mut event_rx).await;
    assert_eq!(
        restarted
            .threads
            .overview
            .threads
            .keys()
            .copied()
            .collect::<HashSet<_>>(),
        ids.into_iter().collect()
    );
    assert!(
        !restarted
            .agents_overview
            .has_more(&restarted.backend_registry)
    );
    app_server.shutdown().await?;
    Ok(())
}

async fn finish_overview_refresh(
    app: &mut App,
    app_server: &AppServerSession,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let AppEvent::AgentsOverviewThreadsLoaded { request_id, result } =
                events.recv().await.expect("overview event")
            {
                // Aborting a refresh task cannot retract an already queued response.
                if app.agents_overview.active_refresh.map(|(id, _)| id) != Some(request_id) {
                    continue;
                }
                assert!(result.is_ok(), "{result:?}");
                app.apply_agents_overview_thread_refresh(app_server, request_id, result);
                return;
            }
        }
    })
    .await
    .expect("overview refresh completed");
}

#[tokio::test]
async fn overview_restores_unarchived_session_without_search() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    crate::app::test_support::enable_side_retention(&mut app)?;
    let id = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            &app.config.codex_home,
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Saved task",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
        )
        .expect("materialize saved task"),
    )?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.open_agents_overview(&server);
    finish_overview_refresh(&mut app, &server, &mut events).await;
    assert_eq!(app.agents_overview.visible_thread_ids, [id]);

    // Bypass the overview actions so only the server notifications update the open view.
    let mut apply_lifecycle = async |app: &mut App, server: &mut AppServerSession| {
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            loop {
                let event = server.next_event().await.expect("server notification");
                if let AppServerEvent::ServerNotification(notification) = &event.event
                    && matches!(
                        notification.as_ref(),
                        ServerNotification::ThreadArchived(_)
                            | ServerNotification::ThreadUnarchived(_)
                    )
                {
                    app.handle_backend_event(server, event).await;
                    break;
                }
            }
        })
        .await
        .expect("archive or unarchive notification");
        finish_overview_refresh(app, server, &mut events).await;
    };
    server.thread_archive(id).await?;
    apply_lifecycle(&mut app, &mut server).await;
    assert!(app.agents_overview.visible_thread_ids.is_empty());

    server.thread_unarchive(id).await?;
    apply_lifecycle(&mut app, &mut server).await;
    assert_eq!(app.agents_overview.visible_thread_ids, [id]);
    let view = app.agents_overview.workspace.view.as_ref().unwrap();
    let screen = command_center::screen(view, /*width*/ 36, /*height*/ 10)
        .replace(&test_path_display("/"), "/");
    insta::assert_snapshot!(screen, @r"
    Command Center  by Project  ⌃g
     All 1   Needs you 0           ›
    ────────────────────────────────
        Tasks
    /  1
    › ○ Saved task
        Inactive


    ? help · ↑/↓ move · enter open …
    ");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn delayed_activity_restores_a_hidden_startup_task_on_either_backend() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let owner = server.backend_id();
    app.open_agents_overview(&server);
    finish_overview_refresh(&mut app, &server, &mut events).await;

    let startup = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            app.config.codex_home.as_path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Started in another client",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
        )
        .expect("materialize startup task"),
    )?;
    let turn =
        ServerNotification::TurnStarted(codex_app_server_protocol::TurnStartedNotification {
            thread_id: startup.to_string(),
            turn: crate::app::tests::test_turn(
                "turn",
                codex_app_server_protocol::TurnStatus::InProgress,
                Vec::new(),
            ),
        });
    let rename = ServerNotification::ThreadNameUpdated(ThreadNameUpdatedNotification {
        thread_id: startup.to_string(),
        thread_name: Some("Started in another client".into()),
    });
    let unarchive = ServerNotification::ThreadUnarchived(
        codex_app_server_protocol::ThreadUnarchivedNotification {
            thread_id: startup.to_string(),
        },
    );
    let pin = ServerNotification::ThreadSectionChanged(
        codex_app_server_protocol::ThreadSectionChangedNotification {
            thread_id: startup.to_string(),
            section_id: Some("pinned".into()),
        },
    );
    for (displayed, notification) in [
        (BackendId::new(), pin),
        (owner, turn),
        (BackendId::new(), rename),
        (owner, unarchive),
    ] {
        app.bind_test_backend(displayed);
        app.threads.overview.unused_startup_thread = Some((owner, startup));
        app.remove_agents_overview_thread(startup);
        app.repaint_agents_overview();
        assert!(app.agents_overview.visible_thread_ids.is_empty());
        app.handle_polled_backend_event(
            &server,
            crate::app_server_session::AppServerSessionEvent {
                backend_id: owner,
                event: AppServerEvent::ServerNotification(Box::new(notification)),
            },
        )
        .await;
        assert_eq!(
            app.agents_overview.active_refresh.map(|(_, id)| id),
            Some(owner)
        );
        finish_overview_refresh(&mut app, &server, &mut events).await;
        assert_eq!(app.agents_overview.visible_thread_ids, [startup]);
        let row = app.threads.overview.threads[&startup].as_ref().unwrap();
        insta::allow_duplicates! {
            insta::assert_snapshot!(row.preview, @"Started in another client");
        }
    }
    // Once established, section changes still need to refresh the shared order.
    for displayed in [owner, BackendId::new()] {
        app.bind_test_backend(displayed);
        for pinned in [true, false] {
            let section_id = pinned.then(|| codex_state::PINNED_THREAD_SECTION_ID.to_string());
            server
                .request_handle()
                .request_typed::<codex_app_server_protocol::ThreadSectionMoveResponse>(
                    ClientRequest::ThreadSectionMove {
                        request_id: RequestId::String(Uuid::new_v4().to_string()),
                        params: codex_app_server_protocol::ThreadSectionMoveParams {
                            thread_id: startup.to_string(),
                            section_id: section_id.clone(),
                            before_thread_id: None,
                        },
                    },
                )
                .await?;
            let changed = ServerNotification::ThreadSectionChanged(
                codex_app_server_protocol::ThreadSectionChangedNotification {
                    thread_id: startup.to_string(),
                    section_id,
                },
            );
            app.handle_polled_backend_event(
                &server,
                crate::app_server_session::AppServerSessionEvent {
                    backend_id: owner,
                    event: AppServerEvent::ServerNotification(Box::new(changed)),
                },
            )
            .await;
            assert_eq!(
                app.agents_overview.active_refresh.map(|(_, id)| id),
                Some(owner)
            );
            finish_overview_refresh(&mut app, &server, &mut events).await;
            assert_eq!(
                app.agents_overview.pins_by_backend[&owner].shared,
                SharedPins::Listed(pinned.then_some(startup).into_iter().collect())
            );
        }
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn hidden_system_thread_does_not_refresh_shared_overview() {
    check_hidden_thread_does_not_refresh_shared_overview("system").await;
}

#[tokio::test]
async fn hidden_title_thread_does_not_refresh_shared_overview() {
    check_hidden_thread_does_not_refresh_shared_overview("thread_title").await;
}

async fn check_hidden_thread_does_not_refresh_shared_overview(source: &str) {
    let mut app = make_test_app().await;
    let app_server = crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref())
        .await
        .expect("embedded app server");
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));

    let request_id = uuid::Uuid::new_v4();
    app.agents_overview.active_refresh = Some((request_id, app_server.backend_id()));

    let parent_thread_id = ThreadId::new();
    app.bind_task_root(parent_thread_id);
    app.bind_thread_view(Some(parent_thread_id));
    app.ensure_thread_channel(parent_thread_id);
    app.threads
        .overview
        .dispatched_requests
        .insert(parent_thread_id, Vec::new());

    let hidden_thread_id = ThreadId::new();
    let mut thread = overview_thread(
        hidden_thread_id,
        Some(parent_thread_id),
        "Generate thread title",
        ThreadStatus::Idle,
    );
    thread.ephemeral = true;
    thread.thread_source = Some(ThreadSource::Feature(source.to_string()));

    app.handle_app_server_event(
        &app_server,
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ThreadStarted(
            ThreadStartedNotification { thread },
        ))),
    )
    .await;

    assert_eq!(
        (
            app.agents_overview.active_refresh.map(|(id, _)| id),
            app.agents_overview
                .pending_refresh_backends
                .contains(&app_server.backend_id()),
        ),
        (Some(request_id), false)
    );
    assert!(
        !app.threads
            .thread_event_channels
            .contains_key(&hidden_thread_id)
    );
    assert!(
        !app.threads
            .overview
            .dispatched_requests
            .contains_key(&hidden_thread_id)
    );

    let visible_thread_id = ThreadId::new();
    let mut thread = overview_thread(
        visible_thread_id,
        Some(parent_thread_id),
        "Persisted system thread",
        ThreadStatus::Idle,
    );
    thread.thread_source = Some(ThreadSource::Feature(source.to_string()));

    app.handle_app_server_event(
        &app_server,
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ThreadStarted(
            ThreadStartedNotification { thread },
        ))),
    )
    .await;

    assert_eq!(
        (
            app.agents_overview.active_refresh.map(|(id, _)| id),
            app.agents_overview
                .pending_refresh_backends
                .contains(&app_server.backend_id()),
        ),
        (Some(request_id), true)
    );
    assert!(
        app.threads
            .thread_event_channels
            .contains_key(&visible_thread_id)
    );
    assert!(
        app.threads
            .overview
            .dispatched_requests
            .contains_key(&visible_thread_id)
    );

    app_server.shutdown().await.expect("shutdown app server");
}

#[tokio::test]
async fn agents_overview_details_show_available_attention() -> Result<()> {
    let mut app = make_test_app_with_chat().await;
    let app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let [root, failed_agent, child, unloaded] = std::array::from_fn(|_| ThreadId::new());
    let waiting = ThreadStatus::Active {
        active_flags: vec![
            ThreadActiveFlag::WaitingOnApproval,
            ThreadActiveFlag::WaitingOnUserInput,
        ],
    };
    // The child question takes priority over the generic waiting parent.
    let mut threads = [
        (root, None, "Repair authentication", waiting.clone()),
        (child, Some(failed_agent), "Check dependencies", waiting),
        (
            unloaded,
            None,
            "Investigate parser",
            ThreadStatus::NotLoaded,
        ),
        (
            failed_agent,
            Some(root),
            "Failed agent",
            ThreadStatus::SystemError,
        ),
    ]
    .map(|(id, parent, title, status)| overview_thread(id, parent, title, status))
    .to_vec();
    threads[0].name = None;
    threads[2].name = None;
    threads[2].preview = "Investigate parser\nInclude edge cases\n".repeat(8);
    threads[2].model = Some("provider/".repeat(12));
    threads[2].reasoning_effort = Some(codex_protocol::openai_models::ReasoningEffort::Custom(
        "deliberate".repeat(12),
    ));
    app.threads.overview.threads = threads
        .iter()
        .cloned()
        .map(|thread| (ThreadId::from_string(&thread.id).unwrap(), Some(thread)))
        .collect();
    app.threads.overview.last_messages.insert(
        unloaded,
        super::super::agents_overview_details::preview_text(
            &"Found the regression\nin the parser. ".repeat(20),
        ),
    );
    app.threads.overview.dispatched_requests.insert(
        child,
        vec![ServerRequest::ToolRequestUserInput {
            request_id: RequestId::Integer(42),
            params: ToolRequestUserInputParams {
                thread_id: child.to_string(),
                turn_id: "turn".into(),
                item_id: "question".into(),
                questions: vec![ToolRequestUserInputQuestion {
                    id: "version".into(),
                    header: "Version".into(),
                    question: "Which dependency version should I use?".into(),
                    is_other: false,
                    is_secret: false,
                    options: None,
                }],
                is_blocking: true,
                auto_resolution_ms: None,
            },
        }]
        .into_iter()
        .map(|request| BufferedServerRequest::new(request, &app_server.request_handle()))
        .collect(),
    );
    let view = app.agents_overview_view(threads.clone(), Some(root));
    app.agents_overview.visible_thread_ids = view.thread_ids();
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let project = test_path_display("/tmp/project");
    let normalized_group = format!(
        "/tmp/project  2{}",
        " ".repeat(project.len().saturating_sub("/tmp/project".len()))
    );
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_snapshot!("agents_overview_attention", render_bottom_popup(&app.chat_widget, /*width*/ 96).replace(&format!("{project}  2"), &normalized_group).replace(&project, "/tmp/project"));
    });
    app.handle_app_server_event(
        &app_server,
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ServerRequestResolved(
            codex_app_server_protocol::ServerRequestResolvedNotification {
                thread_id: child.to_string(),
                request_id: RequestId::Integer(42),
            },
        ))),
    )
    .await;
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(!rendered.contains("Which dependency version"));
    assert!(rendered.contains("Waiting for approval."));
    assert!(app.threads.thread_event_channels.is_empty());
    assert!(app.agents_overview.active_refresh.is_none());

    let view = app.agents_overview_view(threads, Some(unloaded));
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_snapshot!("agents_overview_last_message", render_bottom_popup(&app.chat_widget, /*width*/ 96).replace(&format!("{project}  2"), &normalized_group).replace(&project, "/tmp/project"));
    });
    app.track_agents_overview_notification(&ServerNotification::ThreadReverted(
        codex_app_server_protocol::ThreadRevertedNotification {
            thread_id: unloaded.to_string(),
        },
    ));
    assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 96).contains("Last message"));
    app_server.shutdown().await?;
    Ok(())
}

fn reasoning_delta(thread_id: ThreadId, item_id: &str, delta: &str) -> ServerNotification {
    ServerNotification::ReasoningSummaryTextDelta(ReasoningSummaryTextDeltaNotification {
        thread_id: thread_id.to_string(),
        turn_id: "turn".into(),
        item_id: item_id.into(),
        summary_index: 0,
        delta: delta.into(),
    })
}

#[tokio::test]
async fn agents_overview_details_render_markdown() {
    let mut app = make_test_app_with_chat().await;
    let thread_id = ThreadId::new();
    let mut thread = overview_thread(
        thread_id,
        /*parent_thread_id*/ None,
        "Review parser",
        ThreadStatus::Idle,
    );
    thread.preview = "Review **parser** and `token` handling.".into();
    app.threads
        .overview
        .threads
        .insert(thread_id, Some(thread.clone()));
    let message = "## Findings\n\n- Fixed **parsing** and `tokens` with a long explanation that wraps.\n- Kept *compatibility*.\n\n```rust\nlet token = 1;\n```";
    app.threads.overview.last_messages.insert(
        thread_id,
        super::super::agents_overview_details::preview_markdown(message),
    );
    let view = app.agents_overview_view(vec![thread.clone()], Some(thread_id));
    let mut terminal = Terminal::new(TestBackend::new(/*width*/ 96, /*height*/ 40)).unwrap();
    terminal
        .draw(|frame| view.render(frame.area(), frame.buffer_mut()))
        .unwrap();
    let cached = terminal.backend().to_string();
    insta::assert_snapshot!(
        "agents_overview_markdown",
        normalize_agent_center_snapshot(&cached)
    );

    app.threads.overview.last_messages.clear();
    app.track_agents_overview_activity(
        thread_id,
        &ServerNotification::ItemCompleted(
            codex_app_server_protocol::ItemCompletedNotification::new(
                thread.id.clone(),
                "turn".into(),
                ThreadItemPayload::AgentMessage {
                    file_environment: None,
                    moderation: None,
                    id: "answer".into(),
                    text: message.into(),
                    phase: None,
                    memory_citation: None,
                    delivery: None,
                    questions: None,
                    intelligent_ui: None,
                },
                /*started_at_ms*/ None,
                /*completed_at_ms*/ 0,
            ),
        ),
    );
    let view = app.agents_overview_view(vec![thread.clone()], Some(thread_id));
    terminal
        .draw(|frame| view.render(frame.area(), frame.buffer_mut()))
        .unwrap();
    assert_eq!(terminal.backend().to_string(), cached);
    app.track_agents_overview_notification(&ServerNotification::ThreadClosed(
        ThreadClosedNotification {
            thread_id: thread_id.to_string(),
        },
    ));
    assert_eq!(
        app.threads
            .overview
            .last_messages
            .get(&thread_id)
            .map(String::as_str),
        Some(message)
    );

    thread.preview = format!("```\n{}\n```", "long prompt ".repeat(25));
    app.threads.overview.activity.clear();
    app.threads.overview.last_messages.insert(
        thread_id,
        "```\nlet explanation = \"A long code line should wrap inside the task details panel.\";\n```".into(),
    );
    let view = app.agents_overview_view(vec![thread.clone()], Some(thread_id));
    app.chat_widget.show_bottom_pane_view(Box::new(view));

    insta::assert_snapshot!(
        "agents_overview_markdown_long_lines",
        normalize_agent_center_snapshot(render_bottom_popup(&app.chat_widget, /*width*/ 96))
    );

    app.threads.overview.last_messages.insert(
        thread_id,
        "```md\n| Check | Result |\n| --- | --- |\n| Parser | Fixed |\n```".into(),
    );
    let view = app.agents_overview_view(vec![thread], Some(thread_id));
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    insta::assert_snapshot!(
        "agents_overview_markdown_table",
        normalize_agent_center_snapshot(render_bottom_popup(&app.chat_widget, /*width*/ 96))
    );
}

#[tokio::test]
async fn agents_overview_preview_links_survive_wrapping_and_clipping() {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    let mut thread = overview_thread(
        thread_id,
        /*parent_thread_id*/ None,
        "Review links",
        ThreadStatus::Idle,
    );
    let destination = "https://example.com/a/long/path/to/the/pull/request";
    thread.preview = "[Prompt](https://example.com/prompt)".into();
    app.threads.overview.last_messages.insert(
        thread_id,
        format!("Opened [a pull request with a label that wraps across rows]({destination}).\n\nMore context that should be clipped in a short preview.\n\nAdditional details."),
    );
    let view = app.agents_overview_view(vec![thread], Some(thread_id));
    for height in [40, 22] {
        let area =
            ratatui::layout::Rect::new(/*x*/ 0, /*y*/ 0, /*width*/ 96, height);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        view.render(area, &mut buffer);
        let mut linked_rows = Vec::new();
        for y in 0..height {
            let linked = (0..area.width)
                .map(|x| buffer[(x, y)].symbol())
                .filter(|symbol| symbol.starts_with(&format!("\x1b]8;;{destination}\x07")))
                .map(crate::terminal_hyperlinks::strip_osc8)
                .collect::<String>();
            if !linked.is_empty() {
                linked_rows.push(linked);
            }
        }
        assert!(linked_rows.len() >= 2, "link must span multiple rows");
        assert!(buffer.content.iter().all(|cell| {
            crate::terminal_hyperlinks::strip_osc8(cell.symbol()) != "…"
                || !cell.symbol().contains("\x1b]8;;")
        }));
        if height == 40 {
            insta::assert_snapshot!("agents_overview_link_rows", linked_rows.join("\n"));
            assert!(buffer.content.iter().any(|cell| {
                cell.symbol()
                    .starts_with("\x1b]8;;https://example.com/prompt\x07")
            }));
        } else {
            assert!(buffer.content.iter().any(|cell| cell.symbol() == "…"));
        }
    }
}

#[test]
fn agents_overview_markdown_preview_preserves_layout_and_bounds() {
    let text = format!("a\r\n\t\u{1b}{}", "界".repeat(600));
    assert_eq!(
        super::super::agents_overview_details::preview_markdown(&text),
        format!("a\n\t{}", "界".repeat(509))
    );
}

#[tokio::test]
async fn agents_overview_reasoning_uses_existing_events_and_expires_with_attachment() {
    let mut app = make_test_app_with_chat().await;
    let thread_id = ThreadId::new();
    let mut thread = overview_thread(
        thread_id,
        /*parent_thread_id*/ None,
        "Check startup performance",
        ThreadStatus::Active {
            active_flags: Vec::new(),
        },
    );
    thread.preview.clear();
    app.threads
        .overview
        .threads
        .insert(thread_id, Some(thread.clone()));
    app.threads
        .thread_event_channels
        .insert(thread_id, ThreadEventChannel::new(/*capacity*/ 8));
    let view = app.agents_overview_view(vec![thread.clone()], Some(thread_id));
    app.agents_overview.visible_thread_ids = view.thread_ids();
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    for delta in ["**Checking", " cold-start regressions**\nFurther reasoning"] {
        app.track_agents_overview_notification(&reasoning_delta(thread_id, "reasoning", delta));
    }
    let project = test_path_display("/tmp/project");
    let normalized_group = format!(
        "/tmp/project  1{}",
        " ".repeat(project.len().saturating_sub("/tmp/project".len()))
    );
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_snapshot!("agents_overview_live_activity", render_bottom_popup(&app.chat_widget, /*width*/ 96).replace(&format!("{project}  1"), &normalized_group).replace(&project, "/tmp/project"));
    });
    assert!(app.agents_overview.active_refresh.is_none());

    // A working child can stream through a server attachment without a local channel.
    let parent = overview_thread(
        ThreadId::new(),
        /*parent_thread_id*/ None,
        "Parent",
        thread.status.clone(),
    );
    let parent_id = ThreadId::from_string(&parent.id).unwrap();
    app.threads
        .overview
        .threads
        .insert(parent_id, Some(parent.clone()));
    app.track_agents_overview_notification(&ServerNotification::ItemCompleted(
        codex_app_server_protocol::ItemCompletedNotification::new(
            parent.id.clone(),
            "previous-turn".into(),
            ThreadItemPayload::AgentMessage {
                file_environment: None,
                moderation: None,
                id: "answer".into(),
                text: "Previous answer".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
                intelligent_ui: None,
            },
            /*started_at_ms*/ None,
            /*completed_at_ms*/ 0,
        ),
    ));
    let channel = app
        .threads
        .thread_event_channels
        .remove(&thread_id)
        .unwrap();
    let details = app.agents_overview_details(
        &parent,
        &HashMap::from([(parent.id.clone(), vec![&thread])]),
    );
    assert!(
        details
            .lines
            .iter()
            .any(|line| line.to_string().contains("Checking cold-start regressions"))
    );
    app.threads.thread_event_channels.insert(thread_id, channel);

    // A new, oversized header clears the previous one and cannot grow the parsing buffer indefinitely.
    for delta in [format!("**{}", "界".repeat(10_000)), "**".into()] {
        app.track_agents_overview_notification(&reasoning_delta(thread_id, "oversized", &delta));
    }
    let details = app.agents_overview_details(&thread, &HashMap::new());
    assert_eq!((details.lines, details.last_message), (Vec::new(), None));
    app.track_agents_overview_notification(&reasoning_delta(
        thread_id,
        "next",
        "**Running tests**",
    ));
    app.threads
        .thread_event_channels
        .get_mut(&thread_id)
        .unwrap()
        .mark_replay_only();
    let details = app.agents_overview_details(&thread, &HashMap::new());
    assert_eq!((details.lines, details.last_message), (Vec::new(), None));
    app.track_agents_overview_notification(&ServerNotification::ThreadClosed(
        ThreadClosedNotification {
            thread_id: thread_id.to_string(),
        },
    ));
    assert!(!app.threads.overview.activity.contains_key(&thread_id));
}

#[tokio::test]
async fn worktrees_overview_groups_by_project_or_directory() {
    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    attach_thread(&mut app, ThreadId::new());
    let root = tempfile::tempdir().unwrap();
    let primary = root.path().join("primary");
    let linked = root.path().join("linked");
    let primary_subdir = primary.join("shared/child");
    let linked_subdir = linked.join("shared/child");
    let nested = primary.join("subdir");
    let nested_child = nested.join("child");
    let admin = primary.join(".git/worktrees/linked");
    std::fs::create_dir_all(&admin).unwrap();
    std::fs::create_dir_all(&primary_subdir).unwrap();
    std::fs::create_dir_all(&linked_subdir).unwrap();
    std::fs::create_dir_all(nested.join(".git")).unwrap();
    std::fs::create_dir_all(&nested_child).unwrap();
    std::fs::write(primary.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(nested.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(admin.join("commondir"), "../..").unwrap();
    std::fs::write(
        admin.join("gitdir"),
        linked.join(".git").display().to_string(),
    )
    .unwrap();
    std::fs::write(linked.join(".git"), format!("gitdir: {}", admin.display())).unwrap();
    let primary = dunce::canonicalize(primary).unwrap();
    let primary_subdir = dunce::canonicalize(primary_subdir).unwrap();
    let linked = dunce::canonicalize(linked).unwrap();
    let linked_subdir = dunce::canonicalize(linked_subdir).unwrap();
    let nested_child = dunce::canonicalize(nested_child).unwrap();
    let threads = [
        ("Primary README", primary.clone()),
        ("Primary tree", primary.clone()),
        ("Linked README", linked.clone()),
        ("Linked tree", linked.clone()),
        ("Primary child", primary_subdir.clone()),
        ("Linked child", linked_subdir.clone()),
        ("Nested repository", nested_child.clone()),
    ]
    .into_iter()
    .map(|(title, cwd)| {
        let mut thread = overview_thread(
            ThreadId::new(),
            /*parent_thread_id*/ None,
            title,
            ThreadStatus::Idle,
        );
        thread.cwd = AbsolutePathBuf::from_absolute_path(cwd).unwrap().into();
        thread
    })
    .collect::<Vec<_>>();
    let directory_headings = [
        (&primary, "/tmp/worktree-root/primary"),
        (&linked, "/tmp/worktree-root/linked"),
        (&primary_subdir, "/tmp/worktree-root/primary/shared/child"),
        (&linked_subdir, "/tmp/worktree-root/linked/shared/child"),
        (&nested_child, "/tmp/worktree-root/primary/subdir/child"),
    ]
    .map(|(path, stable)| {
        (
            crate::text_formatting::center_truncate_path(
                &crate::status::format_directory_display(path, /*max_width*/ None),
                /*max_width*/ 64,
            ),
            stable,
        )
    });
    let width = 160;
    let view = app.agents_overview_view(threads, /*selected_thread_id*/ None);
    app.agents_overview.visible_thread_ids = view.thread_ids();
    for row in &view.rows {
        app.threads
            .overview
            .threads
            .insert(row.thread_id, Some(row.thread.clone()));
    }
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let initial = render_bottom_popup(&app.chat_widget, width);
    for (heading, _) in &directory_headings[..2] {
        assert!(initial.contains(&format!("{heading}  2")), "{initial}");
    }
    let selected = app.overview_selected_thread_id().unwrap();
    let project_root = primary.join("");
    let project_headings = [
        (&project_root, "/tmp/worktree-root/primary"),
        (&primary_subdir, "/tmp/worktree-root/primary/shared/child"),
        (&nested_child, "/tmp/worktree-root/primary/subdir/child"),
    ]
    .map(|(path, stable)| {
        (
            crate::text_formatting::center_truncate_path(
                &crate::status::format_directory_display(path, /*max_width*/ None),
                /*max_width*/ 64,
            ),
            stable,
        )
    });
    let mut project_popup = initial;
    tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
        while !project_popup.contains(&format!("{}  4", project_headings[0].0))
            || !project_popup.contains(&format!("{}  2", project_headings[1].0))
        {
            if matches!(
                events.recv().await.unwrap(),
                AppEvent::AgentsOverviewGroupsUpdated
            ) {
                app.repaint_agents_overview();
                project_popup = render_bottom_popup(&app.chat_widget, width);
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Timed out waiting for grouped worktrees\n{project_popup}"));
    assert_eq!(app.overview_selected_thread_id(), Some(selected));
    let mut project_grouping = project_popup
        .lines()
        .map(|line| line.split('│').next().unwrap_or(line).trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    for (heading, stable) in project_headings.iter().rev() {
        project_grouping = project_grouping.replace(heading, stable);
    }
    let project_grouping = project_grouping.replace('\\', "/");
    app.agents_overview.view_state.lock().unwrap().grouping = AgentsOverviewGrouping::Directory;
    let directory_popup = render_bottom_popup(&app.chat_widget, width);
    for (heading, _) in &directory_headings[..2] {
        assert!(
            directory_popup.contains(&format!("{heading}  2")),
            "{directory_popup}"
        );
    }
    let mut directory_grouping = directory_popup
        .lines()
        .map(|line| line.split('│').next().unwrap_or(line).trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    for (heading, stable) in directory_headings.iter().rev() {
        // Long paths can truncate to the same heading for both worktrees.
        directory_grouping = directory_grouping.replacen(heading, stable, 1);
    }
    let directory_grouping = directory_grouping.replace('\\', "/");
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_snapshot!(
            "agents_overview_worktree_grouping",
            normalize_agent_center_snapshot(project_grouping)
        );
        insta::assert_snapshot!(
            "agents_overview_directory_grouping",
            normalize_agent_center_snapshot(directory_grouping)
        );
    });
}

#[cfg(unix)]
#[test]
fn overview_directory_group_keys_normalize_aliases() {
    use super::super::agents_overview_view::directory_group_key;

    let root = tempfile::tempdir().unwrap();
    let checkout = root.path().join("checkout");
    let alias = root.path().join("alias");
    std::fs::create_dir(&checkout).unwrap();
    std::os::unix::fs::symlink(&checkout, &alias).unwrap();

    assert_eq!(
        directory_group_key(&checkout, /*worktrees_enabled*/ true),
        directory_group_key(&alias, /*worktrees_enabled*/ true),
    );
    let worktrees_enabled = false;
    assert_eq!(directory_group_key(&alias, worktrees_enabled), alias);
}

#[tokio::test]
async fn overview_model_grouping_shows_details_and_preserves_selection() {
    let mut app = make_test_app_with_chat().await;
    let threads = [
        ("Older task", Some("model-a"), 1),
        ("Other model", Some("model-b"), 2),
        ("Recent task", Some("model-a"), 3),
        ("Legacy task", None, 4),
    ]
    .into_iter()
    .map(|(name, model, index)| {
        let mut thread = overview_thread(
            ThreadId::from_u128(index),
            /*parent_thread_id*/ None,
            name,
            ThreadStatus::Idle,
        );
        thread.model = model.map(str::to_string);
        thread.updated_at = *OVERVIEW_TIMESTAMP + index as i64 - 30;
        thread
    })
    .collect();
    let selected = ThreadId::from_u128(/*value*/ 1);
    let mut view = app.agents_overview_view(threads, Some(selected));
    for _ in 0..3 {
        view.handle_key_event(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    }
    assert_eq!(
        app.agents_overview.view_state.lock().unwrap().grouping,
        AgentsOverviewGrouping::Model
    );
    assert_eq!(
        view.rows[view.selected_index().unwrap()].thread_id,
        selected
    );
    // Within a model, newer tasks come first; navigation then crosses model groups.
    for (key, expected) in [
        (KeyCode::Up, 3),
        (KeyCode::Down, 1),
        (KeyCode::Down, 2),
        (KeyCode::Down, 4),
    ] {
        view.handle_key_event(key.into());
        assert_eq!(
            view.rows[view.selected_index().unwrap()].thread_id,
            ThreadId::from_u128(expected)
        );
    }
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    insta::assert_snapshot!(
        "agents_overview_model_grouping",
        render_bottom_popup(&app.chat_widget, /*width*/ 100)
            .replace(&test_path_display("/tmp/project"), "/tmp/project")
            .replace("fwd del", "del")
    );
}

#[tokio::test]
async fn shared_overview_shows_only_root_sessions() {
    let mut app = make_test_app().await;
    let first_root = ThreadId::from_string("00000000-0000-0000-0000-000000000101").unwrap();
    let unloaded_root = ThreadId::from_string("00000000-0000-0000-0000-000000000102").unwrap();
    let [child, second_root, side_thread] = std::array::from_fn(|_| ThreadId::new());
    attach_thread(&mut app, first_root);
    app.bind_task_root(first_root);

    let mut threads = vec![
        overview_thread(
            first_root,
            /*parent_thread_id*/ None,
            "Build the dashboard",
            ThreadStatus::Idle,
        ),
        overview_thread(
            child,
            Some(first_root),
            "Inspect keyboard shortcuts",
            ThreadStatus::Active {
                active_flags: vec![ThreadActiveFlag::WaitingOnApproval],
            },
        ),
        overview_thread(
            second_root,
            /*parent_thread_id*/ None,
            "Repair authentication",
            ThreadStatus::Active {
                active_flags: Vec::new(),
            },
        ),
        overview_thread(
            unloaded_root,
            /*parent_thread_id*/ None,
            "Review yesterday's changes",
            ThreadStatus::NotLoaded,
        ),
    ];
    let mut side = overview_thread(
        side_thread,
        /*parent_thread_id*/ None,
        "Ephemeral side",
        ThreadStatus::Idle,
    );
    side.ephemeral = true;
    threads.push(side);
    let mut attached = overview_thread(
        ThreadId::new(),
        /*parent_thread_id*/ None,
        "Saved side chat",
        ThreadStatus::Idle,
    );
    attached.attached_to_thread_id = Some(first_root.to_string());
    threads.push(attached);
    let default_model = app
        .model_catalog
        .models()
        .first()
        .expect("test model catalog");
    threads[0].model = Some(default_model.model.clone());
    let view = app.agents_overview_view(threads, /*selected_thread_id*/ None);

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut action_view = AgentsOverviewView::new(
        view.rows.clone(),
        Some(first_root),
        /*worktrees_enabled*/ false,
        /*use_theme_colors*/ true,
        crate::app_event_sender::AppEventSender::new(event_tx),
        app.keymap.clone(),
        Arc::clone(&app.agents_overview.view_state),
    );
    let state = &app.agents_overview.view_state;
    assert_eq!(
        state.lock().unwrap().grouping,
        AgentsOverviewGrouping::Project
    );
    action_view.handle_key_event(KeyCode::Char('/').into());
    assert!(action_view.handle_paste("Repair authentication".into()));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(AppEvent::SearchAgentsOverview(..))
    ));
    action_view.handle_key_event(KeyCode::Enter.into());
    assert!(
        matches!(event_rx.try_recv(), Ok(AppEvent::SelectAgentsOverviewThread { thread_id }) if thread_id == second_root)
    );
    state.lock().unwrap().finish_search();
    crate::chatwidget::tests::helpers::set_active_cell(
        &mut app.chat_widget,
        Box::new(crate::history_cell::PlainHistoryCell::new(vec![
            Line::from("Previous session status"),
        ])),
    );
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let project = test_path_display("/tmp/project");
    let normalized_project_group = format!(
        "/tmp/project  3{}",
        " ".repeat(project.len().saturating_sub("/tmp/project".len()))
    );
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_snapshot!(
            "agents_overview",
            render_bottom_popup(&app.chat_widget, /*width*/ 96)
                .replace(&format!("{project}  3"), &normalized_project_group)
                .replace(&project, "/tmp/project")
        );
    });

    let threads = (0..20)
        .map(|index| {
            let thread_id = if index == 0 {
                first_root
            } else {
                ThreadId::new()
            };
            let status = if index == 0 {
                ThreadStatus::Active {
                    active_flags: vec![ThreadActiveFlag::WaitingOnApproval],
                }
            } else {
                ThreadStatus::Idle
            };
            let mut candidate = overview_thread(
                thread_id,
                /*parent_thread_id*/ None,
                &format!("Task {index}"),
                status,
            );
            if index == 0 {
                candidate.name = None;
                candidate.preview = "Inspect unnamed task".to_string();
            }
            candidate.updated_at = index;
            candidate.cwd = if index == 0 {
                test_path_buf("/tmp/project-selected").abs().into()
            } else {
                test_path_buf(&format!("/tmp/project-{}", index % 3))
                    .abs()
                    .into()
            };
            candidate
        })
        .collect();
    app.agents_overview.view_state.lock().unwrap().completion =
        Some(crate::bottom_pane::ViewCompletion::Accepted);
    app.chat_widget.pre_draw_tick();
    let view = app.agents_overview_view(threads, /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(
        rendered
            .lines()
            .any(|line| line.contains("› ● Inspect unnamed task"))
    );

    app.transcript_cells.push(std::sync::Arc::new(
        crate::history_cell::PlainHistoryCell::new(vec![ratatui::text::Line::from(
            "Previous conversation",
        )]),
    ));
    let screen_size = Size::new(/*width*/ 200, /*height*/ 24);
    let mut tui =
        crate::tui::test_support::make_test_tui_with_size(screen_size).expect("test terminal");
    app.local_settings.tui.max_conversation_width = Some(80);
    for owned in [true, false] {
        tui.set_owned_screen(owned).unwrap();
        let dashboard = super::super::test_support::side_frame(&mut app, &mut tui, screen_size)
            .expect("render full-screen dashboard");
        assert!(
            dashboard.lines().any(|row| row
                .split_once("Task details")
                .is_some_and(|(before, _)| before.chars().count() >= 80)),
            "{dashboard}"
        );
    }
    assert_eq!(tui.terminal.viewport_area.height, screen_size.height);
    app.agents_overview.view_state.lock().unwrap().completion =
        Some(crate::bottom_pane::ViewCompletion::Accepted);
    app.chat_widget.pre_draw_tick();
    let chat = app
        .render_chat_widget_frame(&mut tui, screen_size)
        .expect("restore conversation after closing dashboard");
    assert_eq!(chat.width, 80);
    assert!(tui.terminal.viewport_area.height < screen_size.height);
    assert!(app.has_emitted_history_lines);
}

#[tokio::test]
async fn filtered_dashboard_actions_use_configured_shortcuts() {
    let mut app = make_test_app().await;
    app.chat_widget.toggle_vim_mode_and_notify();
    let mut keymap = TuiKeymap::default();
    keymap.agents.search = Some(KeybindingsSpec::One(KeybindingSpec("f6".to_string())));
    keymap.agents.stop = Some(KeybindingsSpec::One(KeybindingSpec("f10".to_string())));
    keymap.agents.resume = Some(KeybindingsSpec::One(KeybindingSpec("f8".to_string())));
    keymap.list.cancel = Some(KeybindingsSpec::One(KeybindingSpec("f7".into())));
    keymap.list.move_down = Some(KeybindingsSpec::One(KeybindingSpec("v".into())));
    app.keymap = crate::keymap::RuntimeKeymap::from_config(&keymap).expect("runtime keymap");
    let first = ThreadId::new();
    let second = ThreadId::new();
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut view = AgentsOverviewView::new(
        app.agents_overview_view(
            vec![
                overview_thread(
                    first,
                    /*parent_thread_id*/ None,
                    "First task",
                    ThreadStatus::Idle,
                ),
                overview_thread(
                    second,
                    /*parent_thread_id*/ None,
                    "Second task",
                    ThreadStatus::Active {
                        active_flags: Vec::new(),
                    },
                ),
            ],
            Some(first),
        )
        .rows,
        Some(first),
        /*worktrees_enabled*/ false,
        /*use_theme_colors*/ true,
        crate::app_event_sender::AppEventSender::new(event_tx),
        app.keymap.clone(),
        Arc::clone(&app.agents_overview.view_state),
    );

    view.handle_key_event(KeyEvent::new(KeyCode::F(10), KeyModifiers::NONE));
    assert!(event_rx.try_recv().is_err());
    for (key, expected) in [('v', second), ('k', first), ('j', first)] {
        view.handle_key_event(KeyCode::Char(key).into());
        let selected = &view.rows[view.selected_index().unwrap()];
        assert_eq!(selected.thread_id, expected);
    }

    view.handle_key_event(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE));
    assert!(view.handle_paste("Second task".to_string()));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(AppEvent::SearchAgentsOverview(..))
    ));
    view.handle_key_event(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(AppEvent::OpenResumePicker)
    ));
    assert!(!view.is_complete());
    view.handle_key_event(KeyEvent::new(KeyCode::F(10), KeyModifiers::NONE));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(AppEvent::StopAgentsOverviewThread { thread_id }) if thread_id == second
    ));
    view.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(AppEvent::SelectAgentsOverviewThread { thread_id }) if thread_id == second
    ));
    assert!(event_rx.try_recv().is_err());
    let state = &app.agents_overview.view_state;
    state.lock().unwrap().finish_search();
    for offline in [false, true] {
        app.agents_overview
            .view_state
            .lock()
            .unwrap()
            .connection_notice = offline.then_some("Offline");
        view.handle_key_event(KeyCode::F(6).into());
        view.handle_paste("no matching task".into());
        assert_eq!(view.selected_index(), Some(usize::MAX));
        view.handle_key_event(KeyCode::F(7).into());
        assert_eq!(view.selected_index(), Some(0));
    }
}

#[tokio::test]
async fn failed_root_switch_keeps_background_requests_on_the_active_session() -> Result<()> {
    let mut app = make_test_app().await;
    app.local_settings.tui.close_command_center_on_chat_switch = true;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    app.bind_task_root(ThreadId::new());
    app.ensure_thread_channel(ThreadId::new())
        .store
        .lock()
        .await
        .active_turn_id = Some("running-turn".to_string());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    crate::app::test_support::enable_side_retention(&mut app)?;
    app.open_agents_overview(&app_server);

    let select = AppEvent::SelectAgentsOverviewThread {
        thread_id: ThreadId::new(),
    };
    Box::pin(app.handle_event(&mut tui, &mut app_server, select)).await?;

    assert!(app.agents_overview.workspace.is_open());
    app.chat_widget.handle_key_event(KeyCode::Esc.into());
    assert!(app.workspace_center_owns_input());
    assert!(app.threads.overview.dispatched_requests.is_empty());
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn root_switch_preserves_vim_line_yank() -> Result<()> {
    // Keep the large setup and root-switch futures off the test thread's stack.
    let mut app = Box::pin(make_test_app()).await;
    trust_fixture_folders(&mut app);
    std::fs::write(
        app.local_settings.user_config_path.as_path(),
        "[tui]\nresume_cwd = \"session\"\n",
    )?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let previous = Box::pin(app_server.start_thread(&app.config)).await?;
    app.enqueue_primary_thread_session(previous.session, previous.turns)
        .await?;
    let target_thread_id = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            app.config.codex_home.as_path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Target task",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
        )
        .expect("materialize target rollout"),
    )?;
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("saved line");
    for code in [KeyCode::Esc, KeyCode::Char('d'), KeyCode::Char('d')] {
        app.chat_widget
            .handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
    }
    assert_eq!(app.chat_widget.composer_text_with_pending(), "");
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    crate::app::test_support::enable_side_retention(&mut app)?;
    app.open_agents_overview(&app_server);

    let select = AppEvent::SelectAgentsOverviewThread {
        thread_id: target_thread_id,
    };
    Box::pin(app.handle_event(&mut tui, &mut app_server, select)).await?;

    assert_eq!(app.current_displayed_thread_id(), Some(target_thread_id));
    assert!(app.agents_overview.workspace.is_open());
    assert!(!app.workspace_center_owns_input());
    app.chat_widget.toggle_vim_mode_and_notify();
    app.chat_widget.insert_str("new line");
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "new line\nsaved line"
    );
    let composer_lines = render_bottom_popup(&app.chat_widget, /*width*/ 80)
        .lines()
        .take(2)
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(composer_lines, @"› new line\n  saved line");
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn new_session_highlights_the_pending_task_until_the_real_row_is_ready() -> Result<()> {
    let mut app = Box::pin(make_test_app()).await;
    trust_fixture_folders(&mut app);
    app.local_settings.tui.animations = false;
    std::fs::write(
        &app.local_settings.user_config_path,
        "[features]\ntui_workspace = true\n[tui]\nanimations = false\n",
    )?;
    app.config.features.enable(Feature::TuiWorkspace)?;
    let mut tui = crate::tui::test_support::make_test_tui_with_size(Size::new(
        /*width*/ 100, /*height*/ 24,
    ))?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.local_settings.transcript_mode = tui.transcript_mode();
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let previous = Box::pin(server.start_thread(&app.config)).await?;
    let previous_id = previous.session.thread_id;
    app.enqueue_primary_thread_session(previous.session, previous.turns)
        .await?;
    let mut previous_row = overview_thread(
        previous_id,
        /*parent_thread_id*/ None,
        "Previous task",
        ThreadStatus::Idle,
    );
    previous_row.cwd = app.config.cwd.clone().into();
    app.threads
        .overview
        .threads
        .insert(previous_id, Some(previous_row));
    app.open_agents_overview(&server);
    app.focus_workspace_composer(&mut tui);
    assert_eq!(app.overview_selected_thread_id(), Some(previous_id));

    let task_lines = |tui: &crate::tui::Tui| {
        let screen =
            crate::app::owned_transcript::tests::buffer_text(tui.terminal.previous_buffer());
        screen
            .lines()
            .filter_map(|line| line.split_once('│'))
            .map(|(dock, _)| dock.trim())
            .filter(|line| line.starts_with(['›', '○']) || line.contains("Starting…"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    tui.pause_events();
    let mut draft = StartupDraftPump::for_new_session(
        &tui,
        &app.local_settings,
        app.config.cwd.as_path(),
        app.draft_command_center(&tui, /*name*/ None),
    );
    draft.show(&mut tui)?;
    insta::assert_snapshot!(task_lines(&tui), @"› ○ Previous task");
    assert_eq!(app.overview_selected_thread_id(), Some(previous_id));
    draft
        .handoff_after_navigation(
            &mut tui,
            &mut app.chat_widget,
            /*opened_new_session*/ false,
        )
        .await;
    insta::assert_snapshot!(task_lines(&tui), @"› ○ Previous task");

    // The overview read starts before the name is acknowledged.
    let request_id = Uuid::new_v4();
    app.agents_overview.active_refresh = Some((request_id, server.backend_id()));
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::NewSession {
            name: Some("Design review".into()),
        },
    ))
    .await?;
    // The live frame is deferred, so the last paint is still the editable loading screen.
    insta::assert_snapshot!(task_lines(&tui), @r"
    › ○ Design review
    ◌ Starting…
    ○ Previous task
    ");
    let chat = app.workspace_chat_area(tui.terminal.last_known_screen_size.into());
    assert!(chat.contains(tui.terminal.last_known_cursor_pos));
    let new_id = app.current_displayed_thread_id().expect("new conversation");
    assert_ne!(new_id, previous_id);
    assert_eq!(app.overview_selected_thread_id(), Some(new_id));
    app.render_chat_widget_frame(&mut tui, Size::new(/*width*/ 100, /*height*/ 24))?;
    let ready = task_lines(&tui);
    insta::assert_snapshot!(ready, @r"
    › ○ Design review
    ○ Previous task
    ");
    // The queued thread/started predates the successful rename.
    let mut thread = server.thread_read(new_id, /*include_turns*/ false).await?;
    thread.name = None;
    thread.updated_at = *OVERVIEW_TIMESTAMP + 1;
    let stale = thread.clone();
    let started = ServerNotification::ThreadStarted(ThreadStartedNotification { thread });
    Box::pin(app.handle_app_server_event(
        &server,
        AppServerEvent::ServerNotification(Box::new(started)),
    ))
    .await;
    assert_eq!(app.overview_selected_thread_id(), Some(new_id));
    assert!(!app.workspace_center_owns_input());

    app.render_chat_widget_frame(&mut tui, Size::new(/*width*/ 100, /*height*/ 24))?;
    assert_eq!(task_lines(&tui), ready);

    assert_eq!(
        app.agents_overview.active_refresh,
        Some((request_id, server.backend_id()))
    );
    app.apply_agents_overview_thread_refresh(
        &server,
        request_id,
        Ok(AgentsOverviewThreadRefresh {
            cleared_unread: Vec::new(),
            last_messages: HashMap::new(),
            threads: HashMap::from([(new_id, Some((stale, false, None)))]),
            recent_seed_complete: true,
            discovery: None,
            pinned_thread_ids: None,
        }),
    );
    app.render_chat_widget_frame(&mut tui, Size::new(/*width*/ 100, /*height*/ 24))?;
    assert_eq!(task_lines(&tui), ready);
    app.track_agents_overview_notification(&ServerNotification::ThreadNameUpdated(
        ThreadNameUpdatedNotification {
            thread_id: new_id.to_string(),
            thread_name: Some("Revised title".into()),
        },
    ));
    assert_eq!(
        app.threads.overview.threads[&new_id]
            .as_ref()
            .unwrap()
            .name
            .as_deref(),
        Some("Revised title")
    );

    app.open_agents_overview(&server);
    app.handle_workspace_key(&mut tui, &mut server, KeyCode::Down.into())
        .await;
    assert_eq!(app.overview_selected_thread_id(), Some(previous_id));
    app.focus_workspace_composer(&mut tui);
    app.repaint_agents_overview();
    assert_eq!(app.overview_selected_thread_id(), Some(previous_id));

    app.open_agents_overview(&server);
    Box::pin(app.new_agents_overview_session(&mut tui, &mut server, /*cwd*/ None)).await?;
    assert_ne!(app.current_displayed_thread_id(), Some(new_id));
    let displayed = app.current_displayed_thread_id().expect("new dock task");
    assert!(!app.agents_overview.visible_thread_ids.contains(&displayed));
    let size = Size::new(/*width*/ 100, /*height*/ 24);
    app.chat_widget.insert_str("x");
    app.render_chat_widget_frame(&mut tui, size)?;
    insta::assert_snapshot!(task_lines(&tui), @"› ○ Untitled task\n○ Revised title\n○ Previous task");
    app.save_active_thread_state().await;
    app.chat_widget.handle_key_event(KeyCode::Backspace.into());
    app.render_chat_widget_frame(&mut tui, size)?;
    insta::assert_snapshot!(task_lines(&tui), @"› ○ Revised title\n○ Previous task");
    let turn = crate::app::tests::turn_started_notification(displayed, "first");
    let event = AppServerEvent::ServerNotification(Box::new(turn));
    Box::pin(app.handle_app_server_event(&server, event)).await;
    assert_eq!(
        app.overview_selected_thread_id(),
        app.current_displayed_thread_id()
    );
    assert!(app.agents_overview.workspace.is_open());
    assert!(!app.workspace_center_owns_input());

    // Read receipts follow the visible conversation, including while the wide dock has focus.
    app.open_agents_overview(&server);
    for (width, visible) in [(100, Some(displayed)), (50, None)] {
        let size = Size::new(width, /*height*/ 24);
        tui.terminal.resize(size)?;
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Resize(size))).await?;
        assert_eq!(server.focused_conversation, visible);
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn blank_release_rechecks_foreground_and_pins_after_a_slow_reply() {
    use crate::app::backend_sessions::BackendSessions;

    let mut app = make_test_app().await;
    let owner = BackendId::new();
    let (server, _commands, _events) = overview_session_stub(owner, ThreadParamsMode::Cloud);
    app.bind_test_backend(owner);
    let mut backends = BackendSessions::new(server);
    let pinned = ThreadId::new();
    let reopened = ThreadId::new();
    for id in [pinned, reopened] {
        assert!(app.backend_registry.observe(owner, id));
        app.threads.overview.threads.insert(id, None);
        app.threads
            .overview
            .pending_blank_releases
            .insert(owner.thread(id), BlankRelease::Released);
    }
    app.bind_task_root(reopened);
    app.agents_overview
        .pins_by_backend
        .insert(owner, OverviewPins::shared(vec![pinned]));
    app.release_abandoned_startup(&mut backends).await;
    assert!(app.threads.overview.pending_blank_releases.is_empty());
    assert_eq!(
        app.threads.overview.threads,
        HashMap::from([(pinned, None), (reopened, None)])
    );
}

#[tokio::test]
async fn root_switch_loads_local_preferences_from_disk() -> Result<()> {
    use crate::app::owned_transcript::tests::mouse;
    use crate::app::test_support::side_frame;
    use crate::app::tests::drain_app_events;

    // Keep the large setup and root-switch futures off the test thread's stack.
    let (mut app, mut events, _ops) = Box::pin(make_test_app_with_channels()).await;
    trust_fixture_folders(&mut app);
    app.local_settings.tui.animations = false;
    app.local_settings.tui.close_command_center_on_chat_switch = true;
    std::fs::write(
        &app.local_settings.user_config_path,
        "thread_unload_delay_secs = 0\n",
    )?;
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let previous = Box::pin(app_server.start_thread(&app.config)).await?;
    let startup = previous.session.thread_id;
    app.pending_startup_thread_start = true;
    app.handle_startup_thread_started(&mut app_server, Ok(previous))
        .await?;
    let target_thread_id = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            app.config.codex_home.as_path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Target task",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
        )
        .expect("materialize target rollout"),
    )?;
    std::fs::write(
        app.local_settings.user_config_path.as_path(),
        "thread_unload_delay_secs = 0\n[features]\ntui_workspace = true\n[tui]\nanimations = false\ntheme = \"dracula\"\nresume_cwd = \"session\"\n[history]\npersistence = \"none\"\n",
    )?;
    let config = Box::pin(app.rebuild_config_for_cwd(app.config.cwd.to_path_buf())).await?;
    let wide = Size::new(/*width*/ 100, /*height*/ 24);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(wide)?;
    tui.set_owned_screen(/*owned*/ true)?;
    let expected = crate::test_support::client_settings(&config).for_tui(&tui);
    app.config.features.enable(Feature::TuiWorkspace)?;
    app.local_settings.transcript_mode = tui.transcript_mode();
    for id in [startup, target_thread_id] {
        let row = app_server.thread_read(id, /*include_turns*/ false).await?;
        app.threads.overview.threads.insert(id, Some(row));
    }
    app.open_agents_overview(&app_server);
    let dock = side_frame(&mut app, &mut tui, wide)?;
    let row = command_center::painted_row(&dock, "Target task");
    let click = mouse(
        MouseEventKind::Down(MouseButton::Left),
        /*column*/ 6,
        row,
    );
    Box::pin(app.handle_tui_event(&mut tui, &mut app_server, click)).await?;
    Box::pin(drain_app_events(
        &mut app,
        &mut tui,
        &mut app_server,
        &mut events,
    ))
    .await?;
    assert!(!app.agents_overview.workspace.is_open());
    assert_eq!(app.current_displayed_thread_id(), Some(target_thread_id));
    assert_eq!(app.local_settings, expected);
    assert_eq!(app.chat_widget.local_settings, expected);

    // This draft fits on a single line only after the wide dock has closed.
    let draft = "Summarize the changes so far and list the questions we still need to answer.";
    let paste = TuiEvent::Paste(draft.into());
    Box::pin(app.handle_tui_event(&mut tui, &mut app_server, paste)).await?;
    let frame = side_frame(&mut app, &mut tui, wide)?;
    assert!(app.conversation_frame.command_center.is_none());
    let composer = frame
        .lines()
        .find(|line| line.contains("Summarize"))
        .unwrap();
    insta::assert_snapshot!(composer, @"› Summarize the changes so far and list the questions we still need to answer.");

    app.bind_test_backend(app_server.backend_id());
    let mut backends =
        crate::app::backend_sessions::BackendSessions::from_initial(app_server, Vec::new());
    app.release_abandoned_startup(&mut backends).await;
    let server = backends.session_at_mut(backends.registered_slot(app.selected_backend_id()));
    let thread = server.thread_read(startup, /*include_turns*/ false).await?;
    let live = Box::pin(app.live_blank_session(&mut tui, server, startup, &thread)).await;
    assert!(live.is_none());
    let current = app.task_root;
    let overview = &mut app.threads.overview;
    assert!(overview.blank_sessions.contains_key(&startup));
    tokio::time::timeout(
        Duration::from_secs(/*secs*/ 5),
        overview.wait_for_blank_release(current),
    )
    .await?;
    assert!(!overview.blank_sessions.contains_key(&startup));
    app.release_abandoned_startup(&mut backends).await;
    let server = backends.session_at_mut(backends.registered_slot(app.selected_backend_id()));
    app.open_agents_overview(server);
    assert_eq!(app.overview_selected_thread_id(), Some(target_thread_id));
    let rows = &app.threads.overview.threads;
    let titles = app
        .agents_overview
        .visible_thread_ids
        .iter()
        .map(|id| rows[id].as_ref().unwrap().preview.as_str())
        .collect::<Vec<_>>();
    insta::assert_snapshot!(format!("{titles:?}"), @r#"["Target task"]"#);
    tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
        while let Some(event) = server.next_event().await {
            if matches!(event.event, AppServerEvent::ServerNotification(n)
                if matches!(*n, ServerNotification::ThreadClosed(ref closed) if closed.thread_id == startup.to_string())) {
                return;
            }
        }
        panic!("event stream ended before startup thread closed");
    }).await?;
    let read = server.thread_read(startup, /*include_turns*/ false).await;
    assert!(read.is_err());

    // A call on another task must not keep abandoned editors subscribed.
    crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, target_thread_id);
    tui.pause_events();
    Box::pin(app.new_agents_overview_session(&mut tui, server, /*cwd*/ None)).await?;
    let slot = backends.registered_slot(app.selected_backend_id());
    for _ in 0..3 {
        let abandoned = app.root_thread_id().unwrap();
        let server = backends.session_at_mut(slot);
        Box::pin(app.handle_event(&mut tui, server, AppEvent::NewSession { name: None })).await?;
        assert_eq!(app.voice_owner_thread_id(), Some(target_thread_id));
        app.release_abandoned_startup(&mut backends).await;
        assert!(app.threads.overview.blank_sessions.contains_key(&abandoned));
        let current = app.task_root;
        tokio::time::timeout(
            Duration::from_secs(/*secs*/ 5),
            app.threads.overview.wait_for_blank_release(current),
        )
        .await?;
        app.release_abandoned_startup(&mut backends).await;
        assert!(!app.threads.overview.blank_sessions.contains_key(&abandoned));
        let server = backends.session_at_mut(slot);
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            loop {
                let event = server.next_event().await.expect("server still running");
                let closed = matches!(&event.event, AppServerEvent::ServerNotification(n)
                    if matches!(n.as_ref(), ServerNotification::ThreadClosed(c) if c.thread_id == abandoned.to_string()));
                app.handle_backend_event(server, event).await;
                if closed { break; }
            }
        }).await?;
        let overview = &app.threads.overview;
        assert!(!overview.threads.contains_key(&abandoned));
        assert!(!overview.removed_threads.contains(&abandoned));
        assert!(!overview.dispatched_requests.contains_key(&abandoned));
        assert!(!overview.refresh_thread_ids.contains(&abandoned));
    }
    backends.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn root_switch_preserves_idle_root_with_running_subagent() -> Result<()> {
    let mut app = make_test_app().await;
    trust_fixture_folders(&mut app);
    let mut app_server = Box::pin(crate::start_embedded_app_server_for_picker(
        app.chat_widget.config_ref(),
    ))
    .await?;
    let previous = app_server.start_thread(&app.config).await?;
    let previous_root_id = previous.session.thread_id;
    app.enqueue_primary_thread_session(previous.session, previous.turns)
        .await?;
    let target_thread_id = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            app.config.codex_home.as_path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Target task",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
        )
        .expect("materialize target rollout"),
    )?;
    let target = app_server
        .resume_thread(
            &app.local_settings,
            app.config.clone(),
            target_thread_id,
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        )
        .await?;
    let child_id = ThreadId::new();
    let idle_child_id = ThreadId::new();
    app.ensure_thread_channel(idle_child_id);
    app.upsert_agent_picker_thread(
        child_id, /*agent_nickname*/ None, /*agent_role*/ None, /*is_closed*/ false,
    );
    app.agents_mut().mark_running(child_id);
    app.bind_thread_view(Some(child_id));
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.select_agents_overview_thread(&mut tui, &mut app_server, target.session.thread_id)
        .await?;

    assert!(
        app.threads
            .overview
            .dispatched_requests
            .contains_key(&idle_child_id)
    );
    app.handle_app_server_event(
        &app_server,
        AppServerEvent::ServerRequest(Box::new(ServerRequest::DynamicToolCall {
            request_id: RequestId::Integer(99),
            params: DynamicToolCallParams {
                supported_result_format: None,
                thread_id: idle_child_id.to_string(),
                turn_id: "turn".into(),
                call_id: "call".into(),
                namespace: None,
                tool: "test".into(),
                arguments: serde_json::Value::Null,
            },
        })),
    )
    .await;
    assert!(app.threads.overview.dispatched_requests[&idle_child_id].is_empty());
    let response: ThreadUnsubscribeResponse = app_server
        .request_handle()
        .request_typed(ClientRequest::ThreadUnsubscribe {
            request_id: RequestId::String("verify-root-subscription".to_string()),
            params: ThreadUnsubscribeParams {
                thread_id: previous_root_id.to_string(),
            },
        })
        .await?;
    assert_eq!(response.status, ThreadUnsubscribeStatus::Unsubscribed);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn overview_resumes_without_reapplying_launch_permissions() -> Result<()> {
    let mut app = Box::pin(make_test_app()).await;
    trust_fixture_folders(&mut app);
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        "[tui]\nresume_cwd = \"session\"\n",
    )?;
    let mut server_config = app.config.clone();
    server_config
        .permissions
        .set_permission_profile(PermissionProfile::workspace_write())?;
    server_config
        .permissions
        .approval_policy
        .set(codex_protocol::protocol::AskForApproval::Never)?;
    let mut thread_ids = Vec::new();
    for day in 1..=2 {
        thread_ids.push(ThreadId::from_string(
            &app_test_support::create_fake_rollout(
                &server_config.codex_home,
                &format!("2025-01-{day:02}T12-00-00"),
                &format!("2025-01-{day:02}T12:00:00Z"),
                "Historical session",
                Some(&server_config.model_provider_id),
                /*git_info*/ None,
            )
            .expect("create historical session"),
        )?);
    }
    let mut app_server =
        Box::pin(crate::start_embedded_app_server_for_picker(&server_config)).await?;
    let loaded = Box::pin(app_server.resume_thread(
        &crate::test_support::client_settings(&server_config),
        server_config.clone(),
        thread_ids[0],
        crate::app_server_session::ResumeModelSettings::RestoreFromThread,
    ))
    .await?
    .session;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    for thread_id in thread_ids {
        app.runtime_approvals_reviewer_override = Some(ApprovalsReviewer::AutoReview);
        app.harness_overrides.sandbox_mode =
            Some(codex_protocol::config_types::SandboxMode::ReadOnly);
        app.harness_overrides.approval_policy =
            Some(codex_protocol::protocol::AskForApproval::UnlessTrusted);
        app.config
            .permissions
            .set_permission_profile(PermissionProfile::read_only())?;
        app.runtime_permission_profile_override =
            Some(RuntimePermissionProfileOverride::from_config(&app.config));
        app.runtime_approval_policy_override = Some(RuntimeApprovalPolicyOverride::Explicit(
            AskForApproval::UnlessTrusted,
        ));
        Box::pin(app.select_agents_overview_thread(&mut tui, &mut app_server, thread_id)).await?;
        let observed = Box::pin(app_server.resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        ))
        .await?
        .session;
        assert_eq!(
            (
                app.root_thread_id(),
                observed.permission_profile,
                observed.approval_policy,
                observed.approvals_reviewer
            ),
            (
                Some(thread_id),
                loaded.permission_profile.clone(),
                loaded.approval_policy,
                loaded.approvals_reviewer
            ),
        );
        assert_eq!(app.runtime_approvals_reviewer_override, None);
        assert_eq!(
            app.chat_widget
                .config_ref()
                .permissions
                .approval_policy
                .value(),
            loaded.approval_policy.to_core()
        );
    }
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn overview_cold_resume_honors_working_directory_selection() -> Result<()> {
    for (mode, cli_cwd, runtime_cwd) in [
        ("current", false, false),
        ("session", true, false),
        ("session", true, true),
        ("session", false, true),
        ("session", false, false),
    ] {
        // Keep the large setup and cold-resume futures off the Windows test stack.
        let mut app = Box::pin(make_test_app()).await;
        trust_fixture_folders(&mut app);
        let chosen = app.config.codex_home.join("chosen");
        let overridden = app.config.codex_home.join("overridden");
        std::fs::create_dir(&chosen)?;
        std::fs::create_dir(&overridden)?;
        std::fs::write(
            app.config.codex_home.join("config.toml"),
            format!("[tui]\nresume_cwd = \"{mode}\"\n"),
        )?;
        crate::legacy_core::config::set_project_trust_level(
            app.config.codex_home.as_path(),
            &chosen,
            codex_protocol::config_types::TrustLevel::Trusted,
        )
        .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
        let thread_id = ThreadId::from_string(
            &app_test_support::create_fake_rollout(
                &app.config.codex_home,
                "2025-01-01T12-00-00",
                "2025-01-01T12:00:00Z",
                "Historical session",
                Some(&app.config.model_provider_id),
                /*git_info*/ None,
            )
            .expect("create historical session"),
        )?;
        let mut app_server =
            Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        app.launch_cwd = chosen.to_path_buf();
        app.harness_overrides.cwd = cli_cwd.then(|| {
            if runtime_cwd {
                overridden.to_path_buf()
            } else {
                chosen.to_path_buf()
            }
        });
        app.runtime_working_directory_override = runtime_cwd.then(|| chosen.to_path_buf());
        let expected_cwd = if mode == "current" || cli_cwd {
            chosen
        } else {
            test_path_buf("/").abs()
        };
        let mut tui = crate::tui::test_support::make_test_tui()?;
        // On this current-thread runtime, the server cannot answer until we yield. Cancel the
        // pending selection to release its terminal borrow and inspect what the user sees now.
        let mut selection =
            Box::pin(app.select_agents_overview_thread(&mut tui, &mut app_server, thread_id));
        assert!(futures::poll!(&mut selection).is_pending());
        drop(selection);
        let pending_loading =
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal).clone();
        Box::pin(app.select_agents_overview_thread(&mut tui, &mut app_server, thread_id)).await?;
        // The widget replacement clears the terminal; feedback must remain until the next draw.
        let loading =
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal).clone();
        assert_eq!(pending_loading, loading);
        let loading_text = loading
            .content
            .chunks(usize::from(loading.area.width))
            .map(|row| {
                row.iter()
                    .map(ratatui::buffer::Cell::symbol)
                    .collect::<String>()
            })
            .map(|line| line.trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        insta::allow_duplicates! {
            insta::assert_snapshot!(loading_text.trim_end(), @"Loading task…");
        }
        Box::pin(app.handle_tui_event(&mut tui, &mut app_server, TuiEvent::Draw)).await?;
        assert_ne!(
            crate::custom_terminal::test_support::last_rendered_buffer(&tui.terminal),
            &loading,
        );
        let observed = Box::pin(app_server.resume_thread(
            &app.local_settings,
            app.config.clone(),
            thread_id,
            crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
        ))
        .await?
        .session;
        assert_eq!(
            (app.config.cwd.clone(), observed.cwd),
            (expected_cwd.clone(), expected_cwd.into()),
        );
        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn restored_server_permission_profile_survives_cd_without_turn_override() -> Result<()> {
    let mut app = make_test_app().await;
    let destination = app.config.codex_home.join("destination");
    std::fs::create_dir(&destination)?;
    crate::legacy_core::config::set_project_trust_level(
        app.config.codex_home.as_path(),
        &destination,
        codex_protocol::config_types::TrustLevel::Trusted,
    )
    .map_err(|error| color_eyre::eyre::eyre!(error.to_string()))?;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let previous = app_server.start_thread(&app.config).await?;
    app.enqueue_primary_thread_session(previous.session, previous.turns)
        .await?;
    let target = app_server.start_thread(&app.config).await?;
    let target_thread_id = target.session.thread_id;
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.select_agents_overview_thread(&mut tui, &mut app_server, target_thread_id)
        .await?;
    app.config
        .permissions
        .set_permission_profile(PermissionProfile::read_only())?;
    app.chat_widget.set_permission_profile_with_active_profile(
        PermissionProfile::read_only(),
        /*active_permission_profile*/ None,
    )?;
    app.runtime_permission_profile_override = Some(
        RuntimePermissionProfileOverride::from_restored_config(app.chat_widget.config_ref()),
    );

    assert_eq!(
        app.chat_widget
            .config_ref()
            .permissions
            .effective_permission_profile(),
        PermissionProfile::read_only()
    );
    assert_eq!(
        app.runtime_permission_profile_override
            .as_ref()
            .map(|profile| profile.turn_override),
        Some(RuntimePermissionProfileTurnOverride::Preserve)
    );
    assert_eq!(
        App::turn_permissions_override_from_config(
            app.chat_widget.config_ref(),
            /*active_permission_profile*/ None,
            app.runtime_permission_profile_override
                .as_ref()
                .and_then(RuntimePermissionProfileOverride::turn_permission_profile),
        ),
        TurnPermissionsOverride::Preserve
    );

    app.change_working_directory(&mut tui, &mut app_server, destination.clone())
        .await;

    assert_eq!(app.chat_widget.config_ref().cwd, destination);
    assert_eq!(
        app.chat_widget
            .config_ref()
            .permissions
            .effective_permission_profile(),
        PermissionProfile::read_only()
    );

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancelling_resume_picker_preserves_command_center_state() -> Result<()> {
    for primary_thread_id in [None, Some(ThreadId::new())] {
        let mut app = make_test_app().await;
        app.config.disable_paste_burst = true;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = crate::app_event_sender::AppEventSender::new(event_tx);
        app.task_root = primary_thread_id.map(|id| app.selected_backend_id().thread(id));
        let threads = ["First task", "Second task"].map(|name| {
            overview_thread(
                ThreadId::new(),
                /*parent_thread_id*/ None,
                name,
                ThreadStatus::Idle,
            )
        });
        let selected = ThreadId::from_string(&threads[1].id).unwrap();
        let view = app.agents_overview_view(threads.into(), Some(selected));
        app.chat_widget.show_bottom_pane_view(Box::new(view));
        for key in [
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('S'), KeyModifiers::NONE),
            KeyCode::Esc.into(),
        ] {
            app.chat_widget.handle_key_event(key);
        }
        let before = render_bottom_popup(&app.chat_widget, /*width*/ 96);
        let selection = app
            .chat_widget
            .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID);
        while event_rx.try_recv().is_ok() {}
        app.chat_widget
            .handle_key_event(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        assert!(matches!(
            event_rx.try_recv(),
            Ok(AppEvent::OpenResumePicker)
        ));
        assert!(event_rx.try_recv().is_err());
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        for selection in [SessionSelection::StartFresh, SessionSelection::Exit] {
            assert!(matches!(
                app.apply_resume_picker_selection(&mut tui, &mut server, selection)
                    .await?,
                AppRunControl::Continue
            ));
            app.chat_widget.pre_draw_tick();
            assert_eq!(render_bottom_popup(&app.chat_widget, /*width*/ 96), before);
        }
        server.shutdown().await?;
        assert_eq!(
            app.chat_widget
                .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID),
            selection
        );
    }
    Ok(())
}

#[tokio::test]
async fn command_center_cursor_tracks_fixed_footer() {
    let app = make_test_app().await;
    let mut view = app.agents_overview_view(
        vec![overview_thread(
            ThreadId::new(),
            /*parent_thread_id*/ None,
            "Task",
            ThreadStatus::Idle,
        )],
        /*selected_thread_id*/ None,
    );
    for (key, label) in [('/', "Search ›"), ('r', "Rename ›")] {
        view.handle_key_event(KeyCode::Esc.into());
        view.handle_key_event(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
        for width in [48, 96, 120] {
            let area =
                ratatui::layout::Rect::new(/*x*/ 0, /*y*/ 0, width, /*height*/ 24);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            view.render(area, &mut buffer);
            let prompt_row = buffer
                .content()
                .chunks(usize::from(width))
                .position(|row| {
                    row.iter()
                        .map(ratatui::buffer::Cell::symbol)
                        .collect::<String>()
                        .contains(label)
                })
                .expect("rendered prompt");
            assert_eq!(
                view.cursor_pos(area).map(|(_, y)| usize::from(y)),
                Some(prompt_row)
            );
            assert!(area.contains(view.cursor_pos(area).unwrap().into()));
        }
    }
}

#[tokio::test]
async fn empty_command_center_can_open_resume_picker() {
    let mut app = make_test_app().await;
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(event_tx);
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    while event_rx.try_recv().is_ok() {}
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(AppEvent::OpenResumePicker)
    ));
    // Crossterm labels forward Delete as "fwd del" on macOS and "del" elsewhere.
    let rendered =
        normalize_agent_center_snapshot(render_bottom_popup(&app.chat_widget, /*width*/ 48))
            .replace("fwd del", "del");
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_snapshot!("agents_overview_empty_narrow", rendered);
    });
}

#[tokio::test]
async fn resuming_active_session_closes_command_center() -> Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    app.bind_thread_view(Some(thread_id));
    app.bind_task_root(thread_id);
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let backend_id = server.backend_id();
    assert!(matches!(
        app.apply_resume_picker_selection(
            &mut tui,
            &mut server,
            SessionSelection::Resume(SessionTarget {
                backend_id,
                path: None,
                thread_id,
                cwd: None,
                history_mode: None,
            })
        )
        .await?,
        AppRunControl::Continue
    ));
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID),
        None
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn resume_failure_keeps_command_center_available() {
    let mut app = make_test_app().await;
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let before = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    app.add_session_picker_error("The session is unavailable.".to_string());
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_snapshot!("agents_overview_resume_error", render_bottom_popup(&app.chat_widget, /*width*/ 96));
    });
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(render_bottom_popup(&app.chat_widget, /*width*/ 96), before);
}

#[tokio::test]
async fn resume_round_trip_preserves_input_and_dispatches_idle_queue() -> Result<()> {
    check_resume_round_trip(ResumeRoundTrip::CompleteWhileAway).await
}

#[tokio::test]
async fn resume_round_trip_drains_buffered_completion_without_sending_on_other_thread() -> Result<()>
{
    check_resume_round_trip(ResumeRoundTrip::BufferCompletion).await
}

#[tokio::test]
async fn resume_round_trip_keeps_buffered_esc_retry_on_original_thread() -> Result<()> {
    check_resume_round_trip(ResumeRoundTrip::BufferInterruption).await
}

#[derive(PartialEq, Eq)]
enum ResumeRoundTrip {
    CompleteWhileAway,
    BufferCompletion,
    BufferInterruption,
}

async fn check_resume_round_trip(round_trip: ResumeRoundTrip) -> Result<()> {
    use codex_app_server_protocol::RequestId;
    use codex_app_server_protocol::TurnStartParams;
    use codex_app_server_protocol::TurnStartResponse;
    use codex_app_server_protocol::TurnStatus;
    use codex_model_provider_info::ModelProviderInfo;
    use core_test_support::responses;
    use core_test_support::streaming_sse::StreamingSseChunk;
    use core_test_support::streaming_sse::start_streaming_sse_server;

    async fn wait_for_turn_status(
        server: &mut AppServerSession,
        outgoing: ThreadId,
        status: TurnStatus,
    ) -> Result<codex_app_server_protocol::Turn> {
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            loop {
                let thread = server.thread_read(outgoing, /*include_turns*/ true).await?;
                if let Some(turn) = thread.turns.into_iter().last()
                    && turn.status == status
                {
                    break Ok::<_, color_eyre::eyre::Report>(turn);
                }
                tokio::task::yield_now().await;
            }
        })
        .await?
    }

    let interrupted = round_trip == ResumeRoundTrip::BufferInterruption;
    let requests_before_return = if interrupted { 1 } else { 2 };
    let steer_text = "Steer for the first task";
    let (release, gate) = tokio::sync::oneshot::channel();
    let (responses_server, _completions) = start_streaming_sse_server(vec![
        vec![
            StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![responses::ev_response_created("running")]),
            },
            StreamingSseChunk {
                gate: Some(gate),
                body: responses::sse(vec![responses::ev_completed("running")]),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![responses::ev_completed("steer")]),
        }],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![responses::ev_completed("follow-up")]),
        }],
    ])
    .await;
    let (mut app, mut events, _ops) = Box::pin(make_test_app_with_channels()).await;
    trust_fixture_folders(&mut app);
    app.config.model = Some("gpt-5.2".into());
    app.config.model_provider_id = "resume-test".into();
    app.config.model_provider = ModelProviderInfo {
        name: "Resume test".into(),
        base_url: Some(format!("{}/v1", responses_server.uri())),
        request_max_retries: Some(0),
        stream_max_retries: Some(0),
        ..ModelProviderInfo::default()
    };
    app_test_support::MockResponsesConfig::new(responses_server.uri())
        .with_model("gpt-5.2")
        .with_model_provider("resume-test")
        .with_provider_name("Resume test")
        .with_extra_config("[tui]\nresume_cwd = \"current\"")
        .write(app.config.codex_home.as_path())?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let backend_id = server.backend_id();
    app.bind_test_backend(backend_id);
    let mut targets = Vec::new();
    for (timestamp, name) in [
        ("2025-01-05T12-00-00", "First task"),
        ("2025-01-05T13-00-00", "Second task"),
    ] {
        let id = app_test_support::create_fake_rollout(
            app.config.codex_home.as_path(),
            timestamp,
            "2025-01-05T12:00:00Z",
            name,
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
        )
        .expect("saved rollout");
        targets.push(SessionTarget {
            backend_id,
            path: Some(app_test_support::rollout_path(
                app.config.codex_home.as_path(),
                timestamp,
                &id,
            )),
            thread_id: ThreadId::from_string(&id)?,
            cwd: None,
            history_mode: None,
        });
    }
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut expected_states = Vec::new();
    let mut release = Some(release);
    for target in targets.iter().chain(&targets) {
        if round_trip != ResumeRoundTrip::CompleteWhileAway
            && expected_states.len() == targets.len()
            && target.thread_id == targets[1].thread_id
        {
            let outgoing = targets[0].thread_id;
            assert_eq!(app.chat_widget.thread_id(), Some(outgoing));
            assert_eq!(
                app.chat_widget
                    .capture_thread_input_state()
                    .unwrap()
                    .pending_steers
                    .len(),
                1
            );
            tokio::time::timeout(
                Duration::from_secs(/*secs*/ 5),
                responses_server.wait_for_request_count(requests_before_return),
            )
            .await?;
            assert_eq!(
                responses_server.requests().await.len(),
                requests_before_return
            );
            let status = if interrupted {
                let turn_id = app
                    .chat_widget
                    .last_turn_id()
                    .expect("running turn")
                    .to_owned();
                app.chat_widget
                    .handle_key_event(KeyEvent::from(KeyCode::Esc));
                assert!(
                    std::iter::from_fn(|| events.try_recv().ok())
                        .any(|event| matches!(event, AppEvent::CodexOp(AppCommand::Interrupt)))
                );
                server.turn_interrupt(outgoing, turn_id).await?;
                TurnStatus::Interrupted
            } else {
                release.take().unwrap().send(()).unwrap();
                TurnStatus::Completed
            };
            let turn = wait_for_turn_status(&mut server, outgoing, status).await?;
            drop(release.take());
            // Route the real completion to A's receiver, leaving it buffered across the switch.
            app.enqueue_thread_notification(
                outgoing,
                ServerNotification::TurnCompleted(
                    codex_app_server_protocol::TurnCompletedNotification {
                        thread_id: outgoing.to_string(),
                        turn,
                    },
                ),
            )
            .await?;
            assert!(app.has_queued_thread_events());
        }
        let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
        app.chat_widget.show_bottom_pane_view(Box::new(view));
        Box::pin(app.apply_resume_picker_selection(
            &mut tui,
            &mut server,
            SessionSelection::Resume(target.clone()),
        ))
        .await?;
        assert_eq!(app.chat_widget.thread_id(), Some(target.thread_id));
        if expected_states.len() < targets.len() {
            assert_eq!(app.chat_widget.composer_text_with_pending(), "");
            assert!(app.chat_widget.queued_user_message_texts().is_empty());
            let running_turn = if target.thread_id == targets[0].thread_id {
                let response = server
                    .request_handle()
                    .request_typed::<TurnStartResponse>(ClientRequest::TurnStart {
                        request_id: RequestId::String(Uuid::new_v4().to_string()),
                        params: TurnStartParams {
                            thread_id: target.thread_id.to_string(),
                            input: vec![codex_app_server_protocol::UserInput::Text {
                                text: "Keep working".into(),
                                text_elements: Vec::new(),
                            }],
                            ..Default::default()
                        },
                    })
                    .await?;
                tokio::time::timeout(
                    Duration::from_secs(/*secs*/ 5),
                    responses_server.wait_for_request_count(/*count*/ 1),
                )
                .await?;
                Some(response.turn)
            } else {
                None
            };
            app.chat_widget.handle_server_notification(
                ServerNotification::TurnStarted(
                    codex_app_server_protocol::TurnStartedNotification {
                        thread_id: target.thread_id.to_string(),
                        turn: running_turn.unwrap_or_else(|| codex_app_server_protocol::Turn {
                            id: "turn-with-follow-up".to_string(),
                            client_turn_id: None,
                            root_turn_id: None,
                            items_view: codex_app_server_protocol::TurnItemsView::Full,
                            items: Vec::new(),
                            status: codex_app_server_protocol::TurnStatus::InProgress,
                            error: None,
                            started_at: None,
                            completed_at: None,
                            duration_ms: None,
                        }),
                    },
                ),
                /*replay_kind*/ None,
            );
            let follow_up = format!("Follow-up for {}", target.thread_id);
            app.chat_widget.apply_external_edit(follow_up.clone());
            app.chat_widget
                .handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            assert_eq!(app.chat_widget.queued_user_message_texts(), vec![follow_up]);
            app.chat_widget
                .apply_external_edit(format!("Draft for {}", target.thread_id));
            if target.thread_id != targets[0].thread_id {
                let mut input_state = app.chat_widget.capture_thread_input_state().unwrap();
                // Recovered follow-ups stay paused until the user explicitly submits them.
                input_state.recovered_queue = true;
                app.chat_widget.restore_thread_input_state(
                    Some(input_state),
                    crate::chatwidget::ThreadInputStateRestoreMode {
                        preserve_in_flight_turn: false,
                    },
                );
            }
            expected_states.push(app.chat_widget.capture_thread_input_state());
        } else {
            let index = targets
                .iter()
                .position(|t| t.thread_id == target.thread_id)
                .unwrap();
            assert_eq!(
                app.chat_widget.capture_thread_input_state(),
                expected_states[index]
            );
            if target.thread_id == targets[0].thread_id {
                app.chat_widget.apply_external_edit(steer_text.to_string());
                app.chat_widget
                    .handle_key_event(KeyEvent::from(KeyCode::Enter));
                let steer_event = std::iter::from_fn(|| events.try_recv().ok())
                    .find(|event| matches!(event, AppEvent::CodexOp(AppCommand::UserTurn { .. })))
                    .expect("steer submission");
                // Leave the steer uncommitted when exercising Esc's retry path.
                if !interrupted {
                    Box::pin(app.handle_event(&mut tui, &mut server, steer_event)).await?;
                }
                app.chat_widget
                    .apply_external_edit(format!("Draft for {}", target.thread_id));
            }
        }
    }
    assert_eq!(app.chat_widget.thread_id(), Some(targets[1].thread_id));
    if let Some(release) = release {
        let outgoing = targets[0].thread_id;
        assert_eq!(
            app.threads.input_states[&app.thread_view_key(outgoing)]
                .pending_steers
                .len(),
            1
        );
        tokio::time::timeout(
            Duration::from_secs(/*secs*/ 5),
            responses_server.wait_for_request_count(/*count*/ 2),
        )
        .await?;
        // Simulate missing the completion while the first task is in the background.
        release.send(()).unwrap();
        wait_for_turn_status(&mut server, outgoing, TurnStatus::Completed).await?;
        app.handle_app_server_event(&server, AppServerEvent::Lagged { skipped: 1 })
            .await;
    }
    assert_eq!(
        responses_server.requests().await.len(),
        requests_before_return
    );
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(
            event,
            AppEvent::CodexOp(AppCommand::UserTurn { .. })
        ));
    }
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::ResumeSessionByIdOrName(targets[0].thread_id.to_string()),
    ))
    .await?;
    assert_eq!(app.active_thread_id(), Some(targets[0].thread_id));
    let mut submitted = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AppEvent::CodexOp(AppCommand::UserTurn { ref items, .. }) = event {
            submitted.push(items.clone());
            Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        }
    }
    let follow_up = format!("Follow-up for {}", targets[0].thread_id);
    let expected_text = if interrupted {
        steer_text.to_string()
    } else {
        follow_up.clone()
    };
    assert_eq!(
        submitted,
        vec![vec![codex_app_server_protocol::UserInput::Text {
            text: expected_text,
            text_elements: Vec::new(),
        }]]
    );
    tokio::time::timeout(
        Duration::from_secs(/*secs*/ 5),
        responses_server.wait_for_request_count(requests_before_return + 1),
    )
    .await?;
    assert_eq!(
        responses_server.requests().await.len(),
        requests_before_return + 1
    );
    if interrupted {
        assert_eq!(app.chat_widget.queued_user_message_texts(), [follow_up]);
    }
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        format!("Draft for {}", targets[0].thread_id)
    );
    server.shutdown().await?;
    responses_server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn command_center_handles_resume_failure_and_success() -> Result<()> {
    let mut app = Box::pin(make_test_app()).await;
    trust_fixture_folders(&mut app);
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        "[tui]\nresume_cwd = \"current\"\n",
    )?;
    let timestamp = "2025-01-05T12-00-00";
    let id = app_test_support::create_fake_rollout(
        app.config.codex_home.as_path(),
        timestamp,
        "2025-01-05T12:00:00Z",
        "Saved task",
        Some(&app.config.model_provider_id),
        /*git_info*/ None,
    )
    .expect("saved rollout");
    let thread_id = ThreadId::from_string(&id)?;
    let path = app_test_support::rollout_path(app.config.codex_home.as_path(), timestamp, &id);
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let backend_id = server.backend_id();
    assert!(matches!(
        Box::pin(app.apply_resume_picker_selection(
            &mut tui,
            &mut server,
            SessionSelection::Resume(SessionTarget {
                backend_id,
                path: None,
                thread_id: ThreadId::new(),
                cwd: None,
                history_mode: None,
            })
        ))
        .await?,
        AppRunControl::Continue
    ));
    assert!(
        app.chat_widget
            .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID)
            .is_some()
    );
    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 96).contains("Unable to resume session")
    );
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(
        Box::pin(app.apply_resume_picker_selection(
            &mut tui,
            &mut server,
            SessionSelection::Resume(SessionTarget {
                backend_id,
                path: Some(path),
                thread_id,
                cwd: None,
                history_mode: None,
            })
        ))
        .await?,
        AppRunControl::Continue
    ));
    assert_eq!(app.chat_widget.thread_id(), Some(thread_id));
    assert_eq!(
        app.chat_widget
            .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID),
        None
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn command_center_attach_conflict_opens_read_only_and_retries() -> Result<()> {
    let mut app = Box::pin(make_test_app()).await;
    crate::app::test_support::use_modal_agents_overview(&mut app);
    trust_fixture_folders(&mut app);
    std::fs::write(
        app.config.codex_home.join("config.toml"),
        "[tui]\nresume_cwd = \"current\"\n",
    )?;
    for cwd in [test_path_buf("/"), app.config.cwd.to_path_buf()] {
        crate::legacy_core::config::set_project_trust_level(
            app.config.codex_home.as_path(),
            &cwd,
            codex_protocol::config_types::TrustLevel::Trusted,
        )
        .map_err(std::io::Error::other)?;
    }
    let thread_id = ThreadId::from_string(
        &app_test_support::create_fake_rollout(
            app.config.codex_home.as_path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Saved task",
            Some(&app.config.model_provider_id),
            /*git_info*/ None,
        )
        .expect("saved task"),
    )?;
    let mut owner = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    Box::pin(owner.resume_thread(
        &app.local_settings,
        app.config.clone(),
        thread_id,
        crate::app_server_session::ResumeModelSettings::PreserveExistingThread,
    ))
    .await?;
    let thread = owner
        .thread_read(thread_id, /*include_turns*/ false)
        .await?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.bind_test_backend(server.backend_id());
    app.app_server_target = AppServerTarget::LocalDaemon {
        allow_embedded_fallback: true,
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
    };
    app.chat_widget.remote_connection =
        crate::status::remote_connection::remote_connection_status_value(
            &app.app_server_target,
            /*server_version*/ None,
        );
    app.threads
        .overview
        .threads
        .insert(thread_id, Some(thread.clone()));
    app.chat_widget.insert_str("Retained task draft");
    app.threads.input_states.insert(
        app.thread_view_key(thread_id),
        app.thread_views
            .current_mut()
            .chat_widget
            .capture_thread_input_state()
            .expect("task draft"),
    );
    app.threads.overview.dispatched_requests.insert(
        thread_id,
        vec![ServerRequest::ToolRequestUserInput {
            request_id: RequestId::Integer(42),
            params: ToolRequestUserInputParams {
                thread_id: thread_id.to_string(),
                turn_id: "turn".into(),
                item_id: "question".into(),
                questions: Vec::new(),
                is_blocking: true,
                auto_resolution_ms: None,
            },
        }]
        .into_iter()
        .map(|request| BufferedServerRequest::new(request, &server.request_handle()))
        .collect(),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let mut view = app.agents_overview_view(vec![thread], Some(thread_id));
    view.handle_key_event(KeyCode::Esc.into());
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let selection = app
        .chat_widget
        .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID);
    let mut tui = crate::tui::test_support::make_test_tui()?;

    // A confirmed Read Only choice supersedes --yolo, even while viewing another task.
    app.harness_overrides.sandbox_mode =
        Some(codex_protocol::config_types::SandboxMode::DangerFullAccess);
    app.harness_overrides.approval_policy = Some(AskForApproval::Never.to_core());
    app.chat_widget.set_permission_profile_with_active_profile(
        PermissionProfile::read_only(),
        Some(ActivePermissionProfile::read_only()),
    )?;
    app.chat_widget
        .set_approval_policy(AskForApproval::OnRequest);
    app.chat_widget
        .set_approvals_reviewer(ApprovalsReviewer::AutoReview);
    app.adopt_server_permissions();
    let expected_overrides = (
        app.runtime_approvals_reviewer_override,
        app.runtime_approval_policy_override,
        app.runtime_permission_profile_override.clone(),
    );
    app.chat_widget.handle_key_event(KeyCode::Right.into());
    let event = rx.try_recv()?;
    assert!(
        matches!(event, AppEvent::SelectAgentsOverviewThread { thread_id: id } if id == thread_id)
    );
    Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
    assert_eq!(app.chat_widget.thread_id(), Some(thread_id));
    assert!(app.chat_widget.is_external_writer_view());
    assert_eq!(
        app.threads.thread_event_channels[&thread_id].attachment(),
        ThreadEventAttachment::ExternalWriter
    );
    assert_eq!(
        app.threads.overview.dispatched_requests[&thread_id].len(),
        1
    );
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Retained task draft"
    );
    let turns = app.threads.thread_event_channels[&thread_id]
        .store
        .lock()
        .await
        .snapshot()
        .turns;
    assert!(serde_json::to_string(&turns)?.contains("Saved task"));
    insta::with_settings!({snapshot_path => "../snapshots"}, {
        insta::assert_snapshot!("agents_overview_attach_conflict", render_bottom_popup(&app.chat_widget, /*width*/ 96));
    });

    for key in [KeyCode::Left, KeyCode::Esc] {
        Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(key.into()))).await?;
        assert_eq!(
            app.chat_widget
                .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID),
            selection
        );

        // Opening the displayed task returns to the same frozen snapshot without retrying.
        Box::pin(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::SelectAgentsOverviewThread { thread_id },
        ))
        .await?;
    }
    assert!(app.chat_widget.no_modal_or_popup_active());
    assert!(app.chat_widget.is_external_writer_view());
    app.chat_widget.handle_paste(" should be ignored".into());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Retained task draft"
    );
    assert_eq!(
        app.threads.thread_event_channels[&thread_id]
            .store
            .lock()
            .await
            .snapshot()
            .turns,
        turns
    );

    // An explicit retry remains read-only while the other server owns the task.
    Box::pin(app.handle_key_event(&mut tui, &mut server, KeyCode::Char('r').into())).await;
    assert!(app.chat_widget.is_external_writer_view());
    assert_eq!(
        (
            app.runtime_approvals_reviewer_override,
            app.runtime_approval_policy_override,
            app.runtime_permission_profile_override.clone()
        ),
        expected_overrides,
    );
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Retained task draft"
    );
    assert!(
        server
            .thread_loaded_list(codex_app_server_protocol::ThreadLoadedListParams {
                cursor: None,
                limit: None,
            })
            .await?
            .data
            .is_empty()
    );

    // Buffered requests stay untouched while viewing; remove the synthetic request before retry.
    assert_eq!(
        app.threads
            .overview
            .dispatched_requests
            .remove(&thread_id)
            .unwrap()
            .len(),
        1
    );
    tui.pause_events();
    app.open_agents_overview(&server);
    Box::pin(app.new_agents_overview_session(&mut tui, &mut server, /*cwd*/ None)).await?;
    assert_ne!(app.chat_widget.thread_id().expect("new task"), thread_id);
    assert_eq!(
        app.chat_widget
            .config_ref()
            .permissions
            .active_permission_profile(),
        Some(ActivePermissionProfile::read_only())
    );
    assert_eq!(
        app.config.permissions.approval_policy.value(),
        AskForApproval::OnRequest.to_core()
    );
    Box::pin(app.select_agents_overview_thread(&mut tui, &mut server, thread_id)).await?;
    assert!(app.chat_widget.is_external_writer_view());
    owner.shutdown().await?;
    Box::pin(app.handle_key_event(&mut tui, &mut server, KeyCode::Char('r').into())).await;
    assert_eq!(app.chat_widget.thread_id(), Some(thread_id));
    assert!(!app.chat_widget.is_external_writer_view());
    assert_eq!(
        app.threads.thread_event_channels[&thread_id].attachment(),
        ThreadEventAttachment::Live
    );
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Retained task draft"
    );
    assert!(app.chat_widget.no_modal_or_popup_active());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn command_center_refresh_failure_is_inline_and_clears_on_success() -> Result<()> {
    let mut app = make_test_app().await;
    let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Keep searching".into());
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let before = render_bottom_popup(&app.chat_widget, /*width*/ 48);
    for result in [
        Err("unavailable".into()),
        Ok(AgentsOverviewThreadRefresh {
            cleared_unread: Vec::new(),
            threads: HashMap::new(),
            last_messages: HashMap::new(),
            recent_seed_complete: false,
            discovery: None,
            pinned_thread_ids: None,
        }),
    ] {
        let request_id = Uuid::new_v4();
        app.agents_overview.active_refresh = Some((request_id, server.backend_id()));
        app.apply_agents_overview_thread_refresh(&server, request_id, result);
        assert!(
            app.agents_overview
                .view_state
                .lock()
                .unwrap()
                .refresh_failed
        );
    }
    let notice = render_bottom_popup(&app.chat_widget, /*width*/ 32)
        .lines()
        .last()
        .unwrap()
        .to_owned();
    insta::assert_snapshot!(notice, @r"
  Error loading tasks
    ");
    let request_id = Uuid::new_v4();
    app.agents_overview.active_refresh = Some((request_id, server.backend_id()));
    app.apply_agents_overview_thread_refresh(
        &server,
        request_id,
        Ok(AgentsOverviewThreadRefresh {
            cleared_unread: Vec::new(),
            threads: HashMap::new(),
            last_messages: HashMap::new(),
            recent_seed_complete: true,
            discovery: Some(Default::default()),
            pinned_thread_ids: None,
        }),
    );
    assert_eq!(render_bottom_popup(&app.chat_widget, /*width*/ 48), before);
    server.shutdown().await?;
    Ok(())
}

pub(in crate::app) async fn next_rename_result(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> AppEvent {
    tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 10), async {
        loop {
            let event = events.recv().await.expect("rename completion");
            if matches!(event, AppEvent::ThreadNameSaved { .. }) {
                return event;
            }
        }
    })
    .await
    .expect("rename should settle")
}

#[tokio::test]
async fn command_center_and_chat_share_pending_renames() -> Result<()> {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let owner = BackendId::new();
    let (mut server, mut requests, _events) =
        overview_session_stub(owner, ThreadParamsMode::Remote);
    let id = ThreadId::new();
    app.backend_registry.observe(owner, id);
    attach_thread(&mut app, id);
    let row =
        |id, name| overview_thread(id, /*parent_thread_id*/ None, name, ThreadStatus::Idle);
    let thread = row(id, "Initial");
    let token = tokio_util::sync::CancellationToken::new();
    let writer = server.automatic_thread_name_writer(id, thread.name.clone());
    let mut fallback = std::pin::pin!(writer.save("Stale".into(), &token));
    assert!(fallback.as_mut().now_or_never().is_none());
    let read = requests.try_recv()?;
    let other = ThreadId::new();
    let neighbor = row(other, "Other");
    let rows = &mut app.threads.overview.threads;
    rows.insert(id, Some(thread.clone()));
    rows.insert(other, Some(neighbor.clone()));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.try_submit_active_thread_op_via_app_server(
        &mut server,
        id,
        &crate::app_command::AppCommand::set_thread_name("First edit".into()),
    )
    .await?;
    let first = requests.recv().await.unwrap();
    let old = serde_json::json!({"thread": thread});
    read.response.send(Ok(Ok(old))).unwrap();
    let view = app.agents_overview_view(vec![thread.clone(), neighbor], Some(id));
    app.agents_overview.visible_thread_ids = view.thread_ids();
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let rename = AppEvent::RenameAgentsOverviewThread {
        thread_id: id,
        name: "Latest edit".into(),
    };
    app.handle_event(&mut tui, &mut server, rename).await?;
    assert!(requests.try_recv().is_err());
    first.response.send(Ok(Ok(serde_json::json!({})))).unwrap();
    let second = requests.recv().await.unwrap();
    assert_eq!(fallback.now_or_never(), Some(()));
    app.handle_event(&mut tui, &mut server, next_rename_result(&mut events).await)
        .await?;
    // An echo from the earlier write and a stale list refresh must not hide the latest edit.
    let update = |name: &str| {
        let n = crate::app::thread_rename::name_update(id, Some(name.into()));
        AppServerEvent::ServerNotification(Box::new(n))
    };
    app.handle_app_server_event(&server, update("First edit"))
        .await;
    let view = app.agents_overview_view(vec![thread], Some(id));
    let rendered = command_center::screen(&view, /*width*/ 88, /*height*/ 16);
    let row = rendered
        .lines()
        .find(|line| line.contains("Latest edit"))
        .unwrap();
    let selected_title = row.trim().split("  ").next().unwrap();
    insta::assert_snapshot!(selected_title, @"› ○ Latest edit");
    assert_eq!(app.chat_widget.thread_name().unwrap(), "Latest edit");
    // A failed save must not pull focus back to the old row.
    app.chat_widget.handle_key_event(KeyCode::Down.into());
    assert_eq!(app.overview_selected_thread_id(), Some(other));
    // A newer server title on a background connection becomes the rollback point.
    app.bind_test_backend(BackendId::new());
    let event = crate::app_server_session::AppServerSessionEvent {
        backend_id: owner,
        event: update("External"),
    };
    app.handle_polled_backend_event(&server, event).await;
    app.bind_test_backend(owner);
    drop(second.response);
    app.handle_event(&mut tui, &mut server, next_rename_result(&mut events).await)
        .await?;
    let row = app.threads.overview.threads[&id].as_ref().unwrap();
    assert_eq!(row.name.as_deref(), Some("External"));
    assert_eq!(app.chat_widget.thread_name(), row.name);
    assert_eq!(app.overview_selected_thread_id(), Some(other));
    let state = app.agents_overview.view_state.lock().unwrap();
    assert_eq!(state.rename_target, None);
    Ok(())
}

#[tokio::test]
async fn delayed_rename_error_follows_its_thread() {
    let (mut app, mut events, _) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    let key = app.thread_view_key(thread_id);
    let (mut server, _pending, _) = overview_session_stub(key.backend_id, ThreadParamsMode::Remote);
    attach_thread(&mut app, thread_id);
    app.rename_thread(&mut server, thread_id, "Draft".into(), RenameOrigin::Chat);
    assert_eq!(app.chat_widget.thread_name().as_deref(), Some("Draft"));
    attach_thread(&mut app, ThreadId::new());
    app.disconnect_backend(key.backend_id);
    app.cancel_dynamic_tools_for_backend(key.backend_id);
    for id in [ThreadId::new(), thread_id, thread_id] {
        attach_thread(&mut app, id);
        app.restore_thread_rename();
        let deferred = app.threads.rename_errors.contains_key(&key);
        assert_eq!(deferred, id != thread_id);
    }
    let mut errors = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AppEvent::InsertHistoryCell(cell) = event {
            for line in cell.display_lines(/*width*/ 80) {
                if line.to_string().contains("Draft") {
                    errors.push(line.to_string());
                }
            }
        }
    }
    insta::assert_snapshot!(errors.join("\n"), @"■ Connection lost before confirming the title “Draft”.");
}

#[tokio::test]
async fn command_center_action_failures_remain_visible() -> Result<()> {
    let (mut app, mut events, _) = Box::pin(make_test_app_with_channels()).await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let thread_id = ThreadId::new();
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    for (event, expected) in [
        (
            AppEvent::SelectAgentsOverviewThread { thread_id },
            "is unavailable",
        ),
        (
            AppEvent::RenameAgentsOverviewThread {
                thread_id,
                name: "New name".into(),
            },
            "Failed to rename task",
        ),
        (
            AppEvent::StopAgentsOverviewThread { thread_id },
            "Failed to stop background task",
        ),
    ] {
        let rename = matches!(event, AppEvent::RenameAgentsOverviewThread { .. });
        if rename {
            // Submitting a rename exits history search, leaving no selected dashboard row.
            let found = overview_thread(
                thread_id,
                /*parent_thread_id*/ None,
                "Found",
                ThreadStatus::NotLoaded,
            );
            app.threads.overview.search_matches.insert(thread_id, found);
        }
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        if rename {
            let mut search = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
            search.handle_key_event(KeyCode::Char('/').into());
            search.handle_paste("New name".into());
            let id = {
                let state = app.agents_overview.view_state.lock().unwrap();
                state.history.as_ref().unwrap().scan_id
            };
            app.search_agents_overview(tui.frame_requester(), &server, id, /*limit*/ 10);
            assert_eq!(app.overview_selected_thread_id(), Some(thread_id));
            search.handle_key_event(KeyCode::Esc.into());
            app.repaint_agents_overview();
            let completed = next_rename_result(&mut events).await;
            app.handle_event(&mut tui, &mut server, completed).await?;
            let state = app.agents_overview.view_state.lock().unwrap();
            assert_eq!(
                (state.rename_target, state.input.text()),
                (Some(thread_id), "New name")
            );
        }
        let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 96);
        assert!(rendered.contains("Unable to complete action"), "{rendered}");
        assert!(rendered.contains(expected), "{rendered}");
        app.chat_widget.handle_key_event(KeyCode::Esc.into());
        if rename {
            app.chat_widget.handle_key_event(KeyCode::Esc.into());
            app.repaint_agents_overview();
            assert!(app.threads.overview.search_matches.is_empty());
        }
        assert!(
            render_bottom_popup(&app.chat_widget, /*width*/ 96).contains("Agent command center")
        );
    }
    // The retained primary task can also fail in the nested agent-attachment path.
    app.bind_task_root(thread_id);
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::SelectAgentsOverviewThread { thread_id },
    ))
    .await?;
    let rendered = render_bottom_popup(&app.chat_widget, /*width*/ 96);
    assert!(rendered.contains("Unable to complete action"), "{rendered}");
    assert!(rendered.contains("is no longer available"), "{rendered}");
    server.shutdown().await?;
    Ok(())
}
#[path = "agents_overview_actions_tests.rs"]
mod actions;

#[tokio::test]
async fn overview_fork_preserves_an_open_side_conversation() -> Result<()> {
    let mut app = Box::pin(make_test_app()).await;
    let side = ThreadId::new();
    app.bind_thread_view(Some(side));
    app.threads.side_threads.insert(
        side,
        super::super::side::SideThreadState::new(ThreadId::new()),
    );
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let RequestId::Integer(request) = server.next_request_id() else {
        panic!("integer request ID")
    };
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::ForkAgentsOverviewThread {
            thread_id: ThreadId::new(),
        },
    ))
    .await?;
    assert_eq!(app.current_displayed_thread_id(), Some(side));
    assert!(app.threads.side_threads.contains_key(&side));
    assert!(!app.chat_widget.fork_in_progress);
    assert_eq!(server.next_request_id(), RequestId::Integer(request + 1));
    insta::assert_snapshot!(render_bottom_popup(&app.chat_widget, /*width*/ 80));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn overview_fork_keeps_idle_source_input_queued() -> Result<()> {
    for cached_primary in [false, true] {
        let (app, mut events, _) = make_test_app_with_channels().await;
        let mut app = Box::pin(app);
        trust_fixture_folders(&mut app);
        std::fs::write(
            app.config.codex_home.join("config.toml"),
            "[tui]\nresume_cwd = \"session\"\n",
        )?;
        let source = ThreadId::from_string(
            &app_test_support::create_fake_rollout(
                app.config.codex_home.as_path(),
                "2025-01-05T12-00-00",
                "2025-01-05T12:00:00Z",
                "Source task",
                Some(&app.config.model_provider_id),
                /*git_info*/ None,
            )
            .expect("saved rollout"),
        )?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        app.bind_test_backend(server.backend_id());
        if cached_primary {
            Box::pin(app.select_agents_overview_thread(&mut tui, &mut server, source)).await?;
            assert_eq!(app.current_displayed_thread_id(), Some(source));
            app.save_active_thread_state().await;
        }
        app.chat_widget
            .set_queue_autosend_suppressed(/*suppressed*/ true);
        app.chat_widget.queue_user_message_with_options(
            "Keep this on the source".into(),
            crate::bottom_pane::QueuedInputAction::Plain,
            Vec::new(),
        );
        let input = app.chat_widget.capture_thread_input_state().unwrap();
        app.threads
            .input_states
            .insert(server.backend_id().thread(source), input.clone());
        if cached_primary {
            app.ensure_thread_channel(source)
                .store
                .lock()
                .await
                .input_state = Some(input);
            let child = ThreadId::new();
            app.bind_thread_view(Some(child));
            let mut session = app
                .ensure_thread_channel(source)
                .store
                .lock()
                .await
                .session
                .clone()
                .unwrap();
            session.thread_id = child;
            app.chat_widget.handle_thread_session(session);
        }
        while events.try_recv().is_ok() {}
        Box::pin(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::ForkAgentsOverviewThread { thread_id: source },
        ))
        .await?;
        assert_eq!(
            app.current_displayed_thread_id(),
            Some(source),
            "{}",
            render_bottom_popup(&app.chat_widget, /*width*/ 96)
        );
        assert_eq!(
            app.chat_widget.queued_user_message_texts(),
            vec!["Keep this on the source"]
        );
        let retained = app.threads.input_states[&app.thread_view_key(source)].clone();
        let mut ready = None;
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(
                event,
                AppEvent::CodexOp(AppCommand::UserTurn { .. })
            ));
            if matches!(event, AppEvent::ForkAgentsOverviewThreadReady { .. }) {
                ready = Some(event);
            }
        }
        if cached_primary {
            tui.set_owned_screen(/*owned*/ true)?;
            app.local_settings.transcript_mode = tui.transcript_mode();
            app.config.features.enable(Feature::TuiWorkspace)?;
            app.open_agents_overview(&server);
        }
        // Failed reattachment can leave the source displayed as a saved replay.
        app.app_server_target = AppServerTarget::LocalDaemon {
            allow_embedded_fallback: true,
            endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
        };
        app.ensure_thread_channel(source).mark_replay_only();
        let RequestId::Integer(request) = server.next_request_id() else {
            panic!("integer request ID")
        };
        Box::pin(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::ForkAgentsOverviewThreadReady { thread_id: source },
        ))
        .await?;
        assert_eq!(app.current_displayed_thread_id(), Some(source));
        assert_eq!(server.next_request_id(), RequestId::Integer(request + 1));
        assert!(!app.chat_widget.fork_in_progress);
        assert_eq!(app.workspace_center_owns_input(), cached_primary);
        app.app_server_target = AppServerTarget::Embedded;
        Box::pin(app.handle_event(&mut tui, &mut server, ready.expect("fork continuation")))
            .await?;
        assert_eq!(app.agents_overview.workspace.is_open(), cached_primary);
        assert!(!app.workspace_center_owns_input());
        assert_ne!(app.current_displayed_thread_id(), Some(source));
        assert_eq!(
            app.threads.input_states[&app.thread_view_key(source)],
            retained
        );
        assert!(app.chat_widget.queued_user_message_texts().is_empty());
        assert!(!app.chat_widget.fork_in_progress);
        server.shutdown().await?;
    }
    Ok(())
}

fn trust_fixture_folders(app: &mut App) {
    let projects = serde_json::json!({
        test_path_buf("/").display().to_string(): {"trust_level": "trusted"},
        app.config.cwd.display().to_string(): {"trust_level": "trusted"},
    });
    app.cli_kv_overrides.push((
        "projects".into(),
        toml::Value::try_from(projects).expect("trust fixture"),
    ));
}

#[path = "agents_overview_usage_tests.rs"]
mod usage;

#[tokio::test]
async fn overview_grouping_persists_across_config_reloads() -> Result<()> {
    let (mut app, mut events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    let home = tempfile::tempdir()?;
    let config_path = home.path().join("work.config.toml");
    std::fs::write(&config_path, "[tui]\nanimations = false\n")?;
    app.local_settings.user_config_path = AbsolutePathBuf::try_from(config_path.clone())?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    for (selected, persisted) in [
        (
            AgentsOverviewGrouping::Directory,
            PersistedAgentsOverviewGrouping::Project,
        ),
        (
            AgentsOverviewGrouping::Status,
            PersistedAgentsOverviewGrouping::Status,
        ),
        (
            AgentsOverviewGrouping::Model,
            PersistedAgentsOverviewGrouping::Model,
        ),
        (
            AgentsOverviewGrouping::Project,
            PersistedAgentsOverviewGrouping::Project,
        ),
    ] {
        let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
        view.handle_key_event(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        drop(view);
        assert_eq!(
            app.agents_overview.view_state.lock().unwrap().grouping,
            selected
        );
        if selected == AgentsOverviewGrouping::Directory {
            assert!(events.try_recv().is_err());
            assert!(!std::fs::read_to_string(&config_path)?.contains("agents_overview_grouping"));
        } else {
            let event = std::iter::from_fn(|| events.try_recv().ok())
                .find(|event| matches!(event, AppEvent::PersistAgentsOverviewGrouping(_)))
                .expect("persisted grouping change emits persistence event");
            Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        }

        let mut loader = codex_config::LoaderOverrides::without_managed_config_for_tests();
        loader.user_config_path = Some(AbsolutePathBuf::try_from(config_path.clone())?);
        let config = ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .loader_overrides(loader)
            .build()
            .await?;
        app.local_settings = crate::test_support::client_settings(&config);
        assert_eq!(app.local_settings.tui.agents_overview_grouping, persisted);
        assert!(!app.local_settings.tui.animations);
    }
    assert!(!home.path().join("config.toml").exists());
    app.local_settings.user_config_path = AbsolutePathBuf::try_from(home.path())?;
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    app.agents_overview.view_state.lock().unwrap().grouping = AgentsOverviewGrouping::Status;
    Box::pin(app.handle_event(
        &mut tui,
        &mut server,
        AppEvent::PersistAgentsOverviewGrouping(PersistedAgentsOverviewGrouping::Status),
    ))
    .await?;
    assert_eq!(
        app.agents_overview.view_state.lock().unwrap().grouping,
        AgentsOverviewGrouping::Status
    );
    assert_eq!(
        app.local_settings.tui.agents_overview_grouping,
        PersistedAgentsOverviewGrouping::Status
    );
    assert!(
        render_bottom_popup(&app.chat_widget, /*width*/ 100)
            .contains("Failed to save Command Center grouping")
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn command_center_new_actions_use_selection_and_leave_metadata_text_alone() {
    let mut app = make_test_app().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let id = ThreadId::new();
    let mut target = overview_thread(
        id,
        /*parent_thread_id*/ None,
        "Task",
        ThreadStatus::Idle,
    );
    let owner = BackendId::new();
    let (server, _commands, _events) = overview_session_stub(owner, ThreadParamsMode::Embedded);
    app.backend_registry.connect(&server);
    app.backend_registry.observe(owner, id);
    target.cwd = test_path_buf("/tmp/checkout/subdir").abs().into();
    app.agents_overview.pins_by_backend = [(owner, OverviewPins::shared(Vec::new()))].into();
    let mut view = app.agents_overview_view(vec![target.clone()], Some(id));
    view.handle_key_event(KeyCode::Char('p').into());
    let _ = rx.try_recv().expect("first pin shortcut emits an event");
    view.handle_key_event(KeyCode::Char('p').into());
    assert!(rx.try_recv().is_err());
    for grouping_index in 0..3 {
        view.handle_key_event(KeyCode::Char('n').into());
        assert!(
            matches!(rx.try_recv(), Ok(AppEvent::NewAgentsOverviewSession { backend_id: Some(id), cwd: Some(cwd) }) if id == owner && cwd.as_path() == target.cwd.as_path())
        );
        view.handle_key_event(KeyCode::Char('w').into());
        assert!(
            matches!(rx.try_recv(), Ok(AppEvent::NewAgentsOverviewWorktree { backend_id: Some(id), cwd: Some(cwd) }) if id == owner && cwd.as_path() == target.cwd.as_path())
        );
        view.handle_key_event(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        if grouping_index == 0 {
            assert!(rx.try_recv().is_err());
        } else {
            assert!(matches!(
                rx.try_recv(),
                Ok(AppEvent::PersistAgentsOverviewGrouping(_))
            ));
        }
    }
    view.handle_key_event(KeyCode::Char('r').into());
    for character in "nwogrxfhap".chars() {
        view.handle_key_event(KeyCode::Char(character).into());
    }
    assert!(rx.try_recv().is_err());
    view.handle_key_event(KeyCode::Enter.into());
    assert!(
        matches!(rx.try_recv(), Ok(AppEvent::RenameAgentsOverviewThread { name, .. }) if name.ends_with("nwogrxfhap"))
    );
    let mut empty = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    empty.handle_key_event(KeyCode::Char('n').into());
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::NewAgentsOverviewSession {
            backend_id: None,
            cwd: None
        })
    ));
}

// An independent screen, deliberately absent from the history implementation.
fn open_bookmarks(app: &mut App, _server: &AppServerSession) {
    struct Bookmarks;

    impl Renderable for Bookmarks {
        fn render(&self, _area: Rect, _buf: &mut ratatui::buffer::Buffer) {}

        fn desired_height(&self, _width: u16) -> u16 {
            1
        }
    }

    impl BottomPaneView for Bookmarks {
        fn main_screen(&self) -> Option<crate::app::MainScreen> {
            Some(crate::app::MainScreen {
                id: "bookmarks",
                open: open_bookmarks,
            })
        }
    }

    app.chat_widget.show_bottom_pane_view(Box::new(Bookmarks));
}

#[tokio::test]
async fn view_navigation_retraces_visits_and_branches_in_both_center_hosts() -> Result<()> {
    use crate::app::backend_sessions::BackendSessions;

    for docked in [false, true] {
        let mut app = Box::pin(make_test_app()).await;
        trust_fixture_folders(&mut app);
        std::fs::write(
            &app.local_settings.user_config_path,
            format!("[features]\ntui_workspace = {docked}\n[tui]\nresume_cwd = \"session\"\n"),
        )?;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        if docked {
            app.config.features.enable(Feature::TuiWorkspace)?;
            tui.set_owned_screen(/*owned*/ true)?;
            app.local_settings.transcript_mode = tui.transcript_mode();
        }
        let create = |name| {
            crate::tests::write_session_rollout(
                app.config.codex_home.as_path(),
                "2025-01-02T10-00-00",
                "2025-01-02T10:00:00Z",
                name,
                &app.config.model_provider_id,
                app.config.cwd.as_path(),
            )
        };
        let first = create("First")?;
        let second = create("Second")?;
        let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        app.bind_test_backend(server.backend_id());
        let mut backends = BackendSessions::new(server);
        let slot = backends.registered_slot(app.selected_backend_id());
        Box::pin(app.select_agents_overview_thread(&mut tui, backends.session_at_mut(slot), first))
            .await?;
        app.chat_widget.insert_str("draft");
        app.record_main_view();
        open_bookmarks(&mut app, backends.session_at(slot));
        app.record_main_view();
        app.chat_widget
            .show_selection_view(crate::bottom_pane::SelectionViewParams {
                view_id: Some("picker"),
                ..Default::default()
            });
        app.record_main_view();
        let h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT);
        assert!(!app.request_view_navigation(&tui, h, BaseCommandCopy::Allowed));
        assert!(app.chat_widget.take_active_view("picker").is_some());
        app.record_main_view();
        app.open_agents_overview(backends.session_at(slot));
        assert_eq!(app.workspace_center_owns_input(), docked);
        app.record_main_view();
        for help in [true, false] {
            let event = TuiEvent::Key(KeyCode::Char('?').into());
            Box::pin(app.handle_tui_event(&mut tui, backends.session_at_mut(slot), event)).await?;
            assert!(app.agents_overview_has_focus());
            assert_eq!(app.key_chord_contexts(&tui).allows_view_navigation(), !help);
            app.record_main_view();
        }
        let arrows = KeyModifiers::ALT | KeyModifiers::SHIFT;
        let left = KeyEvent::new(KeyCode::Left, arrows);
        let right = KeyEvent::new(KeyCode::Right, arrows);
        let l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::ALT);
        for (key, expected, screen) in [
            (None, second, None),
            (Some(right), second, None),
            (Some(left), second, Some(AGENTS_OVERVIEW_VIEW_ID)),
            (Some(h), second, Some("bookmarks")),
            (Some(left), first, None),
            (Some(left), first, None),
            (Some(l), first, Some("bookmarks")),
            (Some(right), first, Some(AGENTS_OVERVIEW_VIEW_ID)),
            (Some(right), second, None),
            (Some(h), second, Some(AGENTS_OVERVIEW_VIEW_ID)),
            (None, first, None),
            (Some(l), first, None),
        ] {
            if let Some(key) = key {
                let event = TuiEvent::Key(key);
                Box::pin(app.handle_tui_event(&mut tui, backends.session_at_mut(slot), event))
                    .await?;
                let direction = app.navigation.pending.take().expect("navigation shortcut");
                Box::pin(app.navigate_views(&mut tui, &mut backends, direction)).await?;
            } else {
                let event = AppEvent::SelectAgentsOverviewThread {
                    thread_id: expected,
                };
                Box::pin(app.handle_event(&mut tui, backends.session_at_mut(slot), event)).await?;
            }
            app.record_main_view();
            assert_eq!(app.main_screen().map(|view| view.id), screen);
            if let Some(id) = screen {
                assert!(app.chat_widget.active_view_is(id) || app.workspace_center_owns_input());
            }
            assert_eq!(app.current_displayed_thread_id(), Some(expected));
            if expected == first {
                assert_eq!(app.chat_widget.composer_text_with_pending(), "draft");
            }
        }
    }
    Ok(())
}
