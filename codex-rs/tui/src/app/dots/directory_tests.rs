#![cfg(test)]
use super::tests::finish_dot_open;
use super::*;
use crate::bottom_pane::BottomPaneView;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::dot::live::Activity;
use crate::dot::live::Batch;
use crate::dot::live::Update;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;

pub(super) async fn next_directory_event(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    matches_event: impl Fn(&Event) -> bool,
) -> Event {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let AppEvent::Dot(event) = events.recv().await.expect("Dot event channel closed")
                && matches_event(&event)
            {
                return event;
            }
        }
    })
    .await
    .expect("timed out waiting for Dot event")
}

fn toggle_dots_off_and_on(app: &mut App) -> Result<()> {
    for enabled in [false, true] {
        app.config.features.set_enabled(Feature::TuiDots, enabled)?;
        app.sync_dot_availability();
        app.thread_views
            .current_mut()
            .chat_widget
            .sync_plugin_mentions_config(&app.config);
    }
    Ok(())
}

#[tokio::test]
async fn rapid_opt_in_keeps_the_open_room_live_on_escape() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let (mut server, client) = super::tests::connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    super::tests::install_fixture_dot(&mut app, &mut tui, client);
    app.chat_widget.apply_external_edit("Unsent draft".into());
    toggle_dots_off_and_on(&mut app)?;
    let close = next_directory_event(&mut events, |e| matches!(e, Event::OptOut(_))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, close)).await?;
    assert!(app.chat_widget.opening_dot.is_none());
    Box::pin(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(KeyCode::Esc.into())))
        .await?;
    assert_eq!(app.chat_widget.dot_room.as_deref(), Some("room"));
    assert_eq!(app.chat_widget.composer_text_with_pending(), "Unsent draft");
    let room = app.threads.dots.room.as_ref().unwrap();
    assert!(
        room.sync
            .poll
            .as_ref()
            .is_some_and(|poll| !poll.is_finished())
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn opting_out_of_an_active_dot_keeps_the_unsent_draft() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    let (mut server, client) = super::tests::connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    super::tests::install_fixture_dot(&mut app, &mut tui, client);
    app.chat_widget.apply_external_edit("Save for later".into());
    // The replacement widget hasn't received the parked draft yet.
    app.park_dot();
    let room = app.threads.dots.room.as_mut().unwrap();
    let old_generation = room.generation;
    room.append_new_messages([serde_json::from_value(json!({
        "id": "parent", "role": "user", "account_user_id": "dot-member",
        "created_at": "2026-10-24T00:00:00Z", "content": {"text":"Incoming"}
    }))?]);
    let mut replies = super::reply_history::ReplyThreadHistory::new("parent".into());
    replies.open(/*around*/ None);
    let reply_id = replies.generation;
    replies.start_read(
        &room.client,
        &room.profile.messaging_room_id,
        &app.app_event_tx,
    );
    room.reply_histories.push(replies);
    app.chat_widget.apply_external_edit(String::new());
    app.pending_thread_switch_resets += 1;
    app.config.features.disable(Feature::TuiDots)?;
    app.sync_dot_availability();
    assert_ne!(
        app.threads.dots.room.as_ref().unwrap().reply_histories[0].generation,
        reply_id
    );
    app.observe_dot_input(&tui, &TuiEvent::FocusGained);
    app.acknowledge_visible_dot(&tui);
    let sync = &app.threads.dots.room.as_ref().unwrap().sync;
    assert!(sync.observed.is_none() && sync.read_task.is_none());
    Box::pin(app.handle_dot(
        &mut tui,
        &mut server,
        Event::PresentHistory(old_generation, /*snapshot*/ None),
    ))
    .await?;
    let event = next_directory_event(&mut events, |e| matches!(e, Event::OptOut(_))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    assert!(app.chat_widget.dot_room.is_none());
    let input = app.threads.dots.room.as_mut().unwrap().input.take();
    app.chat_widget.restore_thread_input_state(
        input,
        ThreadInputStateRestoreMode {
            preserve_in_flight_turn: false,
        },
    );
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Save for later"
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn changing_login_after_a_cached_open_cannot_restore_the_previous_draft() -> Result<()> {
    let mut app = crate::app::test_support::make_test_app().await;
    app.config.features.enable(Feature::TuiDots)?;
    let (mut server, client) = super::tests::connect_fixture_dot(&mut app).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    super::tests::install_fixture_dot(&mut app, &mut tui, client);
    app.chat_widget
        .apply_external_edit("first account draft".into());
    app.park_dot();
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.bind_thread_view(Some(ThreadId::new()));
    app.chat_widget.apply_external_edit("coding draft".into());
    let room = app.threads.dots.room.as_mut().unwrap();
    room.sync.poll = Some(AbortOnDropHandle::new(tokio::spawn(std::future::pending())));
    app.request_dot(&server, Some("dot".into()), OpenOrigin::Conversation);
    let event = next_directory_event(&mut events, |event| matches!(event, Event::Loaded(..))).await;
    let Event::Loaded(_, Ok(Some(loaded))) = &event else {
        panic!("expected cached room")
    };
    assert!(loaded.initial.is_none());
    let old_login = loaded.client.clone();
    super::tests::seed_dot_login_with_account(&app, "second");
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    assert!(app.threads.dots.room.is_none());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "coding draft");
    // An old directory response must not cancel the new login's independent open.
    app.request_dot(&server, /*target*/ None, OpenOrigin::Conversation);
    let opening = app.chat_widget.opening_dot.as_mut().unwrap();
    let generation = opening.generation;
    opening.display_name = Some("Previous account".into());
    let request = Uuid::new_v4();
    app.threads.dots.directory.discovery = Discovery::Loading(request);
    let mut catalog = crate::dot::transport::catalog::Catalog::default();
    catalog.entries.push(serde_json::from_value(json!({
        "id":"shared", "display_name":"Previous account", "scope":"shared"
    }))?);
    let event = Event::Discovered(request, Some(Box::new((old_login, catalog))));
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    assert!(app.threads.dots.rows().is_empty());
    let opening = app.chat_widget.opening_dot.as_ref().unwrap();
    assert_eq!(opening.generation, generation);
    assert!(opening.display_name.is_none());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn visible_directory_refreshes_after_account_switch_in_either_event_order() -> Result<()> {
    let http = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tbo/primary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"profile": null})))
        .mount(&http)
        .await;
    Mock::given(method("GET"))
        .and(path("/tbo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{"id":"new", "display_name":"New account Dot", "scope":"shared"}]
        })))
        .mount(&http)
        .await;
    let mut old = crate::app::test_support::make_test_app().await;
    old.config.chatgpt_base_url = http.uri();
    super::tests::seed_dot_login_with_account(&old, "old-account");
    let old_server = crate::start_embedded_app_server_for_picker(&old.config).await?;
    let old_client = Client::connect(&old.config, &old_server.request_handle())
        .await
        .expect("connect with old fixture login");
    let mut tui = crate::tui::test_support::make_test_tui()?;

    for identity_first in [true, false] {
        let mut app = crate::app::test_support::make_test_app().await;
        app.config.chatgpt_base_url = http.uri();
        app.config.features.enable(Feature::TuiDots)?;
        super::tests::seed_dot_login_with_account(&app, "new-account");
        let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        super::tests::install_fixture_dot(&mut old, &mut tui, old_client.clone());
        app.threads.dots.room = old.threads.dots.room.take();
        let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
        app.chat_widget.show_bottom_pane_view(Box::new(view));
        app.recheck_dot_login(&server);

        // Process the first request and the login check in both possible orders.
        let mut identity = None;
        let mut discovery = None;
        while identity.is_none() || discovery.is_none() {
            let event = next_directory_event(&mut events, |event| {
                matches!(event, Event::IdentityChanged(_) | Event::Discovered(..))
            })
            .await;
            match event {
                Event::IdentityChanged(_) => identity = Some(event),
                Event::Discovered(..) => discovery = Some(event),
                _ => unreachable!(),
            }
        }
        let identity = identity.unwrap();
        let discovery = discovery.unwrap();
        let [first, second] = if identity_first {
            [identity, discovery]
        } else {
            [discovery, identity]
        };
        for event in [first, second] {
            Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
        }
        let refresh =
            next_directory_event(&mut events, |event| matches!(event, Event::Discover)).await;
        Box::pin(app.handle_dot(&mut tui, &mut server, refresh)).await?;
        if identity_first {
            // The original result is stale and a fresh request must replace it.
            assert!(app.threads.dots.rows().is_empty());
            let event =
                next_directory_event(&mut events, |event| matches!(event, Event::Discovered(..)))
                    .await;
            Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
        }
        assert!(app.threads.dots.room.is_none());
        assert!(render_bottom_popup(&app.chat_widget, /*width*/ 88).contains("New account Dot"));
        server.shutdown().await?;
    }
    old_server.shutdown().await?;
    Ok(())
}

async fn mock_shared_dot(http: &MockServer) -> String {
    super::tests::mock_dot_account(http).await;
    let shared = json!({"id":"shared", "display_name":"Shared Dot", "scope":"shared"});
    let room = Uuid::new_v4().to_string();
    for (endpoint, data) in [
        ("/tbo/primary".into(), json!({"profile":null})),
        ("/tbo".into(), json!({"items":[shared.clone()]})),
        ("/tbo/shared".into(), shared),
        (
            format!("/messaging/rooms/{room}"),
            json!({
                "id":room, "aeon_id":"shared",
                "membership_status":"active", "members":[
                    {"account_user_id":"viewer","aeon_id":null},
                    {"account_user_id":"dot-member","aeon_id":"shared"}
                ]
            }),
        ),
        (
            format!("/messaging/rooms/{room}/messages"),
            json!({"items":[]}),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(data))
            .mount(http)
            .await;
    }
    Mock::given(method("POST"))
        .and(path(format!("/messaging/rooms/{room}/messages")))
        .respond_with(ResponseTemplate::new(403))
        .expect(0)
        .mount(http)
        .await;
    room
}

async fn park_shared_dot(
    app: &mut App,
    tui: &mut tui::Tui,
    http: &MockServer,
    key: &str,
) -> Result<AppServerSession> {
    app.config.chatgpt_base_url = http.uri();
    super::tests::seed_dot_login(app);
    let server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let client = Client::connect(&app.config, &server.request_handle())
        .await
        .expect("connect with fixture login");
    super::tests::install_fixture_dot(app, tui, client);
    app.chat_widget.apply_external_edit("Dot draft".into());
    app.park_dot();
    let room = app.threads.dots.room.as_mut().unwrap();
    room.profile.id = "shared".into();
    room.profile.messaging_room_id = key.into();
    room.append_new_messages([serde_json::from_value(json!({
        "id":"old", "role":"user", "created_at":"2026-10-24T00:00:00Z",
        "content":{"text":"Cached shared history"}
    }))?]);
    room.sync.poll = Some(AbortOnDropHandle::new(tokio::spawn(std::future::pending())));
    let thread = ThreadId::new();
    app.threads.dots.memberships.insert(thread, key.into());
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.bind_thread_view(Some(thread));
    app.chat_widget.apply_external_edit("Coding draft".into());
    Ok(server)
}

#[tokio::test]
async fn selecting_a_parked_dot_keeps_the_sidebar_open_by_default() -> Result<()> {
    let http = MockServer::start().await;
    let key = mock_shared_dot(&http).await;
    let (mut app, mut events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    crate::app::test_support::enable_side_retention(&mut app)?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut server = park_shared_dot(&mut app, &mut tui, &http, &key).await?;

    app.open_agents_overview(&server);
    let dock_id = app.agents_overview.workspace.dock_id().unwrap();
    let open = Event::Open(Some("shared".into()), OpenOrigin::CommandCenter(dock_id));
    Box::pin(app.handle_dot(&mut tui, &mut server, open)).await?;
    finish_dot_open(&mut app, &mut tui, &mut server, &mut events).await?;

    assert_eq!(app.chat_widget.composer_text_with_pending(), "Dot draft");
    assert!(app.agents_overview.workspace.is_open());
    assert!(!app.workspace_center_owns_input());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cycling_to_a_parked_dot_keeps_a_later_command_center_open() -> Result<()> {
    let http = MockServer::start().await;
    let key = mock_shared_dot(&http).await;
    let (mut app, mut events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    app.local_settings.tui.close_command_center_on_chat_switch = true;
    crate::app::test_support::enable_side_retention(&mut app)?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut server = park_shared_dot(&mut app, &mut tui, &http, &key).await?;

    assert!(app.cycle_dot(&mut tui, &mut server).await?);
    app.open_agents_overview(&server);
    finish_dot_open(&mut app, &mut tui, &mut server, &mut events).await?;

    assert_eq!(app.chat_widget.composer_text_with_pending(), "Dot draft");
    assert!(app.workspace_center_owns_input());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_pending_dot_cannot_dismiss_a_reopened_command_center() -> Result<()> {
    let http = MockServer::start().await;
    let key = mock_shared_dot(&http).await;
    let (mut app, mut events, _ops) = crate::app::tests::make_test_app_with_channels().await;
    app.local_settings.tui.close_command_center_on_chat_switch = true;
    app.local_settings.tui.keymap = toml::from_str("[list]\ncancel = 'f7'")?;
    crate::app::test_support::enable_side_retention(&mut app)?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut server = park_shared_dot(&mut app, &mut tui, &http, &key).await?;

    app.open_agents_overview(&server);
    let dock_id = app.agents_overview.workspace.dock_id().unwrap();
    let open = Event::Open(Some("shared".into()), OpenOrigin::CommandCenter(dock_id));
    Box::pin(app.handle_dot(&mut tui, &mut server, open)).await?;
    app.handle_workspace_key(&mut tui, &mut server, KeyCode::F(7).into())
        .await;
    assert!(!app.agents_overview.workspace.is_open());
    app.open_agents_overview(&server);
    assert!(app.workspace_center_owns_input());

    finish_dot_open(&mut app, &mut tui, &mut server, &mut events).await?;

    assert_eq!(app.chat_widget.composer_text_with_pending(), "Dot draft");
    assert!(app.workspace_center_owns_input());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn queued_cached_dot_open_survives_personal_token_rotation() -> Result<()> {
    queued_dot_result_survives_rotation(/*discover*/ false).await
}

#[tokio::test]
async fn queued_dot_directory_survives_personal_token_rotation() -> Result<()> {
    queued_dot_result_survives_rotation(/*discover*/ true).await
}

async fn queued_dot_result_survives_rotation(discover: bool) -> Result<()> {
    let http = MockServer::start().await;
    let key = mock_shared_dot(&http).await;
    let mut app = crate::app::test_support::make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let mut server = park_shared_dot(&mut app, &mut tui, &http, &key).await?;
    let room = app.threads.dots.room.as_ref().unwrap();
    room.client
        .snapshot(&room.profile, /*since*/ None)
        .await
        .expect("verify personal viewer");
    let draft = room.input.clone();
    let event = if discover {
        app.discover_dot_for_agents(&server);
        next_directory_event(&mut events, |e| matches!(e, Event::Discovered(_, Some(_)))).await
    } else {
        assert!(app.cycle_dot(&mut tui, &mut server).await?);
        next_directory_event(
            &mut events,
            |e| matches!(e, Event::Loaded(_, Ok(Some(room))) if room.initial.is_none()),
        )
        .await
    };
    // Rotate after the worker finishes but before the queued result checks the login.
    super::tests::seed_dot_membership(&app, "account", /*membership*/ None);
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    let room = app
        .threads
        .dots
        .room
        .as_ref()
        .expect("preserve parked room");
    if discover {
        assert_eq!(room.input, draft);
        assert!(!app.threads.dots.rows().is_empty());
    } else {
        let presented =
            next_directory_event(&mut events, |e| matches!(e, Event::PresentHistory(..))).await;
        Box::pin(app.handle_dot(&mut tui, &mut server, presented)).await?;
        assert_eq!(app.chat_widget.composer_text_with_pending(), "Dot draft");
    }
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn parked_dot_requires_fresh_access_after_opt_in() -> Result<()> {
    let http = MockServer::start().await;
    let key = mock_shared_dot(&http).await;
    let shared_dm = || Mock::given(method("POST")).and(path("/messaging/dots/shared/dm"));
    let denied = shared_dm()
        .respond_with(ResponseTemplate::new(403))
        .mount_as_scoped(&http)
        .await;
    let mut app = crate::app::test_support::make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let mut server = park_shared_dot(&mut app, &mut tui, &http, &key).await?;

    // Hold the cached open across the settings change and the second Ctrl+/.
    assert!(app.cycle_dot(&mut tui, &mut server).await?);
    let loaded = |e: &Event| matches!(e, Event::Loaded(..));
    let stale = next_directory_event(&mut events, loaded).await;
    assert!(matches!(&stale, Event::Loaded(_, Ok(Some(room))) if room.initial.is_none()));
    toggle_dots_off_and_on(&mut app)?;
    assert!(app.cycle_dot(&mut tui, &mut server).await?);
    Box::pin(app.handle_dot(&mut tui, &mut server, stale)).await?;
    assert!(app.chat_widget.dot_room.is_none());
    let refused = next_directory_event(&mut events, loaded).await;
    assert!(matches!(&refused, Event::Loaded(_, Err(e)) if e.is::<RoomUnavailable>()));
    Box::pin(app.handle_dot(&mut tui, &mut server, refused)).await?;
    assert!(app.chat_widget.dot_room.is_none());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "Coding draft");

    drop(denied);
    shared_dm()
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":key})))
        .mount(&http)
        .await;
    assert!(app.cycle_dot(&mut tui, &mut server).await?);
    let fresh = next_directory_event(&mut events, loaded).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, fresh)).await?;
    let presented =
        next_directory_event(&mut events, |e| matches!(e, Event::PresentHistory(..))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, presented)).await?;
    assert_eq!(app.chat_widget.dot_room.as_deref(), Some(key.as_str()));
    assert!(app.threads.dots.room.as_ref().unwrap().messages.is_empty());
    assert_eq!(app.chat_widget.composer_text_with_pending(), "Dot draft");
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn interrupted_cached_presentation_leaves_safely_on_escape_or_denial() -> Result<()> {
    let http = MockServer::start().await;
    let key = mock_shared_dot(&http).await;
    for cancel in [true, false] {
        let mut app = crate::app::test_support::make_test_app().await;
        let mut tui = crate::tui::test_support::make_test_tui()?;
        let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        let mut server = park_shared_dot(&mut app, &mut tui, &http, &key).await?;
        let draft = app.threads.dots.room.as_ref().unwrap().input.clone();
        assert!(app.cycle_dot(&mut tui, &mut server).await?);
        let loaded = |e: &Event| matches!(e, Event::Loaded(..));
        let cached = next_directory_event(&mut events, loaded).await;
        Box::pin(app.handle_dot(&mut tui, &mut server, cached)).await?;
        let old =
            next_directory_event(&mut events, |e| matches!(e, Event::PresentHistory(_, None)))
                .await;
        toggle_dots_off_and_on(&mut app)?;
        Box::pin(app.handle_dot(&mut tui, &mut server, old)).await?;
        let close = next_directory_event(&mut events, |e| matches!(e, Event::OptOut(_))).await;
        Box::pin(app.handle_dot(&mut tui, &mut server, close)).await?;
        // No live update may paint the old history into this incomplete widget.
        let room = app.threads.dots.room.as_ref().unwrap();
        assert!(room.messages.is_empty() && room.viewer.is_empty());
        let refused = next_directory_event(&mut events, loaded).await;
        assert!(matches!(&refused, Event::Loaded(_, Err(e)) if e.is::<RoomUnavailable>()));
        if cancel {
            Box::pin(app.handle_tui_event(
                &mut tui,
                &mut server,
                TuiEvent::Key(KeyCode::Esc.into()),
            ))
            .await?;
            assert!(app.chat_widget.dot_room.is_none());
        }
        Box::pin(app.handle_dot(&mut tui, &mut server, refused)).await?;
        assert!(app.chat_widget.dot_room.is_none());
        assert_eq!(app.threads.dots.room.as_ref().unwrap().input, draft);
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn embedded_shared_dot_open_preserves_dock_until_success() -> Result<()> {
    use crate::app::test_support::enable_side_retention;

    let http = MockServer::start().await;
    let room = mock_shared_dot(&http).await;
    let no_access = Mock::given(method("POST"))
        .and(path("/messaging/dots/shared/dm"))
        .respond_with(ResponseTemplate::new(403))
        .mount_as_scoped(&http)
        .await;

    let mut app = crate::app::test_support::make_test_app().await;
    enable_side_retention(&mut app)?;
    app.local_settings.tui.close_command_center_on_chat_switch = true;
    app.config.features.enable(Feature::TuiDots)?;
    app.config.chatgpt_base_url = http.uri();
    let token = super::tests::seed_dot_login(&app);
    app.bind_thread_view(Some(ThreadId::new()));
    let (mut server, rpc) = super::tests::connect_with_stable_fixture_login(
        token,
        crate::app_server_session::ThreadParamsMode::Embedded,
    )
    .await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);

    app.request_dot(&server, /*target*/ None, OpenOrigin::Conversation);
    let event = next_directory_event(&mut events, |event| matches!(event, Event::Loaded(..))).await;
    assert!(matches!(event, Event::Loaded(_, Ok(None))));
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    app.discover_dot_for_agents(&server);
    let event =
        next_directory_event(&mut events, |event| matches!(event, Event::Discovered(..))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    assert_eq!(app.threads.dots.rows()[0].id, "shared");
    assert!(app.threads.dots.primary_id.is_none());
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.agents_overview.workspace.replace_view(view);
    app.agents_overview.workspace.focus_center();
    app.handle_workspace_key(&mut tui, &mut server, KeyCode::End.into())
        .await;

    for cancel in [false, true] {
        app.handle_workspace_key(&mut tui, &mut server, KeyCode::Enter.into())
            .await;
        assert!(app.workspace_center_owns_input());
        let event =
            next_directory_event(&mut events, |event| matches!(event, Event::Open(..))).await;
        assert!(
            matches!(&event, Event::Open(Some(id), OpenOrigin::CommandCenter(_)) if id == "shared")
        );
        Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
        if cancel {
            Box::pin(app.handle_tui_event(
                &mut tui,
                &mut server,
                TuiEvent::Key(KeyCode::Esc.into()),
            ))
            .await?;
            assert!(app.chat_widget.opening_dot.is_none());
        } else {
            let event =
                next_directory_event(&mut events, |event| matches!(event, Event::Loaded(..))).await;
            let Event::Loaded(_, result) = &event else {
                unreachable!()
            };
            assert!(
                result
                    .as_ref()
                    .is_err_and(anyhow::Error::is::<RoomUnavailable>),
                "{:?}",
                result.as_ref().err()
            );
            Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
        }
        assert!(app.workspace_center_owns_input());
        assert!(app.chat_widget.dot_room.is_none());
    }

    drop(no_access);
    Mock::given(method("POST"))
        .and(path("/messaging/dots/shared/dm"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":room})))
        .mount(&http)
        .await;
    app.handle_workspace_key(&mut tui, &mut server, KeyCode::Enter.into())
        .await;
    let event = next_directory_event(&mut events, |event| matches!(event, Event::Open(..))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    let generation = app.chat_widget.opening_dot.as_ref().unwrap().generation;
    loop {
        let event =
            next_directory_event(&mut events, |event| matches!(event, Event::Loaded(..))).await;
        let Event::Loaded(id, result) = &event else {
            unreachable!()
        };
        let loaded = *id == generation;
        if loaded {
            assert!(matches!(result, Ok(Some(_))), "{:?}", result.as_ref().err());
        }
        Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
        if loaded {
            break;
        }
    }
    let event = next_directory_event(&mut events, |event| {
        matches!(event, Event::PresentHistory(..))
    })
    .await;
    // Opt out and back in before this first open has finished presenting its history.
    assert!(app.workspace_center_owns_input());
    toggle_dots_off_and_on(&mut app)?;
    Box::pin(app.handle_dot(&mut tui, &mut server, event)).await?;
    let close = next_directory_event(&mut events, |e| matches!(e, Event::OptOut(_))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, close)).await?;
    // Interrupt the retry while its result is queued and the room still needs a snapshot.
    let stale = next_directory_event(&mut events, |e| matches!(e, Event::Loaded(..))).await;
    toggle_dots_off_and_on(&mut app)?;
    Box::pin(app.handle_dot(&mut tui, &mut server, stale)).await?;
    let close = next_directory_event(&mut events, |e| matches!(e, Event::OptOut(_))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, close)).await?;
    let loaded = next_directory_event(&mut events, |e| matches!(e, Event::Loaded(..))).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, loaded)).await?;
    let presented =
        next_directory_event(&mut events, |e| matches!(e, Event::PresentHistory(..))).await;
    app.repaint_agents_overview();
    assert!(app.workspace_center_owns_input());
    Box::pin(app.handle_dot(&mut tui, &mut server, presented)).await?;
    assert!(!app.threads.dots.room.as_ref().unwrap().viewer.is_empty());
    assert_eq!(app.chat_widget.dot_room.as_deref(), Some(room.as_str()));
    assert!(!app.agents_overview.workspace.is_open());
    server.shutdown().await?;
    tokio::time::timeout(Duration::from_secs(10), rpc).await???;
    Ok(())
}

#[tokio::test]
async fn paged_discovery_lists_shared_dots_without_opening_their_rooms() -> Result<()> {
    let http = MockServer::start().await;
    let mut app = crate::app::test_support::make_test_app().await;
    app.config.chatgpt_base_url = http.uri();
    super::tests::seed_dot_login(&app);
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    app.app_server_target = AppServerTarget::LocalDaemon {
        allow_embedded_fallback: true,
        endpoint: crate::resolve_remote_addr("ws://127.0.0.1:4500")?,
    };
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let primary_room = Uuid::new_v4();
    let primary = json!({
        "id": "primary", "display_name": "My Dot", "messaging_room_id": primary_room,
        "status": "active", "is_primary": true
    });
    let shared = json!({
        "id": "shared", "display_name": "Shared Dot", "scope": "shared",
        "messaging_room_id": Uuid::new_v4(), "status": "active", "is_paused": true, "is_primary": false, "created_at":"2026-11-20T00:00:00Z"
    });
    let older_shared = json!({"id":"older", "display_name":"Older Shared Dot", "scope":"shared", "status":"active", "is_primary":false, "created_at":"2026-10-01T00:00:00Z"});
    Mock::given(method("GET"))
        .and(path("/tbo/primary"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&http)
        .await;
    for (query, data) in [
        (None, json!({ "items": [primary], "cursor": "next" })),
        (Some("next"), json!({ "items": [shared, older_shared] })),
    ] {
        let mut response = Mock::given(method("GET"))
            .and(path("/tbo"))
            .and(query_param("include_room_preview", "false"));
        if let Some(query) = query {
            response = response.and(query_param("cursor", query));
        } else {
            response = response.and(wiremock::matchers::query_param_is_missing("cursor"));
        }
        response
            .respond_with(ResponseTemplate::new(200).set_body_json(data))
            .expect(1)
            .mount(&http)
            .await;
    }

    Mock::given(method("GET"))
        .and(path(format!("/messaging/rooms/{primary_room}/messages")))
        .and(query_param("limit", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{
                "id": "a", "role": "user", "created_at": "2026-01-01T00:00:00Z",
                "content": {"text":"Recent message"}
            }]
        })))
        .expect(1)
        .mount(&http)
        .await;
    app.discover_dot_for_agents(&server);
    assert!(app.threads.dots.directory.discovery == Discovery::Idle);
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    app.config.features.enable(Feature::TuiDots)?;
    app.sync_dot_availability();
    let discover = next_directory_event(&mut events, |e| matches!(e, Event::Discover)).await;
    Box::pin(app.handle_dot(&mut tui, &mut server, discover)).await?;
    // A second settings notification cannot start another copy of the same request.
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Discover)).await?;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("timed out waiting for Dot discovery")
            .expect("Dot discovery event channel closed");
        assert!(
            !matches!(event, AppEvent::Dot(Event::Discovered(_, None))),
            "Dot discovery failed"
        );
        let latest = matches!(event, AppEvent::Dot(Event::LatestMessage(..)));
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
        if latest {
            break;
        }
    }
    let rows = app.threads.dots.rows();
    assert_eq!(
        rows.iter()
            .map(|row| (
                row.name.as_str(),
                row.primary,
                row.shared,
                row.status,
                row.updated_at.is_some()
            ))
            .collect::<Vec<_>>(),
        [
            ("My Dot", true, false, "Available", true),
            ("Shared Dot", false, true, "Paused", false),
            ("Older Shared Dot", false, true, "Available", false)
        ]
    );
    assert_eq!(
        http.received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|req| req.url.path().starts_with("/messaging/"))
            .map(|req| format!("{} {}", req.method, req.url.path()))
            .collect::<Vec<_>>(),
        [format!("GET /messaging/rooms/{primary_room}/messages")]
    );

    let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    view.handle_key_event(KeyCode::Home.into());
    view.handle_key_event(KeyCode::Down.into());
    view.handle_key_event(KeyCode::Enter.into());
    let selected = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        AppEvent::Dot(Event::Open(selected, OpenOrigin::Conversation)) => selected,
        _ => None,
    });
    assert_eq!(selected.as_deref(), Some("shared"));

    let client = Client::connect(&app.config, &server.request_handle())
        .await
        .expect("connect with fixture login");
    super::tests::install_fixture_dot(&mut app, &mut tui, client);
    let room = app.threads.dots.room.as_mut().unwrap();
    room.profile.id = "primary".into();
    room.sync.poll = Some(AbortOnDropHandle::new(tokio::spawn(std::future::pending())));
    app.park_dot();
    let init = app.chatwidget_init_for_forked_or_resumed_thread(
        &mut tui,
        app.config.clone(),
        /*initial_user_message*/ None,
    );
    app.replace_chat_widget(ChatWidget::new_with_app_event(init));
    app.chat_widget.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    // This width shows the list columns without opening the task details pane.
    let width = 88;
    // A different project can disable Dots while the backend retains its directory.
    app.config.features.disable(Feature::TuiDots)?;
    app.repaint_agents_overview();
    assert!(!render_bottom_popup(&app.chat_widget, width).contains("My Dot"));
    let generation = app.threads.dots.room.as_ref().unwrap().generation;
    app.config.features.enable(Feature::TuiDots)?;
    app.repaint_agents_overview();
    let popup = render_bottom_popup(&app.chat_widget, width);
    assert!(
        popup
            .lines()
            .any(|line| line.contains("My Dot") && line.contains("Available")),
        "{popup}"
    );
    app.dot_live_batch(
        &mut tui,
        generation,
        Batch {
            updates: vec![Update::Activity(Some(Activity::Waiting))],
            offsets: Default::default(),
        },
    );
    let popup = render_bottom_popup(&app.chat_widget, width);
    assert!(
        popup
            .lines()
            .any(|line| line.contains("My Dot") && line.contains("Needs you")),
        "{popup}"
    );
    app.merge_dot_messages(
        &mut tui,
        generation,
        vec![serde_json::from_value(json!({
            "id": "recent", "role": "user", "created_at": "2090-01-01T00:00:00Z",
            "content": {"text": "New message"}
        }))?],
    );
    let popup = render_bottom_popup(&app.chat_widget, width);
    assert!(
        popup
            .lines()
            .any(|line| line.contains("My Dot") && line.ends_with("now")),
        "{popup}"
    );

    let request = Uuid::new_v4();
    app.threads.dots.directory.discovery = Discovery::Loading(request);
    Box::pin(app.handle_dot(&mut tui, &mut server, Event::Discovered(request, None))).await?;
    let popup = render_bottom_popup(&app.chat_widget, width);
    assert!(popup.contains("Shared Dot"));
    let notice = popup.lines().find(|line| line.contains("refresh Dots"));
    insta::assert_snapshot!(notice.unwrap_or_default().trim(), @"Couldn’t refresh Dots");
    app.discover_dot_for_agents(&server);
    let job = app
        .threads
        .dots
        .directory
        .worker
        .as_ref()
        .unwrap()
        .abort_handle();
    let room = app.threads.dots.room.as_mut().unwrap();
    room.sends.push(std::future::pending());
    app.send_dot_message(
        &mut tui,
        &server,
        "room".into(),
        "queued".into(),
        /*reply_to*/ None,
        /*retry*/ None,
    );
    app.config.features.disable(Feature::TuiDots)?;
    app.sync_dot_availability();
    app.restart_dot_subscription();
    assert!(app.threads.dots.directory.worker.is_none());
    assert!(app.threads.dots.room.as_ref().unwrap().sync.poll.is_none());
    assert_eq!(
        app.threads.dots.room.as_ref().unwrap().retries[0]
            .draft
            .text,
        "queued"
    );
    app.thread_views
        .current_mut()
        .chat_widget
        .sync_plugin_mentions_config(&app.config);
    app.config.features.enable(Feature::TuiDots)?;
    app.sync_dot_availability();
    assert!(app.threads.dots.room.as_ref().unwrap().sync.poll.is_some());
    server.shutdown().await?;
    assert!(job.is_finished());
    Ok(())
}
