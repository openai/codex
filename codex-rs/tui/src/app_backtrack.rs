//! Backtracking and detailed transcript event routing.
//!
//! This file owns backtrack mode (Esc/Enter navigation in the transcript overlay) and also
//! mediates a key rendering boundary for the transcript overlay.
//!
//! Overall goal: keep the main chat view and the transcript overlay in sync while allowing users
//! to edit an earlier prompt in place. Confirming a selection reverts before
//! the selected turn and restores its prompt in the composer.
//!
//! Backtrack operates as a small state machine:
//! - The first `Esc` in the main view "primes" the feature and captures a base thread id.
//! - A subsequent `Esc` starts compact transcript browsing and highlights the latest user prompt.
//! - Left/Right choose prompts, Ctrl+T toggles details, and Esc restores the browsing origin.
//! - `Enter` requests a revert before the selected prompt and reopens it for editing.
//!
//! Owned sessions use the shared transcript viewport for `Ctrl+T`; inline sessions retain the
//! overlay. Both render committed cells and a live tail from the current `ChatWidget.active_cell`.
//!
//! That live tail is kept in sync during `TuiEvent::Draw` handling for `Overlay::Transcript` by
//! asking `ChatWidget` for an active-cell cache key and transcript lines and by passing them into
//! `TranscriptOverlay::sync_live_tail`. This preserves the invariant that the overlay reflects
//! both committed history and in-flight activity without changing flush or coalescing behavior.

mod browsing;
mod legacy_input;
mod prompt_navigation;

use std::any::TypeId;
use std::sync::Arc;

use crate::app::App;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::bottom_pane::LocalImageAttachment;
use crate::chatwidget::ChatWidget;
use crate::chatwidget::MentionProjection;
use crate::chatwidget::UserMessage;
use crate::chatwidget::recalled_mentions;
use crate::history_cell::SessionInfoCell;
use crate::history_cell::UserHistoryCell;
use crate::history_cell::sanitize_user_text;
use crate::pager_overlay::Overlay;
use crate::pager_overlay::TranscriptHistoryState;
use crate::tui;
use crate::tui::TuiEvent;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::ThreadId;
use codex_protocol::models::local_image_label_text;
use color_eyre::eyre::Result;
use color_eyre::eyre::bail;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;

const NO_PREVIOUS_MESSAGE_TO_EDIT: &str = "No previous message to edit.";
pub(crate) const SIDE_EDIT_PREVIOUS_UNAVAILABLE_MESSAGE: &str =
    "Editing previous prompts is unavailable in side conversations.";

/// Aggregates all backtrack-related state used by the App.
#[derive(Default)]
pub(crate) struct BacktrackState {
    /// Hold terminal input between confirming a prompt edit and dispatching its revert.
    pub(crate) revert_queued: bool,
    /// True when Esc has primed backtrack mode in the main view.
    pub(crate) primed: bool,
    /// Session id of the base thread whose transcript is being inspected.
    ///
    /// If the current thread changes, backtrack selections become invalid and must be ignored.
    pub(crate) base_id: Option<ThreadId>,
    /// Index of the currently highlighted user message.
    ///
    /// This is an index into the filtered "user messages since the last session start" view,
    /// not an index into `transcript_cells`. `usize::MAX` indicates "no selection".
    pub(crate) nth_user_message: usize,
    /// True when the transcript overlay is showing a backtrack preview.
    pub(crate) overlay_preview_active: bool,
    /// Consume held-key input after a fresh press acts on transcript select mode.
    pub(crate) select_exit_key: Option<crate::key_hint::KeyBinding>,
    /// Preserve the initiating key while a select-and-follow copy is pending.
    pub(crate) pending_select_exit_key: Option<(u64, crate::key_hint::KeyBinding)>,
    origin: Option<browsing::BrowsingOrigin>,
}

impl BacktrackState {
    pub(crate) fn observe_pending_select_exit_key(&mut self, event: KeyEvent) {
        if event.kind == KeyEventKind::Release
            && self.pending_select_exit_key.is_some_and(|(_, binding)| {
                binding.parts() == crate::key_hint::KeyBinding::from_event(event).parts()
            })
        {
            self.pending_select_exit_key = None;
        }
    }

    pub(crate) fn finish_pending_select_exit_key(
        &mut self,
        completed_id: u64,
        select_mode_closed: bool,
    ) -> Option<crate::key_hint::KeyBinding> {
        match self.pending_select_exit_key {
            Some((id, key)) if id == completed_id => {
                self.pending_select_exit_key = None;
                select_mode_closed.then_some(key)
            }
            Some((id, _)) if id < completed_id => {
                self.pending_select_exit_key = None;
                None
            }
            _ => None,
        }
    }
}

/// A user-visible backtrack choice that can be reopened in the current thread.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BacktrackSelection {
    pub(crate) thread_id: ThreadId,
    /// The selected user message, counted from the most recent session start.
    pub(crate) nth_user_message: usize,
    pub(crate) prompt: UserMessage,
}

impl App {
    /// Route overlay events, reserving backtracking for the transcript overlay.
    ///
    /// If browsing is active, Left/Right steps selection, Esc cancels, and Enter
    /// confirms. Otherwise, Esc begins preview mode and all other events are forwarded to the
    /// overlay.
    pub(crate) fn handle_backtrack_overlay_event(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        event: TuiEvent,
    ) -> Result<bool> {
        self.handle_backtrack_overlay_event_with_copy(
            tui,
            app_server,
            event,
            crate::text_selection::BaseCommandCopy::Allowed,
        )
    }

    pub(crate) fn handle_backtrack_overlay_event_with_copy(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        event: TuiEvent,
        base_command_copy: crate::text_selection::BaseCommandCopy,
    ) -> Result<bool> {
        if !matches!(self.overlay, Some(Overlay::Transcript(_))) {
            self.overlay_forward_event(tui, event)?;
            return Ok(true);
        }
        let activation = match event {
            TuiEvent::Key(key) => Some(key),
            _ => None,
        };
        let selection_event = match event {
            TuiEvent::Key(key) => TuiEvent::Key(base_command_copy.selection_key(key)),
            event => event,
        };
        let handled = self.handle_legacy_transcript_event(tui, app_server, selection_event)?;
        if let Some(key) = activation
            && self.dot_composer_focused()
        {
            self.guard_dot_focus_key(key);
        }
        Ok(handled)
    }

    /// Handle global Esc presses for backtracking when no overlay is present.
    pub(crate) fn handle_backtrack_esc_key(&mut self, tui: &mut tui::Tui) {
        if !self.chat_widget.composer_is_empty() {
            return;
        }

        if !self.backtrack.primed {
            self.remember_browsing_origin(tui);
            self.prime_backtrack();
        } else if self.overlay.is_none() {
            self.open_backtrack_preview(tui);
        }
    }

    /// Revert the current thread before the selected prompt.
    pub(crate) fn apply_backtrack_selection(&mut self, selection: BacktrackSelection) {
        if self.chat_widget.side_conversation_active() {
            self.reset_backtrack_state();
            self.chat_widget
                .add_error_message(SIDE_EDIT_PREVIOUS_UNAVAILABLE_MESSAGE.to_string());
            return;
        }

        if self.chat_widget.thread_id() != Some(selection.thread_id) {
            return;
        }

        let Some(index) = nth_user_position(&self.transcript_cells, selection.nth_user_message)
        else {
            return;
        };
        self.backtrack.revert_queued = true;
        self.app_event_tx
            .send(AppEvent::RevertSessionForPromptEdit {
                thread_id: selection.thread_id,
                selected_cell: Arc::clone(&self.transcript_cells[index]),
                prompt: selection.prompt,
            });
    }

    pub(crate) fn restore_backtrack_prompt_after_revert_error(
        &mut self,
        prompt: UserMessage,
        err: impl std::fmt::Display,
    ) {
        self.chat_widget.restore_user_message_to_composer(prompt);
        self.chat_widget
            .add_error_message(format!("Failed to edit the selected prompt: {err:#}"));
    }

    /// Show detailed history in the owned viewport or the inline session's transcript overlay.
    pub(crate) fn open_transcript_overlay(&mut self, tui: &mut tui::Tui) {
        if tui.is_owned_screen() {
            if self.scrollback_has_older_history
                && !self.transcript_view.history.has_unloaded_history()
            {
                self.transcript_view.history = TranscriptHistoryState::Partial;
            }
            let thread_view = self.thread_views.current_mut();
            thread_view.transcript_view.set_presentation(
                /*detailed*/ true,
                thread_view.chat_widget.history_render_mode(),
            );
            tui.frame_requester().schedule_frame();
            return;
        }
        let _ = tui.enter_alt_screen();
        self.overlay = Some(self.new_transcript_reader(tui, self.transcript_cells.clone()));
        if self.scrollback_has_older_history
            && let Some(Overlay::Transcript(overlay)) = self.overlay.as_mut()
        {
            overlay.set_history_state(TranscriptHistoryState::Partial);
        }
        tui.frame_requester().schedule_frame();
    }

    pub(crate) fn new_transcript_reader(
        &self,
        tui: &tui::Tui,
        cells: Vec<Arc<dyn crate::history_cell::HistoryCell>>,
    ) -> Overlay {
        Overlay::new_transcript(
            cells,
            self.keymap.pager.clone(),
            self.local_settings.copy_on_select(),
            self.local_settings
                .tui
                .mouse_scroll_speed
                .unwrap_or(/*default*/ 1.0),
            tui.terminal.bidi_layout,
        )
        .with_copy_on_select_clear_selection(self.local_settings.tui.copy_on_select_clear_selection)
    }

    /// Close the current overlay and restore normal UI, retaining Analytics navigation state.
    pub(crate) fn close_transcript_overlay(&mut self, tui: &mut tui::Tui) {
        if tui.is_owned_screen() && self.overlay.is_none() {
            let thread_view = self.thread_views.current_mut();
            thread_view.transcript_view.set_presentation(
                /*detailed*/ false,
                thread_view.chat_widget.history_render_mode(),
            );
            self.backtrack.overlay_preview_active = false;
            self.reset_backtrack_state();
            tui.frame_requester().schedule_frame();
            return;
        }
        if self.restore_dot_exchange_opener() {
            tui.frame_requester().schedule_frame();
            return;
        }
        let _ = tui.leave_alt_screen();
        let was_backtrack = self.backtrack.overlay_preview_active;
        if !self.deferred_history_lines.is_empty() {
            let lines = std::mem::take(&mut self.deferred_history_lines);
            tui.insert_history_hyperlink_lines_with_wrap_policy(
                lines,
                self.history_line_wrap_policy(),
            );
        }
        if let Some(Overlay::Analytics(mut view)) = self.overlay.take() {
            view.cancel_loads();
            self.retained_analytics = Some(view);
        }
        self.backtrack.overlay_preview_active = false;
        tui.frame_requester().schedule_frame();
        if was_backtrack {
            // Ensure backtrack state is fully reset when overlay closes (e.g. via 'q').
            self.reset_backtrack_state();
        }
    }

    /// Initialize backtrack state and show composer hint.
    fn prime_backtrack(&mut self) {
        self.backtrack.primed = true;
        self.backtrack.nth_user_message = usize::MAX;
        self.backtrack.base_id = self.chat_widget.thread_id();
        if has_backtrack_target(&self.transcript_cells) {
            self.chat_widget.show_esc_backtrack_hint();
        }
    }

    /// Open overlay and begin backtrack preview flow (first step + highlight).
    fn open_backtrack_preview(&mut self, tui: &mut tui::Tui) {
        if !has_backtrack_target(&self.transcript_cells) && !self.scrollback_has_older_history {
            self.reset_backtrack_state();
            self.chat_widget
                .add_info_message(NO_PREVIOUS_MESSAGE_TO_EDIT.to_string(), /*hint*/ None);
            tui.frame_requester().schedule_frame();
            return;
        }

        self.open_transcript_overlay(tui);
        self.backtrack.overlay_preview_active = true;
        self.set_browsing_details(/*detailed*/ false);
        // The selected prompt now supplies the backtrack context instead of the composer hint.
        self.chat_widget.clear_esc_backtrack_hint();
        self.step_backtrack_and_highlight(tui);
    }

    /// When overlay is already open, begin preview mode and select latest user message.
    fn begin_overlay_backtrack_preview(&mut self, tui: &mut tui::Tui) {
        if !has_backtrack_target(&self.transcript_cells) && !self.scrollback_has_older_history {
            self.close_transcript_overlay(tui);
            self.chat_widget
                .add_info_message(NO_PREVIOUS_MESSAGE_TO_EDIT.to_string(), /*hint*/ None);
            tui.frame_requester().schedule_frame();
            return;
        }

        self.remember_browsing_origin(tui);
        self.backtrack.nth_user_message = usize::MAX;
        self.backtrack.primed = true;
        self.backtrack.base_id = self.chat_widget.thread_id();
        self.backtrack.overlay_preview_active = true;
        self.set_browsing_details(/*detailed*/ false);
        let count = user_count(&self.transcript_cells);
        if let Some(last) = count.checked_sub(1) {
            self.apply_backtrack_selection_internal(last);
        }
        tui.frame_requester().schedule_frame();
    }

    /// Step selection to the next older user message and update overlay.
    fn step_backtrack_and_highlight(&mut self, tui: &mut tui::Tui) {
        let count = user_count(&self.transcript_cells);
        if count == 0 {
            return;
        }

        let last_index = count.saturating_sub(1);
        let next_selection = if self.backtrack.nth_user_message == usize::MAX {
            last_index
        } else if self.backtrack.nth_user_message == 0 {
            0
        } else {
            self.backtrack
                .nth_user_message
                .saturating_sub(1)
                .min(last_index)
        };

        self.apply_backtrack_selection_internal(next_selection);
        tui.frame_requester().schedule_frame();
    }

    /// Step selection to the next newer user message and update overlay.
    fn step_forward_backtrack_and_highlight(&mut self, tui: &mut tui::Tui) {
        let count = user_count(&self.transcript_cells);
        if count == 0 {
            return;
        }

        let last_index = count.saturating_sub(1);
        let next_selection = if self.backtrack.nth_user_message == usize::MAX {
            last_index
        } else {
            self.backtrack
                .nth_user_message
                .saturating_add(1)
                .min(last_index)
        };

        self.apply_backtrack_selection_internal(next_selection);
        tui.frame_requester().schedule_frame();
    }

    /// Apply a computed backtrack selection to the overlay and internal counter.
    pub(crate) fn apply_backtrack_selection_internal(&mut self, nth_user_message: usize) {
        self.thread_views
            .current_mut()
            .update_backtrack_selection(nth_user_message, self.overlay.as_mut());
    }

    /// Forwards an event to the overlay and closes it if done.
    ///
    /// The transcript overlay draw path is special because the overlay should match the main
    /// viewport while the active cell is still streaming or mutating.
    ///
    /// `TranscriptOverlay` owns committed transcript cells, while `ChatWidget` owns the current
    /// in-flight active cell (often a coalesced exec/tool group). During draws we append that
    /// in-flight cell as a cached, render-only live tail so `Ctrl+T` does not appear to "lose" tool
    /// calls until a later flush boundary.
    ///
    /// This logic lives here (instead of inside the overlay widget) because `ChatWidget` is the
    /// source of truth for the active cell and its cache invalidation key, and because `App` owns
    /// overlay lifecycle and frame scheduling for animations.
    fn overlay_forward_event(&mut self, tui: &mut tui::Tui, event: TuiEvent) -> Result<()> {
        let hud = self
            .key_chord_matcher
            .guide(&self.keymap.chords, &tui.frame_requester());
        let select_exit_key = Self::transcript_select_exit_key(&event);
        if matches!(
            &event,
            TuiEvent::Draw | TuiEvent::Resume | TuiEvent::Resize(_) | TuiEvent::FocusGained
        ) {
            self.chat_widget.refresh_terminal_program_status();
        }
        let width = tui.terminal.last_known_screen_size.width.max(/*other*/ 1);
        let footer = self.prompt_navigation_footer(width.saturating_sub(/*rhs*/ 2));
        if let Some(Overlay::Transcript(overlay)) = &mut self.overlay
            && !overlay.is_dot_exchange()
        {
            overlay.browsing_footer =
                footer.and_then(|footer| footer.text.lines.into_iter().next());
        }
        let input = matches!(&event, TuiEvent::Key(key) if key.kind != KeyEventKind::Release)
            || matches!(&event, TuiEvent::Mouse(mouse) if mouse.kind != crossterm::event::MouseEventKind::Moved);
        if (input
            || matches!(
                &event,
                TuiEvent::Draw | TuiEvent::Resume | TuiEvent::Resize(_) | TuiEvent::FocusGained
            ))
            && let Some(Overlay::Transcript(t)) = &mut self.overlay
        {
            let was_select_mode = t.is_select_mode();
            let pending_follow_before = t.pending_follow_id();
            tui.set_mouse_capture(tui::MouseCapture::Enabled)?;
            t.motion = crate::motion::MotionMode::from_animations_enabled(
                self.local_settings.tui.animations && self.local_settings.tui.effects.shimmer,
            );
            let thread_view = self.thread_views.current();
            let active_key = thread_view.chat_widget.active_cell_transcript_key();
            // Input can arrive before a resize notification. Only batch scrolls against
            // the last painted viewport if the terminal still has the same dimensions.
            let size = tui.prepare_draw_size()?;
            if size == tui.terminal.last_known_screen_size
                && t.can_scroll_without_refresh(&event, active_key)
            {
                t.handle_event(tui, event)?;
                return Ok(());
            }
            let chat_widget = &thread_view.chat_widget;
            let detailed = t.is_detailed();
            t.sync_search_live_tail(size.width.max(/*other*/ 1), active_key, |width| {
                chat_widget.active_cell_transcript_hyperlink_lines(width)
            });
            t.sync_live_tail(size.width.max(/*other*/ 1), active_key, |width| {
                if detailed {
                    chat_widget.active_cell_transcript_hyperlink_lines(width)
                } else {
                    chat_widget
                        .active_cell_owned_transcript_lines(width, /*expanded*/ false)
                        .map(|mut lines| {
                            lines.activity.extend(lines.auxiliary);
                            lines.activity
                        })
                }
            });
            // Refresh visible rows before selection captures this live revision.
            let completed_copy = t.prepare_event(tui, &event);
            let result = if t.is_dot_exchange() && tui.is_owned_screen() {
                self.render_owned_transcript(tui, size).map(|_| ())
            } else {
                tui.with_shortcut_hud(hud, |tui| t.draw(tui))
                    .map_err(Into::into)
            };
            if result.is_err() {
                let _ = tui.set_mouse_capture(tui::MouseCapture::Inherit);
            }
            result?;
            let Some(Overlay::Transcript(t)) = &mut self.overlay else {
                return Ok(());
            };
            t.handle_input(tui, event);
            if let Some(action) = t.dot_action.take() {
                self.dot_message_action(tui, action);
                return Ok(());
            }
            let thread_link = t.pending_thread_link.take();
            let close_overlay = t.is_done() || thread_link.is_some();
            let select_mode_closed = was_select_mode && (!t.is_select_mode() || close_overlay);
            let pending_follow_id = t.pending_follow_id();
            if let Some(thread_id) = thread_link {
                self.app_event_tx
                    .send(AppEvent::OpenThreadLink { thread_id });
            }
            if !close_overlay
                && active_key.is_some_and(|key| key.animation_tick.is_some())
                && t.is_scrolled_to_bottom()
            {
                tui.frame_requester()
                    .schedule_frame_in(std::time::Duration::from_millis(50));
            }
            let thread_view = self.thread_views.current_mut();
            if pending_follow_id != pending_follow_before
                && let (Some(id), Some(key)) = (pending_follow_id, select_exit_key)
            {
                thread_view.backtrack.pending_select_exit_key = Some((id, key));
            }
            let completed_exit_key = completed_copy.and_then(|completed_id| {
                thread_view
                    .backtrack
                    .finish_pending_select_exit_key(completed_id, select_mode_closed)
            });
            if select_mode_closed {
                thread_view.backtrack.select_exit_key = select_exit_key.or(completed_exit_key);
                if select_exit_key.is_some() {
                    thread_view.backtrack.pending_select_exit_key = None;
                }
            }
            if close_overlay {
                let dot_exchange = t.is_dot_exchange();
                self.close_transcript_overlay(tui);
                // In press-only terminals the next Esc exits room message navigation.
                if dot_exchange
                    && self.dot_action_view().has_dot_focus()
                    && (!self.enhanced_keys_supported || !tui::reports_key_releases())
                    && select_exit_key
                        == Some(crate::key_hint::plain(crossterm::event::KeyCode::Esc))
                {
                    self.backtrack.select_exit_key = None;
                }
                tui.frame_requester().schedule_frame();
            }
            return Ok(());
        }

        if let Some(overlay) = &mut self.overlay {
            tui.with_shortcut_hud(hud, |tui| overlay.handle_event(tui, event))?;
            if overlay.is_done() {
                self.close_transcript_overlay(tui);
                tui.frame_requester().schedule_frame();
            }
        }
        Ok(())
    }

    /// Handle Enter in overlay backtrack preview: confirm selection and reset state.
    fn overlay_confirm_backtrack(&mut self, tui: &mut tui::Tui) {
        let nth_user_message = self.backtrack.nth_user_message;
        let Some(selection) = self.backtrack_selection(nth_user_message) else {
            return;
        };
        self.close_transcript_overlay(tui);
        self.apply_backtrack_selection(selection);
        tui.frame_requester().schedule_frame();
    }

    /// Confirm a primed backtrack from the main view (no overlay visible).
    /// Computes the prompt state from the selected user message.
    pub(crate) fn confirm_backtrack_from_main(&mut self) -> Option<BacktrackSelection> {
        let selection = self.backtrack_selection(self.backtrack.nth_user_message);
        self.reset_backtrack_state();
        selection
    }

    fn backtrack_selection(&self, nth_user_message: usize) -> Option<BacktrackSelection> {
        let base_id = self.backtrack.base_id?;
        if self.chat_widget.thread_id() != Some(base_id) {
            return None;
        }

        let selected = nth_user_position(&self.transcript_cells, nth_user_message)
            .and_then(|idx| self.transcript_cells.get(idx))
            .and_then(|cell| cell.as_any().downcast_ref::<UserHistoryCell>())?;
        let local_images = selected
            .local_image_paths
            .iter()
            .enumerate()
            .map(|(index, path)| LocalImageAttachment {
                placeholder: local_image_label_text(index + 1),
                path: path.clone(),
            })
            .collect();

        Some(BacktrackSelection {
            thread_id: base_id,
            nth_user_message,
            prompt: UserMessage {
                text: selected.message.clone(),
                local_images,
                remote_image_urls: selected.remote_image_urls.clone(),
                text_elements: selected.text_elements.clone(),
                mention_bindings: Vec::new(),
            },
        })
    }
}

/// Keep a boundary for each paged turn, including metadata-only gaps.
pub(crate) fn loaded_prompt_boundaries(turns: &[Turn]) -> Vec<(String, Option<String>)> {
    // When we attach before the active turn's first item, its prompt arrives
    // through live notifications. It belongs after the retained history.
    let turns = match turns.split_last() {
        Some((tail, earlier)) if tail.status == TurnStatus::InProgress && tail.items.is_empty() => {
            earlier
        }
        _ => turns,
    };
    turns
        .iter()
        .map(|turn| {
            (
                turn.id.clone(),
                turn.items.first().map(|item| item.id().to_string()),
            )
        })
        .collect()
}

/// Find the persisted turn that contains a selected transcript prompt.
///
/// Replay hides review prompts and other display-empty inputs, so the selected ordinal must be
/// resolved against the same visible projection before restoring its canonical mention bindings.
/// On success, retain only the displayed prefix preceding the selected turn.
///
/// A turn can contain multiple user messages when it was steered. Only its initial prompt can be
/// reopened independently because app-server cannot revert in the middle of a turn.
pub(crate) fn backtrack_revert_before_turn_id(
    projection: MentionProjection,
    turns: &mut Vec<Turn>,
    loaded: &[(String, Option<String>)],
    nth_user_message: usize,
    prompt: &mut UserMessage,
) -> Result<String> {
    // Items are paged in completion order. A late result can leave multiple turns
    // partially loaded, so each turn has its own boundary. New live turns follow
    // the loaded tail and have no clipped items.
    let mut offsets = vec![0; turns.len()];
    if let Some((tail, _)) = loaded.last() {
        let boundary_missing =
            || color_eyre::eyre::eyre!("the loaded history boundary no longer exists");
        let tail_index = turns
            .iter()
            .position(|turn| turn.id == *tail)
            .ok_or_else(boundary_missing)?;
        let mut loaded = loaded.iter().rev();
        for index in (0..=tail_index).rev() {
            let turn = &turns[index];
            offsets[index] = match loaded.next() {
                Some((id, _)) if *id != turn.id => return Err(boundary_missing()),
                Some((_, Some(item_id))) => turn
                    .items
                    .iter()
                    .position(|item| item.id() == item_id)
                    .ok_or_else(boundary_missing)?,
                _ => turn.items.len(),
            };
        }
        if loaded.any(|(_, item)| item.is_some()) {
            return Err(boundary_missing());
        }
    }
    let mut visible_user_messages_seen = 0_usize;
    let mut review_mode = false;
    for (turn_index, turn) in turns.iter().enumerate() {
        let first_item = offsets[turn_index];
        let hidden_nested_review_turn = turn_index > 0
            && turns.get(turn_index - 1).is_some_and(|previous| {
                let previous_items = &previous.items[offsets[turn_index - 1]..];
                is_hidden_nested_review_turn(previous, turn)
                    && previous_items.iter().any(|item| {
                        matches!(&item.payload, ThreadItemPayload::EnteredReviewMode { .. })
                    })
                    && previous_items.iter().any(|item| {
                        matches!(&item.payload, ThreadItemPayload::ExitedReviewMode { .. })
                    })
            });
        // Clipped items affect whether an input is a steer, but were never displayed and
        // therefore must not change the transcript's review visibility or prompt ordinals.
        let mut user_messages_in_turn = turn
            .item_payloads()
            .take(first_item)
            .filter(|item| matches!(item, ThreadItemPayload::UserMessage { .. }))
            .count();
        for item in &turn.items[first_item..] {
            let content = match &item.payload {
                ThreadItemPayload::EnteredReviewMode { .. } => {
                    review_mode = true;
                    continue;
                }
                ThreadItemPayload::ExitedReviewMode { .. } => {
                    review_mode = false;
                    continue;
                }
                ThreadItemPayload::UserMessage { content, .. } => content,
                _ => continue,
            };
            let is_steer = user_messages_in_turn > 0;
            user_messages_in_turn = user_messages_in_turn.saturating_add(/*rhs*/ 1);
            if review_mode {
                continue;
            }

            let annotated = projection.annotate(content);
            let content = annotated.as_deref().unwrap_or(content);
            let display = ChatWidget::user_message_display_from_inputs(content);
            if hidden_nested_review_turn {
                continue;
            }
            if sanitize_user_text((&display.message).into())
                .trim()
                .is_empty()
                && display.text_elements.is_empty()
                && display.local_images.is_empty()
                && display.remote_image_urls.is_empty()
            {
                continue;
            }
            if visible_user_messages_seen != nth_user_message {
                visible_user_messages_seen =
                    visible_user_messages_seen.saturating_add(/*rhs*/ 1);
                continue;
            }

            if is_steer {
                bail!("the selected prompt is a steer and cannot be edited independently");
            }
            if matches!(turn.status, TurnStatus::InProgress) {
                bail!("the selected prompt belongs to a turn that is still in progress");
            }

            let selected_local_images = prompt.local_images.iter().map(|image| &image.path);
            if prompt.text != display.message
                || prompt.text_elements != display.text_elements
                || prompt.remote_image_urls != display.remote_image_urls
                || !selected_local_images.eq(display.local_images.iter())
            {
                bail!("the selected transcript prompt no longer matches the persisted thread");
            }
            (prompt.mention_bindings, prompt.text_elements) = recalled_mentions(content);
            // Match the original transcript first. Only the editable copy gets quote framing.
            if let Some(text) = display.editable_reply_text() {
                prompt.text = text;
            }

            let before_turn_id = turn.id.clone();
            turns.truncate(turn_index);
            for (turn, offset) in turns.iter_mut().zip(offsets) {
                turn.items.drain(..offset);
            }
            return Ok(before_turn_id);
        }
        if turn.status == TurnStatus::Interrupted {
            review_mode = false;
        }
    }
    bail!("the selected prompt was not found in the persisted thread");
}

/// Returns whether a turn is the reconstructed inline-review child with duplicated prompt inputs.
pub(crate) fn is_hidden_nested_review_turn(previous: &Turn, turn: &Turn) -> bool {
    if previous.status != TurnStatus::Completed
        || turn.status != TurnStatus::Interrupted
        || turn.completed_at.is_some()
        || !previous
            .item_payloads()
            .any(|item| matches!(item, ThreadItemPayload::EnteredReviewMode { .. }))
        || !previous
            .item_payloads()
            .any(|item| matches!(item, ThreadItemPayload::ExitedReviewMode { .. }))
    {
        return false;
    }

    let mut user_messages = turn.item_payloads().filter_map(|item| match item {
        ThreadItemPayload::UserMessage { content, .. } => Some(content),
        _ => None,
    });
    matches!(
        (
            user_messages.next(),
            user_messages.next(),
            user_messages.next(),
        ),
        (Some(first), Some(second), None) if first == second
    )
}

pub(crate) fn user_count(cells: &[Arc<dyn crate::history_cell::HistoryCell>]) -> usize {
    user_positions_iter(cells).count()
}

fn has_backtrack_target(cells: &[Arc<dyn crate::history_cell::HistoryCell>]) -> bool {
    user_count(cells) > 0
}

pub(crate) fn nth_user_position(
    cells: &[Arc<dyn crate::history_cell::HistoryCell>],
    nth: usize,
) -> Option<usize> {
    user_positions_iter(cells)
        .enumerate()
        .find_map(|(i, idx)| (i == nth).then_some(idx))
}

fn user_positions_iter(
    cells: &[Arc<dyn crate::history_cell::HistoryCell>],
) -> impl Iterator<Item = usize> + '_ {
    let session_start_type = TypeId::of::<SessionInfoCell>();
    let type_of = |cell: &Arc<dyn crate::history_cell::HistoryCell>| cell.as_any().type_id();

    let start = cells
        .iter()
        .rposition(|cell| type_of(cell) == session_start_type)
        .map_or(0, |idx| idx + 1);

    cells
        .iter()
        .enumerate()
        .skip(start)
        .filter_map(|(idx, cell)| {
            let user = cell.as_any().downcast_ref::<UserHistoryCell>()?;
            user.has_visible_content().then_some(idx)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bottom_pane::MentionBinding;
    use crate::history_cell::AgentMessageCell;
    use crate::history_cell::HistoryCell;
    use codex_app_server_protocol::ThreadItem;
    use codex_app_server_protocol::UserInput;
    use pretty_assertions::assert_eq;
    use ratatui::prelude::Line;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn render_lines(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn pending_select_exit_key_ends_on_completion_or_release() {
        let key = crate::key_hint::KeyBinding::from_event(KeyCode::Enter.into());
        let mut state = BacktrackState {
            pending_select_exit_key: Some((7, key)),
            ..BacktrackState::default()
        };

        assert_eq!(
            state.finish_pending_select_exit_key(
                /*completed_id*/ 7, /*select_mode_closed*/ false,
            ),
            None
        );
        assert_eq!(state.pending_select_exit_key, None);
        state.pending_select_exit_key = Some((8, key));
        state.observe_pending_select_exit_key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert_eq!(state.pending_select_exit_key, None);
        state.pending_select_exit_key = Some((9, key));
        assert_eq!(
            state.finish_pending_select_exit_key(
                /*completed_id*/ 9, /*select_mode_closed*/ true,
            ),
            Some(key)
        );
        assert_eq!(state.pending_select_exit_key, None);
    }

    fn turn(turn_id: &str, status: TurnStatus, user_messages: usize) -> Turn {
        Turn {
            id: turn_id.to_string(),
            client_turn_id: None,
            root_turn_id: None,
            items: (0..user_messages)
                .map(|index| ThreadItemPayload::UserMessage {
                    id: format!("user-{index}"),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: format!("{turn_id}-prompt-{index}"),
                        text_elements: Vec::new(),
                    }],
                })
                .map(ThreadItem::untimed)
                .collect(),
            items_view: codex_app_server_protocol::TurnItemsView::Full,
            status,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        }
    }

    fn prompt(text: &str) -> UserMessage {
        UserMessage {
            text: text.to_string(),
            local_images: Vec::new(),
            remote_image_urls: Vec::new(),
            text_elements: Vec::new(),
            mention_bindings: Vec::new(),
        }
    }

    #[test]
    fn backtrack_revert_before_turn_id_resolves_first_and_later_prompts() {
        let mut hidden = turn("hidden", TurnStatus::Completed, /*user_messages*/ 1);
        let ThreadItemPayload::UserMessage { content, .. } = &mut hidden.items[0].payload else {
            unreachable!()
        };
        *content = vec![UserInput::Text {
            text: "\u{0007}".into(),
            text_elements: Vec::new(),
        }];
        let mut turns = vec![
            hidden,
            turn("turn-1", TurnStatus::Completed, /*user_messages*/ 1),
            turn(
                "turn-compaction",
                TurnStatus::Completed,
                /*user_messages*/ 0,
            ),
            turn("turn-2", TurnStatus::Completed, /*user_messages*/ 1),
        ];

        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns.clone(),
                &[],
                /*nth_user_message*/ 0,
                &mut prompt("turn-1-prompt-0"),
            )
            .expect("first prompt should resolve"),
            "turn-1".to_string()
        );
        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns,
                &[],
                /*nth_user_message*/ 1,
                &mut prompt("turn-2-prompt-0"),
            )
            .expect("later prompt should resolve"),
            "turn-2".to_string()
        );
    }

    #[test]
    fn backtrack_revert_before_turn_id_rejects_mid_turn_steers() {
        let mut turns = vec![turn(
            "turn-1",
            TurnStatus::Completed,
            /*user_messages*/ 2,
        )];

        let error = backtrack_revert_before_turn_id(
            MentionProjection::Unchanged,
            &mut turns,
            &[],
            /*nth_user_message*/ 1,
            &mut prompt("turn-1-prompt-1"),
        )
        .expect_err("a steer cannot be edited independently");

        assert_eq!(
            error.to_string(),
            "the selected prompt is a steer and cannot be edited independently"
        );
    }

    #[test]
    fn backtrack_revert_skips_unloaded_prompts_after_a_late_item() {
        // The page contains a late item from the first turn, none of the
        // second, and only the end of the third. The fourth repeats the second.
        let mut turns = vec![
            turn("first", TurnStatus::Completed, /*user_messages*/ 1),
            turn("second", TurnStatus::Completed, /*user_messages*/ 1),
            turn("third", TurnStatus::Completed, /*user_messages*/ 1),
            turn("fourth", TurnStatus::Interrupted, /*user_messages*/ 1),
        ];
        turns[3].items = turns[1].items.clone();
        for index in [0, 2] {
            turns[index]
                .items
                .push(ThreadItem::untimed(ThreadItemPayload::ContextCompaction {
                    id: "last".into(),
                }));
        }
        let mut expected = turns[..3].to_vec();
        for turn in &mut expected {
            turn.items.remove(0);
        }
        // The fourth prompt arrived live after the TUI attached to the active turn.
        let mut snapshot = expected.clone();
        snapshot.push(turn(
            "fourth",
            TurnStatus::InProgress,
            /*user_messages*/ 0,
        ));
        let loaded = loaded_prompt_boundaries(&snapshot);
        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns,
                &loaded,
                /*nth_user_message*/ 0,
                &mut prompt("second-prompt-0"),
            )
            .expect("edit the visible copy"),
            "fourth"
        );
        assert_eq!(turns, expected);
    }

    #[test]
    fn backtrack_revert_partial_history_does_not_make_a_steer_editable() {
        let mut turns = vec![turn(
            "turn-1",
            TurnStatus::Completed,
            /*user_messages*/ 2,
        )];
        let start_item = (
            turns[0].id.clone(),
            Some(turns[0].items[1].id().to_string()),
        );
        let error = backtrack_revert_before_turn_id(
            MentionProjection::Unchanged,
            &mut turns,
            &[start_item],
            /*nth_user_message*/ 0,
            &mut prompt("turn-1-prompt-1"),
        )
        .expect_err("the loaded page starts mid-turn");
        assert_eq!(
            error.to_string(),
            "the selected prompt is a steer and cannot be edited independently"
        );
    }

    #[test]
    fn backtrack_revert_before_turn_id_rejects_in_progress_and_missing_prompts() {
        let mut turns = vec![turn(
            "turn-1",
            TurnStatus::InProgress,
            /*user_messages*/ 1,
        )];

        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns,
                &[],
                /*nth_user_message*/ 0,
                &mut prompt("turn-1-prompt-0"),
            )
            .expect_err("in-progress prompt cannot be edited")
            .to_string(),
            "the selected prompt belongs to a turn that is still in progress"
        );
        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns,
                &[],
                /*nth_user_message*/ 1,
                &mut prompt("missing prompt"),
            )
            .expect_err("missing prompt cannot be edited")
            .to_string(),
            "the selected prompt was not found in the persisted thread"
        );

        let mut completed_turns = vec![turn(
            "turn-1",
            TurnStatus::Completed,
            /*user_messages*/ 1,
        )];
        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut completed_turns,
                &[],
                /*nth_user_message*/ 0,
                &mut prompt("different prompt"),
            )
            .expect_err("a stale transcript prompt cannot be edited")
            .to_string(),
            "the selected transcript prompt no longer matches the persisted thread"
        );
    }

    #[test]
    fn backtrack_revert_before_turn_id_skips_hidden_review_prompts() {
        let mut review_turn = turn(
            "turn-review",
            TurnStatus::Completed,
            /*user_messages*/ 1,
        );
        review_turn.items.insert(
            /*index*/ 0,
            ThreadItem::untimed(ThreadItemPayload::EnteredReviewMode {
                id: "review-start".to_string(),
                review: "changes against main".to_string(),
            }),
        );
        review_turn
            .items
            .push(ThreadItem::untimed(ThreadItemPayload::ExitedReviewMode {
                id: "review-end".to_string(),
                review: "review complete".to_string(),
            }));
        let mut turns = vec![
            turn("turn-1", TurnStatus::Completed, /*user_messages*/ 1),
            review_turn,
            turn("turn-2", TurnStatus::Completed, /*user_messages*/ 1),
        ];

        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns.clone(),
                &[],
                /*nth_user_message*/ 1,
                &mut prompt("turn-2-prompt-0"),
            )
            .expect("the visible prompt after review should resolve"),
            "turn-2".to_string()
        );
        // This loaded page starts after the review marker, so its review prompt is visible.
        let start_item = (
            turns[1].id.clone(),
            Some(turns[1].items[1].id().to_string()),
        );
        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns,
                &[start_item],
                /*nth_user_message*/ 1,
                &mut prompt("turn-2-prompt-0"),
            )
            .expect("ordinal must match the clipped transcript"),
            "turn-2"
        );
    }

    #[test]
    fn backtrack_revert_before_turn_id_skips_hidden_nested_review_prompts() {
        let review_hint = "current changes";
        let review_prompt =
            "Review the current code changes (staged, unstaged, and untracked files).";
        let review_turn = Turn {
            items: vec![
                ThreadItem::untimed(ThreadItemPayload::EnteredReviewMode {
                    id: "review-start".to_string(),
                    review: review_hint.to_string(),
                }),
                ThreadItem::untimed(ThreadItemPayload::ExitedReviewMode {
                    id: "review-end".to_string(),
                    review: "review complete".to_string(),
                }),
            ],
            ..turn(
                "turn-review",
                TurnStatus::Completed,
                /*user_messages*/ 0,
            )
        };
        let review_child_turn = Turn {
            items: (0..2)
                .map(|index| ThreadItemPayload::UserMessage {
                    id: format!("review-prompt-{index}"),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: review_prompt.to_string(),
                        text_elements: Vec::new(),
                    }],
                })
                .map(ThreadItem::untimed)
                .collect(),
            ..turn(
                "turn-review-child",
                TurnStatus::Interrupted,
                /*user_messages*/ 0,
            )
        };
        let interrupted_steered_turn = Turn {
            items: review_child_turn.items.clone(),
            completed_at: Some(1),
            ..turn(
                "turn-interrupted-steer",
                TurnStatus::Interrupted,
                /*user_messages*/ 0,
            )
        };
        assert!(!is_hidden_nested_review_turn(
            &review_turn,
            &interrupted_steered_turn,
        ));
        let mut turns = vec![
            review_turn,
            review_child_turn,
            turn("turn-2", TurnStatus::Completed, /*user_messages*/ 1),
        ];

        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns,
                &[],
                /*nth_user_message*/ 0,
                &mut prompt("turn-2-prompt-0"),
            )
            .expect("the visible prompt after a nested review should resolve"),
            "turn-2".to_string()
        );
    }

    #[test]
    fn backtrack_matches_the_display_before_restoring_a_question_for_editing() {
        let mut selected = turn("t", TurnStatus::Completed, /*user_messages*/ 1);
        let ThreadItemPayload::UserMessage { content, .. } = &mut selected.items[0].payload else {
            unreachable!()
        };
        *content = vec![UserInput::Text {
            text: r#"<send_user_message_question_reply>{"questionItemId":"a","question":"Use $prompt?","answer":"No, use $other"}</send_user_message_question_reply>"#.into(),
            text_elements: Vec::new(),
        }];
        let mut visible = prompt("> Use $prompt?\n\nNo, use $other");
        backtrack_revert_before_turn_id(
            MentionProjection::Unchanged,
            &mut vec![selected],
            &[],
            /*nth_user_message*/ 0,
            &mut visible,
        )
        .unwrap();
        assert_eq!(visible.text, "> Re: Use $prompt?\n\nNo, use $other");
        let mentions = codex_skills::extract_tool_mentions(&visible.text);
        assert_eq!(mentions.plain_names().collect::<Vec<_>>(), ["other"]);
    }

    #[test]
    fn cloud_backtrack_restores_an_unannotated_desktop_plugin() {
        let mut selected = turn("t", TurnStatus::Completed, /*user_messages*/ 1);
        let ThreadItemPayload::UserMessage { content, .. } = &mut selected.items[0].payload else {
            unreachable!()
        };
        *content = vec![UserInput::Text {
            text: "[@Team Site](plugin://sites@custom)".into(),
            text_elements: Vec::new(),
        }];
        let mut visible = prompt("@Team Site");
        visible.text_elements = vec![codex_protocol::user_input::TextElement::new(
            (0..visible.text.len()).into(),
            Some(visible.text.clone()),
        )];
        backtrack_revert_before_turn_id(
            MentionProjection::Cloud {
                plugins_enabled: true,
            },
            &mut vec![selected],
            &[],
            /*nth_user_message*/ 0,
            &mut visible,
        )
        .unwrap();
        assert_eq!(
            visible.mention_bindings,
            vec![MentionBinding {
                sigil: '@',
                mention: "Team Site".into(),
                path: "plugin://sites@custom".into(),
            }]
        );
    }

    #[test]
    fn backtrack_revert_before_turn_id_restores_canonical_mention_bindings() {
        let mut selected_turn = turn("turn-2", TurnStatus::Completed, /*user_messages*/ 1);
        selected_turn.items = vec![ThreadItem::untimed(ThreadItemPayload::UserMessage {
            id: "selected-prompt".to_string(),
            client_id: None,
            content: vec![
                UserInput::Text {
                    text: "use $skill @sample $google-calendar".to_string(),
                    text_elements: Vec::new(),
                },
                UserInput::Skill {
                    name: "skill".to_string(),
                    path: PathBuf::from("/tmp/skills/skill/SKILL.md"),
                },
                UserInput::Mention {
                    name: "Sample Plugin".to_string(),
                    path: "plugin://sample@test".to_string(),
                },
                UserInput::Mention {
                    name: "Google Calendar".to_string(),
                    path: "app://google_calendar".to_string(),
                },
            ],
        })];
        let mut turns = vec![
            turn("turn-1", TurnStatus::Completed, /*user_messages*/ 1),
            selected_turn,
        ];
        let mut selected_prompt = prompt("use $skill @sample $google-calendar");

        assert_eq!(
            backtrack_revert_before_turn_id(
                MentionProjection::Unchanged,
                &mut turns,
                &[],
                /*nth_user_message*/ 1,
                &mut selected_prompt,
            )
            .expect("the selected prompt should resolve"),
            "turn-2".to_string()
        );
        assert_eq!(
            selected_prompt.mention_bindings,
            vec![
                MentionBinding {
                    sigil: '$',
                    mention: "skill".to_string(),
                    path: "/tmp/skills/skill/SKILL.md".to_string(),
                },
                MentionBinding {
                    sigil: '@',
                    mention: "sample".to_string(),
                    path: "plugin://sample@test".to_string(),
                },
                MentionBinding {
                    sigil: '$',
                    mention: "google-calendar".to_string(),
                    path: "app://google_calendar".to_string(),
                },
            ]
        );
    }

    #[test]
    fn backtrack_target_requires_user_message() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(AgentMessageCell::new(
                vec![Line::from("assistant")],
                /*is_first_line*/ true,
            )) as Arc<dyn HistoryCell>,
            Arc::new(crate::history_cell::new_info_event(
                "Context compacted".to_string(),
                /*hint*/ None,
            )) as Arc<dyn HistoryCell>,
        ];

        assert!(!has_backtrack_target(&cells));

        cells.push(Arc::new(UserHistoryCell {
            presentation: Default::default(),
            message: "hello".to_string(),
            text_elements: Vec::new(),
            local_image_paths: Vec::new(),
            remote_image_urls: Vec::new(),
        }) as Arc<dyn HistoryCell>);

        assert!(has_backtrack_target(&cells));
    }

    #[test]
    fn backtrack_unavailable_info_message_snapshot() {
        let cell = crate::history_cell::new_info_event(
            NO_PREVIOUS_MESSAGE_TO_EDIT.to_string(),
            /*hint*/ None,
        );
        let rendered = render_lines(&cell.display_lines(/*width*/ 80)).join("\n");

        insta::assert_snapshot!(rendered);
    }
}
