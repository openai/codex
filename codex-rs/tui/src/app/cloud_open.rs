//! A read-only transcript while Command Center prepares a Cloud conversation.
//! Back can discard preparation until the scoped Cloud stream starts committing.

use super::App;
use crate::key_hint::KeyBindingListExt;
use crate::keymap::PagerKeymap;
use crate::legacy_core::config::Config;
use crate::pager_overlay::TranscriptOverlay;
use crate::resume_picker::SessionTarget;
use crate::thread_transcript::RawReasoningVisibility;
use crate::thread_transcript::thread_items_to_transcript_cells;
use crate::tui::Tui;
use crate::tui::TuiEvent;
use codex_app_server_protocol::ThreadItem;
use color_eyre::Result;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use ratatui::style::Stylize;
use ratatui::text::Line;
use std::future::Future;
use std::sync::Arc;
use tokio_stream::Stream;
use tokio_stream::StreamExt;

#[derive(Debug, thiserror::Error)]
#[error("Returned to Command Center")]
pub(super) struct Canceled;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Phase {
    Preparing,
    Committing,
    Canceled,
}

pub(super) struct CloudOpen {
    target: SessionTarget,
    pub(super) preview: Option<crate::reactive::Resource<Vec<ThreadItem>>>,
    items: Option<Arc<Vec<ThreadItem>>>,
    reader: TranscriptOverlay,
    chords: crate::keymap::KeyChordMatcher,
    title: String,
    phase: Phase,
}

pub(super) fn preview_reader<'a>(
    rows: &'a mut super::cloud_rows::CloudRows,
    views: &super::thread_views::ThreadViews,
    config: &Config,
    pager: &PagerKeymap,
) -> Option<&'a mut TranscriptOverlay> {
    let view = views.current();
    if !view.chat_widget.cloud_connection_pending() || !view.transcript_cells.is_empty() {
        return None;
    }
    let opening = rows.preview(views.current_key()?)?;
    opening.update_history(opening.preview.as_ref()?.snapshot(), config, pager);
    (!opening.reader.dot_cells().is_empty()).then_some(&mut opening.reader)
}

impl CloudOpen {
    fn update_history(
        &mut self,
        snapshot: Option<Arc<Vec<ThreadItem>>>,
        config: &Config,
        pager: &PagerKeymap,
    ) {
        match (&self.items, &snapshot) {
            (None, None) => return,
            (Some(old), Some(new)) if Arc::ptr_eq(old, new) || old == new => {
                self.items = snapshot;
                return;
            }
            _ => {}
        }

        let cells = snapshot.as_ref().map_or_else(Vec::new, |items| {
            thread_items_to_transcript_cells(
                Some(self.target.thread_id),
                self.target.cwd.as_deref().unwrap_or(config.cwd.as_path()),
                items.iter().map(|item| item.payload.clone()),
                if config.show_raw_agent_reasoning {
                    RawReasoningVisibility::Visible
                } else {
                    RawReasoningVisibility::Hidden
                },
                Some(config),
            )
        });
        // A scrolled reader can pin its own copy. Discard it on revocation.
        self.reader = TranscriptOverlay::new(cells, pager.clone());
        self.items = snapshot;
        self.set_phase(self.phase);
    }

    pub(super) fn set_phase(&mut self, phase: Phase) {
        self.phase = phase;
        // An unnamed task's display title can be the first message.
        let title = match self.items {
            Some(_) => self.title.as_str(),
            None => "Cloud thread",
        };
        let footer = match phase {
            Phase::Preparing => format!("Esc back · Opening {title}…"),
            Phase::Committing => format!("Connecting to {title}…"),
            Phase::Canceled => return,
        };
        self.reader.browsing_footer = Some(Line::from(footer).dim());
    }
}

impl App {
    pub(super) fn finish_cloud_open(&mut self, tui: &mut Tui) {
        if let Some(opening) = self.agents_overview.cloud_open.take() {
            if opening.phase != Phase::Canceled {
                // Even an already attached blank task can restore a writable draft.
                self.finish_thread_input_drain(tui, super::ThreadTransition::DiscardTypeahead);
            }
            tui.frame_requester().schedule_frame();
        }
    }

    pub(super) fn cloud_reader(
        &self,
        tui: &Tui,
        target: SessionTarget,
        title: String,
    ) -> Box<CloudOpen> {
        let preview = self.cloud_open_preview(&target, tui.frame_requester());
        let reader = TranscriptOverlay::new(Vec::new(), self.keymap.pager.clone());
        let mut opening = Box::new(CloudOpen {
            target,
            preview,
            title,
            reader,
            chords: Default::default(),
            items: None,
            phase: Phase::Preparing,
        });
        opening.set_phase(Phase::Preparing);
        opening
    }

    pub(super) fn begin_cloud_open(
        &mut self,
        tui: &mut Tui,
        target: SessionTarget,
        title: String,
    ) -> Result<()> {
        // Enter can precede the draw for a newly highlighted row.
        self.bind_cloud_preview(target.thread_id, tui.frame_requester());
        let key = target.backend_id.thread(target.thread_id);
        let parked = self.threads.parked_stores.contains_key(&key);
        let opening = self.cloud_reader(tui, target, title);
        self.agents_overview.cloud_open = Some(opening);
        // Leave Command Center visible during parked-root preflight. The first
        // serviced wait draws the appropriate preparing or committing footer.
        if parked {
            return Ok(());
        }
        let result = self.handle_cloud_open_event(tui, TuiEvent::Draw);
        if result.is_err() {
            self.agents_overview.cloud_open = None;
        }
        result
    }

    fn handle_cloud_open_event(&mut self, tui: &mut Tui, mut event: TuiEvent) -> Result<()> {
        if let TuiEvent::Key(key) = &event
            && key.kind == KeyEventKind::Release
            && self.chat_widget.consume_view_transition_key_event(*key)
        {
            return Ok(());
        }
        let Some(opening) = self.agents_overview.cloud_open.as_mut() else {
            return Ok(());
        };
        let snapshot = self
            .backend_registry
            .request_handle(opening.target.backend_id)
            .filter(|handle| matches!(handle, codex_app_server_client::AppServerRequestHandle::Cloud(handle) if handle.model_catalog_is_current()))
            .and_then(|_| opening.preview.as_ref()?.snapshot());
        if opening.phase == Phase::Canceled {
            return Err(Canceled.into());
        }
        if let TuiEvent::Key(key) = &mut event {
            use crate::keymap::KeyChordMatch;
            use crate::keymap::KeymapContext;
            use crate::keymap::KeymapContextSet;
            let contexts = KeymapContextSet::new(KeymapContext::Global).with(KeymapContext::Pager);
            *key = self
                .keymap
                .resolve_layout(*key, &opening.chords, || contexts);
            if key.code != KeyCode::Esc && !crate::key_hint::ctrl(KeyCode::Char('c')).is_press(*key)
            {
                match opening.chords.advance(*key, &self.keymap.chords, contexts) {
                    KeyChordMatch::Completed(dispatch) => *key = dispatch,
                    KeyChordMatch::PassThrough => {}
                    KeyChordMatch::Pending(_)
                    | KeyChordMatch::Cancelled
                    | KeyChordMatch::Ignored => return Ok(()),
                }
            }
        }
        let exit = matches!(event, TuiEvent::Key(key) if crate::key_hint::ctrl(KeyCode::Char('c')).is_press(key));
        if exit {
            self.app_event_tx.send(crate::app_event::AppEvent::Exit(
                crate::app_event::ExitMode::ShutdownFirst,
            ));
        }
        if exit
            || matches!(event, TuiEvent::Key(key) if key.kind == KeyEventKind::Press
            && (key.code == KeyCode::Esc || self.keymap.app.open_agents.is_pressed(key)))
        {
            if opening.phase != Phase::Committing {
                opening.phase = Phase::Canceled;
                return Err(Canceled.into());
            }
            return Ok(());
        }
        opening.update_history(snapshot, &self.config, &self.keymap.pager);
        if tui.is_owned_screen() {
            let view = self.thread_views.current();
            opening.reader.set_presentation(
                view.transcript_view.is_detailed(),
                view.chat_widget.history_render_mode(),
            );
            let collapse = self.local_settings.tui.collapse_turn_details;
            opening.reader.sync_cloud_preview(collapse);
        }
        tui.screen_size_for_event(&event)?;
        // Feed only reader navigation. Enter, paste, and live conversation actions have no destination.
        match event {
            TuiEvent::Key(key)
                if key.kind != KeyEventKind::Release && opening.reader.navigate_pager(key) =>
            {
                tui.frame_requester().schedule_frame();
            }
            TuiEvent::Mouse(mouse)
                if matches!(
                    mouse.kind,
                    crossterm::event::MouseEventKind::ScrollUp
                        | crossterm::event::MouseEventKind::ScrollDown
                ) =>
            {
                opening.reader.handle_input(tui, TuiEvent::Mouse(mouse));
            }
            TuiEvent::Draw | TuiEvent::Resize(_) | TuiEvent::FocusGained | TuiEvent::Resume => {
                opening.reader.draw(tui)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) async fn wait_for_cloud_open<T>(
        &mut self,
        tui: &mut Tui,
        request: impl Future<Output = Result<T>>,
        events: impl Stream<Item = TuiEvent> + Unpin,
    ) -> Result<T> {
        let reader = self.agents_overview.cloud_open.as_ref();
        let phase = reader.map(|reader| reader.phase);
        if phase == Some(Phase::Canceled) {
            return Err(Canceled.into());
        }
        let mut events = events.fuse();
        tokio::pin!(request);
        loop {
            tokio::select! {
                biased;
                Some(event) = events.next() => {
                    if let Err(error) = self.handle_cloud_open_event(tui, event) {
                        if phase == Some(Phase::Committing) {
                            tracing::warn!(%error, "failed to draw committing Cloud attachment");
                            return request.await;
                        }
                        return Err(error);
                    }
                }
                result = &mut request => return result,
            }
        }
    }
}

#[cfg(test)]
#[path = "cloud_open_tests.rs"]
mod tests;
