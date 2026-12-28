//! Keeps the composer editable while a Cloud backend switch owns navigation.
//!
//! Enter confirms only a draft switching from another backend. The original handoff owns
//! session preparation and adoption, so no competing navigation can install a Cloud stream.

use super::App;
use crate::app_event::AppEvent;
use crate::app_event::ExitMode;
use crate::backend_id::ThreadKey;
use crate::bottom_pane::CancellationEvent;
use crate::bottom_pane::RestrictedInputMode;
use crate::chatwidget::ClipboardPasteContext;
use crate::tui;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use std::future::Future;
use std::ops::ControlFlow;
use tokio_stream::Stream;
use tokio_stream::StreamExt;

#[derive(Clone, Copy)]
pub(crate) enum ClipboardHandoff {
    ContinueEditing,
    SettleBeforeNextView,
}

#[derive(Clone, Copy)]
enum CloudSwitchProgress {
    Connecting(ClipboardHandoff, RestrictedInputMode),
    Failed,
}

/// Process editor and repaint events while a Cloud switch owns navigation.
fn handle_cloud_switch_event(
    app: &mut App,
    tui: &mut tui::Tui,
    event: tui::TuiEvent,
    progress: CloudSwitchProgress,
) -> ControlFlow<()> {
    let screen_size = match tui.screen_size_for_event(&event) {
        Ok(size) => size,
        Err(error) => {
            tracing::warn!(%error, "failed to inspect terminal size during cloud switch");
            return ControlFlow::Continue(());
        }
    };
    let mode = match progress {
        CloudSwitchProgress::Connecting(_, mode) => mode,
        CloudSwitchProgress::Failed => RestrictedInputMode::DraftHandoff,
    };
    // Clipboard text is delivered on Draw after ordinary input invalidation and target checks.
    // A chord prefix isn't an edit. Check the resolved submit before canceling a pending paste.
    let cloud_handoff = mode == RestrictedInputMode::CloudHandoff;
    if !cloud_handoff || !matches!(event, tui::TuiEvent::Key(_)) {
        app.invalidate_right_click_paste(&event);
    }
    app.thread_views
        .current_mut()
        .chat_widget
        .finish_image_paste(&event, app.overlay.is_none());
    if matches!(event, tui::TuiEvent::FocusLost | tui::TuiEvent::Resume) {
        for pane in app.threads.sidebars.values_mut() {
            pane.cancel_hidden_document_primary(/*visible*/ false);
        }
    }
    // Polling retains copy feedback for the ordinary event loop.
    tui.clipboard.poll();
    let event = app.finish_right_click_paste(tui, event);
    if app.pending_right_click_paste.is_some() {
        if matches!(event, tui::TuiEvent::Draw) {
            // A PRIMARY read may be waiting for an earlier copy or publication.
            app.cancel_hidden_sidebar_primary(tui);
            tui.clipboard.advance(tui.frame_requester());
        } else if matches!(event, tui::TuiEvent::Resize(_)) {
            // A size change can consume the worker's completion frame.
            tui.frame_requester().schedule_frame();
        }
    }
    match event {
        tui::TuiEvent::Key(key) => {
            let (mut key, base_command_copy) = app.resolve_key_layout(tui, key);
            if key.kind == KeyEventKind::Press
                && crate::key_hint::ctrl(KeyCode::Char('c')).is_press(key)
            {
                app.pending_right_click_paste = None;
                app.cancel_pending_key_chord();
                if app.chat_widget.cancel_cloud_handoff_input() == CancellationEvent::NotHandled
                    && app.chat_widget.no_modal_or_popup_active()
                {
                    app.app_event_tx
                        .send(AppEvent::Exit(ExitMode::ShutdownFirst));
                    clear_cloud_switch_hint(app);
                    return ControlFlow::Break(());
                }
                show_cloud_switch_hint(app, progress);
                return ControlFlow::Continue(());
            }
            let escape = if app.should_recover_vim_insert_escape(tui, key)
                && !(tui.is_owned_screen()
                    && crate::transcript_view::JumpTarget::from_key(key).is_some())
            {
                key.modifiers.remove(KeyModifiers::ALT);
                Some(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            } else {
                None
            };
            for (key, base_command_copy) in escape
                .into_iter()
                .map(|escape| (escape, crate::text_selection::BaseCommandCopy::Allowed))
                .chain([(key, base_command_copy)])
            {
                if app.chat_widget.cloud_submission_pending()
                    && app.chat_widget.handle_startup_submission_key(key)
                {
                    app.cancel_pending_key_chord();
                } else if let Some(key) =
                    app.route_key_chord_event_with_copy(tui, key, base_command_copy)
                {
                    if cloud_handoff {
                        let event = tui::TuiEvent::Key(key);
                        if app.guard_pending_paste_submission(tui, &event) {
                            continue;
                        }
                        app.invalidate_right_click_paste(&event);
                    }
                    let action = app.chat_widget.handle_restricted_key(key, mode);
                    app.handle_widget_key_action(tui, action);
                }
            }
            show_cloud_switch_hint(app, progress);
        }
        tui::TuiEvent::Paste(text) => {
            app.cancel_pending_key_chord();
            app.chat_widget
                .handle_paste(text.replace("\r\n", "\n").replace('\r', "\n"));
            show_cloud_switch_hint(app, progress);
        }
        tui::TuiEvent::Draw
        | tui::TuiEvent::Resize(_)
        | tui::TuiEvent::Resume
        | tui::TuiEvent::FocusGained => {
            if app
                .chat_widget
                .handle_handoff_paste_tick(tui.frame_requester())
            {
                tui.defer_screen_size(screen_size);
                return ControlFlow::Continue(());
            }
            app.chat_widget.pre_draw_tick();
            draw_cloud_switch(app, tui);
        }
        tui::TuiEvent::FocusLost => {
            app.cancel_pending_key_chord();
            show_cloud_switch_hint(app, progress);
        }
        tui::TuiEvent::Mouse(mouse) => {
            if !app.chat_widget.cloud_submission_pending() {
                app.start_right_click_paste(tui, mouse, ClipboardPasteContext::DraftHandoff);
            }
        }
    }
    ControlFlow::Continue(())
}

fn show_cloud_switch_hint(app: &mut App, progress: CloudSwitchProgress) {
    let (label, action) = match progress {
        CloudSwitchProgress::Connecting(..) if app.chat_widget.cloud_submission_pending() => return,
        CloudSwitchProgress::Connecting(..) if app.chat_widget.fork_in_progress => {
            ("Forking conversation…", "")
        }
        CloudSwitchProgress::Connecting(..) => ("Connecting to Cloud…", ""),
        CloudSwitchProgress::Failed => ("Cloud conversation did not open", "draft kept"),
    };
    app.chat_widget
        .set_footer_hint_override(Some(vec![(label.into(), action.into())]));
}

fn clear_cloud_switch_hint(app: &mut App) {
    app.cancel_pending_key_chord();
    if !app.chat_widget.cloud_submission_pending() {
        app.chat_widget.set_footer_hint_override(/*items*/ None);
    }
}

fn draw_cloud_switch(app: &mut App, tui: &mut tui::Tui) {
    let result = (|| {
        let screen_size = tui.prepare_draw_size()?;
        app.handle_draw_pre_render(tui, screen_size)?;
        app.render_chat_widget_frame(tui, screen_size)
    })();
    if let Err(error) = result {
        tracing::warn!(%error, "failed to render during cloud switch");
    }
}

/// Keep input restricted through the failure frame and any input that arrived during its paint.
pub(super) async fn finish_failed_cloud_switch(
    app: &mut App,
    tui: &mut tui::Tui,
    mut events: impl Stream<Item = tui::TuiEvent> + Unpin,
) -> ControlFlow<()> {
    app.chat_widget.take_cloud_handoff_confirmation();
    let progress = CloudSwitchProgress::Failed;
    show_cloud_switch_hint(app, progress);
    draw_cloud_switch(app, tui);
    drain_cloud_switch_events(app, tui, &mut events, progress).await
}

async fn drain_cloud_switch_events(
    app: &mut App,
    tui: &mut tui::Tui,
    events: &mut (impl Stream<Item = tui::TuiEvent> + Unpin),
    progress: CloudSwitchProgress,
) -> ControlFlow<()> {
    // Settle clipboard jobs that belong to the draft being carried into the next view.
    let settle_clipboard = matches!(
        progress,
        CloudSwitchProgress::Connecting(ClipboardHandoff::SettleBeforeNextView, _)
    );
    if settle_clipboard
        && (app.pending_right_click_paste.is_some()
            || app.chat_widget.handoff_image_deadline().is_some())
    {
        tui.frame_requester().schedule_frame();
    }
    loop {
        let clipboard_deadline = if settle_clipboard {
            app.pending_right_click_paste
                .as_ref()
                .and_then(|pending| tui.clipboard.text_read_deadline(&pending.request))
                .max(app.chat_widget.handoff_image_deadline())
        } else {
            None
        };
        let deadline = app
            .chat_widget
            .composer_paste_deadline()
            .max(clipboard_deadline)
            .map(tokio::time::Instant::from_std)
            .unwrap_or_else(tokio::time::Instant::now);
        let Ok(Some(event)) = tokio::time::timeout_at(deadline, events.next()).await else {
            if clipboard_deadline.is_some() {
                // The terminal stream can end or the deadline can beat its scheduled Draw.
                handle_cloud_switch_event(app, tui, tui::TuiEvent::Draw, progress)?;
                app.pending_right_click_paste = None;
            }
            break;
        };
        handle_cloud_switch_event(app, tui, event, progress)?;
    }
    clear_cloud_switch_hint(app);
    ControlFlow::Continue(())
}

pub(super) async fn wait_for_fork<T, E>(
    app: &mut App,
    tui: &mut tui::Tui,
    request: impl Future<Output = Result<T, E>>,
) -> Option<Result<T, E>> {
    if app.chat_widget.thread_params_mode != crate::ThreadParamsMode::Cloud {
        return Some(request.await);
    }
    let events = tui.event_stream();
    let handoff = ClipboardHandoff::SettleBeforeNextView;
    wait_for_cloud_switch(app, tui, request, events, handoff)
        .await
        .transpose()
}

/// Keep the draft editable while Cloud prepares its destination. Other app actions wait
/// until the handoff completes, so a second navigation cannot replace the pending stream.
/// Returns `Ok(None)` when the user requests exit, dropping the pending operation.
pub(crate) async fn wait_for_cloud_switch<T, E>(
    app: &mut App,
    tui: &mut tui::Tui,
    operation: impl Future<Output = Result<T, E>>,
    events: impl Stream<Item = tui::TuiEvent> + Unpin,
    clipboard_handoff: ClipboardHandoff,
) -> Result<Option<T>, E> {
    // A same-backend Cloud environment change is an edit-only handoff.
    let mode = if app.app_server_target == crate::AppServerTarget::Cloud {
        RestrictedInputMode::DraftHandoff
    } else {
        RestrictedInputMode::CloudHandoff
    };
    let progress = CloudSwitchProgress::Connecting(clipboard_handoff, mode);
    app.cancel_pending_key_chord();
    show_cloud_switch_hint(app, progress);
    draw_cloud_switch(app, tui);
    if app.pending_right_click_paste.is_some() || app.chat_widget.handoff_image_deadline().is_some()
    {
        // A completion frame can arrive between Cloud preparation phases.
        tui.frame_requester().schedule_frame();
    }
    let mut events = events.fuse();
    tokio::pin!(operation);
    let result = loop {
        tokio::select! {
            biased;
            result = &mut operation => break result,
            Some(event) = events.next() => {
                if handle_cloud_switch_event(app, tui, event, progress).is_break() {
                    return Ok(None);
                }
            }
        }
    };
    let input = if result.is_err() {
        finish_failed_cloud_switch(app, tui, events).await
    } else {
        drain_cloud_switch_events(app, tui, &mut events, progress).await
    };
    if input.is_break() {
        return Ok(None);
    }
    result.map(Some)
}

/// Settle input received during attachment, including cancellation, before arming the send.
pub(super) async fn finish_cloud_handoff(app: &mut App, tui: &mut tui::Tui, target: ThreadKey) {
    let mut events = tui.event_stream();
    let progress = CloudSwitchProgress::Connecting(
        ClipboardHandoff::SettleBeforeNextView,
        RestrictedInputMode::CloudHandoff,
    );
    if drain_cloud_switch_events(app, tui, &mut events, progress)
        .await
        .is_continue()
    {
        app.chat_widget.bind_cloud_submission_destination(target);
    }
}
