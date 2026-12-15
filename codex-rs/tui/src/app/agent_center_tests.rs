//! Dashboard rows, paging, metadata clipping and status-filter regressions.

use super::*;
use crate::app::agents_overview_discovery::HistorySort;
use crate::app::agents_overview_view::StartingTask;
use crate::app::owned_transcript::tests::buffer_text;
use assert_matches::assert_matches;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind::ScrollDown;
use crossterm::event::MouseEventKind::ScrollUp;
use pretty_assertions::assert_eq;

const WHEEL_DOWN: MouseEvent = MouseEvent {
    kind: ScrollDown,
    column: 6,
    row: 5,
    modifiers: KeyModifiers::NONE,
};

pub(super) fn painted_row(text: &str, label: &str) -> u16 {
    text.lines()
        .position(|line| line.contains(label))
        .unwrap_or_else(|| panic!("missing {label:?} in rendered screen:\n{text}")) as u16
}

pub(super) fn screen(view: &AgentsOverviewView, width: u16, height: u16) -> String {
    let area = Rect::new(/*x*/ 0, /*y*/ 0, width, height);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    view.render(area, &mut buf);
    crate::chatwidget::tests::helpers::normalize_agent_center_snapshot(
        buf.content
            .chunks(usize::from(width))
            .map(|row| {
                row.iter()
                    .map(ratatui::buffer::Cell::symbol)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

#[tokio::test]
async fn starting_task_follows_its_project_and_preserves_the_live_page() {
    let app = make_test_app().await;
    let [first, last] = std::array::from_fn(|_| ThreadId::new());
    let threads = [(first, "First", "a"), (last, "Last", "c")].map(|(id, name, folder)| {
        let mut thread =
            overview_thread(id, /*parent_thread_id*/ None, name, ThreadStatus::Idle);
        thread.cwd = test_path_buf(&format!("/tmp/project-{folder}"))
            .abs()
            .into();
        thread
    });
    let mut view = app.agents_overview_view(threads.into(), Some(first));
    view.dock_focused = Some(false);
    view.dock_motion = Some((
        crate::motion::MotionMode::Reduced,
        crate::tui::FrameRequester::test_dummy(),
    ));
    let compact = |view: &AgentsOverviewView| screen(view, /*width*/ 48, /*height*/ 10);
    let before = compact(&view);
    let rows = |view: &AgentsOverviewView| {
        screen(view, /*width*/ 48, /*height*/ 24)
            .lines()
            .map(str::trim)
            .filter(|line| {
                line.starts_with("/tmp/project")
                    || line.starts_with(['›', '○'])
                    || line.contains("Starting…")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    view.starting_task = Some(StartingTask {
        name: "Design review".into(),
        started_at: std::time::Instant::now(),
        cwd: test_path_buf("/tmp/project-c"),
    });
    insta::assert_snapshot!(rows(&view), @r"
    /tmp/project-a  1
    ○ First
    /tmp/project-c  2
    › ○ Design review
    ◌ Starting…
    ○ Last
    ");
    let scrolled = compact(&view);
    assert!(scrolled.contains("/tmp/project-c  2"));
    assert!(scrolled.contains("› ○ Design review"));
    assert!(scrolled.contains("Starting…"));
    view.starting_task.as_mut().unwrap().cwd = test_path_buf("/tmp/project-b");
    insta::assert_snapshot!(rows(&view), @r"
    /tmp/project-a  1
    ○ First
    /tmp/project-b  1
    › ○ Design review
    ◌ Starting…
    /tmp/project-c  1
    ○ Last
    ");
    view.starting_task = None;
    assert_eq!(compact(&view), before);
}

#[tokio::test]
async fn starting_task_respects_the_status_filter() {
    let app = make_test_app().await;
    let id = ThreadId::new();
    let task = overview_thread(
        id,
        /*parent_thread_id*/ None,
        "Running job",
        ThreadStatus::Active {
            active_flags: vec![],
        },
    );
    let mut view = app.agents_overview_view(vec![task], Some(id));
    view.dock_focused = Some(true);
    view.dock_motion = Some((
        crate::motion::MotionMode::Reduced,
        crate::tui::FrameRequester::test_dummy(),
    ));
    view.handle_key_event(KeyCode::Tab.into()); // Needs you
    view.handle_key_event(KeyCode::Tab.into()); // Working
    let render = |view: &AgentsOverviewView| screen(view, /*width*/ 48, /*height*/ 16);
    let before = render(&view);
    assert!(before.contains("› ● Running job"));
    view.starting_task = Some(StartingTask {
        name: "Design review".into(),
        started_at: std::time::Instant::now(),
        cwd: view.rows[0].thread.cwd.to_path_buf(),
    });
    let working = render(&view);
    let (rows, footer) = working.rsplit_once('\n').unwrap();
    assert_eq!(rows, before.rsplit_once('\n').unwrap().0);
    insta::assert_snapshot!(footer.trim(), @"◌ Starting task…");

    view.handle_key_event(KeyCode::Tab.into()); // Ready
    let ready = render(&view);
    assert!(ready.contains("› ○ Design review"));
    assert!(ready.contains("Starting…"));
    assert!(!ready.contains("Starting task…"));
}

#[tokio::test]
async fn task_progress_follows_the_visible_status() {
    use crate::app::agents_overview_view::OpeningTask;

    let app = make_test_app().await;
    let id = ThreadId::new();
    let task = overview_thread(
        id,
        /*parent_thread_id*/ None,
        "Investigate retry",
        ThreadStatus::Idle,
    );
    let mut view = app.agents_overview_view(vec![task], Some(id));
    view.dock_focused = Some(true);
    view.dock_motion = Some((
        crate::motion::MotionMode::Reduced,
        crate::tui::FrameRequester::test_dummy(),
    ));
    let state = &app.agents_overview.view_state;
    let opening = OpeningTask {
        thread_id: id,
        started_at: std::time::Instant::now(),
    };
    view.starting_task = Some(StartingTask {
        name: "Design review".into(),
        started_at: opening.started_at,
        cwd: view.rows[0].thread.cwd.to_path_buf(),
    });
    let starting = screen(&view, /*width*/ 36, /*height*/ 7);
    assert!(starting.contains("› ○ Design review"));
    insta::assert_snapshot!(starting.lines().last().unwrap().trim(), @"◌ Starting task…");
    view.starting_task = None;

    let compact = || screen(&view, /*width*/ 36, /*height*/ 7);
    let before = compact();
    state.lock().unwrap().opening_task = Some(opening);
    let pending = compact();
    assert!(pending.contains("Investigate retry"));
    insta::assert_snapshot!(pending.lines().last().unwrap().trim(), @"◌ Opening task…");

    // With room for the status, reverse video must keep a continuous selection fill.
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 36, /*height*/ 14,
    );
    let mut buf = ratatui::buffer::Buffer::empty(area);
    crate::terminal_palette::with_test_palette(
        /*colors*/ None,
        || view.render(area, &mut buf),
    );
    let spinner = buf
        .content
        .iter()
        .position(|cell| cell.symbol() == "◌")
        .unwrap();
    let label = &buf.content[spinner + 2];
    assert_eq!(label.symbol(), "O");
    assert!(label.modifier.contains(ratatui::style::Modifier::REVERSED));
    assert_eq!(buf.content[spinner].style(), label.style());
    assert!(buffer_text(&buf).lines().last().unwrap().contains("? help"));
    state.lock().unwrap().opening_task = None;
    assert_eq!(compact(), before);

    // If the search is closed while opening a history-only result, feedback moves to the footer.
    state.lock().unwrap().has_more = true;
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Investigate retry".into());
    view.rows[0].search_id = Some(state.lock().unwrap().history.as_ref().unwrap().id);
    view.handle_key_event(KeyCode::Enter.into());
    view.handle_key_event(KeyCode::Esc.into());
    state.lock().unwrap().opening_task = Some(opening);
    let pending = screen(&view, /*width*/ 80, /*height*/ 14);
    insta::assert_snapshot!(pending.lines().last().unwrap().trim(), @"◌ Opening task…");
}
#[tokio::test]
async fn dot_row_shares_task_columns_before_the_pinned_group() {
    let mut app = make_test_app().await;
    app.config
        .features
        .enable(codex_features::Feature::TuiDots)
        .unwrap();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let id = ThreadId::from_u128(/*value*/ 42);
    let mut task = overview_thread(
        id,
        /*parent_thread_id*/ None,
        "Pinned task",
        ThreadStatus::Idle,
    );
    task.updated_at = 4_000_000_000;
    app.agents_overview.pins_by_backend =
        [(BackendId::new(), OverviewPins::shared(vec![id]))].into();
    use crate::app::agents_overview_view::command_center::DotRow;
    app.chat_widget.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );
    app.threads.dots.directory.discovery = crate::app::dots::Discovery::Loading(Uuid::new_v4());
    let render = |view: &AgentsOverviewView| {
        screen(view, /*width*/ 88, /*height*/ 14)
            .lines()
            .skip_while(|line| !line.contains("Updated") && !line.contains("Created"))
            .take_while(|line| !line.trim_start().starts_with("? help"))
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_owned()
    };
    let loading = render(&app.agents_overview_view(vec![task.clone()], Some(id)));
    app.threads.dots.directory.discovery = crate::app::dots::Discovery::Idle;
    let mut view = app.agents_overview_view(vec![task], Some(id));
    let dot_rows = || {
        vec![
            DotRow {
                id: "personal".into(),
                name: "Review Dot".into(),
                primary: true,
                shared: false,
                status: "Working",
                color: crate::dot::live::Activity::Working.color(),
                created_at: Some((chrono::Utc::now() - chrono::TimeDelta::hours(84)).timestamp()),
                updated_at: Some(4_000_000_000),
            },
            DotRow {
                id: "shared".into(),
                name: "Shared Dot".into(),
                primary: false,
                shared: true,
                status: "Available",
                color: ratatui::style::Color::DarkGray,
                created_at: None,
                updated_at: None,
            },
        ]
    };
    view.set_dot_rows(dot_rows(), /*previous*/ None);
    view.handle_key_event(KeyCode::Home.into());
    let expanded = render(&view);
    view.handle_key_event(KeyCode::Down.into());
    assert!(render(&view).contains("› ◈ Shared Dot"));
    view.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    assert!(render(&view).contains("› ○ Pinned task"));
    view.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert!(render(&view).contains("› ◈ Shared Dot"));
    view.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert!(render(&view).contains("› ◈ Review Dot"));
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Shared Dot".into());
    let searched = render(&view);
    assert!(searched.contains("› ◈ Shared Dot"));
    view.handle_key_event(KeyCode::Esc.into());
    assert!(render(&view).contains("› ◈ Review Dot"));
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Review Dot".into());
    view.handle_key_event(KeyCode::Tab.into());
    let created = render(&view);
    view.handle_key_event(KeyCode::Tab.into());
    view.handle_key_event(KeyCode::Esc.into());
    insta::assert_snapshot!(
        "dot_row_in_task_columns",
        format!("{loading}\n\n{expanded}\n\n{searched}\n\n{created}")
    );

    let state = &app.agents_overview.view_state;
    {
        let mut state = state.lock().unwrap();
        state.has_more = true;
        state.search_sort = HistorySort::Relevance;
    }
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Dot".into());
    assert!(state.lock().unwrap().history.is_some());
    view.handle_key_event(KeyCode::Down.into());
    // A ranked result arriving before Enter must not switch back to the first Dot.
    view.select_first_ranked_match(/*selected*/ None);
    view.handle_key_event(KeyCode::Enter.into());
    assert!(state.lock().unwrap().history.is_none());
    let selected = std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
        AppEvent::Dot(crate::dot::Event::Open(id, crate::dot::OpenOrigin::Conversation)) => id,
        _ => None,
    });
    assert_eq!(selected.as_deref(), Some("shared"));

    // Opening a Dot can return directly to its existing Insert-mode draft.
    app.chat_widget.toggle_vim_mode_and_notify();
    let mut dock = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    dock.set_dot_rows(dot_rows(), /*previous*/ None);
    dock.handle_key_event(KeyCode::Home.into());
    assert_docked_vim_open_guard(&mut app, &mut dock);
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
        event,
        AppEvent::Dot(crate::dot::Event::Open(Some(_), crate::dot::OpenOrigin::CommandCenter(id)))
            if Some(id) == dock.dock_id
    )));
}

#[tokio::test]
async fn live_center_jumps_preserve_selection_across_refreshes() {
    let mut app = make_test_app().await;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let thread = overview_thread(
        ThreadId::from_u128(/*value*/ 42),
        /*parent_thread_id*/ None,
        "Task",
        ThreadStatus::Idle,
    );
    let state = &app.agents_overview.view_state;
    state.lock().unwrap().has_more = true;
    let view = || app.agents_overview_view(vec![thread.clone()], /*selected_thread_id*/ None);
    let mut center = view();
    center.handle_key_event(KeyCode::Char('G').into());
    assert!(screen(&view(), /*width*/ 88, /*height*/ 14).contains("›   Show more"));
    let mut center = view();
    center.handle_key_event(KeyCode::Home.into());
    assert!(!screen(&view(), /*width*/ 88, /*height*/ 14).contains("›   Show more"));
    let mut center = view();
    center.handle_key_event(KeyCode::End.into());
    view().handle_key_event(KeyCode::Enter.into());
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::ShowMoreAgentsOverview))
    );
}

#[tokio::test]
async fn live_center_keeps_status_order_across_progress_refreshes() {
    let mut app = make_test_app_with_chat().await;
    app.agents_overview.view_state.lock().unwrap().grouping = AgentsOverviewGrouping::Status;
    let ids = [1, 2, 3, 4, 5].map(ThreadId::from_u128);
    let mut threads = [
        (
            "Alpha",
            ThreadStatus::Active {
                active_flags: vec![],
            },
            10,
        ),
        (
            "Bravo",
            ThreadStatus::Active {
                active_flags: vec![],
            },
            20,
        ),
        (
            "Charlie",
            ThreadStatus::Active {
                active_flags: vec![],
            },
            20,
        ),
        ("Ready task", ThreadStatus::Idle, 40),
        ("Needs input", ThreadStatus::SystemError, 0),
    ]
    .into_iter()
    .zip(ids)
    .map(|((name, status, updated_at), id)| {
        let mut thread = overview_thread(id, /*parent_thread_id*/ None, name, status);
        // Future timestamps render as "now", keeping the visual fixture clock-independent.
        thread.updated_at = 4_000_000_000 + updated_at;
        thread
    })
    .collect::<Vec<_>>();
    threads.reverse();
    let view = app.agents_overview_view(threads.clone(), Some(ids[0]));
    let expected = vec![ids[4], ids[1], ids[2], ids[0], ids[3]];
    assert_eq!(view.thread_ids(), expected);
    let before = screen(&view, /*width*/ 100, /*height*/ 18);
    app.agents_overview.visible_thread_ids = view.thread_ids();
    app.chat_widget.show_bottom_pane_view(Box::new(view));

    for (step, id) in [ids[0], ids[2], ids[1], ids[0]].into_iter().enumerate() {
        let thread = threads
            .iter_mut()
            .find(|thread| thread.id == id.to_string())
            .unwrap();
        thread.updated_at = 4_000_000_100 + step as i64;
        thread.preview = format!("Progress update {step}");
        threads.rotate_left(/*mid*/ 1);
        app.threads.overview.threads = threads
            .iter()
            .cloned()
            .map(|thread| (ThreadId::from_string(&thread.id).unwrap(), Some(thread)))
            .collect();
        app.repaint_agents_overview();
        assert_eq!(app.agents_overview.visible_thread_ids[1], id);
        let selected = app
            .chat_widget
            .selected_index_for_present_view(AGENTS_OVERVIEW_VIEW_ID)
            .unwrap();
        assert_eq!(app.agents_overview.visible_thread_ids[selected], ids[0]);
    }
    app.agents_overview.pins_by_backend = [(
        crate::backend_id::BackendId::new(),
        OverviewPins::shared(vec![ids[3], ids[2]]),
    )]
    .into();
    for parent in [ids[0], ids[3]] {
        threads.push(overview_thread(
            ThreadId::new(),
            Some(parent),
            "Failed subagent",
            ThreadStatus::SystemError,
        ));
    }
    let view = app.agents_overview_view(threads, Some(ids[0]));
    assert!(
        view.rows[view.selected_index().unwrap()]
            .details
            .lines
            .is_empty()
    );
    let after = screen(&view, /*width*/ 100, /*height*/ 18);
    insta::assert_snapshot!(format!(
        "Initial display:\n{before}\n\nAfter subagents fail under Alpha and Ready task:\n{after}"
    ));
}

#[tokio::test]
async fn failed_background_worker_only_needs_attention_for_a_pending_request() {
    let app = make_test_app().await;
    let worker_id = ThreadId::new();
    let mut worker = overview_thread(
        worker_id,
        /*parent_thread_id*/ None,
        "Background review",
        ThreadStatus::SystemError,
    );
    worker.source = SessionSource::SubAgent(SubAgentSource::Review);
    let view = app.agents_overview_view(vec![worker.clone()], Some(worker_id));
    assert_eq!(view.rows[0].group, AgentsOverviewGroup::Finished);
    assert!(view.rows[0].details.lines.is_empty());

    let child = overview_thread(
        ThreadId::new(),
        Some(worker_id),
        "Check dependencies",
        ThreadStatus::Active {
            active_flags: vec![ThreadActiveFlag::WaitingOnApproval],
        },
    );
    let view = app.agents_overview_view(vec![worker, child], Some(worker_id));
    assert_eq!(view.rows[0].group, AgentsOverviewGroup::NeedsYou);
    let rendered = screen(&view, /*width*/ 100, /*height*/ 32);
    assert!(rendered.contains("● Needs input"));
    assert!(rendered.contains("Waiting for approval."));
}

#[tokio::test]
async fn live_center_sorts_arrivals_and_status_transitions_by_update_time() {
    let (app, mut events, _ops) = make_test_app_with_channels().await;
    app.agents_overview.view_state.lock().unwrap().grouping = AgentsOverviewGrouping::Status;
    let [alpha, bravo, charlie, delta, child] = [1, 2, 3, 4, 5].map(ThreadId::from_u128);
    let working = ThreadStatus::Active {
        active_flags: vec![],
    };
    let mut threads = vec![
        overview_thread(
            alpha,
            /*parent_thread_id*/ None,
            "Alpha",
            working.clone(),
        ),
        overview_thread(
            bravo,
            /*parent_thread_id*/ None,
            "Bravo",
            working.clone(),
        ),
        overview_thread(
            charlie,
            /*parent_thread_id*/ None,
            "Charlie",
            ThreadStatus::Idle,
        ),
    ];
    assert_eq!(
        app.agents_overview_view(threads.clone(), Some(bravo))
            .thread_ids(),
        vec![alpha, bravo, charlie]
    );
    let mut arrival = overview_thread(delta, /*parent_thread_id*/ None, "Delta", working);
    arrival.updated_at += 100;
    threads.push(arrival);
    let mut child = overview_thread(
        child,
        /*parent_thread_id*/ None,
        "Child",
        ThreadStatus::SystemError,
    );
    child.parent_thread_id = Some(bravo.to_string());
    threads.push(child);
    assert_eq!(
        app.agents_overview_view(threads.clone(), Some(bravo))
            .thread_ids(),
        vec![delta, alpha, bravo, charlie]
    );
    threads[1].status = ThreadStatus::Idle;
    let mut view = app.agents_overview_view(threads.clone(), Some(bravo));
    view.dock_focused = Some(true);
    assert_eq!(view.thread_ids(), vec![delta, alpha, bravo, charlie]);
    let selected = &view.rows[view.selected_index().unwrap()];
    assert_eq!(selected.group, AgentsOverviewGroup::Ready);
    assert!(selected.details.lines.is_empty());
    // Capture the actual compact rows before the refresh moves Alpha to a different index.
    let area = Rect::new(
        /*x*/ 17, /*y*/ 8, /*width*/ 48, /*height*/ 28,
    );
    let mut buf = ratatui::buffer::Buffer::empty(area);
    view.render(area, &mut buf);
    let text = buffer_text(&buf);
    let alpha_y = painted_row(&text, "Alpha");
    assert_eq!(
        text.lines().nth(usize::from(alpha_y) + 1).unwrap().trim(),
        "Working"
    );
    let point = |y| (area.right() - 3, area.y + y).into();

    // A request from a descendant can still bring its idle parent to the top.
    threads.last_mut().unwrap().status = ThreadStatus::Active {
        active_flags: vec![ThreadActiveFlag::WaitingOnApproval],
    };
    let mut view = app.agents_overview_view(threads.clone(), Some(bravo));
    assert_eq!(view.thread_ids(), vec![bravo, delta, alpha, charlie]);
    // A heading and a blank row in the list don't select or activate a task.
    let heading = painted_row(&text, "Working  ");
    let blank = area.height - 3;
    assert!(
        text.lines()
            .nth(usize::from(blank))
            .unwrap()
            .trim()
            .is_empty()
    );
    for y in [heading, blank] {
        view.click_row(point(y));
    }
    assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, bravo);
    assert!(events.try_recv().is_err());

    view.handle_key_event(KeyCode::Char('?').into());
    view.click_row(point(alpha_y));
    assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, bravo);
    assert!(events.try_recv().is_err());
    view.handle_key_event(KeyCode::Esc.into());
    for y in [alpha_y, alpha_y + 1] {
        view.handle_key_event(KeyCode::Char('/').into());
        view.handle_paste("Alpha".into());
        assert_matches!(events.try_recv(), Ok(AppEvent::SearchAgentsOverview(..)));
        view.click_row(point(y));
        assert_matches!(
            events.try_recv(),
            Ok(AppEvent::SelectAgentsOverviewThread { thread_id }) if thread_id == alpha
        );
        let state = &app.agents_overview.view_state;
        state.lock().unwrap().finish_search();
    }
    view.handle_key_event(KeyCode::Tab.into()); // Needs you hides Alpha before the next paint.
    view.click_row(point(alpha_y));
    assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, bravo);
    assert!(events.try_recv().is_err());
    view.handle_key_event(KeyCode::BackTab.into());
    threads.pop();
    let view = app.agents_overview_view(threads.clone(), Some(bravo));
    assert_eq!(view.thread_ids(), vec![delta, alpha, bravo, charlie]);
    assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, bravo);
    // Rediscovery restores the task to its position by update time.
    let removed = threads.remove(/*index*/ 0);
    let mut view = app.agents_overview_view(threads.clone(), Some(bravo));
    assert_eq!(view.thread_ids(), vec![delta, bravo, charlie]);
    view.click_row(point(alpha_y));
    assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, bravo);
    assert!(events.try_recv().is_err());
    threads.push(removed);
    assert_eq!(
        app.agents_overview_view(threads, Some(bravo)).thread_ids(),
        vec![delta, alpha, bravo, charlie]
    );
}

#[tokio::test]
async fn live_center_status_order_tracks_updates_while_filtered_and_pinned() {
    let mut app = make_test_app().await;
    app.agents_overview.view_state.lock().unwrap().grouping = AgentsOverviewGrouping::Status;
    let ids = [1, 2, 3].map(ThreadId::from_u128);
    let mut threads = ["Alpha", "Bravo", "Charlie"]
        .into_iter()
        .zip(ids)
        .map(|(name, id)| {
            overview_thread(
                id,
                /*parent_thread_id*/ None,
                name,
                ThreadStatus::Active {
                    active_flags: vec![],
                },
            )
        })
        .collect::<Vec<_>>();
    let rendered_titles = |view: &AgentsOverviewView| {
        screen(view, /*width*/ 100, /*height*/ 18)
            .lines()
            .filter_map(|line| {
                let (_, task_column) = line.split('│').next()?.split_once("● ")?;
                let task_column = task_column.trim_start_matches('📌').trim_start();
                ["Alpha", "Bravo", "Charlie"]
                    .into_iter()
                    .find(|title| task_column.starts_with(title))
            })
            .collect::<Vec<_>>()
    };
    let mut view = app.agents_overview_view(threads.clone(), Some(ids[1]));
    // Hidden rows also pick up timestamp changes when the filter is cleared.
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Bravo".into());
    threads[2].updated_at += 100;
    view = app.agents_overview_view(threads.clone(), Some(ids[1]));
    assert_eq!(rendered_titles(&view), vec!["Bravo"]);
    view.handle_key_event(KeyCode::Esc.into());
    assert_eq!(rendered_titles(&view), vec!["Charlie", "Alpha", "Bravo"]);
    // Update another working task while the empty Needs input tab is selected.
    view.handle_key_event(KeyCode::Tab.into());
    assert!(rendered_titles(&view).is_empty());
    threads[1].updated_at += 200;
    view = app.agents_overview_view(threads.clone(), /*selected_thread_id*/ None);
    view.handle_key_event(KeyCode::Tab.into());
    assert_eq!(rendered_titles(&view), vec!["Bravo", "Charlie", "Alpha"]);
    view.handle_key_event(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    view.handle_key_event(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    app.agents_overview.pins_by_backend = [(
        crate::backend_id::BackendId::new(),
        OverviewPins::shared(vec![ids[0], ids[2]]),
    )]
    .into();
    view = app.agents_overview_view(threads.clone(), Some(ids[1]));
    assert_eq!(rendered_titles(&view), vec!["Alpha", "Charlie", "Bravo"]);
    app.agents_overview.pins_by_backend = [(BackendId::new(), OverviewPins::shared(vec![]))].into();
    view = app.agents_overview_view(threads, Some(ids[1]));
    assert_eq!(rendered_titles(&view), vec!["Bravo", "Charlie", "Alpha"]);
}

#[tokio::test]
async fn live_center_columns() {
    let mut app = make_test_app().await;
    let current = ThreadId::from_u128(/*value*/ 42);
    app.bind_task_root(current);
    let cloud = crate::backend_id::BackendId::new();
    app.backend_registry = crate::app::backend_registry::BackendRegistry::new([cloud].into());
    assert!(app.backend_registry.observe(cloud, current));
    assert!(
        app.backend_registry
            .observe(cloud, ThreadId::from_u128(/*value*/ 43))
    );
    assert!(
        app.backend_registry
            .observe(cloud, ThreadId::from_u128(/*value*/ 47))
    );
    let now = chrono::Utc::now().timestamp();
    let fixtures = [
        ("Current task", ThreadStatus::Idle, -3600),
        (
            "A longer task title that uses the available column",
            ThreadStatus::Idle,
            330,
        ),
        (
            "Needs an answer",
            ThreadStatus::Active {
                active_flags: vec![ThreadActiveFlag::WaitingOnUserInput],
            },
            7230,
        ),
        ("Unloaded task", ThreadStatus::NotLoaded, 172830),
        (
            "Working task",
            ThreadStatus::Active {
                active_flags: Vec::new(),
            },
            86430,
        ),
        ("Failed task", ThreadStatus::SystemError, 3630),
    ];
    let mut threads = fixtures
        .iter()
        .enumerate()
        .map(|(index, (title, status, age))| {
            let mut thread = overview_thread(
                ThreadId::from_u128(index as u128 + 42),
                /*parent_thread_id*/ None,
                title,
                status.clone(),
            );
            thread.updated_at = now - age;
            thread
        })
        .collect::<Vec<_>>();
    let child = ThreadId::from_u128(/*value*/ 48);
    threads.push(overview_thread(
        child,
        Some(ThreadId::from_u128(/*value*/ 43)),
        "Child",
        ThreadStatus::Idle,
    ));
    app.bind_thread_view(Some(child));
    crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, child);
    app.agents_overview.pins_by_backend = [(
        crate::backend_id::BackendId::new(),
        OverviewPins::shared(vec![current, ThreadId::from_u128(/*value*/ 44)]),
    )]
    .into();
    app.threads
        .overview
        .unread
        .insert(ThreadId::from_u128(/*value*/ 47));
    let mut view = app.agents_overview_view(threads, Some(current));
    let narrow = screen(&view, /*width*/ 50, /*height*/ 24);
    assert!(narrow.contains("● Error: ☁️  Failed task"));
    assert!(
        narrow
            .lines()
            .any(|line| { line.contains("☁️  A longer task title") && line.contains('…') })
    );
    insta::assert_snapshot!(screen(&view, /*width*/ 160, /*height*/ 22));
    view.pinned_thread_ranks.clear();
    let mut selected_status_styles = Vec::new();
    for _ in 0..fixtures.len() {
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 160, /*height*/ 22,
        );
        let mut buf = ratatui::buffer::Buffer::empty(area);
        view.render(area, &mut buf);
        let selected_row = buf
            .content
            .chunks(usize::from(area.width))
            .find(|row| row.iter().any(|cell| cell.symbol() == "›"))
            .unwrap();
        let marker = selected_row
            .iter()
            .position(|cell| cell.symbol() == "›")
            .unwrap();
        selected_status_styles.push(format!(
            "{} | {:?}",
            selected_row[marker + 2].symbol(),
            selected_row[marker + 2].style()
        ));
        view.handle_key_event(KeyCode::Down.into());
    }
    insta::assert_snapshot!(
        "live_center_selected_status_styles",
        selected_status_styles.join("\n")
    );
}

#[tokio::test]
async fn holding_stop_after_wheeling_reveals_the_task_until_a_fresh_press() -> Result<()> {
    use crossterm::event::KeyEventKind;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    crate::app::test_support::enable_side_retention(&mut app)?;
    // Stop takes priority over a matching list shortcut, including while hidden.
    let config: TuiKeymap = toml::from_str("[list]\ncancel = 'x'\n[agents]\nstop = 'x'")?;
    app.keymap = RuntimeKeymap::from_config(&config).unwrap();
    let mut tui = crate::tui::test_support::make_test_tui()?;
    tui.set_owned_screen(/*owned*/ true)?;
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let id = ThreadId::from_u128(/*value*/ 100);
    let tasks = (0..7)
        .map(|index| {
            let mut task = overview_thread(
                ThreadId::from_u128(100 + index),
                /*parent_thread_id*/ None,
                &format!("Working task {index}"),
                ThreadStatus::Active {
                    active_flags: vec![],
                },
            );
            task.updated_at -= index as i64;
            task
        })
        .collect();
    let view = app.agents_overview_view(tasks, Some(id));
    app.agents_overview.workspace.replace_view(view);
    app.agents_overview.workspace.focus_center();
    let page = |app: &crate::app::App| {
        screen(
            app.agents_overview.workspace.view.as_ref().unwrap(),
            /*width*/ 40,
            /*height*/ 9,
        )
    };
    let first = page(&app);
    let wheel = MouseEvent {
        row: painted_row(&first, "Working task 0"),
        ..WHEEL_DOWN
    };
    while app
        .agents_overview
        .workspace
        .view
        .as_ref()
        .unwrap()
        .scroll_mouse(wheel)
    {
        page(&app);
    }
    assert!(!page(&app).contains("Working task 0"));
    while events.try_recv().is_ok() {}
    let stop = KeyEvent::from(KeyCode::Char('x'));
    for kind in [
        KeyEventKind::Press,
        KeyEventKind::Repeat,
        KeyEventKind::Press,
        KeyEventKind::Release,
    ] {
        Box::pin(app.handle_workspace_key(&mut tui, &mut server, KeyEvent { kind, ..stop })).await;
        assert_eq!(page(&app), first);
        assert!(events.try_recv().is_err());
    }
    Box::pin(app.handle_workspace_key(&mut tui, &mut server, stop)).await;
    assert_matches!(events.try_recv(), Ok(AppEvent::StopAgentsOverviewThread { thread_id }) if thread_id == id);
    tui.set_owned_screen(/*owned*/ false)?;
    Ok(())
}

#[tokio::test]
async fn live_center_pages_visible_rows_without_wrapping() {
    for (count, offline) in [(5, false), (30, true)] {
        let mut app = make_test_app().await;
        let first = ThreadId::from_u128(/*value*/ 100);
        let threads = (0..count)
            .map(|index| {
                let mut thread = overview_thread(
                    ThreadId::from_u128(100 + index),
                    /*parent_thread_id*/ None,
                    &format!("Paging task {index:02}"),
                    ThreadStatus::Idle,
                );
                thread.updated_at -= index as i64;
                if offline {
                    thread.git_info = Some(codex_app_server_protocol::GitInfo {
                        sha: None,
                        branch: Some(format!("branch-{index:02}")),
                        origin_url: None,
                    });
                }
                if index >= 10 {
                    thread.cwd = test_path_buf(&format!("/tmp/second-project-{index:02}"))
                        .abs()
                        .into();
                }
                thread
            })
            .collect::<Vec<_>>();
        let mut view = app.agents_overview_view(threads.clone(), Some(first));
        if offline {
            // Cross both a project boundary and the start of the archive.
            let archived = view
                .rows
                .iter()
                .position(|row| row.thread_id == ThreadId::from_u128(100 + count - 1))
                .unwrap();
            view.rows[archived].archived = true;
            // Each title and its context should be reachable in a short viewport.
            for height in 7..=11 {
                use crossterm::event::MouseEventKind;
                let first = screen(&view, /*width*/ 40, height);
                let row = painted_row(&first, "Paging task 00");
                for kind in [MouseEventKind::ScrollDown, MouseEventKind::ScrollUp] {
                    let mut pages = screen(&view, /*width*/ 40, height);
                    let wheel = MouseEvent {
                        row,
                        kind,
                        ..WHEEL_DOWN
                    };
                    while view.scroll_mouse(wheel) {
                        let frame = screen(&view, /*width*/ 40, height);
                        assert!(frame.contains("Paging task"), "{frame}");
                        assert!(
                            !pages.ends_with(&frame),
                            "stationary wheel at height {height}"
                        );
                        pages.push_str(&frame);
                    }
                    if height == 8 {
                        let archive_page = pages
                            .lines()
                            .skip_while(|line| !line.contains("Archived"))
                            .take(2)
                            .map(str::trim)
                            .collect::<Vec<_>>()
                            .join("\n");
                        insta::allow_duplicates! {
                            insta::assert_snapshot!(archive_page, @r"
                            Archived
                            ○ Paging task 29
                            ");
                        }
                    }
                    for index in 0..count {
                        assert!(pages.contains(&format!("Paging task {index:02}")));
                        if height > 7 {
                            let branch = format!("branch-{index:02}");
                            assert!(
                                pages.contains(&branch),
                                "missing {branch} at height {height}"
                            );
                        }
                    }
                }
                view.follow_keyboard_selection();
            }
            view.rows[archived].archived = false;
            app.agents_overview
                .view_state
                .lock()
                .unwrap()
                .connection_notice = Some("Reconnecting…");
            view.handle_key_event(KeyCode::Char('/').into());
            screen(&view, /*width*/ 48, /*height*/ 12);
            assert!(view.scroll_mouse(WHEEL_DOWN));
            view.handle_paste("Paging".into());
            assert!(screen(&view, /*width*/ 48, /*height*/ 12).contains("Paging task 00"));
        } else {
            let page =
                |view: &AgentsOverviewView| screen(view, /*width*/ 48, /*height*/ 10);
            let first_page = page(&view);
            assert!(!view.scroll_mouse(MouseEvent {
                row: 0,
                ..WHEEL_DOWN
            }));
            assert!(view.scroll_mouse(WHEEL_DOWN));
            let next_page = page(&view);
            let short =
                |view: &AgentsOverviewView| screen(view, /*width*/ 48, /*height*/ 9);
            // Return from a resized guide and wheel before the task list is repainted.
            short(&view);
            view.handle_key_event(KeyCode::Char('?').into());
            page(&view);
            view.handle_key_event(KeyCode::Esc.into());
            assert!(view.scroll_mouse(WHEEL_DOWN));
            assert_eq!(page(&view), next_page);

            app.bind_task_root(first);
            let mut current = app.agents_overview_view(threads, Some(first));
            current.follow_changed_conversation(&view);
            assert_eq!(page(&current), first_page);
            view = current;
            for _ in 0..3 {
                short(&view);
                view.scroll_mouse(WHEEL_DOWN);
            }
            let short_page = short(&view);
            insta::assert_snapshot!(
                "live_center_after_wheel",
                format!("{next_page}\n\n{short_page}")
            );
            assert!(!next_page.contains("Paging task 00"));
            assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, first);
            for _ in 0..count {
                view.scroll_mouse(WHEEL_DOWN);
            }
            assert!(!view.scroll_mouse(WHEEL_DOWN));
            assert!(page(&view).contains("Paging task 04"));
            // The first shortcut brings its target back into view.
            view.handle_key_event(KeyCode::Char('?').into());
            page(&view);
            view.handle_key_event(KeyCode::Esc.into());
            view.handle_key_event(KeyCode::Char('r').into());
            assert_eq!(page(&view), first_page);
            view.handle_key_event(KeyCode::Char('r').into());
            assert!(page(&view).contains("Rename"));
            assert!(!view.scroll_mouse(WHEEL_DOWN));
            view.handle_key_event(KeyCode::Esc.into());
        }
        screen(&view, /*width*/ 110, /*height*/ 18);
        view.handle_key_event(KeyCode::PageDown.into());
        // Eleven visible rows: skip the next heading/gap, or clamp a short list.
        assert_eq!(
            view.rows[view.selected_index().unwrap()].thread_id,
            ThreadId::from_u128(100 + (count - 1).min(10)),
        );
        let page_down = view.selected_index().unwrap();
        view.handle_key_event(KeyCode::PageUp.into());
        assert!(view.selected_index().unwrap() < page_down);
        view.handle_key_event(KeyCode::PageUp.into());
        assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, first);
        // Page through a dense group followed by one-task groups in both layouts.
        let mut pages = screen(&view, /*width*/ 110, /*height*/ 18);
        for _ in 0..count {
            view.handle_key_event(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
            pages.push_str(&screen(&view, /*width*/ 110, /*height*/ 18));
        }
        for index in 0..count {
            assert!(
                pages.contains(&format!("Paging task {index:02}")),
                "skipped task {index} paging down"
            );
        }
        let last = view.rows[view.selected_index().unwrap()].thread_id;
        view.handle_key_event(KeyCode::PageDown.into());
        assert_eq!(
            (last, view.rows[view.selected_index().unwrap()].thread_id),
            (ThreadId::from_u128(100 + count - 1), last)
        );
        let mut pages = screen(&view, /*width*/ 48, /*height*/ 18);
        for _ in 0..count {
            view.handle_key_event(KeyCode::PageUp.into());
            pages.push_str(&screen(&view, /*width*/ 48, /*height*/ 18));
        }
        assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, first);
        for index in 0..count {
            assert!(
                pages.contains(&format!("Paging task {index:02}")),
                "skipped task {index} paging up"
            );
        }
    }
}

#[tokio::test]
async fn live_center_pages_full_task_rows_and_restores_the_first_heading() {
    let app = make_test_app().await;
    let ids = (100..130).map(ThreadId::from_u128).collect::<Vec<_>>();
    let threads = ids
        .iter()
        .enumerate()
        .map(|(index, &id)| {
            let mut thread = overview_thread(
                id,
                /*parent_thread_id*/ None,
                &format!("Paging task {}", index + 1),
                ThreadStatus::Idle,
            );
            thread.updated_at -= index as i64;
            thread
        })
        .collect::<Vec<_>>();
    let selected = |view: &AgentsOverviewView| view.rows[view.selected_index().unwrap()].thread_id;
    let mut view = app.agents_overview_view(threads.clone(), Some(ids[9]));
    let first_page = screen(&view, /*width*/ 80, /*height*/ 16);
    assert!(first_page.contains("Paging task 1 "));
    assert!(first_page.contains("Paging task 10 "));
    for expected in [ids[19], ids[29]] {
        view.handle_key_event(KeyCode::PageDown.into());
        assert_eq!(selected(&view), expected);
    }

    view.handle_key_event(KeyCode::Char('g').into());
    assert_eq!(selected(&view), ids[0]);
    view.handle_key_event(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::SHIFT));
    assert_eq!(selected(&view), ids[29]);

    // Three visible lines fit one complete title and detail pair.
    view.handle_key_event(KeyCode::Home.into());
    screen(&view, /*width*/ 40, /*height*/ 9);
    for expected in [ids[1], ids[2]] {
        view.handle_key_event(KeyCode::PageDown.into());
        assert_eq!(selected(&view), expected);
    }

    let mut view = app.agents_overview_view(threads, Some(ids[0]));
    let initial = screen(&view, /*width*/ 80, /*height*/ 16);
    view.handle_key_event(KeyCode::PageDown.into());
    let second_page = screen(&view, /*width*/ 80, /*height*/ 16);
    assert!(second_page.contains('↑'));
    view.handle_key_event(KeyCode::PageUp.into());
    assert_eq!(selected(&view), ids[0]);
    assert_eq!(screen(&view, /*width*/ 80, /*height*/ 16), initial);

    // Resize in help, then page tasks before they have been painted at the new size.
    screen(&view, /*width*/ 40, /*height*/ 12);
    view.handle_key_event(KeyCode::Char('?').into());
    screen(&view, /*width*/ 80, /*height*/ 16);
    assert!(app.agents_overview.view().rendered_threads.is_empty());
    view.handle_key_event(KeyCode::Esc.into());
    view.handle_key_event(KeyCode::PageDown.into());
    assert_eq!(screen(&view, /*width*/ 80, /*height*/ 16), second_page);
    // Only painted tasks subscribe, with the highlight first even in an unfocused dock.
    let other = crate::backend_id::BackendId::new();
    let owner = app.selected_backend_id();
    view.rows[0].backend_id = None;
    view.rows[2].backend_id = Some(other);
    view.rows[4].archived = true;
    for code in [KeyCode::Home, KeyCode::Down, KeyCode::Down] {
        view.handle_key_event(code.into());
    }
    view.dock_focused = Some(false);
    screen(&view, /*width*/ 80, /*height*/ 16);
    let visible = || app.agents_overview.view().rendered_threads.clone();
    assert_eq!(visible()[..2], [other.thread(ids[2]), owner.thread(ids[1])]);
    assert!(!visible().contains(&owner.thread(ids[4])));
    let narrow = screen(&view, /*width*/ 36, /*height*/ 7);
    assert_eq!(visible(), [other.thread(ids[2])]);
    let row = painted_row(&narrow, "Paging task 3");
    assert!(view.scroll_mouse(MouseEvent { row, ..WHEEL_DOWN }));
    screen(&view, /*width*/ 36, /*height*/ 7);
    assert_eq!(visible(), [owner.thread(ids[3])]);
    app.agents_overview.view().connection_notice = Some("Offline");
    screen(&view, /*width*/ 80, /*height*/ 16);
    assert!(visible().is_empty());
}

#[tokio::test]
async fn live_center_navigates_sections() {
    let mut app = make_test_app().await;
    let config: TuiKeymap =
        toml::from_str("[agents]\nnext_group = ['shift-down', 'shift-j', 'f8']").unwrap();
    app.keymap = RuntimeKeymap::from_config(&config).unwrap();
    let threads = (0..6)
        .map(|index| {
            let mut thread = overview_thread(
                ThreadId::from_u128(100 + index),
                /*parent_thread_id*/ None,
                &format!("Section task {index}"),
                ThreadStatus::Idle,
            );
            thread.updated_at -= index as i64;
            thread.cwd = test_path_buf(&format!("/tmp/project-{}", index / 2))
                .abs()
                .into();
            thread
        })
        .collect();
    let mut view = app.agents_overview_view(threads, Some(ThreadId::from_u128(/*value*/ 101)));
    let selected = |view: &AgentsOverviewView| view.rows[view.selected_index().unwrap()].thread_id;
    for (key, expected) in [
        (KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT), 102),
        (KeyCode::Char('J').into(), 104),
        (KeyEvent::new(KeyCode::Char('j'), KeyModifiers::SHIFT), 105),
        (KeyCode::Char('J').into(), 105),
        (KeyCode::Char('K').into(), 104),
        (KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT), 102),
        (KeyCode::Down.into(), 103),
        (KeyCode::Char('K').into(), 102),
        (KeyCode::Char('K').into(), 100),
        (KeyEvent::new(KeyCode::Char('k'), KeyModifiers::SHIFT), 100),
    ] {
        view.handle_key_event(key);
        assert_eq!(selected(&view), ThreadId::from_u128(expected));
    }
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_key_event(KeyCode::Char('J').into());
    assert!(screen(&view, /*width*/ 80, /*height*/ 18).contains("Search › J"));
    view.handle_key_event(KeyCode::Esc.into());
    view.handle_key_event(KeyCode::Char('r').into());
    view.handle_key_event(KeyCode::F(8).into());
    assert_eq!(selected(&view), ThreadId::from_u128(/*value*/ 100));
}

#[tokio::test]
async fn live_center_metadata_clips_at_grapheme_boundaries() {
    let app = make_test_app().await;
    let mut view = app.agents_overview_view(
        vec![overview_thread(
            ThreadId::new(),
            /*parent_thread_id*/ None,
            "Retained task",
            ThreadStatus::Idle,
        )],
        /*selected_thread_id*/ None,
    );
    let input = format!("{}日本語 e\u{301} 👩\u{200d}💻", "界".repeat(/*n*/ 100_000));
    for (key, label) in [('r', "Rename › "), ('/', "Search › ")] {
        view.handle_key_event(KeyCode::Char(key).into());
        view.handle_paste(input.clone());
        let rendered = screen(&view, /*width*/ 40, /*height*/ 18);
        let prompt = rendered.lines().find(|line| line.contains(label)).unwrap();
        assert!(prompt.contains("e\u{301}"));
        assert!(prompt.ends_with("👩\u{200d}💻"));
        assert_eq!(
            view.cursor_pos(Rect::new(
                /*x*/ 0, /*y*/ 0, /*width*/ 40, /*height*/ 18
            )),
            Some((36, 3))
        );
        if key == 'r' {
            let cursor = view
                .cursor_pos(Rect::new(
                    /*x*/ 0, /*y*/ 0, /*width*/ 24, /*height*/ 18,
                ))
                .unwrap();
            assert!(cursor.0 < 24);
            insta::assert_snapshot!("live_center_narrow_rename", rendered);
        }
        view.handle_key_event(KeyCode::Esc.into());
    }
}

#[tokio::test]
async fn live_center_rename_retains_target_when_status_leaves_filter() -> Result<()> {
    let mut app = make_test_app().await;
    app.chat_widget.toggle_vim_mode_and_notify();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let id = ThreadId::new();
    let other = ThreadId::new();
    let mut threads = vec![
        overview_thread(
            id,
            /*parent_thread_id*/ None,
            "Tar\nget",
            ThreadStatus::Idle,
        ),
        overview_thread(
            other,
            /*parent_thread_id*/ None,
            "Other",
            ThreadStatus::Idle,
        ),
    ];
    for key in [KeyCode::Esc, KeyCode::Enter] {
        threads[0].status = ThreadStatus::Idle;
        let mut view = app.agents_overview_view(threads.clone(), Some(id));
        // Reuse the Ready tab after the first iteration.
        if key == KeyCode::Esc {
            for _ in 0..3 {
                view.handle_key_event(KeyCode::Tab.into());
            }
        }
        view.handle_key_event(KeyCode::Char('r').into());
        assert_eq!(
            view.cursor_style(Rect::default()),
            crossterm::cursor::SetCursorStyle::SteadyBar
        );
        threads[0].status = ThreadStatus::SystemError;
        view = app.agents_overview_view(threads.clone(), Some(id));
        if key == KeyCode::Enter {
            for edit in [
                KeyCode::Esc,
                KeyCode::Char('0'),
                KeyCode::Char('c'),
                KeyCode::Char('w'),
            ] {
                view.handle_key_event(edit.into());
            }
            view.handle_paste("Target".into());
        }
        view.handle_key_event(KeyCode::Char('!').into());
        view.handle_key_event(key.into());
        if key == KeyCode::Esc {
            assert_eq!(
                view.cursor_style(Rect::default()),
                crossterm::cursor::SetCursorStyle::DefaultUserShape
            );
            view.handle_key_event(KeyCode::Esc.into());
        }
        assert_eq!(view.rows[view.selected_index().unwrap()].thread_id, other);
        if key == KeyCode::Enter {
            let rename = rx.try_recv().unwrap();
            // The newline becomes a space, so `cw` changes only the first word.
            assert!(
                matches!(&rename, AppEvent::RenameAgentsOverviewThread { thread_id, name } if *thread_id == id && name == "Target! get")
            );
            app.threads.overview.threads = threads
                .iter()
                .map(|thread| {
                    (
                        ThreadId::from_string(&thread.id).unwrap(),
                        Some(thread.clone()),
                    )
                })
                .collect();
            app.agents_overview.visible_thread_ids = view.thread_ids();
            app.chat_widget.show_bottom_pane_view(Box::new(view));
            let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
            let mut tui = crate::tui::test_support::make_test_tui()?;
            // Synthetic IDs have no rollout: the server rejects the rename.
            Box::pin(app.handle_event(&mut tui, &mut server, rename)).await?;
            let completed = next_rename_result(&mut rx).await;
            app.handle_event(&mut tui, &mut server, completed).await?;
            let mut retry = app.agents_overview_view(threads.clone(), Some(other));
            assert_eq!(retry.rows[retry.selected_index().unwrap()].thread_id, id);
            retry.handle_key_event(KeyCode::Enter.into());
            assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(event, AppEvent::RenameAgentsOverviewThread { thread_id, name } if thread_id == id && name == "Target! get")));
            server.shutdown().await?;
        } else {
            assert!(rx.try_recv().is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn escape_returns_to_a_chat_that_is_still_starting() {
    let mut app = make_test_app().await;
    app.pending_startup_thread_start = true;
    let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    view.handle_key_event(KeyCode::Esc.into());
    assert!(view.is_complete());
}

#[tokio::test]
async fn live_center_navigation_and_complete_hints() {
    let app = make_test_app_with_chat().await;
    let ready = ThreadId::from_u128(/*value*/ 42);
    let needs_you = ThreadId::from_u128(/*value*/ 43);
    let unloaded = ThreadId::from_u128(/*value*/ 44);
    let mut view = app.agents_overview_view(
        vec![
            overview_thread(
                ready,
                /*parent_thread_id*/ None,
                "Ready task",
                ThreadStatus::Idle,
            ),
            overview_thread(
                needs_you,
                /*parent_thread_id*/ None,
                "Needs input",
                ThreadStatus::SystemError,
            ),
            overview_thread(
                unloaded,
                /*parent_thread_id*/ None,
                "Unloaded task",
                ThreadStatus::NotLoaded,
            ),
        ],
        Some(ready),
    );
    let selected = |view: &AgentsOverviewView| view.rows[view.selected_index().unwrap()].thread_id;
    // A narrow filter strip can reach the offscreen status using its chevron.
    let click_filter = |view: &mut AgentsOverviewView, width, label: &str| {
        let frame = screen(view, width, /*height*/ 12);
        let row = frame.lines().nth(1).unwrap();
        let x = row
            .find(label)
            .unwrap_or_else(|| panic!("missing {label} in {row}"));
        view.click_row(ratatui::layout::Position::new(
            row[..x].chars().count() as u16,
            /*y*/ 1,
        ));
    };
    click_filter(&mut view, /*width*/ 23, "›");
    assert_eq!(selected(&view), needs_you);
    click_filter(&mut view, /*width*/ 23, "‹");
    click_filter(&mut view, /*width*/ 100, "Inactive");
    assert_eq!(selected(&view), unloaded);
    click_filter(&mut view, /*width*/ 100, "All");
    view.handle_key_event(KeyCode::Tab.into());
    assert_eq!(selected(&view), needs_you);
    view.handle_key_event(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    view.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
    assert_eq!(selected(&view), unloaded);
    insta::assert_snapshot!(
        "live_center_status_filter",
        screen(&view, /*width*/ 40, /*height*/ 12)
    );
    view.handle_key_event(KeyCode::Tab.into());

    let repeat_help =
        KeyEvent::new_with_kind(KeyCode::Char('?'), KeyModifiers::NONE, KeyEventKind::Repeat);
    screen(&view, /*width*/ 40, /*height*/ 24);
    view.handle_key_event(KeyCode::Char('?').into());
    view.handle_key_event(KeyCode::End.into());
    let first_open_end = screen(&view, /*width*/ 40, /*height*/ 24);
    view.handle_key_event(KeyCode::Home.into());
    view.handle_key_event(repeat_help);
    for (name, width, height) in [
        ("live_center_help_three_columns", 100, 24),
        ("live_center_help_two_columns", 60, 24),
        ("live_center_help_one_column", 40, 34),
        ("live_center_navigation_and_complete_hints", 40, 24),
    ] {
        insta::assert_snapshot!(name, screen(&view, width, height));
    }
    let top = screen(&view, /*width*/ 40, /*height*/ 24);
    assert!(view.scroll_mouse(WHEEL_DOWN));
    assert_ne!(screen(&view, /*width*/ 40, /*height*/ 24), top);
    view.handle_key_event(KeyCode::PageDown.into());
    let bottom = screen(&view, /*width*/ 40, /*height*/ 24);
    assert!(bottom.contains("/         Search") && bottom.contains("⌃g        Group"));
    assert_eq!(first_open_end, bottom);
    assert!(!view.scroll_mouse(WHEEL_DOWN));
    assert!(view.scroll_mouse(MouseEvent {
        kind: ScrollUp,
        ..WHEEL_DOWN
    }));
    assert_ne!(screen(&view, /*width*/ 40, /*height*/ 24), bottom);
    screen(&view, /*width*/ 100, /*height*/ 24);
    assert_eq!(screen(&view, /*width*/ 40, /*height*/ 24), top);
    view.handle_key_event(KeyCode::Esc.into());
    view.handle_key_event(repeat_help);
    assert!(screen(&view, /*width*/ 40, /*height*/ 24).contains("Tasks"));
    assert!(!view.is_complete());
    view.handle_key_event(KeyCode::Esc.into());
    assert!(view.is_complete());
}

#[tokio::test]
async fn live_center_fixed_shortcuts_yield_to_configured_actions() {
    let mut app = make_test_app().await;
    let config: TuiKeymap = toml::from_str("[list]\ncancel = 'q'").unwrap();
    app.keymap = RuntimeKeymap::from_config(&config).unwrap();
    for editor_key in ['/', 'r'] {
        let mut view = app.agents_overview_view(
            vec![overview_thread(
                ThreadId::from_u128(/*value*/ 42),
                /*parent_thread_id*/ None,
                "Task",
                ThreadStatus::Idle,
            )],
            /*selected_thread_id*/ None,
        );
        view.handle_key_event(KeyCode::Char(editor_key).into());
        assert!(
            app.agents_overview
                .view_state
                .lock()
                .unwrap()
                .editing_metadata()
        );
        view.handle_key_event(KeyCode::Char('q').into());
        assert!(
            !app.agents_overview
                .view_state
                .lock()
                .unwrap()
                .editing_metadata()
        );
        assert!(!view.is_complete());
    }
    for (binding, key) in [
        ("tab", KeyEvent::from(KeyCode::Tab)),
        ("?", KeyEvent::from(KeyCode::Char('?'))),
        (
            "shift-?",
            KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT),
        ),
        ("f9", KeyEvent::from(KeyCode::F(9))),
        ("enter", KeyEvent::from(KeyCode::Enter)),
    ] {
        let mut app = make_test_app().await;
        let config: TuiKeymap = toml::from_str(&format!(
            "[list]\ncancel = 'f9'\n[agents]\nresume = '{binding}'"
        ))
        .unwrap();
        app.keymap = RuntimeKeymap::from_config(&config).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.app_event_tx = AppEventSender::new(tx);
        let mut view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
        view.handle_key_event(KeyCode::Esc.into());
        assert!(!view.is_complete());
        if key.code == KeyCode::Char('?') {
            assert!(!screen(&view, /*width*/ 100, /*height*/ 24).contains("? help"));
        }
        if key.code == KeyCode::Enter {
            assert!(!screen(&view, /*width*/ 100, /*height*/ 24).contains("enter open"));
            view.handle_key_event(KeyCode::Char('?').into());
            assert!(!screen(&view, /*width*/ 100, /*height*/ 24).contains("enter open"));
            app.agents_overview
                .view_state
                .lock()
                .unwrap()
                .server_version_notice = Some("Version notice".into());
            assert!(screen(&view, /*width*/ 100, /*height*/ 24).contains("f9 back"));
            view.handle_key_event(KeyCode::Esc.into());
            assert!(screen(&view, /*width*/ 100, /*height*/ 24).contains("Task shortcuts"));
            view.handle_key_event(KeyCode::F(9).into());
            assert!(!screen(&view, /*width*/ 100, /*height*/ 24).contains("Task shortcuts"));
            app.agents_overview
                .view_state
                .lock()
                .unwrap()
                .server_version_notice = None;
            view.handle_key_event(KeyCode::Char('/').into());
            assert!(!screen(&view, /*width*/ 100, /*height*/ 24).contains("enter open"));
            assert_matches!(rx.try_recv(), Ok(AppEvent::SearchAgentsOverview(..)));
        }
        view.handle_key_event(key);
        assert!(!view.is_complete());
        assert!(
            matches!(rx.try_recv(), Ok(AppEvent::OpenResumePicker)),
            "{binding}"
        );
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn live_center_hints_follow_configured_bindings() {
    let mut app = make_test_app_with_chat().await;
    let config: TuiKeymap = toml::from_str(
        r#"
[global]
open_external_editor = 'ctrl-g'
focus_pane_right = 'g'
[list]
move_up = 'k'
move_down = 'j'
page_up = []
jump_bottom = 'f8'
[agents]
archive = []
rename = 'z r'
toggle_pin = 'z p'
"#,
    )
    .unwrap();
    app.keymap = RuntimeKeymap::for_session(&config, /*workspace*/ true).unwrap();
    let owner = app.selected_backend_id();
    let (server, _commands, _events) = overview_session_stub(owner, ThreadParamsMode::Embedded);
    app.backend_registry.connect(&server);
    app.agents_overview.pins_by_backend = [(owner, OverviewPins::shared(Vec::new()))].into();
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    insta::assert_snapshot!(
        "live_center_custom_footer",
        screen(&view, /*width*/ 100, /*height*/ 12)
    );
    let thread_id = ThreadId::from_u128(/*value*/ 42);
    app.backend_registry.observe(owner, thread_id);
    let mut view = app.agents_overview_view(
        vec![overview_thread(
            thread_id,
            /*parent_thread_id*/ None,
            "Task",
            ThreadStatus::Idle,
        )],
        Some(thread_id),
    );
    view.handle_key_event(KeyCode::Char('?').into());
    insta::assert_snapshot!(
        "live_center_custom_help",
        screen(&view, /*width*/ 100, /*height*/ 24)
    );
    view.rows[0].pin_target = Some(PinTarget::Device);
    let help = screen(&view, /*width*/ 100, /*height*/ 24);
    let pin = help.lines().find(|line| line.contains("Pin/unpin"));
    insta::assert_snapshot!(pin.unwrap().trim(), @"⌃c     Quit              z p        Pin/unpin on this device");
}

#[tokio::test]
async fn live_center_search_row_appears_only_while_editing() {
    let app = make_test_app().await;
    let mut thread = overview_thread(
        ThreadId::from_u128(/*value*/ 0xabcdef),
        /*parent_thread_id*/ None,
        "Task to find",
        ThreadStatus::Idle,
    );
    thread.git_info = Some(codex_app_server_protocol::GitInfo {
        sha: None,
        branch: Some("Fix/Resume".to_string()),
        origin_url: None,
    });
    let mut view = app.agents_overview_view(vec![thread], /*selected_thread_id*/ None);
    let area = Rect::new(
        /*x*/ 0, /*y*/ 0, /*width*/ 88, /*height*/ 16,
    );
    let mut buf = ratatui::buffer::Buffer::empty(area);
    view.render(area, &mut buf);
    let header = &buf.content[3 * 88..4 * 88];
    let text = header
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect::<String>();
    let styles =
        ["Tasks", "Status", "Updated"].map(|label| header[text.find(label).unwrap()].style());
    assert_eq!(styles, [styles[0]; 3]);
    let idle = screen(&view, area.width, area.height);
    for key in [KeyCode::Char('/'), KeyCode::F(3)] {
        view.handle_key_event(key.into());
        view.handle_paste("find".into());
        insta::assert_snapshot!(
            "live_center_search_active",
            screen(&view, area.width, area.height)
        );
        view.handle_key_event(KeyCode::Char('g').into());
        assert!(screen(&view, area.width, area.height).contains("Search › findg"));
        view.handle_key_event(KeyCode::Backspace.into());
        view.handle_key_event(KeyCode::Tab.into());
        let created = screen(&view, area.width, area.height);
        assert!(created.contains("Status  Created"), "{created}");
        assert!(created.contains("Tab sort (Created)"), "{created}");
        view.handle_key_event(KeyCode::BackTab.into());
        assert!(screen(&view, area.width, area.height).contains("Tab sort (Relevance)"));
        view.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
        assert!(screen(&view, area.width, area.height).contains("Tab sort (Updated)"));
        view.handle_key_event(KeyCode::Tab.into());
        view.handle_key_event(KeyCode::Esc.into());
        assert_eq!(screen(&view, area.width, area.height), idle);
    }

    for query in ["FIX/RES", "ABCDEF", "find Task"] {
        view.handle_key_event(KeyCode::Char('/').into());
        view.handle_paste(query.into());
        assert!(screen(&view, area.width, area.height).contains("Task to find"));
        view.handle_key_event(KeyCode::Esc.into());
    }
}

#[tokio::test]
async fn empty_search_moves_archives_below_active_groups_and_opens_them_by_id() -> Result<()> {
    let (mut app, mut rx, _) = make_test_app_with_channels().await;
    let session = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let owner = session.backend_id();
    app.bind_test_backend(owner);
    app.backend_registry.connect(&session);
    let [active, pin] = [ThreadId::new(), ThreadId::new()];
    for (id, name) in [(active, "Active task"), (pin, "Saved task")] {
        app.backend_registry.observe(owner, id);
        app.threads.overview.threads.insert(
            id,
            Some(overview_thread(
                id,
                /*parent_thread_id*/ None,
                name,
                ThreadStatus::NotLoaded,
            )),
        );
    }
    app.agents_overview
        .pins_by_backend
        .insert(owner, OverviewPins::shared(vec![pin]));
    app.threads.overview.unread.insert(pin);
    let rows = |app: &App| {
        app.threads
            .overview
            .threads
            .values()
            .flatten()
            .cloned()
            .collect()
    };
    let mut view = app.agents_overview_view(rows(&app), Some(pin));
    view.handle_key_event(KeyCode::Char('/').into());
    let _ = screen(&view, /*width*/ 88, /*height*/ 20);
    let scan = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::SearchAgentsOverview(id, _) => Some(id),
            _ => None,
        })
        .expect("empty search");
    app.agents_overview.search_id = scan;
    app.track_agents_overview_notification(&ServerNotification::ThreadArchived(
        ThreadArchivedNotification {
            thread_id: pin.to_string(),
        },
    ));
    view = app.agents_overview_view(rows(&app), Some(pin));
    assert!(view.rows[view.selected_index().unwrap()].unread);
    let rendered = screen(&view, /*width*/ 88, /*height*/ 20);
    assert!(painted_row(&rendered, "Active task") < painted_row(&rendered, "Archived"));
    let headings = rendered
        .lines()
        .skip_while(|line| !line.contains("Archived"))
        .take(2)
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(headings, @r"
    Archived
    Pinned  1
    ");
    let enter_hint = rendered
        .lines()
        .flat_map(|line| line.split('·'))
        .map(str::trim)
        .find(|hint| hint.starts_with("enter "))
        .expect("selection hint");
    insta::assert_snapshot!(enter_hint, @"enter open");
    view.handle_key_event(KeyCode::Delete.into());
    assert!(rx.try_recv().is_err());
    view.handle_key_event(KeyCode::Enter.into());
    assert_matches!(rx.try_recv(), Ok(AppEvent::SelectAgentsOverviewThread { thread_id }) if thread_id == pin);
    app.track_agents_overview_notification(&ServerNotification::ThreadDeleted(
        ThreadDeletedNotification {
            thread_id: pin.to_string(),
        },
    ));
    let view = app.agents_overview_view(rows(&app), /*selected_thread_id*/ None);
    assert_eq!(view.thread_ids(), vec![active]);
    session.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn backspace_edits_search_and_rename_without_deleting_tasks() {
    let mut app = make_test_app().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    let mut view = app.agents_overview_view(
        vec![overview_thread(
            ThreadId::new(),
            /*parent_thread_id*/ None,
            "Task",
            ThreadStatus::Idle,
        )],
        /*selected_thread_id*/ None,
    );
    for key in ['/', 'r'] {
        view.handle_key_event(KeyCode::Char(key).into());
        let initial = screen(&view, /*width*/ 88, /*height*/ 16);
        view.handle_paste("!".into());
        view.handle_key_event(KeyCode::Backspace.into());
        assert_eq!(screen(&view, /*width*/ 88, /*height*/ 16), initial);
        if key == '/' {
            // Initial empty query, edit, then back to the empty query.
            for _ in 0..3 {
                assert_matches!(rx.try_recv(), Ok(AppEvent::SearchAgentsOverview(..)));
            }
        }
        assert!(rx.try_recv().is_err());
        view.handle_key_event(KeyCode::Esc.into());
    }
}

#[tokio::test]
async fn overview_clears_voice_badge_after_async_close() -> Result<()> {
    let (mut app, mut events, _) = crate::app::tests::make_test_app_with_channels().await;
    let owner = ThreadId::new();
    crate::chatwidget::activate_voice_for_thread(&mut app.chat_widget, owner);
    app.chat_widget.park_voice();
    let (visible, _, _, _) = crate::chatwidget::tests::make_chatwidget_manual_with_sender().await;
    app.background_voice = Some(std::mem::replace(&mut app.chat_widget, visible).into());
    app.bind_task_root(owner);
    let thread = overview_thread(
        owner,
        /*parent_thread_id*/ None,
        "Voice owner",
        ThreadStatus::Idle,
    );
    app.threads
        .overview
        .threads
        .insert(owner, Some(thread.clone()));
    let view = app.agents_overview_view(vec![thread], Some(owner));
    app.agents_overview.visible_thread_ids = view.thread_ids();
    app.chat_widget.show_bottom_pane_view(Box::new(view));
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("  voice"));
    let mut server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.deliver_background_voice_notification(
        owner,
        &ServerNotification::ThreadRealtimeClosed(
            codex_app_server_protocol::ThreadRealtimeClosedNotification {
                thread_id: owner.to_string(),
                reason: Some("requested".into()),
            },
        ),
    );
    while let Ok(event) = events.try_recv() {
        Box::pin(app.handle_event(&mut tui, &mut server, event)).await?;
    }
    assert!(!render_bottom_popup(&app.chat_widget, /*width*/ 100).contains("  voice"));
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn live_center_show_more_navigation_search_and_loading() {
    let mut app = make_test_app_with_chat().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.app_event_tx = AppEventSender::new(tx);
    app.agents_overview.view_state.lock().unwrap().has_more = true;
    let thread = overview_thread(
        ThreadId::new(),
        /*parent_thread_id*/ None,
        "Recent task",
        ThreadStatus::NotLoaded,
    );
    let mut view = app.agents_overview_view(vec![thread.clone()], /*selected_thread_id*/ None);
    view.handle_key_event(KeyCode::Char('J').into());
    let mut view = app.agents_overview_view(vec![thread], /*selected_thread_id*/ None);
    insta::assert_snapshot!(
        "live_center_show_more",
        screen(&view, /*width*/ 80, /*height*/ 12)
    );
    view.handle_key_event(KeyCode::Char('K').into());
    assert_eq!(view.selected_index(), Some(0));
    view.handle_key_event(KeyCode::Down.into());
    view.handle_key_event(KeyCode::Enter.into());
    view.handle_key_event(KeyCode::Enter.into());
    assert_matches!(rx.try_recv(), Ok(AppEvent::ShowMoreAgentsOverview));
    assert!(rx.try_recv().is_err());
    assert!(screen(&view, /*width*/ 80, /*height*/ 12).contains("Loading more"));
    {
        let mut state = app.agents_overview.view_state.lock().unwrap();
        state.loading = false;
        state.has_more = false;
        state.refresh_failed = true;
    }
    view.handle_key_event(KeyCode::Char('/').into());
    view.handle_paste("Older task".into());
    let id = assert_matches!(rx.try_recv(), Ok(AppEvent::SearchAgentsOverview(id, _)) => id);
    insta::assert_snapshot!(screen(&view, /*width*/ 80, /*height*/ 12).lines().nth(6).unwrap(), @"  ›   Searching history…");
    let backend_id = crate::backend_id::BackendId::new();
    app.apply_agents_overview_search_page(
        id,
        backend_id,
        Vec::new(),
        Default::default(),
        /*ok*/ false,
    );
    insta::assert_snapshot!(
        "live_center_show_more_search_retry",
        screen(&view, /*width*/ 80, /*height*/ 12)
    );
    let rendered = screen(&view, /*width*/ 80, /*height*/ 12);
    let retry = painted_row(&rendered, "Show more (retry)");
    view.click_row(ratatui::layout::Position::new(/*x*/ 6, retry));
    let id = assert_matches!(rx.try_recv(), Ok(AppEvent::SearchAgentsOverview(id, _)) => id);
    app.apply_agents_overview_search_page(
        id,
        backend_id,
        Vec::new(),
        Default::default(),
        /*ok*/ true,
    );
    insta::assert_snapshot!(screen(&view, /*width*/ 80, /*height*/ 12).lines().nth(6).unwrap(), @"  ›   Show more matches");
}

#[tokio::test]
async fn workspace_navigation_preserves_the_draft_and_reading_position() -> Result<()> {
    use crate::app::owned_transcript::tests::attach_thread;
    use crate::app::owned_transcript::tests::buffer_text;

    let (mut app, mut events, _ops) = make_test_app_with_channels().await;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    app.local_settings.tui.animations = false;
    app.local_settings.tui.close_command_center_on_chat_switch = true;
    let wide = Size::new(/*width*/ 90, /*height*/ 14);
    let mut tui = crate::tui::test_support::make_test_tui_with_size(wide)?;
    tui.set_owned_screen(/*owned*/ true)?;
    app.config.features.enable(Feature::TuiWorkspace)?;
    app.keymap =
        RuntimeKeymap::for_session(&app.local_settings.tui.keymap, /*workspace*/ true).unwrap();
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
    let id = ThreadId::from_u128(/*value*/ 12);
    app.bind_test_backend(server.backend_id());
    app.backend_registry.connect(&server);
    assert!(app.backend_registry.observe(server.backend_id(), id));
    attach_thread(&mut app, id);
    let mut title = "Investigate retry";
    let mut task = overview_thread(
        id,
        /*parent_thread_id*/ None,
        title,
        ThreadStatus::Idle,
    );
    task.git_info = Some(codex_app_server_protocol::GitInfo {
        branch: Some("retry-fix".into()),
        sha: None,
        origin_url: None,
    });
    task.updated_at = 4_000_000_000;
    app.agents_overview.initialized.insert(server.backend_id());
    app.threads.overview.threads.insert(id, Some(task));
    app.agents_overview
        .pins_by_backend
        .insert(server.backend_id(), OverviewPins::shared(vec![id]));
    let rows = (0..40)
        .map(|i| format!("Response row {i}").into())
        .collect();
    app.transcript_cells
        .push(Arc::new(history_cell::PlainHistoryCell::new(rows)));
    let paste = TuiEvent::Paste("Keep this draft".into());
    crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, paste)).await?;

    app.render_chat_widget_frame(&mut tui, wide)?;
    app.scroll_transcript(/*rows*/ -10);
    app.render_chat_widget_frame(&mut tui, wide)?;
    let before = buffer_text(tui.terminal.previous_buffer());
    let first = before.lines().next().unwrap().trim();
    assert!(first.starts_with("Response row"));
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Keep this draft"
    );

    let narrow = Size::new(50, 14);
    let mut screens = Vec::new();
    let mut wide_styles = Vec::new();
    for (label, size, center_focused) in [
        ("Wide Command Center", wide, true),
        ("Wide conversation", wide, false),
        ("Narrow conversation", narrow, false),
        ("Narrow Command Center", narrow, true),
        ("Restored dock", wide, true),
    ] {
        tui.terminal.resize(size)?;
        if center_focused && !app.workspace_center_owns_input() {
            let prefix = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
            for key in [prefix, KeyCode::Char('a').into()] {
                let event = TuiEvent::Key(key);
                crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
            }
        } else if !center_focused && app.workspace_center_owns_input() {
            let click = crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: wide.width - 1,
                row: 0,
                modifiers: KeyModifiers::NONE,
            };
            crate::boxed_future!(app.handle_tui_event(
                &mut tui,
                &mut server,
                TuiEvent::Mouse(click)
            ))
            .await?;
        }
        if size == wide && !center_focused {
            title = "Investigate retry again";
            let renamed = ServerNotification::ThreadNameUpdated(ThreadNameUpdatedNotification {
                thread_id: id.to_string(),
                thread_name: Some(title.into()),
            });
            app.handle_app_server_event(
                &server,
                AppServerEvent::ServerNotification(Box::new(renamed)),
            )
            .await;
        }
        tui.screen_size_for_event(&TuiEvent::Resize(size))?;
        crate::terminal_palette::with_test_default_colors(
            crate::terminal_probe::DefaultColors {
                fg: (230, 230, 230),
                bg: (20, 20, 20),
            },
            || app.render_chat_widget_frame(&mut tui, size),
        )?;
        let buffer = tui.terminal.previous_buffer();
        let screen = buffer_text(buffer);
        assert_eq!(app.workspace_center_owns_input(), center_focused, "{label}");
        let visible = (size == wide || center_focused).then_some(server.backend_id().thread(id));
        let rows = app.agents_overview.view().rendered_threads.clone();
        assert_eq!(rows, visible.as_slice(), "{label}");
        if size == wide && wide_styles.len() < 2 {
            wide_styles.push([title, "All 1", "Keep this draft"].map(|text| {
                let (row, prefix) = screen
                    .lines()
                    .enumerate()
                    .find_map(|(row, line)| Some((row, line.split_once(text)?.0)))
                    .expect("visible task, filter and draft");
                buffer[(prefix.chars().count() as u16, row as u16)].style()
            }));
        }
        if label == "Wide conversation" {
            let center_footer = screen.lines().last().unwrap().split_once('│').unwrap().0;
            insta::assert_snapshot!(center_footer.trim(), @"⌃x a focus Command Center");
        }
        if matches!(label, "Wide Command Center" | "Narrow Command Center") {
            let screen = normalize_agent_center_snapshot(screen);
            screens.push(format!("{label}\n{screen}"));
        }
    }
    app.paint_docked_task_opening(&mut tui, id)?;
    let frame = buffer_text(tui.terminal.previous_buffer());
    let status = frame
        .lines()
        .find(|line| line.contains("retry-fix"))
        .and_then(|line| line.split_once('│'))
        .expect("docked task status")
        .0;
    insta::assert_snapshot!(status.trim(), @"◌ Opening… · retry-fix");
    app.finish_docked_task_opening(&tui, id);
    let (previous, primary) = (app.task_root, ThreadId::new());
    let key = app.bind_task_root(primary);
    let _outcome = app.threads.overview.start_archive(key, [primary].into());
    app.repaint_agents_overview();
    app.keymap.app.select_transcript = vec![crate::key_hint::plain(KeyCode::F(12))];
    Box::pin(app.handle_workspace_key(&mut tui, &mut server, KeyCode::F(12).into())).await;
    assert!(app.workspace_center_owns_input());
    app.threads.overview.pending_archives.remove(&key);
    app.task_root = previous;
    app.repaint_agents_overview();

    let [center, conversation] = wide_styles.as_slice() else {
        panic!("expected both wide focus states");
    };
    for (center_style, conversation_style) in center.iter().zip(conversation) {
        assert_ne!(center_style, conversation_style);
    }
    assert_ne!(center[2].fg, conversation[2].fg);
    assert_ne!(center[2].bg, conversation[2].bg);

    let previous_mode = app.agents_overview.view().vim_enabled;
    app.chat_widget.toggle_vim_mode_and_notify();

    crate::boxed_future!(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Tab.into())
    ))
    .await?;
    app.render_chat_widget_frame(&mut tui, wide)?;
    assert!(buffer_text(tui.terminal.previous_buffer()).contains("No matching tasks"));
    assert_eq!(app.agents_overview.view().vim_enabled, !previous_mode);
    app.chat_widget.toggle_vim_mode_and_notify();
    insta::assert_snapshot!("workspace_responsive_focus", screens.join("\n\n"));
    crate::boxed_future!(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Paste("ignored".into())
    ))
    .await?;
    for key in [KeyCode::BackTab, KeyCode::Enter] {
        crate::boxed_future!(app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(key.into())
        ))
        .await?;
    }
    let selected = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| {
            matches!(event, AppEvent::SelectAgentsOverviewThread { thread_id } if *thread_id == id)
        })
        .expect("Enter selects the displayed task");
    crate::boxed_future!(app.handle_event(&mut tui, &mut server, selected)).await?;
    let bottom = app.render_chat_widget_frame(&mut tui, wide)?;
    let screen = buffer_text(tui.terminal.previous_buffer());
    assert!(screen.contains(title));
    assert!(screen.lines().next().unwrap().ends_with(first));
    assert!(bottom.contains(tui.terminal.last_known_cursor_pos));
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Keep this draft"
    );

    crate::boxed_future!(app.handle_event(&mut tui, &mut server, AppEvent::OpenAgentsOverview))
        .await?;
    app.sidebar_mut().show(
        crate::app::sidebar::SidebarContent::Chooser,
        crate::app::sidebar::PaneFocus::Sidebar,
    );
    let three_panes = Size::new(185, 18);
    let combined = crate::app::test_support::side_frame(&mut app, &mut tui, three_panes)?;
    let center = app.conversation_frame.command_center.unwrap();
    let side = app.conversation_frame.panel_area().unwrap();
    let middle = app.conversation_area(Rect::new(0, 0, 185, 18));
    assert!(center.right() <= middle.x && middle.right() <= side.x && !middle.is_empty());
    let labels = ["Command Center", "Keep this draft", "Open in sidebar"].map(|label| {
        combined
            .lines()
            .find_map(|line| line.find(label))
            .map(|_| label)
    });
    insta::assert_snapshot!(format!("{labels:?}"),@"[Some(\"Command Center\"), Some(\"Keep this draft\"), Some(\"Open in sidebar\")]");
    let divider = app
        .conversation_frame
        .divider_area()
        .expect("right divider");
    let mouse = |kind, column| {
        TuiEvent::Mouse(crossterm::event::MouseEvent {
            kind,
            column,
            row: divider.y,
            modifiers: KeyModifiers::NONE,
        })
    };
    use crossterm::event::MouseButton::Left;
    use crossterm::event::MouseEventKind::Down;
    use crossterm::event::MouseEventKind::Drag;
    use crossterm::event::MouseEventKind::Moved;
    use crossterm::event::MouseEventKind::Up;
    let mut pointers = Vec::new();
    for column in [
        divider.x,
        center.right(),
        center.right() + 1,
        center.right() + 2,
    ] {
        crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, mouse(Moved, column)))
            .await?;
        pointers.push(tui.link_hover.shape);
    }
    // Grab the padding cell. The divider should keep its one-column offset.
    let gutter = center.right() + 1;
    for event in [
        mouse(Down(Left), gutter),
        mouse(Drag(Left), gutter + 5),
        TuiEvent::FocusGained,
    ] {
        crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    crate::app::test_support::side_frame(&mut app, &mut tui, three_panes)?;
    let preview = app.conversation_frame.command_center.unwrap().right();
    assert_eq!(preview, center.right() + 5);
    let accent = tui.terminal.previous_buffer()[(preview, 4)]
        .style()
        .add_modifier
        .contains(ratatui::style::Modifier::BOLD);
    crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, mouse(Up(Left), gutter + 8)))
        .await?;
    crate::app::test_support::side_frame(&mut app, &mut tui, three_panes)?;
    let released = app.conversation_frame.command_center.unwrap().right();
    assert_eq!(released, center.right() + 8);
    // Focus loss can replace a release. Continue to route the focus event.
    for event in [
        mouse(Down(Left), released),
        mouse(Drag(Left), center.right()),
        TuiEvent::FocusLost,
        TuiEvent::FocusGained,
    ] {
        crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    crate::app::test_support::side_frame(&mut app, &mut tui, three_panes)?;
    let interrupted = app.conversation_frame.command_center.unwrap().right();
    assert_eq!(interrupted, center.right());
    insta::assert_snapshot!(format!("preview {preview}, highlighted {accent}, release {released}, focus loss {interrupted}"), @"preview 41, highlighted true, release 44, focus loss 36");
    // Reserve the simulated three-pane size for the sidebar press, after the preview draws.
    tui.screen_size_for_event(&TuiEvent::Resize(three_panes))?;
    crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, mouse(Down(Left), divider.x)))
        .await?;
    crate::boxed_future!(app.handle_tui_event(
        &mut tui,
        &mut server,
        mouse(Drag(Left), divider.x - 6)
    ))
    .await?;
    crate::app::test_support::side_frame(&mut app, &mut tui, three_panes)?;
    let preview = app
        .conversation_frame
        .divider_area()
        .expect("right divider");
    assert_eq!(preview.x, divider.x - 6);

    crate::boxed_future!(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Enter.into())
    ))
    .await?;
    let selected = std::iter::from_fn(|| events.try_recv().ok())
        .find(|event| {
            matches!(event, AppEvent::SelectAgentsOverviewThread { thread_id } if *thread_id == id)
        })
        .expect("Enter selects the displayed task with the chooser open");
    crate::boxed_future!(app.handle_event(&mut tui, &mut server, selected)).await?;
    assert_eq!(
        app.panel_focus(),
        Some(crate::app::sidebar::PaneFocus::Main)
    );
    crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Paste("!".into())))
        .await?;
    assert!(app.chat_widget.composer_text_with_pending().contains('!'));
    crate::boxed_future!(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Backspace.into()),
    ))
    .await?;

    app.open_agents_overview(&server);
    app.sidebar_mut().hide();
    crate::app::test_support::side_frame(&mut app, &mut tui, three_panes)?;
    let resized = center.right() + 4;
    for event in [
        mouse(Down(Left), center.right()),
        mouse(Drag(Left), resized),
    ] {
        crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
        pointers.push(tui.link_hover.shape);
    }
    insta::assert_snapshot!(format!("{pointers:?}"), @"[Resize, Resize, Resize, Default, Resize, Resize]");
    let release = mouse(crossterm::event::MouseEventKind::Up(Left), resized);
    crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, release)).await?;
    crate::app::test_support::side_frame(&mut app, &mut tui, three_panes)?;
    assert_eq!(
        app.conversation_frame.command_center.unwrap().right(),
        resized
    );
    assert_eq!(tui.link_hover.shape, crate::tui::PointerShape::Resize);
    for event in [mouse(Down(Left), resized), TuiEvent::FocusLost] {
        crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, event)).await?;
    }
    assert_eq!(tui.link_hover.shape, crate::tui::PointerShape::Default);
    crate::boxed_future!(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::Esc.into())
    ))
    .await?;
    tui.screen_size_for_event(&TuiEvent::Resize(wide))?;
    app.render_chat_widget_frame(&mut tui, wide)?;
    let returned = buffer_text(tui.terminal.previous_buffer());
    let (header, body) = returned.split_once('\n').expect("restore header");
    assert_eq!(header.trim(), "‹");
    // The restore header replaces the last visible transcript row, without moving its start.
    let mut original = before.lines().collect::<Vec<_>>();
    let transcript_rows = original
        .iter()
        .take_while(|row| row.starts_with("Response row "))
        .count();
    original.remove(transcript_rows - 1);
    assert_eq!(body, original.join("\n"));

    app.local_settings.tui.keymap = serde_json::from_value(serde_json::json!({
        "global":{"leader":"f12","open_agents":"leader a","focus_main_composer":["leader c", "f10"]},
        "agents":{"toggle_grouping":"f11 g","new_task":"f10"},
    }))?;
    app.keymap =
        RuntimeKeymap::for_session(&app.local_settings.tui.keymap, /*workspace*/ true).unwrap();
    for key in [KeyCode::F(12), KeyCode::Char('a')] {
        crate::boxed_future!(app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(key.into())
        ))
        .await?;
    }
    assert!(app.workspace_center_owns_input());
    let repeat =
        |ch| KeyEvent::new_with_kind(KeyCode::Char(ch), KeyModifiers::NONE, KeyEventKind::Repeat);
    crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(repeat('a'))))
        .await?;
    assert!(
        app.agents_overview
            .view_state
            .lock()
            .unwrap()
            .removal
            .is_none()
    );
    crate::boxed_future!(app.handle_tui_event(
        &mut tui,
        &mut server,
        TuiEvent::Key(KeyCode::F(10).into())
    ))
    .await?;
    assert!(app.workspace_center_owns_input());
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AppEvent::NewAgentsOverviewSession { .. }))
    );
    for key in [KeyCode::F(11), KeyCode::Char('g')] {
        crate::boxed_future!(app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(key.into())
        ))
        .await?;
    }
    assert_eq!(
        app.agents_overview.view_state.lock().unwrap().grouping,
        AgentsOverviewGrouping::Directory,
    );
    for key in [KeyCode::F(12), KeyCode::Char('c')] {
        crate::boxed_future!(app.handle_tui_event(
            &mut tui,
            &mut server,
            TuiEvent::Key(key.into())
        ))
        .await?;
    }
    assert!(!app.workspace_center_owns_input());
    crate::boxed_future!(app.handle_tui_event(&mut tui, &mut server, TuiEvent::Key(repeat('c'))))
        .await?;
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "Keep this draft"
    );
    server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn grouping_header_fits_directory_and_a_custom_chord_in_the_dock() {
    let mut app = make_test_app().await;
    let config = toml::from_str("[agents]\ntoggle_grouping = 'f11 g'").unwrap();
    app.keymap = RuntimeKeymap::from_config(&config).unwrap();
    app.agents_overview.view_state.lock().unwrap().grouping = AgentsOverviewGrouping::Directory;
    let view = app.agents_overview_view(Vec::new(), /*selected_thread_id*/ None);
    let headers = [24, 36, 60].map(|width| {
        let screen = screen(&view, width, /*height*/ 16);
        format!("{width} columns: {}", screen.lines().next().unwrap().trim())
    });
    insta::assert_snapshot!(headers.join("\n"), @"
    24 columns: Group: Directory
    36 columns: Command Center  Directory  f11 g
    60 columns: Agent command center  Group: Directory  f11 g
    ");
}

#[tokio::test]
async fn search_sort_tab_respects_configured_list_bindings_and_rename() {
    let mut app = make_test_app().await;
    let id = ThreadId::from_u128(/*value*/ 101);
    let thread = overview_thread(
        id,
        /*parent_thread_id*/ None,
        "Task",
        ThreadStatus::Idle,
    );
    let config: TuiKeymap = toml::from_str(
        "[list]\nmove_down = 'tab'\naccept = 'x'\n[agents]\ntoggle_grouping = 'ctrl-a'",
    )
    .unwrap();
    app.keymap = RuntimeKeymap::from_config(&config).unwrap();
    let mut view = app.agents_overview_view(vec![thread], Some(id));
    view.handle_key_event(KeyCode::Char('/').into());
    let search = screen(&view, /*width*/ 88, /*height*/ 16);
    let group_key = crate::key_hint::ctrl(KeyCode::Char('a')).display_label();
    assert!(
        search.contains(&format!("Group: Project  {group_key}")),
        "{search}"
    );
    assert!(!search.contains("x open"), "{search}");
    view.handle_key_event(KeyCode::Tab.into());
    assert_eq!(
        app.agents_overview
            .view_state
            .lock()
            .unwrap()
            .effective_search_sort(),
        HistorySort::Updated
    );
    assert!(!screen(&view, /*width*/ 88, /*height*/ 16).contains("Tab sort"));
    view.handle_key_event(KeyCode::Esc.into());
    view.handle_key_event(KeyCode::Char('r').into());
    let rename = screen(&view, /*width*/ 88, /*height*/ 16);
    assert!(
        !rename.contains(&format!("Group: Project  {group_key}")),
        "{rename}"
    );
    assert!(!rename.contains("x rename"), "{rename}");
    view.handle_key_event(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(
        app.agents_overview.view_state.lock().unwrap().grouping,
        AgentsOverviewGrouping::Project
    );
    view.handle_key_event(KeyCode::Tab.into());
    assert_eq!(
        app.agents_overview
            .view_state
            .lock()
            .unwrap()
            .effective_search_sort(),
        HistorySort::Updated
    );
}

#[tokio::test]
async fn chord_cancellation_reaches_docked_rename() {
    let mut app = make_test_app().await;
    app.chat_widget.toggle_vim_mode_and_notify();
    let mut view = app.agents_overview_view(
        vec![overview_thread(
            ThreadId::new(),
            /*parent_thread_id*/ None,
            "one two three",
            ThreadStatus::Idle,
        )],
        /*selected_thread_id*/ None,
    );
    for key in [
        KeyCode::Char('r'),
        KeyCode::Esc,
        KeyCode::Char('0'),
        KeyCode::Char('2'),
    ] {
        view.handle_key_event(key.into());
    }
    app.agents_overview.workspace.view = Some(view);
    app.agents_overview.workspace.focus_center();
    app.cancel_focused_vim_count();
    let view = app.agents_overview.workspace.view.as_mut().unwrap();
    for ch in ['d', 'w'] {
        view.handle_key_event(KeyCode::Char(ch).into());
    }
    assert!(screen(view, /*width*/ 88, /*height*/ 16).contains("Rename › two three"));
}
