use super::UserInputRequest;
use crate::app::app_server_requests::ResolvedAppServerRequest;
use crate::bottom_pane::ApprovalRequest;
use crate::bottom_pane::McpServerElicitationFormRequest;
use crate::key_hint::KeyBinding;
use crate::keymap::KeymapContextSet;
use crate::render::renderable::Renderable;
use crate::terminal_program_status::ProgramStatusKind;
use crossterm::event::KeyEvent;
use std::time::Instant;

use super::CancellationEvent;

/// Reason an active bottom-pane view finished.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ViewCompletion {
    Accepted,
    Cancelled,
}

/// How a view is placed over the preceding view in the bottom-pane stack.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ViewPresentation {
    #[default]
    Inline,
    Centered,
}

/// Trait implemented by every view that can be shown in the bottom pane.
pub(crate) trait BottomPaneView: Renderable {
    /// Main screens declare their normal opener here. Both hosts then record
    /// visits and route Back/Forward. Transient prompts and pickers stay local.
    fn main_screen(&self) -> Option<crate::app::MainScreen> {
        None
    }

    /// A nested interaction (such as a rename editor) keeps its screen in
    /// history but owns its keys until the interaction ends.
    fn owns_nested_input(&self) -> bool {
        false
    }

    fn active_keymap_contexts(&self) -> KeymapContextSet {
        let contexts = self.keymap_contexts();
        if self.main_screen().is_some() && !self.owns_nested_input() {
            contexts.with_view_navigation()
        } else {
            contexts
        }
    }

    /// Centered views preserve the preceding view as their backdrop.
    fn presentation(&self) -> ViewPresentation {
        ViewPresentation::Inline
    }

    /// Refresh an open configuration panel, including one below a child editor.
    /// Returns whether this view contains a configuration panel.
    fn update_config_panel(&mut self, _update: &crate::config_panel::ConfigPanelUpdate) -> bool {
        false
    }

    /// Acknowledge that a queued configuration editor has opened.
    fn config_editor_opened(&mut self) {}

    /// Mark a queued editor activation inactive after a non-key interaction.
    fn interrupt_config_editor_transition(&mut self) {}

    /// Handle a key event while the view is active. A redraw is always
    /// scheduled after this call.
    fn handle_key_event(&mut self, _key_event: KeyEvent) {}

    /// Handle a configured action while preserving the physical key that triggered it.
    fn handle_key_event_with_activation_key(
        &mut self,
        key_event: KeyEvent,
        _activation_key: Option<KeyBinding>,
    ) {
        self.handle_key_event(key_event);
    }

    /// Observe a press or repeat while another view is on top without handling it as input.
    fn observe_key_event_while_covered(
        &mut self,
        _key_event: KeyEvent,
        _activation_key: KeyBinding,
    ) {
    }

    /// Observe key releases that the bottom pane otherwise filters before view dispatch.
    fn handle_key_release(&mut self, _key_event: KeyEvent) {}

    /// Discard a count when the focused input's key chord is canceled.
    fn cancel_vim_count(&mut self) {}

    /// Return the keymap contexts whose handlers are active in this view.
    fn keymap_contexts(&self) -> KeymapContextSet {
        KeymapContextSet::default()
    }

    /// Whether this local-only view can continue handling input while disconnected.
    fn accepts_input_when_disconnected(&self) -> bool {
        false
    }

    /// Return `true` if the view has finished and should be removed.
    fn is_complete(&self) -> bool {
        false
    }

    /// Return the completion reason once the view has finished.
    fn completion(&self) -> Option<ViewCompletion> {
        None
    }

    /// Return true when this view should be removed after a child view is accepted.
    fn dismiss_after_child_accept(&self) -> bool {
        false
    }

    /// Clear any pending child-flow cleanup marker after a child view is cancelled.
    fn clear_dismiss_after_child_accept(&mut self) {}

    /// Stable identifier for views that need external refreshes while open.
    fn view_id(&self) -> Option<&'static str> {
        self.main_screen().map(|screen| screen.id)
    }

    /// Actual item index for list-based views that want to preserve selection
    /// across external refreshes.
    fn selected_index(&self) -> Option<usize> {
        None
    }

    /// Current toggle values for list items that preserve local choices across refreshes.
    fn selection_toggle_states(&self) -> Vec<Option<super::SelectionToggleState>> {
        Vec::new()
    }

    /// Mark one previously emitted toggle action as complete.
    fn complete_selection_toggle(&mut self, _index: usize) {}

    /// Current query for searchable list views that preserve filtering across refreshes.
    fn search_query(&self) -> Option<&str> {
        None
    }

    /// Apply a matching background suggestion when this view supports text prefills.
    fn apply_text_suggestion(
        &mut self,
        _request_id: uuid::Uuid,
        _suggestion: Option<&str>,
    ) -> bool {
        false
    }

    /// Active tab id for tabbed list-based views.
    #[allow(dead_code)]
    fn active_tab_id(&self) -> Option<&str> {
        None
    }

    /// Handle Ctrl-C while this view is active.
    fn on_ctrl_c(&mut self) -> CancellationEvent {
        CancellationEvent::NotHandled
    }

    /// Return true if Esc should be routed through `handle_key_event` instead
    /// of the `on_ctrl_c` cancellation path.
    fn prefer_esc_to_handle_key_event(&self) -> bool {
        false
    }

    /// Return true when this key event will interrupt the active agent turn.
    fn will_interrupt_turn_on_key_event(&self, _key_event: KeyEvent) -> bool {
        false
    }

    /// Optional paste handler. Return true if the view modified its state and
    /// needs a redraw.
    fn handle_paste(&mut self, _pasted: String) -> bool {
        false
    }

    /// Flush any pending paste-burst state. Return true if state changed.
    ///
    /// This lets a modal that reuses `ChatComposer` participate in the same
    /// time-based paste burst flushing as the primary composer.
    fn flush_paste_burst_if_due(&mut self) -> bool {
        false
    }

    /// Whether the view is currently holding paste-burst transient state.
    ///
    /// When `true`, the bottom pane will schedule a short delayed redraw to
    /// give the burst time window a chance to flush.
    fn is_in_paste_burst(&self) -> bool {
        false
    }

    /// Process time-based state immediately before rendering.
    ///
    /// Return true when state changed and the bottom pane should redraw or
    /// complete the active view.
    fn pre_draw_tick(&mut self, _now: Instant) -> bool {
        false
    }

    /// A queued prompt replaced the previous one. Ignore old input until the next draw.
    fn queued_prompt_needs_draw(&self) -> bool {
        false
    }

    /// The patch whose inline review should end when this prompt is answered.
    fn current_patch_approval(&self) -> Option<&super::ApplyPatchApprovalRequest> {
        None
    }

    /// Try to handle approval request; return the original value if not
    /// consumed.
    fn try_consume_approval_request(
        &mut self,
        request: ApprovalRequest,
    ) -> Option<ApprovalRequest> {
        Some(request)
    }

    /// Try to handle request_user_input; return the original value if not
    /// consumed.
    fn try_consume_user_input_request(
        &mut self,
        request: UserInputRequest,
    ) -> Option<UserInputRequest> {
        Some(request)
    }

    /// Try to handle a supported MCP server elicitation form request; return the original value if
    /// not consumed.
    fn try_consume_mcp_server_elicitation_request(
        &mut self,
        request: McpServerElicitationFormRequest,
    ) -> Option<McpServerElicitationFormRequest> {
        Some(request)
    }

    /// A sign-in prompt can belong to an inactive subagent.
    fn sign_in_target(&self) -> Option<&super::AppLinkElicitationTarget> {
        None
    }

    /// Return true when this view already presents the matching app-server request.
    fn matches_app_server_request(&self, _request: &ResolvedAppServerRequest) -> bool {
        false
    }

    /// Dismiss a request that was resolved by another client.
    ///
    /// Returns `true` when the view changed state.
    fn dismiss_app_server_request(&mut self, _request: &ResolvedAppServerRequest) -> bool {
        false
    }

    /// Whether this view means the session is blocked waiting for the user.
    ///
    /// Views that return `true` surface an "Action Required" terminal title
    /// instead of the normal working spinner so terminal tabs clearly show that
    /// Codex needs user input.
    fn terminal_title_requires_action(&self) -> bool {
        false
    }

    /// Classify interactive requests that prevent the agent from continuing.
    ///
    /// Ordinary settings and navigation views do not block a running agent.
    fn program_status_blocked_kind(&self) -> Option<ProgramStatusKind> {
        None
    }

    /// Return the next time-based redraw this view needs while it is active.
    fn next_frame_delay(&self) -> Option<std::time::Duration> {
        None
    }
}
