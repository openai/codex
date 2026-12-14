#![cfg(test)]

use super::*;
use crate::app::agents_overview::tests::overview_session_stub;
use crate::app::agents_overview::tests::overview_thread;
use crate::app_server_session::ThreadParamsMode;
use codex_app_server_protocol::ThreadStatus::Idle;
use pretty_assertions::assert_eq;

impl OverviewPins {
    pub(in crate::app) fn shared(ids: Vec<ThreadId>) -> Self {
        Self {
            shared: SharedPins::Listed(ids),
            ..Self::default()
        }
    }
}

#[tokio::test]
async fn cloud_device_pins_keep_order_and_scope_after_search() -> color_eyre::Result<()> {
    let home = tempfile::tempdir()?;
    let file = pin_file(home.path(), ("alice", "work"));
    let [first, second, shared] = std::array::from_fn(|_| ThreadId::new());
    for id in [first, second, first] {
        save_device_pin(&file, id, /*pinned*/ true)?;
    }
    for viewer in [("bob", "work"), ("alice", "personal")] {
        assert!(read_ids(&pin_file(home.path(), viewer))?.is_empty());
    }
    let mut pins = OverviewPins::default();
    pins.read_device(file.clone()).await?;
    assert_eq!(pins.target(shared), None);
    assert_eq!(pins.target(first), Some(PinTarget::Device));
    pins.shared = SharedPins::Disabled;
    assert_eq!(pins.target(shared), Some(PinTarget::Device));
    pins.shared = SharedPins::Listed(vec![shared]);
    let mut app = crate::app::test_support::make_test_app().await;
    let owner = BackendId::new();
    assert_eq!(pins.ids(&app, owner).copied().collect::<Vec<_>>(), [shared]);
    app.agents_overview.pins_by_backend.insert(owner, pins);
    app.agents_overview.view().history = Some(Default::default());
    let hits = [second, first].map(|id| {
        let mut row = overview_thread(id, /*parent_thread_id*/ None, "Task", Idle);
        row.originator = Some("codex_cloud".into());
        (row, false)
    });
    let cursor = Default::default();
    let scan = uuid::Uuid::nil();
    app.apply_agents_overview_search_page(scan, owner, hits.into(), cursor, /*ok*/ true);
    app.agents_overview.view().finish_search();
    app.threads.overview.search_matches.clear();
    let mut pins = app.agents_overview.pins_by_backend.remove(&owner).unwrap();
    let ordered = |owner| pins.ids(&app, owner).copied().collect::<Vec<_>>();
    assert_eq!(ordered(BackendId::new()), [shared]);
    assert_eq!(ordered(owner), [shared, first, second]);
    assert_eq!(pins.target(first), Some(PinTarget::Device));
    save_device_pin(&file, first, /*pinned*/ false)?;
    pins.update(first, /*pinned*/ false, PinTarget::Device);
    assert_eq!(read_ids(&file)?, vec![second]);
    assert_eq!(pins.target(first), Some(PinTarget::Shared));
    pins.shared = SharedPins::Listed(vec![shared, second]);
    assert_eq!(pins.target(second), Some(PinTarget::SharedAndDevice));
    let invalid = br#"["private-invalid-id"]"#;
    std::fs::write(&file, invalid)?;
    let error = pins.read_device(file.clone()).await.unwrap_err();
    assert!(!format!("{error:?} {error}").contains("private-invalid-id"));
    assert_eq!(pins.target(second), Some(PinTarget::SharedAndDevice));
    assert!(save_device_pin(&file, second, /*pinned*/ false).is_err());
    assert_eq!(std::fs::read(&file)?, invalid);

    let mut fresh = OverviewPins::shared(vec![shared]);
    assert!(fresh.read_device(file.clone()).await.is_err());
    assert!(fresh.pin_check_due());
    assert_eq!(fresh.target(shared), Some(PinTarget::Shared));
    assert!(fresh.ids(&app, owner).eq([&shared]));
    std::fs::write(&file, b"[]")?;
    fresh.read_device(file).await?;
    assert!(!fresh.pin_check_due());
    Ok(())
}

#[tokio::test]
async fn unpin_retries_only_device_cleanup_after_cloud_succeeds() -> color_eyre::Result<()> {
    use crate::app_event::AppEvent;
    use crate::chatwidget::tests::helpers::render_bottom_popup;
    use codex_app_server_client::CloudOperation;
    use codex_app_server_protocol::ClientRequest;

    let mut app = crate::app::test_support::make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    // Listen for backend completions independently of the widget's error history.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = crate::app_event_sender::AppEventSender::new(tx);
    crate::app::test_support::use_modal_agents_overview(&mut app);
    let owner = BackendId::new();
    let (mut session, mut commands, _events) =
        overview_session_stub(owner, ThreadParamsMode::Cloud);
    app.bind_test_backend(owner);
    app.backend_registry.connect(&session);
    let id = ThreadId::new();
    assert!(app.backend_registry.observe(owner, id));
    app.agents_overview.initialized.insert(owner);
    let mut row = overview_thread(id, /*parent_thread_id*/ None, "Task", Idle);
    row.originator = Some("codex_cloud".into());
    app.threads.overview.threads.insert(id, Some(row.clone()));
    let home = tempfile::tempdir()?;
    let file = pin_file(home.path(), ("alice", "work"));
    save_device_pin(&file, id, /*pinned*/ true)?;
    let mut pins = OverviewPins::shared(vec![id]);
    pins.read_device(file.clone()).await?;
    app.agents_overview.pins_by_backend.insert(owner, pins);
    let view = app.agents_overview_view(vec![row], Some(id));
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    let lock = File::options()
        .write(true)
        .open(file.with_extension("lock"))?;
    lock.try_lock()?;
    let signed_in = async |_| true;
    let both = PinTarget::SharedAndDevice;
    app.toggle_agents_overview_pin(id, /*pinned*/ false, both, signed_in);
    let command = commands.recv().await.unwrap();
    assert!(matches!(command.operation, CloudOperation::Request(request)
        if matches!(request.as_ref(), ClientRequest::ThreadSectionMove { params, .. }
            if params.thread_id == id.to_string() && params.section_id.is_none())));
    let moved = serde_json::json!({});
    command.response.send(Ok(Ok(moved))).unwrap();
    let event = rx.recv().await.unwrap();
    app.handle_event(&mut tui, &mut session, event).await?;
    let pins = &app.agents_overview.pins_by_backend[&owner];
    assert_eq!(pins.target(id), Some(PinTarget::Device));
    assert_eq!(read_ids(&file)?, vec![id]);
    let popup = render_bottom_popup(&app.chat_widget, /*width*/ 90);
    insta::assert_snapshot!(popup.lines().map(str::trim).filter(|line| line.contains("pinned")).collect::<Vec<_>>().join("\n"), @"
    Unpinned in Cloud
    Still pinned on this device. Unpin again to remove the device pin.
    ");
    drop(lock);
    app.cancel_agents_overview_refresh(owner);
    drop(commands);
    app.toggle_agents_overview_pin(id, /*pinned*/ false, PinTarget::Device, signed_in);
    assert!(matches!(
        rx.recv().await,
        Some(AppEvent::AgentsOverviewPinToggled {
            result: Ok(PinTarget::Device),
            ..
        })
    ));
    assert!(read_ids(&file)?.is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn inventory_retries_slow_pins_and_rechecks_cached_rows() {
    let [slow, waiting, cached] = std::array::from_fn(|_| ThreadId::new());
    let stalled = [slow].into_iter().chain((0..7).map(|_| ThreadId::new()));
    let mut device = DevicePins {
        file: PathBuf::new(),
        ids: stalled.chain([waiting, cached]).collect(),
        checks: HashMap::new(),
    };
    let mut page = AgentsOverviewDiscovery::default();
    let mut row = overview_thread(cached, /*parent_thread_id*/ None, "Cached", Idle);
    row.originator = Some("codex_cloud".into());
    let mut threads = OverviewThreads::from([(cached, Some((row, false, None)))]);
    let refresh_all = true;
    let due_only = false;
    let start = Instant::now();
    let mut requests = Vec::new();
    let stall = |id| {
        requests.push(id);
        std::future::pending()
    };
    device
        .resolve([cached].into(), &mut threads, &mut page, refresh_all, stall)
        .await;
    assert_eq!(start.elapsed(), Duration::from_secs(/*secs*/ 2));
    assert_eq!(requests, device.ids[..8]);
    requests.clear();
    threads.clear();
    tokio::time::advance(Duration::from_secs(/*secs*/ 8)).await;
    let mut recovered = overview_thread(slow, /*parent_thread_id*/ None, "Recovered", Idle);
    recovered.originator = Some("codex_cloud".into());
    let recover = |id| {
        requests.push(id);
        std::future::ready(Ok((id == slow).then(|| (recovered.clone(), true))))
    };
    device
        .resolve([cached].into(), &mut threads, &mut page, due_only, recover)
        .await;
    let expected = [(slow, Some((recovered, true, None)))];
    assert_eq!(threads, OverviewThreads::from(expected));
    assert_eq!(requests.len(), 8);
    assert_eq!(requests[0], waiting);
    device.ids.retain(|&id| id == slow || id == cached);
    assert!(page.unavailable_cloud_pins.is_empty());

    // A missed archive must be confirmed by a direct read, never by a failed lookup.
    for (delay, available, unavailable) in [
        (50, Err(color_eyre::eyre::eyre!("offline")), vec![]),
        (10, Ok(None), vec![cached]),
    ] {
        tokio::time::advance(Duration::from_secs(delay)).await;
        let mut reply = Some(available);
        let check = |id| {
            assert_eq!(id, cached);
            std::future::ready(reply.take().unwrap())
        };
        device
            .resolve([cached].into(), &mut threads, &mut page, due_only, check)
            .await;
        assert!(reply.is_none());
        assert_eq!(page.unavailable_cloud_pins, unavailable);
    }
    assert_eq!(device.ids, [slow, cached]);
}
