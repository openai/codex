//! Restore the sidebar after hiding it or closing a tab opened through a link.

use super::sidebar::PaneFocus;
use super::sidebar::SidebarContent;
use super::sidebar::{self};
use super::*;
use crate::sidebar_tab_strip::SidebarTab;

pub(super) enum Link {
    Document(uuid::Uuid),
    Agent(ThreadId),
}

/// A closed sidebar has no focus. It may still have a hidden tab to restore.
/// Agent links share one tab, so retain the reader's identity across replacements.
pub(super) struct LinkOrigin {
    content: Option<SidebarContent>,
    focus: Option<PaneFocus>,
    zoomed_thread: Option<ThreadId>,
    pub(super) agent: Option<ThreadId>,
    reading: Option<Box<crate::transcript_view::TranscriptView>>,
}

impl App {
    pub(super) fn focused_pane(&self) -> PaneFocus {
        if self.sidebar_has_focus() {
            PaneFocus::Sidebar
        } else {
            PaneFocus::Main
        }
    }

    pub(super) fn has_sidebar_link_history(&self) -> bool {
        self.sidebar()
            .is_some_and(|pane| !pane.link_history.is_empty())
    }

    pub(super) async fn follow_sidebar_link(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        link: Link,
    ) -> Result<()> {
        let parent = self.sidebar_parent();
        let pane = self.sidebar();
        let visible = pane.and_then(sidebar::SidebarPane::visible_content);
        let content = visible.or_else(|| pane?.hidden_content());
        let agent = pane.and_then(|pane| pane.agents.detail);
        let origin = LinkOrigin {
            content,
            focus: visible.map(|_| self.focused_pane()),
            zoomed_thread: self.zoomed_thread,
            agent: agent.filter(|id| {
                content == Some(SidebarContent::Subagents)
                    && !matches!(link, Link::Agent(next) if next == *id)
            }),
            reading: None,
        };
        // A manual switch clears history. Only carry the path across a successful link.
        let mut history = std::mem::take(&mut self.sidebar_mut().link_history);
        history.push(origin);
        // The shared agent tab may be behind a document. Save its reading state
        // before selecting another agent can discard the detached view.
        let displaced = if let Link::Agent(next) = link
            && let Some(old) = agent.filter(|id| *id != next)
            && let Some(entry) = history.iter_mut().find(|entry| entry.agent == Some(old))
        {
            let pending = self.sidebar_mut().agents.pending_reading.take();
            entry.reading = pending.or_else(|| {
                self.view_for_thread_mut(old)
                    .map(|view| Box::new(view.take_reading_for_replay()))
            });
            Some((old, entry))
        } else {
            None
        };
        let (destination, result) = match link {
            Link::Document(id) => (
                SidebarContent::Document(id),
                self.activate_sidebar_tab(tui, server, SidebarTab::Document(id))
                    .await,
            ),
            Link::Agent(id) => (
                SidebarContent::Subagents,
                self.open_sidebar_agent(tui, server, id).await,
            ),
        };
        if let Some((old, entry)) = displaced
            && let Some(view) = self.view_for_thread_mut(old)
            && let Some(reading) = entry.reading.take()
        {
            // The original view survived. Let it continue to own its reading state.
            view.transcript_view = *reading;
        }
        if let Some(pane) = self.threads.sidebars.get_mut(&parent) {
            if result.is_ok()
                && pane.visible_content() == Some(destination)
                && (visible != Some(destination) || pane.agents.detail != agent)
            {
                // Following A → B → A must not leave a second return point for A.
                history.retain(|entry| {
                    if let Some(agent) = entry.agent {
                        return !matches!(link, Link::Agent(id) if id == agent);
                    }
                    entry.focus.is_none()
                        || entry.content.is_some_and(|content| {
                            content != destination && pane.has_content(content)
                        })
                });
            } else if let Some(entry) = history.pop()
                && entry.reading.is_some()
            {
                pane.agents.pending_reading = entry.reading;
            }
            pane.link_history = history;
        }
        result
    }

    pub(super) async fn return_from_sidebar_link(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        closing_focus: PaneFocus,
    ) -> Result<bool> {
        while let Some(origin) = self.sidebar_mut().link_history.pop() {
            let parent = self.sidebar_parent();
            if let Some(agent) = origin.agent {
                if !parent.is_some_and(|root| self.is_confirmed_sidebar_agent(root, agent)) {
                    continue;
                }
                let pane = self.sidebar_mut();
                pane.agents.detail = Some(agent);
                pane.agents.pending_reading = origin.reading;
                pane.restore_content(SidebarContent::Subagents, PaneFocus::Main);
            }
            let pane = self.sidebar_mut();
            let content = origin.content.filter(|content| pane.has_content(*content));
            let Some(focus) = origin.focus else {
                pane.dismiss(content);
                self.zoomed_thread = None;
                return Ok(true);
            };
            // Skip tabs closed in the background. A click from the composer keeps focus there.
            let Some(content) = content else { continue };
            let focus = match focus {
                PaneFocus::Main => PaneFocus::Main,
                PaneFocus::Sidebar => closing_focus,
            };
            pane.restore_content(content, focus);
            if content == SidebarContent::Chooser
                && let Some(parent) = parent
            {
                self.refresh_sidebar_files(server, parent).await;
            }
            if let (Some(parent), Some(agent)) = (parent, origin.agent)
                && (focus == PaneFocus::Sidebar || self.view_for_thread(agent).is_none())
            {
                self.open_sidebar_agent(tui, server, agent).await?;
                if self.current_displayed_thread_id() != Some(agent) {
                    continue;
                }
                if focus == PaneFocus::Main {
                    self.app_event_tx
                        .send(AppEvent::FocusParentAfterAgentReplay { parent, agent });
                }
            } else if let SidebarContent::Chat(id) = content
                && focus == PaneFocus::Sidebar
            {
                self.activate_sidebar_tab(tui, server, SidebarTab::Chat(id))
                    .await?;
            }
            self.zoomed_thread = origin.zoomed_thread.filter(|_| origin.focus == Some(focus));
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn sidebar_is_hidden(&self) -> bool {
        self.sidebar()
            .and_then(sidebar::SidebarPane::hidden_content)
            .is_some()
    }

    /// Hide the sidebar while returning input to its parent conversation.
    pub(super) async fn hide_sidebar(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
    ) -> Result<()> {
        if self.panel_focus().is_none() && self.sidebar_has_focus() {
            let previous = self.current_displayed_thread_id();
            let result = self.hide_focused_side_pane(tui, app_server).await;
            if self.current_displayed_thread_id() != previous {
                self.zoomed_thread = None;
            }
            return result;
        }
        if self
            .sidebar()
            .and_then(sidebar::SidebarPane::visible_content)
            .is_some()
        {
            self.zoomed_thread = None;
            if self.panel_focus() == Some(PaneFocus::Sidebar) {
                self.focus_current_parent_view(tui);
            }
            self.sidebar_mut().hide();
            tui.frame_requester().schedule_frame();
        }
        Ok(())
    }

    pub(super) async fn restore_sidebar(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
    ) -> Result<()> {
        let content = self
            .sidebar()
            .and_then(|pane| pane.hidden_content().or_else(|| pane.visible_content()));
        let tab = content.and_then(SidebarContent::tab);
        if let Some(tab) = tab.filter(|tab| {
            self.sidebar()
                .is_some_and(|pane| pane.chat_tabs().ids.contains(tab))
        }) {
            if tab == SidebarTab::Subagents
                && self
                    .sidebar()
                    .is_some_and(|pane| pane.agents.detail.is_none())
            {
                self.sidebar_mut()
                    .show(SidebarContent::Subagents, PaneFocus::Sidebar);
                tui.frame_requester().schedule_frame();
                return Ok(());
            }
            let hidden = self.sidebar_is_hidden();
            let agent = (tab == SidebarTab::Subagents)
                .then(|| self.sidebar().and_then(|pane| pane.agents.detail))
                .flatten();
            let result = self.activate_sidebar_tab(tui, server, tab).await;
            if let Some(agent) = agent
                && self.current_displayed_thread_id() != Some(agent)
            {
                let pane = self.sidebar_mut();
                pane.show(SidebarContent::Subagents, PaneFocus::Main);
                if hidden {
                    pane.hide();
                }
                return result;
            }
            result?;
            if self.sidebar_has_focus() {
                self.zoomed_thread = None;
                tui.frame_requester().schedule_frame();
            }
            return Ok(());
        }
        self.open_sidebar_tabs(tui, server).await
    }
}
