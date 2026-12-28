//! Drive terminal dispatch in its existing precedence order. UI decisions and painting
//! live in synchronous functions. Only the explicit transitions here may suspend between
//! them. A transition that declines input must resume at the next stage, never restart
//! routing or consume the activation key twice.

use super::*;

pub(super) struct IncomingEvent {
    pub(super) event: TuiEvent,
    pub(super) base_command_copy: BaseCommandCopy,
    pub(super) queued_prompt_needs_draw: bool,
}

pub(super) struct PreparedInput {
    pub(super) event: TuiEvent,
    pub(super) base_command_copy: BaseCommandCopy,
    pub(super) queued_prompt_needs_draw: bool,
    pub(super) composer_paste: bool,
    pub(super) guide_owns_input: bool,
}

pub(super) struct InputFrame {
    pub(super) screen_size: Size,
    pub(super) draws_history: bool,
    pub(super) defer_inline_draw: bool,
}

pub(super) enum InputTarget {
    Handled,
    Exit,
    Workspace {
        key: KeyEvent,
        base_command_copy: BaseCommandCopy,
    },
    Document(TuiEvent, BaseCommandCopy),
    SharedKey(KeyEvent),
    Conversation {
        input: PreparedInput,
        frame: InputFrame,
    },
}

pub(super) enum PassivePress {
    Outside,
    Handled,
    Focus {
        peer: ThreadId,
        draft_cursor: Option<usize>,
        thread_id: ThreadId,
        area: Rect,
        press: crossterm::event::MouseEvent,
    },
}

pub(super) enum InputAction {
    Handled,
    ToggleVoice(KeyEvent),
    Mute,
    Key {
        key: KeyEvent,
        overview_was_open: bool,
        dot_draft: Option<String>,
    },
}

impl App {
    pub(crate) async fn handle_tui_event(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        event: TuiEvent,
    ) -> Result<AppRunControl> {
        let Some(incoming) = self.begin_tui_event(tui, app_server, event) else {
            return Ok(AppRunControl::Continue);
        };
        if Box::pin(sidebar_close::handle(
            self,
            tui,
            app_server,
            &incoming.event,
        ))
        .await
            || self.handle_pane_resize(tui, &incoming.event).await
        {
            return Ok(AppRunControl::Continue);
        }
        let Some(input) = self.prepare_tui_event(tui, app_server, incoming)? else {
            return Ok(AppRunControl::Continue);
        };
        if self.handle_divider_event(tui, &input.event).await? {
            return Ok(AppRunControl::Continue);
        }
        let (mut input, frame) = match self.route_tui_event(tui, app_server, input)? {
            InputTarget::Handled => return Ok(AppRunControl::Continue),
            InputTarget::Exit => return Ok(AppRunControl::Exit(ExitReason::UserRequested)),
            InputTarget::Workspace {
                key,
                base_command_copy,
            } => {
                Box::pin(self.handle_workspace_key_with_copy(
                    tui,
                    app_server,
                    key,
                    base_command_copy,
                ))
                .await;
                return Ok(AppRunControl::Continue);
            }
            InputTarget::Document(event, base_command_copy) => {
                Box::pin(self.handle_document_input(
                    tui,
                    app_server,
                    &base_command_copy.selection_event(&event),
                ))
                .await;
                return Ok(AppRunControl::Continue);
            }
            InputTarget::SharedKey(key) => {
                self.handle_shared_app_keymap_action(tui, app_server, key)
                    .await;
                return Ok(AppRunControl::Continue);
            }
            InputTarget::Conversation { input, frame } => (input, frame),
        };

        if let TuiEvent::Key(mut key_event) = input.event {
            if self.cancel_dot_open(tui, app_server, &key_event).await {
                tui.frame_requester().schedule_frame();
                return Ok(AppRunControl::Continue);
            }
            let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
            if self.should_recover_vim_insert_escape(tui, key_event)
                && !(tui.is_owned_screen()
                    && crate::transcript_view::JumpTarget::from_key(key_event).is_some())
            {
                // A held Alt motion is one physical key, not Escape followed by a command.
                if self
                    .chat_widget
                    .consume_view_transition_key_event(key_event)
                {
                    return Ok(AppRunControl::Continue);
                }
                // Restore both strokes before chords or global shortcuts can consume them.
                if let Some(escape) = self.route_key_chord_event(tui, escape) {
                    self.handle_key_event(tui, app_server, escape).await;
                }
                key_event.modifiers.remove(KeyModifiers::ALT);
            }
            let Some(key) = self.route_conversation_key(tui, key_event, &input) else {
                return Ok(AppRunControl::Continue);
            };
            if self.handle_side_focus_key(tui, app_server, key).await {
                return Ok(AppRunControl::Continue);
            }
            input.event = TuiEvent::Key(key);
        }
        if !input.composer_paste
            && Box::pin(self.handle_sidebar_input(
                tui,
                app_server,
                &input.event,
                input.base_command_copy,
            ))
            .await
        {
            return Ok(AppRunControl::Continue);
        }
        if let TuiEvent::Key(key) = &input.event
            && self.request_view_navigation(tui, *key, input.base_command_copy)
        {
            return Ok(AppRunControl::Continue);
        }
        match self.passive_pane_press(tui, app_server, &input.event)? {
            PassivePress::Outside => {}
            PassivePress::Handled => return Ok(AppRunControl::Continue),
            PassivePress::Focus {
                peer,
                draft_cursor,
                thread_id,
                area,
                press,
            } => {
                if let Err(err) = self.toggle_side_conversation(tui, app_server).await {
                    self.chat_widget.add_error_message(err.to_string());
                } else if self.current_displayed_thread_id() == Some(thread_id) {
                    self.app_event_tx.send(AppEvent::SidePanePressAfterReplay {
                        peer,
                        draft_cursor,
                        thread_id,
                        area,
                        press,
                    });
                }
                return Ok(AppRunControl::Continue);
            }
        }
        self.cancel_primed_browsing_for_event(&input.event);
        // Route against the last presented frame, before transcript input can redraw it.
        if matches!(input.event, TuiEvent::Key(_) | TuiEvent::Mouse(_))
            && self.try_model_welcome(tui, app_server, &input.event).await
        {
            return Ok(AppRunControl::Continue);
        }

        match self.dispatch_tui_event(tui, app_server, input, frame)? {
            InputAction::Handled => {}
            InputAction::ToggleVoice(key) => self.toggle_voice_from_key(tui, key).await,
            InputAction::Mute => {
                self.control_voice(crate::app_event::VoiceControl::Mute)
                    .await
            }
            InputAction::Key {
                key,
                overview_was_open,
                dot_draft,
            } => {
                self.handle_key_event(tui, app_server, key).await;
                self.sync_shortcut_guide_keyboard_mode(tui);
                if overview_was_open
                    && self
                        .chat_widget
                        .selected_index_for_present_view(agents_overview::AGENTS_OVERVIEW_VIEW_ID)
                        .is_none()
                {
                    self.cancel_cloud_inventory_refresh(app_server).await;
                }
                if let Some(previous) = dot_draft {
                    self.dot_draft_edited(&previous, tui);
                }
            }
        }
        Ok(AppRunControl::Continue)
    }
}
