//! The docked Command Center requires the owned transcript renderer.
//! Its view stays in the workspace when focus moves to the conversation.

use super::App;
use super::agents_overview_view::AgentsOverviewView;
use super::agents_overview_view::StartingTask;
use super::sidebar::PaneFocus;
use super::sidebar::SidebarPane;
use crate::activation_key_guard::ActivationKeyGuard;
use crate::activation_key_guard::ActivationKeySuppression;
use crate::app_event::AppEvent;
use crate::app_event::ExitMode;
use crate::app_server_session::AppServerSession;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::CancellationEvent;
use crate::chatwidget::ChatWidget;
use crate::key_hint::KeyBinding;
use crate::key_hint::KeyBindingListExt;
use crate::render::renderable::Renderable;
use crate::text_selection::BaseCommandCopy;
use crate::tui::Tui;
use std::time::Instant;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
use uuid::Uuid;

/// Navigation updates the dock immediately. Only these transitions need the app driver.
#[must_use]
enum WorkspaceAction {
    Handled,
    ToggleVoice(KeyEvent),
    FocusMain(KeyBinding),
    HideSidebars(KeyEvent),
    Close,
}

pub(super) fn dispatch_docked_key(
    view: &mut AgentsOverviewView,
    widget: &mut ChatWidget,
    key: KeyEvent,
    activation: Option<KeyBinding>,
) {
    view.handle_task_key(key, || {
        widget.set_view_transition_key_guard(ActivationKeyGuard::for_task_action(
            activation.unwrap_or_else(|| KeyBinding::from_event(key)),
            Instant::now(),
        ));
    });
}

const CENTER_WIDTH: u16 = 36;
// One column for the divider and one for padding before the conversation.
const GUTTER_WIDTH: u16 = 2;
const MIN_CHAT_WIDTH: u16 = 48;
const MIN_SPLIT_WIDTH: u16 = CENTER_WIDTH + GUTTER_WIDTH + MIN_CHAT_WIDTH;

fn split_areas(viewport: Rect, width: Option<u16>, fraction: f64) -> Option<(Rect, Rect)> {
    if viewport.width < MIN_SPLIT_WIDTH {
        return None;
    }
    let width = center_width(i32::from(width.unwrap_or(CENTER_WIDTH)), viewport.width);
    let [center, _, conversation] = Layout::horizontal([
        Constraint::Length((f64::from(width) * fraction).round() as u16),
        Constraint::Length(GUTTER_WIDTH),
        Constraint::Min(MIN_CHAT_WIDTH),
    ])
    .areas(viewport);
    Some((center, conversation))
}

/// Keep the dock visible while session preparation borrows the app and the draft owns input.
pub(crate) struct DraftCommandCenter {
    view: Box<AgentsOverviewView>,
    width: Option<u16>,
}

impl DraftCommandCenter {
    pub(crate) fn set_starting_directory(&mut self, cwd: &std::path::Path) {
        if let Some(task) = &mut self.view.starting_task {
            cwd.clone_into(&mut task.cwd);
        }
    }

    pub(crate) fn cancel_start(&mut self) {
        self.view.starting_task = None;
    }

    pub(crate) fn areas(&self, viewport: Rect) -> Option<(Rect, Rect)> {
        split_areas(viewport, self.width, /*fraction*/ 1.0)
    }

    pub(crate) fn paint(&self, frame: &mut crate::custom_terminal::Frame<'_>) -> Rect {
        let viewport = frame.area();
        let Some((center, conversation)) = self.areas(viewport) else {
            return viewport;
        };
        self.view.render(center, frame.buffer);
        super::side_pane::paint_divider(
            frame,
            center.right(),
            /*drag*/ None,
            /*highlight_divider*/ false,
        );
        conversation
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Center,
    Conversation,
}

#[derive(Default)]
pub(super) struct Workspace {
    pub(super) view: Option<AgentsOverviewView>,
    /// None while the dock is closed.
    focus: Option<Pane>,
    pub(super) motion: super::pane_motion::PaneMotion,
    pub(super) fraction: Option<f64>,
    pub(super) width: Option<u16>,
}

impl Workspace {
    pub(super) fn is_open(&self) -> bool {
        self.focus.is_some()
    }

    pub(super) fn focus_center(&mut self) {
        self.focus = Some(Pane::Center);
        if let Some(view) = &self.view {
            view.follow_keyboard_selection();
        }
    }

    pub(super) fn dock_id(&self) -> Option<Uuid> {
        self.focus?;
        self.view.as_ref()?.dock_id
    }

    pub(super) fn replace_view(&mut self, mut view: AgentsOverviewView) {
        view.dock_id = Some(self.dock_id().unwrap_or_else(Uuid::new_v4));
        if self.focus == Some(Pane::Conversation)
            && let Some(previous) = &self.view
        {
            view.follow_changed_conversation(previous);
        }
        self.view = Some(view);
    }

    pub(super) fn selected_index(&self) -> Option<usize> {
        self.view.as_ref()?.selected_index()
    }
}

pub(super) fn center_width(width: i32, total: u16) -> u16 {
    width.clamp(
        24,
        i32::from(total.saturating_sub(MIN_CHAT_WIDTH + GUTTER_WIDTH).max(24)),
    ) as u16
}

impl App {
    fn command_center_motion(&self) -> crate::motion::MotionMode {
        crate::motion::MotionMode::from_animations_enabled(self.local_settings.tui.animations)
    }

    pub(super) fn draft_command_center(
        &self,
        tui: &Tui,
        name: Option<&str>,
    ) -> Option<DraftCommandCenter> {
        let workspace = &self.agents_overview.workspace;
        if !workspace.is_open() {
            return None;
        }
        let mut view = Box::new(workspace.view.as_ref()?.clone());
        view.dock_focused = Some(false);
        view.hint_focus = crate::footer_hint::HintFocus::Inactive;
        view.dock_motion = Some((self.command_center_motion(), tui.frame_requester()));
        let name = name.filter(|name| !name.trim().is_empty());
        view.starting_task = name.map(|name| StartingTask {
            name: name.to_owned(),
            started_at: Instant::now(),
            cwd: self.chat_widget.config_ref().cwd.to_path_buf(),
        });
        Some(DraftCommandCenter {
            view,
            width: workspace.width,
        })
    }

    /// Both blank gutter cells belong to the painted outer divider. The task
    /// details separator inside the center is not a workspace resize handle.
    pub(super) fn center_divider_area(&self, viewport: Rect) -> Option<Rect> {
        let workspace = &self.agents_overview.workspace;
        if !workspace.is_open()
            || self.overlay.is_some()
            || self.chat_widget.has_active_view()
            || viewport.width < MIN_SPLIT_WIDTH
            || workspace.fraction != Some(1.0)
        {
            return None;
        }
        let center = self.conversation_frame.command_center?;
        // Between input and paint, only a captured drag may be ahead of the painted center.
        (center.right().saturating_add(GUTTER_WIDTH) <= viewport.right()
            && (self.divider_drag.is_some() || self.workspace_areas(viewport).0 == Some(center)))
        .then(|| Rect::new(center.right(), center.y, GUTTER_WIDTH, center.height))
    }

    pub(super) fn main_screen(&self) -> Option<super::MainScreen> {
        if let Some(screen) = self.chat_widget.main_screen() {
            return Some(screen);
        }
        let workspace = &self.agents_overview.workspace;
        workspace
            .view
            .as_ref()
            .filter(|_| self.workspace_center_focused())?
            .main_screen()
    }

    pub(super) fn finish_main_screen(&mut self) {
        // The standalone center can complete a selection underneath a prompt.
        if !self.agents_overview.workspace.is_open() && self.agents_overview_present() {
            if let Ok(mut state) = self.agents_overview.view_state.lock() {
                state.completion = Some(crate::bottom_pane::ViewCompletion::Accepted);
            }
            self.chat_widget.pre_draw_tick();
        } else {
            self.chat_widget.dismiss_main_screen();
        }
    }

    fn workspace_center_focused(&self) -> bool {
        self.agents_overview.workspace.focus == Some(Pane::Center)
    }

    pub(super) fn workspace_center_owns_input(&self) -> bool {
        self.workspace_center_focused()
            && self.overlay.is_none()
            && !self.chat_widget.has_active_view()
    }

    pub(super) fn can_hide_all_sidebars(&self) -> bool {
        if !self.main_composer_shortcut_available() {
            return false;
        }
        let workspace = &self.agents_overview.workspace;
        if self.workspace_center_owns_input() {
            return workspace
                .view
                .as_ref()
                .is_some_and(|view| view.can_return_to_chat);
        }
        workspace.is_open() || self.sidebar().is_some_and(SidebarPane::can_hide)
    }

    pub(super) fn workspace_chat_area(&self, viewport: Rect) -> Rect {
        if self.agents_overview.workspace.is_open()
            || self
                .agents_overview
                .workspace
                .fraction
                .is_some_and(|fraction| fraction > 0.0)
        {
            self.workspace_areas(viewport).1.unwrap_or_default()
        } else {
            viewport
        }
    }

    pub(super) fn workspace_areas(&self, viewport: Rect) -> (Option<Rect>, Option<Rect>) {
        let workspace = &self.agents_overview.workspace;
        let width = self
            .divider_drag
            .and_then(|drag| drag.center_preview(viewport))
            .or(workspace.width);
        if let Some((center, conversation)) =
            split_areas(viewport, width, workspace.fraction.unwrap_or(1.0))
        {
            (Some(center), Some(conversation))
        } else if self.workspace_center_owns_input() {
            (Some(viewport), None)
        } else {
            (None, Some(viewport))
        }
    }

    pub(super) fn focus_workspace_composer(&mut self, tui: &mut Tui) {
        if self.agents_overview.workspace.is_open() {
            self.agents_overview.workspace.focus = Some(Pane::Conversation);
        }
        if self.panel_focus() == Some(PaneFocus::Sidebar) {
            let pane = self.sidebar_mut();
            if let Some(content) = pane.visible_content() {
                pane.show(content, PaneFocus::Main);
            }
        }
        self.cancel_transcript_browsing(tui);
        self.transcript_view.end_select_mode();
        self.end_transcript_selection();
        self.transcript_view.cancel_search();
        self.transcript_view.clear_activity_focus();
        self.cancel_pending_key_chord();
    }

    pub(super) async fn close_command_center(&mut self, tui: &mut Tui, server: &AppServerSession) {
        self.agents_overview.workspace.focus = None;
        self.focus_workspace_composer(tui);
        self.conversation_frame = Default::default();
        self.cancel_cloud_inventory_refresh(server).await;
        self.leave_reconnect_overview();
    }

    #[cfg(test)]
    pub(super) async fn handle_workspace_key(
        &mut self,
        tui: &mut Tui,
        app_server: &mut AppServerSession,
        key: KeyEvent,
    ) {
        self.handle_workspace_key_with_copy(tui, app_server, key, BaseCommandCopy::Allowed)
            .await;
    }

    pub(super) async fn handle_workspace_key_with_copy(
        &mut self,
        tui: &mut Tui,
        app_server: &mut AppServerSession,
        key: KeyEvent,
        base_command_copy: BaseCommandCopy,
    ) {
        if self.cancel_dot_open(tui, app_server, &key).await {
            tui.frame_requester().schedule_frame();
            return;
        }
        let mut action = self.dispatch_workspace_key(tui, key, base_command_copy);
        loop {
            match action {
                WorkspaceAction::Handled => return,
                WorkspaceAction::ToggleVoice(key) => self.toggle_voice_from_key(tui, key).await,
                WorkspaceAction::FocusMain(activation) => {
                    if let Err(err) = self.focus_main_composer(tui, app_server).await {
                        self.chat_widget.add_error_message(err.to_string());
                        return;
                    }
                    self.return_to_workspace_composer(tui, activation);
                }
                WorkspaceAction::HideSidebars(key) => {
                    if Box::pin(self.handle_side_focus_key(tui, app_server, key)).await {
                        return;
                    }
                    action = self.dispatch_workspace_view_key(tui, key);
                    continue;
                }
                WorkspaceAction::Close => {
                    self.close_command_center(tui, app_server).await;
                    tui.frame_requester().schedule_frame();
                }
            }
            return;
        }
    }

    fn return_to_workspace_composer(&mut self, tui: &mut Tui, activation: KeyBinding) {
        self.focus_workspace_composer(tui);
        self.chat_widget.suppress_current_view_key_until_release(
            activation,
            Instant::now(),
            ActivationKeySuppression::ViewTransition,
        );
        tui.frame_requester().schedule_frame();
    }

    fn dispatch_workspace_key(
        &mut self,
        tui: &mut Tui,
        mut key: KeyEvent,
        base_command_copy: BaseCommandCopy,
    ) -> WorkspaceAction {
        // A dock can stay mounted while the composer switches Vim mode.
        if self.agents_overview.view().vim_enabled != self.chat_widget.composer_is_vim_enabled() {
            self.repaint_agents_overview();
        }
        if self.should_recover_vim_insert_escape(tui, key)
            && let Some(view) = &mut self.agents_overview.workspace.view
        {
            view.handle_key_event(KeyCode::Esc.into());
            key.modifiers.remove(KeyModifiers::ALT);
        }
        let Some(key) = self.route_key_chord_event_with_copy(tui, key, base_command_copy) else {
            return WorkspaceAction::Handled;
        };
        if self.request_view_navigation(tui, key, base_command_copy) {
            return WorkspaceAction::Handled;
        }
        if self.voice_toggle_pressed(key) {
            return WorkspaceAction::ToggleVoice(key);
        }
        if self
            .agents_overview
            .workspace
            .view
            .as_ref()
            .is_some_and(|view| !view.owns_nested_input())
            && !self.keymap.agents_binding_matches(key)
        {
            let bindings = &self.keymap.app;
            let main = bindings.focus_main_composer.is_pressed(key);
            if main || bindings.focus_pane_right.is_pressed(key) {
                if key.kind == crossterm::event::KeyEventKind::Press
                    && self
                        .agents_overview
                        .workspace
                        .view
                        .as_ref()
                        .is_some_and(|view| view.can_return_to_chat)
                {
                    let activation = self
                        .routed_key_activation
                        .take()
                        .unwrap_or_else(|| KeyBinding::from_event(key));
                    if main {
                        return WorkspaceAction::FocusMain(activation);
                    }
                    self.return_to_workspace_composer(tui, activation);
                }
                return WorkspaceAction::Handled;
            }
            if bindings.open_agents.is_pressed(key) || bindings.focus_pane_left.is_pressed(key) {
                return WorkspaceAction::Handled;
            }
            if bindings.hide_all_sidebars.is_pressed(key) {
                return WorkspaceAction::HideSidebars(key);
            }
        }
        self.dispatch_workspace_view_key(tui, key)
    }

    fn dispatch_workspace_view_key(&mut self, tui: &mut Tui, key: KeyEvent) -> WorkspaceAction {
        let Some(view) = &mut self.agents_overview.workspace.view else {
            return WorkspaceAction::Handled;
        };
        if !view.owns_nested_input() && self.keymap.app.select_transcript.is_pressed(key) {
            if !view.can_return_to_chat {
                return WorkspaceAction::Handled;
            }
            self.focus_workspace_composer(tui);
            self.begin_transcript_selection();
        } else {
            if crate::key_hint::ctrl(KeyCode::Char('c')).is_press(key) {
                if view.on_ctrl_c() == CancellationEvent::NotHandled {
                    self.app_event_tx
                        .send(AppEvent::Exit(ExitMode::ShutdownFirst));
                }
            } else {
                let activation = self.routed_key_activation;
                // The destination widget inherits this guard, including during a slow resume.
                let thread_view = self.thread_views.current_mut();
                if self.keymap.list.action_for(key) == Some(crate::keymap::ListAction::Accept) {
                    let activation = self
                        .routed_key_activation
                        .take()
                        .unwrap_or_else(|| crate::key_hint::KeyBinding::from_event(key));
                    thread_view
                        .chat_widget
                        .suppress_current_view_key_until_release(
                            activation,
                            std::time::Instant::now(),
                            crate::activation_key_guard::ActivationKeySuppression::ReportedRepeats,
                        );
                }
                dispatch_docked_key(view, &mut thread_view.chat_widget, key, activation);
            }
            if view.is_complete() {
                return WorkspaceAction::Close;
            }
        }
        tui.frame_requester().schedule_frame();
        WorkspaceAction::Handled
    }

    pub(super) fn handle_workspace_mouse(&mut self, tui: &mut Tui, mouse: MouseEvent) -> bool {
        if !self.agents_overview.workspace.is_open()
            || self.overlay.is_some()
            || self.chat_widget.has_active_view()
        {
            return false;
        }
        let viewport: Rect = tui.terminal.last_known_screen_size.into();
        let center_was_focused = self.agents_overview.workspace.focus == Some(Pane::Center);
        // The press chose the owner. Let its selection finish even outside its pane.
        if matches!(mouse.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_)) {
            return center_was_focused;
        }

        let (center, conversation) = self.workspace_areas(viewport);
        let point = (mouse.column, mouse.row).into();
        let pressed = matches!(mouse.kind, MouseEventKind::Down(_));
        if center.is_some_and(|rect| rect.contains(point)) {
            if pressed {
                self.agents_overview.workspace.focus_center();
                self.cancel_pending_key_chord();
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && let Some(view) = &mut self.agents_overview.workspace.view
                {
                    view.click_row(point);
                }
            }
            if pressed
                || self
                    .agents_overview
                    .workspace
                    .view
                    .as_ref()
                    .is_some_and(|view| view.scroll_mouse(mouse))
            {
                tui.frame_requester().schedule_frame();
            }
            return true;
        }
        if conversation.is_some_and(|rect| rect.contains(point)) {
            if center_was_focused && pressed {
                if !self
                    .agents_overview
                    .workspace
                    .view
                    .as_ref()
                    .is_some_and(|view| view.can_return_to_chat)
                {
                    return true;
                }
                self.focus_workspace_composer(tui);
            }
            return false;
        }
        true
    }

    pub(super) fn paint_command_center(
        &mut self,
        frame: &mut crate::custom_terminal::Frame<'_>,
        center: Rect,
        conversation: Option<Rect>,
        frames: &crate::tui::FrameRequester,
        hint_focus: crate::footer_hint::HintFocus,
    ) {
        if let Some(id) = self.current_displayed_thread_id() {
            let has_draft = self.has_overview_draft();
            if self.threads.overview.update_draft(id, has_draft) {
                self.repaint_agents_overview();
            }
        }
        let center_focused = self.workspace_center_owns_input();
        frame
            .image_placements
            .retain(|image| !center.intersects(image.area));
        if center_focused {
            frame.cursor_position = None;
        }
        let area = center;
        let motion = self.command_center_motion();
        if let Some(view) = &mut self.agents_overview.workspace.view {
            view.dock_focused = conversation.map(|_| center_focused);
            view.hint_focus = hint_focus;
            view.dock_motion = Some((motion, frames.clone()));
            view.render(area, frame.buffer);
            if hint_focus.is_active() {
                frame.cursor_position = view.cursor_pos(area).map(Into::into);
                frame.set_cursor_style(view.cursor_style(area));
            }
        }
    }
}
