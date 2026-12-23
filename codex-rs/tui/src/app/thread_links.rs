//! Follow links to their top-level task, or stop at the task recorded by navigation history.
//! Parent metadata is read without loading threads; only the resolved root is attached as a task.

use super::*;
use codex_app_server_protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;

pub(super) async fn open_thread_link(
    app: &mut App,
    tui: &mut tui::Tui,
    app_server: &mut AppServerSession,
    thread_id: ThreadId,
) -> Result<AppRunControl> {
    open_thread(app, tui, app_server, thread_id, /*recorded_root*/ None).await
}

pub(super) async fn open_thread(
    app: &mut App,
    tui: &mut tui::Tui,
    app_server: &mut AppServerSession,
    thread_id: ThreadId,
    recorded_root: Option<ThreadId>,
) -> Result<AppRunControl> {
    if app.current_displayed_thread_id() == Some(thread_id)
        || app.windows_sandbox_blocks_thread_switch()
        || app.reject_pending_permission_root_switch()
    {
        return Ok(AppRunControl::Continue);
    }
    let mut root = thread_id;
    let mut ancestors = Vec::new();
    let root_session = loop {
        if ancestors.contains(&root) || ancestors.len() >= 64 {
            app.add_agents_overview_error("Invalid linked thread ancestry.".to_string());
            return Ok(AppRunControl::Continue);
        }
        if let Err(error) = app.check_thread_owner(app_server.backend_id().thread(root)) {
            app.add_agents_overview_error(error.to_string());
            return Ok(AppRunControl::Continue);
        }
        if app.threads.overview.blocks_open(&root) {
            return Ok(AppRunControl::Continue);
        }
        ancestors.push(root);
        let thread = match app_server.thread_read(root, /*include_turns*/ false).await {
            Ok(thread) => thread,
            Err(error) => {
                app.add_agents_overview_error(format!(
                    "Linked conversation is unavailable: {error}"
                ));
                return Ok(AppRunControl::Continue);
            }
        };
        if thread.ephemeral {
            app.add_agents_overview_error("This conversation has no saved transcript.".to_string());
            return Ok(AppRunControl::Continue);
        }
        let parent = thread.parent_thread_id.or_else(|| match thread.source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id, ..
            }) => Some(parent_thread_id.to_string()),
            _ => None,
        });
        let Some(parent) = parent.filter(|_| recorded_root != Some(root)) else {
            if recorded_root.is_some_and(|expected| expected != root) {
                app.add_agents_overview_error("Invalid linked thread ancestry.".to_string());
                return Ok(AppRunControl::Continue);
            }
            break SessionTarget {
                backend_id: app_server.backend_id(),
                path: thread.path,
                thread_id: root,
                cwd: Some(thread.cwd.to_path_buf()),
                history_mode: Some(thread.history_mode),
            };
        };
        match ThreadId::from_string(&parent) {
            Ok(parent) => root = parent,
            Err(error) => {
                app.add_agents_overview_error(format!("Invalid linked thread parent: {error}"));
                return Ok(AppRunControl::Continue);
            }
        }
    };
    let child = (thread_id != root).then(|| Arc::new(app_server.backend_id().thread(thread_id)));
    if let Some(child) = &child {
        app.thread_views.linked_child = Arc::downgrade(child);
    }
    if app.root_thread_id() != Some(root) || thread_id == root {
        // Keep the requested child on this stack until its cloud root has attached.
        let control = if thread_id != root
            && app.backend_registry.owner(root) == Some(app_server.backend_id())
            && app_server.thread_params_mode() == crate::app_server_session::ThreadParamsMode::Cloud
            && !app.chat_widget.fork_in_progress
        {
            app.apply_resume_picker_selection(
                tui,
                app_server,
                SessionSelection::Resume(root_session),
            )
            .await?
        } else {
            app.select_agents_overview_thread(tui, app_server, root)
                .await?
        };
        if !matches!(control, AppRunControl::Continue) {
            return Ok(control);
        }
    }
    if thread_id != root && app.root_thread_id() == Some(root) {
        for ancestor in ancestors.into_iter().rev().skip(1) {
            if app.agents().get(&ancestor).is_none()
                && app.view_for_thread(ancestor).is_some_and(|view| {
                    matches!(view.parked, Some(ParkedView::Agent))
                        && view.task_root == app.task_root
                })
            {
                app.upsert_agent_picker_thread(
                    ancestor, /*agent_nickname*/ None, /*agent_role*/ None,
                    /*is_closed*/ false,
                );
            }
            if ancestor != thread_id
                && app.agents().get(&ancestor).is_none()
                && !app
                    .refresh_agent_picker_thread_liveness(app_server, ancestor)
                    .await
            {
                app.add_agents_overview_error(format!("Linked agent {ancestor} is unavailable."));
                return Ok(AppRunControl::Continue);
            }
            if let Err(error) = app
                .attach_live_thread_for_selection(app_server, ancestor)
                .await
            {
                app.add_agents_overview_error(format!("Linked agent is unavailable: {error}"));
                return Ok(AppRunControl::Continue);
            }
        }
        app.select_agent_thread_and_discard_side(tui, app_server, thread_id)
            .await?;
    }
    Ok(AppRunControl::Continue)
}

/// Keep a parent's follow-ups queued while a link passes through it to reach a child.
/// If the child fails to attach, the release reaches the parent while it's still selected.
pub(super) fn defer_parent_input(views: &mut ThreadViews) {
    if let Some(child) = views.linked_child.upgrade()
        && views.current_key() != Some(*child)
    {
        let widget = &mut views.current_mut().chat_widget;
        let release = AppEvent::ResumeQueuedInput(widget.pause_input_for_resume_handoff());
        widget.event_sender().send(release);
    }
}
