use super::HistoryHydrationScope;
use super::HistoryLoadBudget;
use super::advancing_cursor;
use crate::local_settings::LocalSettings;
use crate::transcript_mode::TranscriptMode;
use pretty_assertions::assert_eq;
use std::collections::HashSet;

#[tokio::test]
async fn cloud_history_overlaps_initial_pages_only_during_prepared_navigation()
-> color_eyre::Result<()> {
    use codex_app_server_client::AppServerClient;
    use codex_app_server_client::CloudClient;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ClientRequest;
    use serde_json::json;

    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 2);
    let mut session = super::AppServerSession::new(
        crate::backend_id::BackendId::new(),
        AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Cloud,
    );
    let id = codex_protocol::ThreadId::new().to_string();
    let mut thread = serde_json::from_value(json!({
        "id": id, "sessionId": id, "historyMode": "paginated", "turns": [],
        "preview": "", "ephemeral": false, "modelProvider": "openai",
        "createdAt": 1, "updatedAt": 1, "status": {"type": "idle"},
        "cwd": std::env::current_dir()?, "cliVersion": "test", "source": "cli"
    }))?;
    let mut startup = Box::pin(session.hydrate_initial_thread_history(
        &mut thread,
        Some("turns".into()),
        Some("items".into()),
        /*config*/ None,
        /*local_settings*/ None,
        HistoryHydrationScope::Initial,
    ));
    assert!(futures::poll!(&mut startup).is_pending());
    let turns = commands.try_recv()?;
    assert!(matches!(turns.operation, CloudOperation::Request(request)
        if matches!(*request, ClientRequest::ThreadTurnsList { .. })));
    assert!(commands.try_recv().is_err());
    turns
        .response
        .send(Err(std::io::Error::other("turn failed")))
        .unwrap();
    assert!(startup.await.is_err());
    assert!(commands.try_recv().is_err());

    let mut load = Box::pin(session.hydrate_initial_thread_history(
        &mut thread,
        Some("turns".into()),
        Some("items".into()),
        /*config*/ None,
        /*local_settings*/ None,
        HistoryHydrationScope::PreparedCloud,
    ));
    assert!(futures::poll!(&mut load).is_pending());
    let items = commands.try_recv()?;
    let turns = commands.try_recv()?;
    assert!(matches!(turns.operation, CloudOperation::Request(request)
        if matches!(*request, ClientRequest::ThreadTurnsList { .. })));
    assert!(matches!(items.operation, CloudOperation::Request(request)
        if matches!(*request, ClientRequest::ThreadItemsList { .. })));
    let item = json!({"type": "agentMessage", "id": "reply", "text": "Hello"});
    let items_page = json!({"data": [{"turnId": "turn", "item": item}]});
    items.response.send(Ok(Ok(items_page))).unwrap();
    assert!(futures::poll!(&mut load).is_pending());
    let turns_page = json!({"data": [{"id": "turn", "status": "completed", "items": []}]});
    turns.response.send(Ok(Ok(turns_page))).unwrap();
    load.await?;
    assert_eq!(thread.turns[0].items[0].id(), "reply");

    // Items can end before metadata. Page an older failure without asking for items again.
    let id = codex_protocol::ThreadId::from_string(&id)?;
    let mut state = super::ThreadHistoryPagination {
        preloaded: true,
        next_turn_cursor: Some("older".into()),
        ..Default::default()
    };
    super::mark_loaded_notices(&mut thread.turns, &mut state);
    session.restore_history_pagination(id, Some(state));
    assert!(session.has_older_history(id));
    assert_eq!(session.older_item_cursor(id), None);
    session.stage_preloaded_items(id);
    let (cursor, page) = session.take_deferred_history_page(id).unwrap();
    let mut older =
        Box::pin(session.apply_older_history_page(id, &cursor, page.unwrap(), &mut thread.turns));
    assert!(futures::poll!(&mut older).is_pending());
    let request = commands.try_recv()?;
    assert!(matches!(request.operation, CloudOperation::Request(r)
        if matches!(&*r, ClientRequest::ThreadTurnsList { params, .. } if params.cursor.as_deref() == Some("older"))));
    let page = json!({"data": [{"id": "earlier", "status": "failed", "items": [], "itemsView": "notLoaded"}]});
    request.response.send(Ok(Ok(page))).unwrap();
    assert!(older.await?.is_empty());
    assert_eq!(thread.turns[0].items_view, super::TurnItemsView::Summary);
    assert!(!session.has_older_history(id));

    // Empty pages count toward the four automatic reads. Page Up may keep going.
    let state = super::ThreadHistoryPagination {
        preloaded: true,
        next_item_cursor: Some("items".into()),
        ..Default::default()
    };
    session.restore_history_pagination(id, Some(state));
    for i in 1..=4 {
        let (cursor, check) = session.begin_viewport_fill(id).unwrap();
        assert_eq!(check, None);
        let page = serde_json::from_value(json!({"data": [], "nextCursor": i.to_string()}))?;
        session
            .apply_older_history_page(id, &cursor, page, &mut thread.turns)
            .await?;
    }
    assert_eq!(session.begin_viewport_fill(id), None);
    assert_eq!(session.begin_older_history_page(id).as_deref(), Some("4"));
    Ok(())
}

#[tokio::test]
async fn cloud_history_surfaces_item_error_when_scope_closes_between_polls() {
    use codex_app_server_client::PreparedResumeEnded;
    use codex_app_server_client::TypedRequestError;

    let (reply, pending) = tokio::sync::oneshot::channel();
    let items = async { pending.await.unwrap() };
    let turns = async {
        reply
            .send(Err(color_eyre::eyre::eyre!("item failed")))
            .unwrap();
        Err(color_eyre::Report::new(TypedRequestError::Transport {
            method: "thread/turns/list".into(),
            source: std::io::Error::other(PreparedResumeEnded),
        })
        .wrap_err("turn page failed"))
    };
    let error = super::join_initial_pages(items, turns).await.unwrap_err();
    assert_eq!(error.to_string(), "item failed");
}

#[test]
fn advancing_cursor_rejects_repeated_cursors() {
    let mut seen_cursors = HashSet::new();
    assert_eq!(
        advancing_cursor(
            /*current*/ None,
            Some("first".to_string()),
            &mut seen_cursors,
        ),
        Some("first".to_string())
    );
    assert_eq!(
        advancing_cursor(Some("first"), Some("second".to_string()), &mut seen_cursors,),
        Some("second".to_string())
    );
    assert_eq!(
        advancing_cursor(Some("second"), Some("first".to_string()), &mut seen_cursors,),
        None
    );
    assert_eq!(
        advancing_cursor(Some("second"), /*next*/ None, &mut seen_cursors),
        None
    );
}

#[test]
fn owned_initial_history_stops_after_viewport_or_scan_budget() {
    let home = codex_utils_absolute_path::AbsolutePathBuf::current_dir().unwrap();
    let mut local_settings = LocalSettings::from_layers(&home, &Default::default()).unwrap();
    local_settings.transcript_mode = TranscriptMode::Owned;
    local_settings.tui.terminal_resize_reflow_max_rows = Some(0);
    let budget = HistoryLoadBudget::new(
        HistoryHydrationScope::Initial,
        Some(&local_settings),
        /*terminal_height*/ 10,
    );

    assert_eq!(
        [
            budget.next_page_size(/*rendered_rows*/ 0, /*scanned_items*/ 0),
            budget.next_page_size(/*rendered_rows*/ 29, /*scanned_items*/ 10),
            budget.next_page_size(/*rendered_rows*/ 30, /*scanned_items*/ 11),
            budget.next_page_size(/*rendered_rows*/ 0, /*scanned_items*/ 399),
            budget.next_page_size(/*rendered_rows*/ 0, /*scanned_items*/ 400),
        ],
        [Some(30), Some(100), None, Some(1), None],
    );

    // Recovery remains bounded even when terminal scrollback is unlimited.
    local_settings.transcript_mode = TranscriptMode::Terminal;
    let recovery = HistoryLoadBudget::new(
        HistoryHydrationScope::CloudRecovery {
            anchor: None,
            streamed_turns: &[],
            known_items: None,
            require_complete: false,
            scan_beyond_viewport: false,
        },
        Some(&local_settings),
        /*terminal_height*/ 10,
    );
    assert_eq!((recovery.rows, recovery.items), (budget.rows, budget.items));

    let prepared =
        |scope| HistoryLoadBudget::new(scope, Some(&local_settings), /*terminal_height*/ 10);
    let preload = prepared(HistoryHydrationScope::VisibleCloud);
    let manual = prepared(HistoryHydrationScope::PreparedCloud);
    assert_eq!((preload.rows, preload.items), (budget.rows, budget.items));
    assert_eq!((manual.rows, manual.items), (None, None));

    let complete = HistoryLoadBudget::new(
        HistoryHydrationScope::Complete,
        /*local_settings*/ None,
        /*terminal_height*/ 10,
    );
    assert_eq!(
        complete.next_page_size(/*rendered_rows*/ 10_000, /*scanned_items*/ 10_000),
        Some(100),
    );

    let without_settings = HistoryLoadBudget::new(
        HistoryHydrationScope::Initial,
        /*local_settings*/ None,
        /*terminal_height*/ 10,
    );
    assert_eq!(
        without_settings.items,
        Some(super::HISTORY_ITEM_PAGE_LIMIT as usize)
    );
}
