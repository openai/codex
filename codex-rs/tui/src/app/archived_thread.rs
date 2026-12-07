//! Archive notifications freeze cached threads; external unarchive resumes the displayed thread.
//! Archive metadata is separate from attachment; archived channels only replay cached events.

use super::*;
use crate::chatwidget::ReadOnlyThread;

pub(super) fn read_only_reason(
    error: &color_eyre::Report,
    thread_id: ThreadId,
) -> Option<ReadOnlyThread> {
    if crate::session_start::is_archived_session_error(error, thread_id) {
        Some(ReadOnlyThread::Archived)
    } else if crate::app_server_session::is_active_writer_error(error)
        || crate::app_server_session::model_provider_error(error).is_some()
    {
        Some(ReadOnlyThread::ExternalWriter)
    } else {
        None
    }
}

pub(super) fn navigation_read_only_reason(
    error: &color_eyre::Report,
    thread_id: ThreadId,
    mode: crate::ThreadParamsMode,
) -> Option<ReadOnlyThread> {
    read_only_reason(error, thread_id).filter(|reason| {
        *reason != ReadOnlyThread::Archived || mode == crate::ThreadParamsMode::Cloud
    })
}

pub(super) fn show_read_only_thread(app: &mut App, thread_id: ThreadId, reason: ReadOnlyThread) {
    let channel = app.ensure_thread_channel(thread_id);
    match reason {
        ReadOnlyThread::Archived | ReadOnlyThread::Unarchived => {
            channel.archived = reason == ReadOnlyThread::Archived;
            channel.mark_replay_only();
        }
        ReadOnlyThread::ExternalWriter => channel.mark_external_writer(),
    }
    app.chat_widget.show_read_only_thread(reason);
}

pub(super) fn update_archived_thread(
    app: &mut App,
    thread_id: ThreadId,
    notification: &ServerNotification,
) {
    let Some(channel) = app.threads.thread_event_channels.get_mut(&thread_id) else {
        return;
    };
    match notification {
        ServerNotification::ThreadArchived(_) => {
            channel.archived = true;
            channel.mark_replay_only();
        }
        ServerNotification::ThreadUnarchived(_) if channel.archived => {
            channel.archived = false;
        }
        _ => return,
    }
    let resume = !channel.archived;
    if app.current_displayed_thread_id() == Some(thread_id) {
        show_cached_read_only_thread(app, thread_id);
        if resume {
            app.app_event_tx
                .send(AppEvent::ResumeUnarchivedThread(thread_id));
        }
    }
}

pub(super) async fn resume_displayed_thread(
    app: &mut App,
    tui: &mut tui::Tui,
    app_server: &mut AppServerSession,
    thread_id: ThreadId,
) {
    // Consume the confirmed Cloud transition before the resume. A queued
    // ThreadUnarchived notification must not repeat an ambiguous attempt.
    if app_server.thread_params_mode() == crate::ThreadParamsMode::Cloud
        && app.chat_widget.is_archived_view()
    {
        show_read_only_thread(app, thread_id, ReadOnlyThread::Unarchived);
    }
    if app.primary_thread_id != Some(thread_id) {
        if let Some(channel) = app.threads.thread_event_channels.get_mut(&thread_id) {
            channel.archived = false;
        }
        if let Err(error) = app.select_agent_thread(tui, app_server, thread_id).await {
            app.chat_widget
                .add_error_message(format!("Failed to reopen agent: {error}"));
        }
        return;
    }
    let target = SessionTarget {
        backend_id: app_server.backend_id(),
        path: app
            .primary_session_configured
            .as_ref()
            .and_then(|session| session.rollout_path.clone()),
        thread_id,
        cwd: None,
        history_mode: None,
    };
    if let Ok(AppRunControl::Exit(_)) = app.resume_target_session(tui, app_server, target).await {
        app.app_event_tx.send(AppEvent::Exit(ExitMode::Immediate));
    }
    // A writer conflict does not establish that the thread was unarchived.
    // Keep the archive flag if resume could not replace the archived view.
    if app.current_displayed_thread_id() == Some(thread_id)
        && !app.chat_widget.is_archived_view()
        && let Some(channel) = app.threads.thread_event_channels.get_mut(&thread_id)
    {
        channel.archived = false;
    }
}

pub(super) fn show_cached_read_only_thread(app: &mut App, thread_id: ThreadId) {
    let Some(channel) = app.threads.thread_event_channels.get(&thread_id) else {
        return;
    };
    let reason = if channel.archived {
        ReadOnlyThread::Archived
    } else if channel.attachment() == ThreadEventAttachment::ExternalWriter {
        ReadOnlyThread::ExternalWriter
    } else {
        return;
    };
    app.chat_widget.show_read_only_thread(reason);
}
