//! Keyboard input, external editor, and status-line dispatch for the TUI app.
//!
//! This module owns global key bindings that sit above ChatWidget, including transcript overlay
//! entry, Ctrl-L clear, external editor launch, agent navigation shortcuts, and legacy Vim
//! Escape recovery for the active composer or command-center rename editor.

use super::*;
use crate::app_backtrack::SIDE_EDIT_PREVIOUS_UNAVAILABLE_MESSAGE;
use crate::keymap::KeyChordMatch;
use crate::keymap::KeymapActionId;
use crate::keymap::KeymapContextSet;

mod select_mode;

impl App {
    pub(super) fn update_chat_keymap(&mut self, config: codex_config::types::TuiKeymap) {
        self.thread_views
            .current_mut()
            .chat_widget
            .apply_keymap_update(config, &self.keymap);
        if self.agents_overview.workspace.is_open() {
            self.repaint_agents_overview();
        }
    }

    pub(super) fn resolve_key_layout(&self, tui: &tui::Tui, key: KeyEvent) -> KeyEvent {
        self.keymap
            .resolve_layout(key, &self.key_chord_matcher, || {
                self.key_chord_contexts(tui)
            })
    }

    pub(super) fn overlay_owns_input(&self) -> bool {
        if self.dot_overlay_has_input_view() {
            return false;
        }
        self.overlay.is_some()
    }

    fn inactive_pane_prefix(&self, prefix: KeyBinding, contexts: KeymapContextSet) -> bool {
        !self.can_hide_all_sidebars()
            && !self.keymap.chords.bindings.iter().any(|binding| {
                binding.chord.prefix == prefix
                    && binding.action != KeymapActionId::HIDE_ALL_SIDEBARS
                    && contexts.contains_action(binding.action)
            })
    }

    // Image paste and legacy agent navigation are outside the configurable keymap.
    fn fixed_composer_shortcut(&self, key: KeyEvent) -> bool {
        let legacy = !self.enhanced_keys_supported;
        !self.agents_overview_has_focus()
            && (self.chat_widget.is_image_paste_key(key)
                || (self.chat_widget.composer_text_with_pending().is_empty()
                    && (previous_agent_shortcut_matches(key, legacy)
                        || next_agent_shortcut_matches(key, legacy))))
    }

    pub(super) fn should_recover_vim_insert_escape(
        &self,
        tui: &tui::Tui,
        key_event: KeyEvent,
    ) -> bool {
        let active_contexts = self.key_chord_contexts(tui);
        if self.focused_sidebar_chooser(tui) {
            return false;
        }
        let overview_owns_input = self.agents_overview_has_focus();
        let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let insert_escape = if overview_owns_input {
            let state = self
                .agents_overview
                .view_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.rename_target.is_some() && state.input.should_handle_vim_insert_escape(escape)
        } else {
            self.chat_widget.no_modal_or_popup_active()
                && self.chat_widget.should_handle_vim_insert_escape(escape)
                && self.focused_document().is_none_or(|doc| {
                    doc.path_actions
                        .desktop_key(key_event.code.into(), &self.keymap)
                        .is_none()
                })
        };
        // Legacy terminals encode Alt+character and Escape+character identically. Active
        // bindings and either stroke of a chord win; inactive bindings do not consume input.
        cfg!(unix)
            && !self.enhanced_keys_supported
            && !self.overlay_owns_input()
            && !self.transcript_view.is_search_editing()
            && insert_escape
            && matches!(key_event.code, KeyCode::Char(_))
            && matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && (key_event.modifiers == KeyModifiers::ALT
                || key_event.modifiers == (KeyModifiers::ALT | KeyModifiers::SHIFT))
            && !self.fixed_composer_shortcut(key_event)
            && !self.keymap.has_single_binding(key_event, active_contexts)
            && match self.key_chord_matcher.clone().advance(
                key_event,
                &self.keymap.chords,
                active_contexts,
            ) {
                // Only an otherwise unused prefix can fall back to Escape. Once a
                // chord has started, consume its suffix even if no panes are open.
                KeyChordMatch::Pending(prefix) => {
                    self.inactive_pane_prefix(prefix, active_contexts)
                }
                KeyChordMatch::Completed(_) => false,
                KeyChordMatch::PassThrough | KeyChordMatch::Cancelled | KeyChordMatch::Ignored => {
                    true
                }
            }
    }

    pub(super) fn route_key_chord_event(
        &mut self,
        tui: &mut tui::Tui,
        key_event: KeyEvent,
    ) -> Option<KeyEvent> {
        self.routed_key_activation = None;
        self.expire_pending_key_chord(tui);
        if self
            .chat_widget
            .consume_view_transition_key_event(key_event)
        {
            return None;
        }
        // Pending config handoffs must see the physical key before a chord or global shortcut
        // consumes it.
        self.chat_widget
            .observe_config_editor_transition_key_event(key_event);
        self.thread_views
            .current_mut()
            .transcript_view
            .set_keymap_bindings(&self.keymap);
        if let Some(overlay) = &mut self.overlay {
            overlay.set_keymap_bindings(&self.keymap);
        }
        if self.overlay.is_none()
            && !self.workspace_center_owns_input()
            && self.chat_widget.handle_quick_dial_menu(key_event)
        {
            return None;
        }
        let contexts = self.key_chord_contexts(tui);
        let select_mode_chord = self.select_mode_owns_chord(tui, key_event);
        if (self
            .overlay
            .as_ref()
            .and_then(Overlay::input_transcript)
            .is_some_and(|view| view.owns_interaction_key(key_event))
            || (tui.is_owned_screen()
                && self.overlay.is_none()
                && !self.focused_sidebar_chooser(tui)
                && self.chat_widget.no_modal_or_popup_active()
                && self.focused_document().map_or_else(
                    || {
                        self.transcript_view.owns_interaction_key(key_event)
                            && (self.transcript_view.has_active_interaction()
                                || self.backtrack.overlay_preview_active
                                || crate::transcript_view::JumpTarget::from_key(key_event)
                                    .is_none())
                    },
                    |document| {
                        document.owns_interaction_key(key_event)
                            && (!document.allows_tab_shortcut(key_event, &self.keymap)
                                || crate::transcript_view::JumpTarget::from_key(key_event)
                                    .is_none())
                    },
                )))
            && !select_mode_chord
            && !self.workspace_center_owns_input()
        {
            let close = tui.is_owned_screen()
                && self.overlay.is_none()
                && self.transcript_view.is_detailed()
                && !self.transcript_view.has_active_interaction()
                && !self.backtrack.overlay_preview_active;
            let allowed = |action: crate::keymap::KeymapActionId| {
                (close
                    && action.context == crate::keymap::KeymapContext::Pager
                    && action.action == "close_transcript")
                    || ((action.is_side_pane() || action.action == "open_agents")
                        && contexts.contains_action(action))
            };
            let chord = match self.key_chord_matcher.clone().advance(
                key_event,
                &self.keymap.chords,
                contexts,
            ) {
                crate::keymap::KeyChordMatch::Completed(event) => {
                    self.keymap.chords.bindings.iter().any(|binding| {
                        allowed(binding.action)
                            && crate::keymap::dispatch_event(binding.action) == Some(event)
                    })
                }
                crate::keymap::KeyChordMatch::Pending(prefix) => self
                    .keymap
                    .chords
                    .bindings
                    .iter()
                    .any(|binding| binding.chord.prefix == prefix && allowed(binding.action)),
                crate::keymap::KeyChordMatch::PassThrough
                | crate::keymap::KeyChordMatch::Cancelled
                | crate::keymap::KeyChordMatch::Ignored => false,
            };
            if !chord {
                self.cancel_pending_key_chord();
                return Some(key_event);
            }
        }
        let was_pending = self.key_chord_matcher.is_pending();
        if !was_pending
            && self.workspace_center_owns_input()
            && self.keymap.agents_binding_matches(key_event)
        {
            return Some(key_event);
        }
        if !was_pending
            && contexts.is_warnings()
            && (crate::key_hint::plain(KeyCode::Char('k')).is_press(key_event)
                || (!crate::key_hint::is_plain_text_key_event(key_event)
                    && self
                        .keymap
                        .list
                        .action_for(key_event)
                        .is_some_and(|action| action != crate::keymap::ListAction::Accept)))
        {
            return Some(key_event);
        }
        if !was_pending
            && contexts.contains(crate::keymap::KeymapContext::Agents)
            && {
                let state = self
                    .agents_overview
                    .view_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.editing_metadata() && state.rename_target.is_none()
            }
            && crate::key_hint::is_plain_text_key_event(key_event)
        {
            return Some(key_event);
        }
        let matched = self
            .key_chord_matcher
            .advance(key_event, &self.keymap.chords, contexts);
        if let KeyChordMatch::Pending(prefix) = matched
            && self.inactive_pane_prefix(prefix, contexts)
            && (self.fixed_composer_shortcut(key_event)
                || self.transcript_view.owns_interaction_key(key_event))
        {
            self.cancel_pending_key_chord();
            return Some(key_event);
        }
        let pending = self.key_chord_matcher.is_pending();
        if pending != was_pending {
            self.chat_widget.set_key_chord_pending(pending);
        }
        if was_pending
            && matches!(
                matched,
                crate::keymap::KeyChordMatch::PassThrough
                    | crate::keymap::KeyChordMatch::Pending(_)
                    | crate::keymap::KeyChordMatch::Cancelled
            )
            && (contexts.contains(crate::keymap::KeymapContext::VimNormal)
                || contexts.contains(crate::keymap::KeymapContext::VimOperator))
        {
            self.cancel_focused_vim_count();
        }
        match matched {
            crate::keymap::KeyChordMatch::PassThrough => {
                if was_pending {
                    self.chat_widget.request_redraw();
                }
                Some(key_event)
            }
            crate::keymap::KeyChordMatch::Pending(_) => {
                if self.backtrack.primed && !self.backtrack.overlay_preview_active {
                    self.reset_backtrack_state();
                }
                tui.frame_requester().schedule_frame();
                None
            }
            crate::keymap::KeyChordMatch::Completed(dispatch_event) => {
                self.chat_widget.request_redraw();
                // A view transition needs the physical completion key to suppress held input.
                self.routed_key_activation = Some(KeyBinding::from_event(key_event));
                Some(dispatch_event)
            }
            crate::keymap::KeyChordMatch::Cancelled => {
                self.chat_widget.request_redraw();
                None
            }
            crate::keymap::KeyChordMatch::Ignored => None,
        }
    }

    pub(super) fn expire_pending_key_chord(&mut self, tui: &tui::Tui) {
        if self.chat_widget.take_key_chord_reset() {
            self.cancel_pending_key_chord();
        }
        let contexts = self.key_chord_contexts(tui);
        if let Some(expired_contexts) = self.key_chord_matcher.expire(contexts) {
            self.chat_widget.set_key_chord_pending(/*pending*/ false);
            self.chat_widget.request_redraw();
            if expired_contexts == contexts
                && (contexts.contains(crate::keymap::KeymapContext::VimNormal)
                    || contexts.contains(crate::keymap::KeymapContext::VimOperator))
            {
                self.cancel_focused_vim_count();
            }
        }
    }

    pub(super) fn cancel_focused_vim_count(&mut self) {
        if self.workspace_center_owns_input()
            && let Some(view) = &mut self.agents_overview.workspace.view
        {
            use crate::bottom_pane::BottomPaneView;
            view.cancel_vim_count();
        } else {
            self.chat_widget.cancel_vim_count();
        }
    }

    pub(super) fn cancel_pending_key_chord(&mut self) {
        self.chat_widget.cancel_quick_dial_menu();
        if self.key_chord_matcher.cancel() {
            self.cancel_focused_vim_count();
            self.chat_widget.set_key_chord_pending(/*pending*/ false);
            self.chat_widget.request_redraw();
        }
    }

    pub(super) fn focused_sidebar_chooser(&self, tui: &tui::Tui) -> bool {
        self.conversation_focus_available(tui)
            && self.chooser_focus() == Some(super::sidebar::PaneFocus::Sidebar)
            && self.sidebar_chooser_available()
    }

    pub(super) fn key_chord_contexts(&self, tui: &tui::Tui) -> crate::keymap::KeymapContextSet {
        let contexts = self.active_keymap_contexts();
        if !self.conversation_focus_available(tui) {
            return contexts;
        }
        if self.workspace_center_owns_input()
            && self
                .agents_overview
                .workspace
                .view
                .as_ref()
                .is_some_and(|view| !view.owns_nested_input())
        {
            return contexts.with_command_center_navigation();
        }
        if self.workspace_center_owns_input() {
            return contexts;
        }
        if self.focused_sidebar_chooser(tui) {
            let contexts = KeymapContextSet::focused_sidebar_chooser();
            return if self.can_nudge_side_width(tui) {
                contexts.with_sidebar_resize().with_focused_side_pane()
            } else {
                contexts
            };
        }
        let mut contexts = contexts.with_pane_directions();
        if self.sidebar_has_focus() && self.sidebar_chooser_available() {
            contexts = contexts.with_focused_sidebar();
        }
        if self.open_pane_focus().is_some() {
            contexts = contexts.with_open_pane();
        }
        if self.can_resize_sidebar(tui) {
            contexts = contexts.with_sidebar_resize();
        }
        if self.can_nudge_side_width(tui) {
            contexts = contexts.with_focused_side_pane();
        }
        if self.main_composer_shortcut_available() {
            contexts = contexts.with_main_composer_focus();
        }
        if self.switchable_side_child().is_some() {
            contexts.with_side_pane()
        } else if self.sidebar_chooser_available() {
            contexts.with_sidebar_chooser()
        } else {
            contexts
        }
    }

    pub(super) fn active_keymap_contexts(&self) -> crate::keymap::KeymapContextSet {
        if self.workspace_center_owns_input()
            && let Some(view) = &self.agents_overview.workspace.view
        {
            use crate::bottom_pane::BottomPaneView;
            return view.keymap_contexts().with_voice_toggle(&self.keymap);
        }
        use crate::keymap::KeymapContext;
        use crate::keymap::KeymapContextSet;

        if self.dot_overlay_has_input_view() {
            return self.chat_widget.keymap_contexts();
        }
        if let Some(overlay) = &self.overlay {
            let contexts = match overlay.input_transcript() {
                Some(view) if view.is_search_editing() => {
                    KeymapContextSet::new(KeymapContext::Editor)
                }
                Some(view) if view.is_select_mode() => {
                    KeymapContextSet::transcript().with_transcript_select()
                }
                _ if self.backtrack.overlay_preview_active => KeymapContextSet::browsing(),
                Some(_) => KeymapContextSet::transcript(),
                None => KeymapContextSet::new(KeymapContext::Pager),
            };
            return contexts.with_voice_toggle(&self.keymap);
        }
        if self.chat_widget.no_modal_or_popup_active()
            && let Some(doc) = self.focused_document()
        {
            return if doc.path_actions.scroll.is_some() {
                KeymapContextSet::new(KeymapContext::List)
            } else if doc.is_search_editing() {
                KeymapContextSet::new(KeymapContext::Editor)
            } else {
                KeymapContextSet::transcript()
            }
            .with_voice_toggle(&self.keymap);
        }
        if self.transcript_view.is_search_editing() && self.chat_widget.no_modal_or_popup_active() {
            return KeymapContextSet::new(KeymapContext::Editor).with_voice_toggle(&self.keymap);
        }
        if self.transcript_view.is_select_mode() && self.chat_widget.no_modal_or_popup_active() {
            return KeymapContextSet::transcript()
                .with_transcript_select()
                .with_voice_toggle(&self.keymap);
        }
        if self.transcript_view.is_activity_focused() && self.chat_widget.no_modal_or_popup_active()
        {
            return KeymapContextSet::activity().with_voice_toggle(&self.keymap);
        }
        if self.backtrack.overlay_preview_active && self.chat_widget.no_modal_or_popup_active() {
            return KeymapContextSet::browsing().with_voice_toggle(&self.keymap);
        }
        let voice_available = self.chat_widget.realtime_microphone_shortcut_available()
            || self.voice_owner_thread_id().is_some();
        let contexts = self.chat_widget.keymap_contexts();
        let contexts = if self.chat_widget.no_modal_or_popup_active() {
            let contexts = contexts
                .with(KeymapContext::Global)
                .with(KeymapContext::Chat);
            let contexts = if self.transcript_view.is_detailed() {
                contexts.with_transcript_close()
            } else if self.local_settings.transcript_mode.is_owned()
                && !self.transcript_view.has_active_interaction()
                && !contexts.contains(KeymapContext::List)
                && !self
                    .displayed_docked_agent()
                    .is_some_and(|(_, agent)| self.agents().is_parent_owned(agent))
            {
                contexts.with_chat_scroll()
            } else {
                contexts
            };
            if voice_available {
                contexts.with(KeymapContext::Voice)
            } else {
                contexts
            }
        } else {
            contexts
        };
        contexts.with_voice_toggle(&self.keymap)
    }

    pub(super) fn voice_toggle_pressed(&self, key: KeyEvent) -> bool {
        !self.chat_widget.cloud_connection_pending()
            && key.kind == KeyEventKind::Press
            && self
                .active_keymap_contexts()
                .contains_action(crate::keymap::KeymapActionId {
                    context: crate::keymap::KeymapContext::Chat,
                    action: "toggle_voice",
                })
            && self.keymap.chat.toggle_voice.is_pressed(key)
    }

    pub(super) async fn handle_voice_toggle_key(
        &mut self,
        tui: &mut tui::Tui,
        key: KeyEvent,
    ) -> bool {
        if !self.voice_toggle_pressed(key) {
            return false;
        }
        self.cancel_transcript_browsing(tui);
        if !self.chat_widget.handle_startup_submission_key(key) {
            self.control_voice(crate::app_event::VoiceControl::Toggle)
                .await;
        }
        true
    }

    pub(super) async fn launch_external_editor(&mut self, tui: &mut tui::Tui) {
        self.chat_widget
            .empty_state_animation
            .borrow_mut()
            .pause_clock();
        let editor_cmd = match external_editor::resolve_editor_command() {
            Ok(cmd) => cmd,
            Err(external_editor::EditorError::MissingEditor) => {
                self.chat_widget
                    .add_to_history(history_cell::new_error_event(
                    "Cannot open external editor: set $VISUAL or $EDITOR before starting Codex."
                        .to_string(),
                ));
                self.reset_external_editor_state(tui);
                return;
            }
            Err(err) => {
                self.chat_widget
                    .add_to_history(history_cell::new_error_event(format!(
                        "Failed to open editor: {err}",
                    )));
                self.reset_external_editor_state(tui);
                return;
            }
        };

        let seed = self.chat_widget.composer_text_with_pending();
        let config = self.chat_widget.config_ref();
        let file_system_policy = config.permissions.file_system_sandbox_policy();
        let editor_result = tui
            .with_restored(tui::TerminalHandoff::KeepScreen, || async {
                external_editor::run_editor(
                    &seed,
                    &editor_cmd,
                    config.codex_home.as_path(),
                    &file_system_policy,
                    config.cwd.as_path(),
                )
                .await
            })
            .await;
        self.reset_external_editor_state(tui);

        match editor_result {
            Ok(new_text) => {
                // Trim trailing whitespace
                let cleaned = new_text.trim_end().to_string();
                self.chat_widget.apply_external_edit(cleaned);
            }
            Err(err) => {
                self.chat_widget
                    .add_to_history(history_cell::new_error_event(format!(
                        "Failed to open editor: {err}",
                    )));
            }
        }
        tui.frame_requester().schedule_frame();
    }

    /// Windows can decode Enter alongside Ctrl+G. Keep it queued until the
    /// editor accepts or rejects the handoff, while still servicing redraws.
    pub(super) fn defer_input_for_editor(&self) -> bool {
        cfg!(windows)
            && self.overlay.is_none()
            && self.chat_widget.external_editor_state() != ExternalEditorState::Closed
    }

    pub(super) fn request_external_editor_launch(&mut self, tui: &mut tui::Tui) {
        self.chat_widget
            .empty_state_animation
            .borrow_mut()
            .pause_clock();
        self.chat_widget
            .set_external_editor_state(ExternalEditorState::Requested);
        if self.chat_widget.cloud_connection_pending() {
            return tui.frame_requester().schedule_frame();
        }
        self.chat_widget.set_footer_hint_override(Some(vec![(
            EXTERNAL_EDITOR_HINT.to_string(),
            String::new(),
        )]));
        tui.frame_requester().schedule_frame();
    }

    pub(super) fn reset_external_editor_state(&mut self, tui: &mut tui::Tui) {
        self.chat_widget
            .set_external_editor_state(ExternalEditorState::Closed);
        if self.chat_widget.cloud_connection_pending() {
            return tui.frame_requester().schedule_frame();
        }
        self.chat_widget.set_footer_hint_override(/*items*/ None);
        tui.frame_requester().schedule_frame();
    }

    pub(super) fn apply_raw_output_mode(
        &mut self,
        tui: &mut tui::Tui,
        enabled: bool,
        notify: bool,
    ) {
        if notify {
            self.chat_widget.set_raw_output_mode_and_notify(enabled);
        } else {
            self.chat_widget.set_raw_output_mode(enabled);
        }
        if tui.is_owned_screen() {
            let thread_view = self.thread_views.current_mut();
            thread_view.transcript_view.set_presentation(
                thread_view.transcript_view.is_detailed(),
                thread_view.chat_widget.history_render_mode(),
            );
            tui.frame_requester().schedule_frame();
            return;
        }
        if self.overlay.is_some() {
            self.schedule_immediate_resize_reflow(tui);
            return;
        }
        let terminal_width = tui.terminal.last_known_screen_size.into();
        if let Err(err) = self.reflow_transcript_now(tui, terminal_width) {
            tracing::warn!(error = %err, "failed to reflow transcript after raw output mode toggle");
            self.chat_widget
                .add_error_message(format!("Failed to redraw transcript: {err}"));
        }
        tui.frame_requester().schedule_frame();
    }

    pub(super) async fn handle_key_event(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        key_event: KeyEvent,
    ) {
        let activation_key = self.routed_key_activation.take();
        if self.overlay.is_none()
            && !self.workspace_center_owns_input()
            && !self.keymap.app.open_agents.is_pressed(key_event)
            && self.chat_widget.cloud_submission_pending()
            && self.chat_widget.handle_startup_submission_key(key_event)
        {
            return;
        }
        if self.chat_widget.fork_in_progress {
            return;
        }
        if self.chat_widget.cloud_connection_pending()
            && !self.workspace_center_owns_input()
            && !self.chat_widget.has_active_view()
            && self.overlay.is_none()
        {
            let pressed = key_event.kind == KeyEventKind::Press;
            if pressed && crate::key_hint::ctrl(KeyCode::Char('c')).is_press(key_event) {
                self.cancel_pending_key_chord();
                if self.chat_widget.cancel_cloud_handoff_input()
                    == crate::bottom_pane::CancellationEvent::NotHandled
                    && self.chat_widget.no_modal_or_popup_active()
                {
                    self.app_event_tx
                        .send(AppEvent::Exit(ExitMode::ShutdownFirst));
                }
                return;
            }
            if pressed
                && self.chat_widget.no_modal_or_popup_active()
                && !self.chat_widget.should_handle_vim_insert_escape(key_event)
                && (crate::key_hint::plain(KeyCode::Esc).is_press(key_event)
                    || self.keymap.app.open_agents.is_pressed(key_event))
            {
                return self.open_agents_overview(app_server);
            }
            if self.keymap.app.open_external_editor.is_pressed(key_event)
                && self.chat_widget.can_launch_external_editor()
                && self.chat_widget.external_editor_state() == ExternalEditorState::Closed
            {
                return self.request_external_editor_launch(tui);
            }
            // The connecting widget restricts input to editing the draft.
            let widget = &mut self.chat_widget;
            let action = widget.handle_key_event_with_activation_key(key_event, activation_key);
            return self.handle_widget_key_action(tui, action);
        }
        if key_event.code == KeyCode::Esc
            && key_event.modifiers.is_empty()
            && key_event.kind == KeyEventKind::Press
            && self.scrollback_cycle_pending()
        {
            self.sidebar_mut().cancel_scrollback_cycle();
            tui.frame_requester().schedule_frame();
            return;
        }
        if self.chat_widget.has_provider_error()
            && self.overlay.is_none()
            && self.chat_widget.no_modal_or_popup_active()
            && key_event.kind == KeyEventKind::Press
            && key_event.modifiers == KeyModifiers::NONE
        {
            match key_event.code {
                KeyCode::Char('c') if self.chat_widget.rollout_path().is_some() => {
                    if let Some(thread_id) = self.chat_widget.thread_id() {
                        self.app_event_tx
                            .send(AppEvent::ContinueProviderChat { thread_id });
                    }
                    return;
                }
                KeyCode::Char('n') => {
                    self.app_event_tx.send(AppEvent::NewSession { name: None });
                    return;
                }
                KeyCode::Esc => {
                    self.app_event_tx.send(AppEvent::OpenResumePicker);
                    return;
                }
                _ => {}
            }
        }
        if self.chat_widget.is_read_only_view()
            && self.overlay.is_none()
            && self.chat_widget.no_modal_or_popup_active()
            && key_event.kind == KeyEventKind::Press
        {
            let modifiers = key_event.modifiers;
            if key_event.code == KeyCode::Esc && modifiers == KeyModifiers::NONE {
                self.open_agents_overview(app_server);
                return;
            }
            let quit = match key_event.code {
                KeyCode::Char('q' | 'Q') => {
                    modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT
                }
                KeyCode::Char('c' | 'C') => {
                    modifiers == KeyModifiers::CONTROL
                        || modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
                }
                _ => false,
            };
            if quit {
                self.app_event_tx.send(AppEvent::Exit(ExitMode::Immediate));
                return;
            }
            if self.chat_widget.is_external_writer_view()
                && matches!(key_event.code, KeyCode::Char('f' | 'F'))
                && (modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT)
            {
                self.chat_widget.fork_in_progress = true;
                self.app_event_tx
                    .send(AppEvent::ForkCurrentSession { name: None });
                return;
            }
            let recovery_key = if self.chat_widget.is_archived_view() {
                matches!(key_event.code, KeyCode::Char('u' | 'U'))
            } else {
                matches!(key_event.code, KeyCode::Char('r' | 'R'))
            };
            if recovery_key
                && (modifiers == KeyModifiers::NONE || modifiers == KeyModifiers::SHIFT)
                && let Some(thread_id) = self.current_displayed_thread_id()
            {
                if !self.chat_widget.is_archived_view() {
                    archived_thread::resume_displayed_thread(self, tui, app_server, thread_id)
                        .await;
                    return;
                }
                if let Err(error) = app_server.thread_unarchive(thread_id).await {
                    if app_server.thread_params_mode() != crate::ThreadParamsMode::Cloud
                        && crate::app_server_session::is_active_writer_error(&error)
                    {
                        archived_thread::resume_displayed_thread(self, tui, app_server, thread_id)
                            .await;
                        return;
                    }
                    // Another client may have restored it before its notification arrived.
                    let already_unarchived = error.chain().any(|cause| {
                        cause.to_string().contains(&format!(
                            "no archived rollout found for thread id {thread_id}"
                        ))
                    }) && app_server
                        .thread_read(thread_id, /*include_turns*/ false)
                        .await
                        .is_ok();
                    if !already_unarchived {
                        self.chat_widget
                            .add_error_message(format!("Failed to unarchive thread: {error:#}"));
                        return;
                    }
                }
                archived_thread::resume_after_unarchive(self, tui, app_server, thread_id).await;
                return;
            }
        }
        // Some terminals, especially on macOS, encode Option+Left/Right as Option+b/f unless
        // enhanced keyboard reporting is available. We only treat those word-motion fallbacks as
        // agent-switch shortcuts when the composer is empty so we never steal the expected
        // editing behavior for moving across words inside a draft.
        let allow_agent_word_motion_fallback = !self.enhanced_keys_supported
            && self.chat_widget.composer_text_with_pending().is_empty();
        if self.overlay.is_none()
            && self.chat_widget.no_modal_or_popup_active()
            // Alt+Left/Right are also natural word-motion keys in the composer. Keep agent
            // fast-switch available only once the draft is empty so editing behavior wins whenever
            // there is text on screen.
            && self.chat_widget.composer_text_with_pending().is_empty()
            && previous_agent_shortcut_matches(key_event, allow_agent_word_motion_fallback)
        {
            if let Some(thread_id) = self
                .adjacent_thread_id_with_backfill(app_server, AgentNavigationDirection::Previous)
                .await
            {
                let _ = self.select_agent_thread(tui, app_server, thread_id).await;
            }
            return;
        }
        if self.overlay.is_none()
            && self.chat_widget.no_modal_or_popup_active()
            // Mirror the previous-agent rule above: empty drafts may use these keys for thread
            // switching, but non-empty drafts keep them for expected word-wise cursor motion.
            && self.chat_widget.composer_text_with_pending().is_empty()
            && next_agent_shortcut_matches(key_event, allow_agent_word_motion_fallback)
        {
            if let Some(thread_id) = self
                .adjacent_thread_id_with_backfill(app_server, AgentNavigationDirection::Next)
                .await
            {
                let _ = self.select_agent_thread(tui, app_server, thread_id).await;
            }
            return;
        }
        if matches!(self.app_server_target, AppServerTarget::LocalDaemon { .. })
            && self.overlay.is_none()
            && self.chat_widget.no_modal_or_popup_active()
            && self.chat_widget.composer_is_empty()
            && self.active_side_parent_thread_id().is_none()
            && matches!(
                key_event,
                KeyEvent {
                    code: KeyCode::Char(c),
                    modifiers,
                    kind: KeyEventKind::Press,
                    ..
                } if modifiers.contains(KeyModifiers::CONTROL) && c.eq_ignore_ascii_case(&'c')
            )
        {
            let mut running_thread_id = if self.chat_widget.is_agent_turn_running() {
                self.chat_widget.thread_id()
            } else {
                None
            };
            let mut running_side_thread_id = running_thread_id
                .filter(|thread_id| self.threads.side_threads.contains_key(thread_id));
            if running_side_thread_id.is_none() {
                running_side_thread_id = self.running_side_thread_id().await;
            }
            if running_thread_id.is_none() {
                running_thread_id = running_side_thread_id;
            }

            if let Some(thread_id) = running_thread_id {
                let allow_background = running_side_thread_id.is_none()
                    && !self.chat_widget.has_queued_follow_up_messages();
                self.chat_widget.show_selection_view(SelectionViewParams {
                    title: Some("Task is still running".to_string()),
                    subtitle: Some("Choose what happens to the current task.".to_string()),
                    footer_hint: Some(standard_popup_hint_line()),
                    items: [
                        (
                            "Cancel task",
                            "Stop the current task and stay in Codex",
                            RunningTaskExitAction::CancelTask,
                        ),
                        (
                            "Run in background",
                            "Exit Codex and leave the task running",
                            RunningTaskExitAction::RunInBackground,
                        ),
                        (
                            "Exit",
                            "Stop the current task and exit Codex",
                            RunningTaskExitAction::Exit,
                        ),
                    ]
                    .into_iter()
                    .filter(|(_, _, action)| {
                        allow_background || *action != RunningTaskExitAction::RunInBackground
                    })
                    .map(|(name, description, action)| SelectionItem {
                        name: name.to_string(),
                        description: Some(description.to_string()),
                        actions: vec![Box::new(move |tx| {
                            tx.send(AppEvent::RunningTaskExit { action, thread_id });
                        })],
                        dismiss_on_select: true,
                        ..Default::default()
                    })
                    .collect(),
                    ..SelectionViewParams::picker()
                });
                return;
            }
        }

        if side_return_shortcut_matches(key_event)
            && self
                .maybe_return_from_side(tui, app_server, key_event)
                .await
        {
            return;
        }

        let app_keymap_shortcuts_available = self.app_keymap_shortcuts_available();
        if app_keymap_shortcuts_available
            && self
                .handle_shared_app_keymap_action(tui, app_server, key_event)
                .await
        {
            return;
        }

        let find_transcript = self.keymap.app.find_transcript.is_pressed(key_event);
        let select_transcript = self.keymap.app.select_transcript.is_pressed(key_event);
        if app_keymap_shortcuts_available
            && (self.keymap.app.open_transcript.is_pressed(key_event)
                || find_transcript
                || select_transcript)
        {
            self.scrollback_has_older_history = self
                .chat_widget
                .thread_id()
                .is_some_and(|thread_id| app_server.has_older_history(thread_id));
            self.open_transcript_overlay(tui);
            if find_transcript && let Some(Overlay::Transcript(overlay)) = &mut self.overlay {
                overlay.set_keymap_bindings(&self.keymap);
                overlay.begin_search();
            }
            if select_transcript && let Some(Overlay::Transcript(overlay)) = &mut self.overlay {
                overlay.set_keymap_bindings(&self.keymap);
                overlay.begin_select_mode();
            }
            return;
        }

        if self.overlay.is_none() && self.chat_widget.no_modal_or_popup_active() {
            if self
                .chat_widget
                .blocked_thread_command_center_key_pressed(key_event)
            {
                self.open_agents_overview_from_key(
                    app_server,
                    crate::key_hint::KeyBinding::from_event(key_event),
                );
                return;
            }
            if self.chat_widget.is_read_only_view() {
                return;
            }
        }

        if self.scrollback_cycle_pending()
            && !crate::key_hint::ctrl(KeyCode::Char('c')).is_press(key_event)
        {
            let action = self
                .chat_widget
                .handle_restricted_key(key_event, RestrictedInputMode::DraftHandoff);
            self.handle_widget_key_action(tui, action);
            return;
        }

        if self.should_handle_unavailable_thread_key(key_event) {
            self.chat_widget
                .handle_restricted_key(key_event, RestrictedInputMode::UnavailableThread);
            return;
        }

        if matches!(key_event.code, KeyCode::Esc)
            && matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        {
            // Esc primes/advances backtracking only in normal (not working) mode
            // with the composer focused and empty. In any other state, forward
            // Esc so the active UI (e.g. status indicator, modals, popups)
            // handles it.
            if self.should_handle_backtrack_esc(key_event) {
                self.chat_widget.prepare_composer_sparkle_key(key_event);
                if key_event.kind == KeyEventKind::Press {
                    self.handle_backtrack_esc_key(tui);
                }
            } else if self.should_reject_side_backtrack_esc(key_event) {
                self.reject_side_backtrack_esc();
            } else {
                let action = self
                    .chat_widget
                    .handle_key_event_with_activation_key(key_event, activation_key);
                self.handle_widget_key_action(tui, action);
            }
            return;
        }

        match key_event {
            // Enter confirms backtrack when primed + count > 0. Otherwise pass to widget.
            KeyEvent {
                code: KeyCode::Enter,
                kind: KeyEventKind::Press,
                ..
            } if self.backtrack.primed
                && self.backtrack.nth_user_message != usize::MAX
                && self.chat_widget.composer_is_empty() =>
            {
                if let Some(selection) = self.confirm_backtrack_from_main() {
                    self.apply_backtrack_selection(selection);
                    tui.frame_requester().schedule_frame();
                }
            }
            KeyEvent {
                kind: KeyEventKind::Press | KeyEventKind::Repeat,
                ..
            } => {
                // Any non-Esc key press should cancel a primed backtrack.
                // This avoids stale "Esc-primed" state after the user starts typing
                // (even if they later backspace to empty).
                if key_event.code != KeyCode::Esc && self.backtrack.primed {
                    if self.backtrack.overlay_preview_active {
                        self.cancel_transcript_browsing(tui);
                    } else {
                        self.reset_backtrack_state();
                    }
                }
                let action = self
                    .chat_widget
                    .handle_key_event_with_activation_key(key_event, activation_key);
                self.handle_widget_key_action(tui, action);
            }
            _ => {
                self.chat_widget
                    .handle_key_event_with_activation_key(key_event, activation_key);
            }
        };
    }

    pub(super) fn is_side_toggle(&self, key: KeyEvent) -> bool {
        let bindings = &self.keymap.app.toggle_side_conversation;
        bindings.is_pressed(key)
            || bindings.contains(&crate::key_hint::ctrl(KeyCode::Char('/')))
                && crate::key_hint::ctrl(KeyCode::Char('7')).is_press(key)
    }

    pub(crate) async fn handle_shared_app_keymap_action(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        key_event: KeyEvent,
    ) -> bool {
        if self.keymap.app.open_warnings.is_pressed(key_event) {
            self.verify_managed_daemon().await;
            self.open_warnings();
            return true;
        }
        if self.is_side_toggle(key_event) {
            if let Some(parent) = self.current_displayed_thread_id()
                && self.sidebar_parent() == Some(parent)
                && self.can_cycle_scrollback_chats()
                && app_server.can_list_saved_side_chats(parent)
            {
                self.discover_saved_chats(app_server, parent, /*cycle*/ true);
                tui.frame_requester().schedule_frame();
            } else {
                self.advance_conversation(tui, app_server).await;
            }
            return true;
        }

        if self.keymap.app.toggle_vim_mode.is_pressed(key_event) {
            self.chat_widget.toggle_vim_mode_and_notify();
            return true;
        }

        if self.keymap.app.toggle_fast_mode.is_pressed(key_event)
            && self.chat_widget.can_toggle_fast_mode_from_keybinding()
        {
            self.chat_widget.toggle_fast_mode_from_ui();
            return true;
        }

        if self.keymap.app.toggle_raw_output.is_pressed(key_event) {
            let enabled = !self.chat_widget.raw_output_mode();
            self.apply_raw_output_mode(tui, enabled, /*notify*/ false);
            return true;
        }

        if self.keymap.app.open_agents.is_pressed(key_event) {
            self.open_agents_overview(app_server);
            return true;
        }

        if self.keymap.app.open_external_editor.is_pressed(key_event) {
            if self.overlay.is_none()
                && self.chat_widget.can_launch_external_editor()
                && self.chat_widget.external_editor_state() == ExternalEditorState::Closed
            {
                self.request_external_editor_launch(tui);
            }
            return true;
        }

        if self.keymap.app.clear_terminal.is_pressed(key_event) {
            // Leave cached history intact and let the unavailable-thread input path handle this key.
            if self.should_handle_unavailable_thread_key(key_event) {
                return false;
            }
            if !self.chat_widget.can_run_ctrl_l_clear_now() {
                return true;
            }
            if let Err(err) = self.clear_terminal_ui(tui, /*redraw_header*/ false) {
                tracing::warn!(error = %err, "failed to clear terminal UI");
                self.chat_widget
                    .add_error_message(format!("Failed to clear terminal UI: {err}"));
            } else {
                self.start_cleared_display(tui);
                tui.frame_requester().schedule_frame();
            }
            return true;
        }

        false
    }

    fn should_handle_unavailable_thread_key(&self, key_event: KeyEvent) -> bool {
        !self.chat_widget.has_active_view()
            && self
                .current_displayed_thread_id()
                .is_some_and(|id| self.thread_unavailable(id))
            && !(key_event.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key_event.code, KeyCode::Char('c' | 'd')))
    }

    pub(crate) fn should_handle_backtrack_esc(&self, key_event: KeyEvent) -> bool {
        !self.chat_widget.is_read_only_view()
            && !self.chat_widget.has_provider_error()
            && !self.chat_widget.side_conversation_active()
            && !self.chat_widget.shortcut_overlay_visible()
            && self.chat_widget.is_normal_backtrack_mode()
            && self.chat_widget.composer_is_empty()
            && !self.chat_widget.should_handle_vim_insert_escape(key_event)
    }

    pub(super) fn should_reject_side_backtrack_esc(&self, key_event: KeyEvent) -> bool {
        self.chat_widget.side_conversation_active()
            && !self.chat_widget.shortcut_overlay_visible()
            && self.chat_widget.is_normal_backtrack_mode()
            && self.chat_widget.composer_is_empty()
            && !self.chat_widget.should_handle_vim_insert_escape(key_event)
    }

    pub(super) fn reject_side_backtrack_esc(&mut self) {
        self.reset_backtrack_state();
        self.chat_widget
            .add_error_message(SIDE_EDIT_PREVIOUS_UNAVAILABLE_MESSAGE.to_string());
    }

    fn app_keymap_shortcuts_available(&self) -> bool {
        self.overlay.is_none() && self.chat_widget.no_modal_or_popup_active()
    }

    pub(super) fn refresh_status_line(&mut self) {
        self.chat_widget.refresh_status_line();
    }
}

#[cfg(test)]
#[path = "input_ownership_tests.rs"]
mod ownership_tests;

#[cfg(test)]
mod tests {
    use super::super::test_support::make_test_app;

    #[tokio::test]
    async fn app_keymap_shortcuts_are_disabled_while_keymap_view_is_active() {
        let mut app = make_test_app().await;
        assert!(app.app_keymap_shortcuts_available());

        let keymap = app.keymap.clone();
        app.chat_widget.open_keymap_debug(&keymap);

        assert!(!app.app_keymap_shortcuts_available());
    }
}
