//! Lay out paired conversations and handle pointer resizing for both workspace dividers.

use super::App;
use super::sidebar;
use super::sidebar::PaneFocus;
use super::sidebar::SidebarContent;
use super::sidebar::SidebarLayout;
use super::thread_views::ThreadView;
use crate::bottom_pane;
use crate::bottom_pane::FooterLayout;
use crate::bottom_pane::StatusLineFocus;
use crate::custom_terminal::Frame;
use crate::legacy_core::config::edit::ConfigEdit;
use crate::legacy_core::config::edit::ConfigEditsBuilder;
use crate::local_settings::LocalSettings;
use crate::render::renderable::Renderable;
use crate::tui::Tui;
use crate::tui::TuiEvent;
use codex_protocol::ThreadId;
use color_eyre::eyre::Result;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton::Left;
use crossterm::event::MouseEventKind::Down;
use crossterm::event::MouseEventKind::Drag;
use crossterm::event::MouseEventKind::Up;
use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
use ratatui::widgets::WidgetRef;

pub(super) const GAP: u16 = 1;
pub(super) const MIN_SPLIT_WIDTH: u16 = 100;
pub(super) const RESIZE_HINT: &str = "Resize · ←/h →/l · Shift+←/→ 10 cols · Enter/Esc done";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResizeTarget {
    Sidebar {
        displayed: Option<ThreadId>,
        content: SidebarContent,
    },
    CommandCenter,
}

#[derive(Clone, Copy)]
pub(super) struct PaneResize {
    // Keyboard resize belongs to the parent split, including while a fork replaces the chooser.
    pub(super) parent: Option<ThreadId>,
    preview_width: Option<u16>,
}

#[derive(Clone, Copy)]
pub(super) struct DividerDrag {
    target: ResizeTarget,
    screen: Rect,
    press: u16,
    initial_width: u16,
    width: u16,
    guide_only: bool,
}

impl DividerDrag {
    pub(super) fn is_live_preview(self) -> bool {
        !self.guide_only && self.width != self.initial_width
    }

    pub(super) fn is_center(self) -> bool {
        self.target == ResizeTarget::CommandCenter
    }

    pub(super) fn center_preview(self, viewport: Rect) -> Option<u16> {
        (self.is_center() && !self.guide_only && self.screen == viewport).then_some(self.width)
    }

    fn matches_sidebar(self, area: Rect, app: &App) -> bool {
        area == self.screen && app.sidebar_resize_target() == Some(self.target)
    }

    pub(super) fn valid(self, viewport: Rect, app: &App, tui: &Tui) -> bool {
        match self.target {
            ResizeTarget::CommandCenter => {
                self.screen == viewport && app.center_divider_area(viewport).is_some()
            }
            ResizeTarget::Sidebar { .. } => {
                app.conversation_frame.divider_area().is_some()
                    && !app.conversation_frame.has_caller_inset()
                    && !(app.zoomed_thread.is_some()
                        && app.zoomed_thread == app.current_displayed_thread_id())
                    && app.conversation_focus_available(tui)
                    && self.matches_sidebar(app.workspace_chat_area(viewport), app)
            }
        }
    }

    fn width_at(self, column: u16) -> u16 {
        let delta = i32::from(column) - i32::from(self.press);
        match self.target {
            ResizeTarget::Sidebar { .. } => {
                sidebar_width(i32::from(self.initial_width) - delta, self.screen.width)
            }
            ResizeTarget::CommandCenter => super::conversation_workspace::center_width(
                i32::from(self.initial_width) + delta,
                self.screen.width,
            ),
        }
    }
}

fn width_percent(width: u16, total: u16) -> u8 {
    let total = u32::from(total);
    ((u32::from(width) * 100 + total / 2) / total).clamp(1, 99) as u8
}

fn sidebar_width(width: i32, total: u16) -> u16 {
    width.clamp(36, i32::from(total.saturating_sub(64 + GAP).max(36))) as u16
}

fn preferred_width(total: u16, percent: Option<u8>) -> u16 {
    let width = percent.map_or(total / 3, |p| {
        ((u32::from(total) * u32::from(p) + 50) / 100) as u16
    });
    sidebar_width(i32::from(width), total)
}

#[derive(PartialEq)]
pub(super) struct SidePaneLayout {
    pub(super) focused: Rect,
    pub(super) passive_thread: ThreadId,
    pub(super) passive: Rect,
    pub(super) divider: u16,
    pub(super) tab_strip: Rect,
}

/// The settled chat split used to check pointer events against the last painted frame.
pub(super) fn layout(app: &App, tui: &Tui, area: Rect) -> Option<SidePaneLayout> {
    match visible_split(app, tui, area)? {
        SidebarLayout::Chat(panes) => Some(panes),
        SidebarLayout::Panel { .. } => None,
    }
}

fn visible_split(app: &App, tui: &Tui, area: Rect) -> Option<SidebarLayout> {
    if app.zoomed_thread.is_some() && app.zoomed_thread == app.current_displayed_thread_id() {
        return None;
    }
    split_layout(app, tui, area)
}

pub(super) fn split_layout(app: &App, tui: &Tui, area: Rect) -> Option<SidebarLayout> {
    let area = app.workspace_chat_area(area);
    let content = app.sidebar()?.visible_content()?;
    if area.width < MIN_SPLIT_WIDTH
        || app.conversation_frame.has_caller_inset()
        || !app.side_retention_enabled(tui)
    {
        return None;
    }
    sidebar::content_layout(
        app,
        content,
        app.panel_focus().unwrap_or(PaneFocus::Main),
        sidebar_areas(app, tui, area, /*fraction*/ 1.0)?,
    )
}

pub(super) fn pair_layout(
    app: &App,
    child: ThreadId,
    [parent, sidebar]: [Rect; 2],
) -> Option<SidePaneLayout> {
    if parent.is_empty() || app.agents_overview_present() {
        return None;
    }
    let active = app.current_displayed_thread_id()?;
    let owner = app
        .threads
        .side_threads
        .get(&child)
        .map(|side| side.parent_thread_id)
        .or_else(|| {
            app.docked_agent()
                .filter(|(_, agent)| *agent == child)
                .map(|(parent, _)| parent)
        })?;
    let [tab_strip, sidebar] = tab_and_body(sidebar);
    let (focused, passive, passive_thread) = if active == child {
        (sidebar, parent, owner)
    } else {
        (parent, sidebar, child)
    };
    app.view_for_thread(passive_thread)?;
    Some(SidePaneLayout {
        focused,
        passive,
        passive_thread,
        tab_strip,
        divider: parent.right(),
    })
}

pub(super) fn tab_and_body(area: Rect) -> [Rect; 2] {
    Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area)
}

pub(super) fn sidebar_areas(app: &App, tui: &Tui, area: Rect, fraction: f64) -> Option<[Rect; 2]> {
    let target = app.sidebar_resize_target();
    let preview = app
        .divider_drag
        .filter(|drag| {
            !drag.guide_only
                && drag.matches_sidebar(area, app)
                && app.conversation_focus_available(tui)
        })
        .map(|drag| drag.width);
    let saved = app.local_settings.tui.sidebar_width_percent;
    let keyboard_width = app
        .pane_resize
        .filter(|mode| mode.parent == app.sidebar_parent())
        .and_then(|mode| mode.preview_width);
    let child_width = match (keyboard_width, preview, app.exact_sidebar_width) {
        (Some(width), _, _) => sidebar_width(i32::from(width), area.width),
        (None, Some(width), _) => width,
        (None, None, Some((total, width)))
            if total == area.width && saved == Some(width_percent(width, total)) =>
        {
            width
        }
        _ => preferred_width(area.width, saved),
    };
    // A newly focused composer needs a cell even on the first opening frame.
    let open = target.is_some();
    let child_width = ((f64::from(child_width) * fraction).round() as u16).max(u16::from(open));
    (child_width > 0).then(|| {
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(child_width)])
            .spacing(GAP)
            .areas(area)
    })
}

impl App {
    fn sidebar_resize_target(&self) -> Option<ResizeTarget> {
        Some(ResizeTarget::Sidebar {
            displayed: self.current_displayed_thread_id(),
            content: self.sidebar()?.visible_content()?,
        })
    }

    pub(super) fn begin_pane_resize(&mut self, tui: &mut Tui) -> Result<()> {
        let screen = tui.prepare_draw_size()?.into();
        if split_layout(self, tui, screen).is_some() {
            self.divider_drag = None;
            self.passive_link_drag = None;
            self.pending_right_click_paste = None;
            self.zoomed_thread = None;
            self.pane_resize = Some(PaneResize {
                parent: self.sidebar_parent(),
                preview_width: None,
            });
            tui.frame_requester().schedule_frame();
        }
        Ok(())
    }

    pub(super) async fn handle_pane_resize(&mut self, tui: &Tui, event: &TuiEvent) -> bool {
        let Some(mut mode) = self.pane_resize else {
            return false;
        };
        let screen: Rect = match event {
            TuiEvent::Resize(size) => *size,
            _ => tui.terminal.last_known_screen_size,
        }
        .into();
        let divider = visible_split(self, tui, screen).and_then(|layout| layout.divider_area());
        let Some(divider) = divider.filter(|_| {
            !matches!(event, TuiEvent::FocusLost)
                && self.conversation_focus_available(tui)
                && self.sidebar_parent() == mode.parent
        }) else {
            self.pane_resize = None;
            tui.frame_requester().schedule_frame();
            return false;
        };
        let TuiEvent::Key(key) = event else {
            return matches!(event, TuiEvent::Mouse(_) | TuiEvent::Paste(_));
        };
        if key.kind == KeyEventKind::Release {
            return true;
        }
        let screen = self.workspace_chat_area(screen);
        let current = screen.right() - divider.right();
        let step = match (key.code, key.modifiers) {
            (KeyCode::Left | KeyCode::Char('h'), KeyModifiers::NONE) => 1,
            (KeyCode::Right | KeyCode::Char('l'), KeyModifiers::NONE) => -1,
            (KeyCode::Left, KeyModifiers::SHIFT) => 10,
            (KeyCode::Right, KeyModifiers::SHIFT) => -10,
            (KeyCode::Enter | KeyCode::Esc, KeyModifiers::NONE)
                if key.kind == KeyEventKind::Press =>
            {
                self.pane_resize = None;
                if mode.preview_width.is_some()
                    && self
                        .save_sidebar_width(width_percent(current, screen.width))
                        .await
                {
                    self.exact_sidebar_width = Some((screen.width, current));
                }
                tui.frame_requester().schedule_frame();
                self.chat_widget.suppress_current_view_key_until_release(
                    crate::key_hint::KeyBinding::from_event(*key),
                    std::time::Instant::now(),
                    crate::activation_key_guard::ActivationKeySuppression::ViewTransition,
                );
                return true;
            }
            _ => return true,
        };
        let next = sidebar_width(i32::from(current) + step, screen.width);
        if next != current {
            mode.preview_width = Some(next);
            self.pane_resize = Some(mode);
            tui.frame_requester().schedule_frame();
        }
        true
    }

    pub(super) async fn set_focused_pane_width(
        &mut self,
        tui: &mut Tui,
        focused_percent: u8,
    ) -> Result<()> {
        let screen: Rect = tui.prepare_draw_size()?.into();
        if split_layout(self, tui, screen).is_none() {
            return Ok(());
        }
        let side_percent = if self.sidebar_has_focus() {
            focused_percent
        } else {
            100 - focused_percent
        };
        // The sidebar gets the spare column when an equal split is odd.
        let screen = self.workspace_chat_area(screen);
        let available = u32::from(screen.width - GAP);
        let preferred = (available * u32::from(side_percent)).div_ceil(100);
        let width = sidebar_width(preferred as i32, screen.width);
        let percent = width_percent(width, screen.width);
        if self.save_sidebar_width(percent).await {
            self.exact_sidebar_width = Some((screen.width, width));
            self.zoomed_thread = None;
            self.divider_drag = None;
            tui.frame_requester().schedule_frame();
        }
        Ok(())
    }

    pub(super) fn can_resize_sidebar(&self, tui: &Tui) -> bool {
        split_layout(self, tui, tui.terminal.last_known_screen_size.into()).is_some()
    }

    pub(super) fn divider_is_settled(&self, tui: &Tui, screen: Rect) -> bool {
        self.conversation_frame.sidebar.is_some()
            && visible_split(self, tui, screen) == self.conversation_frame.sidebar
    }

    pub(super) fn can_nudge_side_width(&self, tui: &Tui) -> bool {
        self.sidebar_has_focus()
            && visible_split(self, tui, tui.terminal.last_known_screen_size.into()).is_some()
    }

    pub(super) async fn nudge_side_width(&mut self, tui: &mut Tui, percent: i32) -> Result<()> {
        if self.sidebar_has_focus() {
            let screen: Rect = tui.prepare_draw_size()?.into();
            if let Some(divider) =
                visible_split(self, tui, screen).and_then(|layout| layout.divider_area())
            {
                let current = screen.right() - divider.right();
                let total = self.workspace_chat_area(screen).width;
                let step = (i32::from(total) * percent.abs() + 50) / 100;
                let next = sidebar_width(i32::from(current) + step * percent.signum(), total);
                if next != current {
                    self.save_sidebar_width(width_percent(next, total)).await;
                    tui.frame_requester().schedule_frame();
                }
            }
        }
        Ok(())
    }

    async fn save_sidebar_width(&mut self, percent: u8) -> bool {
        if self.local_settings.tui.sidebar_width_percent != Some(percent)
            && let Err(err) =
                ConfigEditsBuilder::for_config_path(self.local_settings.user_config_path.as_path())
                    .with_edits([ConfigEdit::SetPath {
                        segments: vec!["tui".into(), "sidebar_width_percent".into()],
                        value: i64::from(percent).into(),
                    }])
                    .apply()
                    .await
        {
            self.chat_widget
                .add_error_message(format!("Could not save sidebar width: {err}"));
            return false;
        }
        self.local_settings.tui.sidebar_width_percent = Some(percent);
        self.exact_sidebar_width = None;
        true
    }

    async fn finish_divider_drag(&mut self, drag: DividerDrag) {
        if drag.width == drag.initial_width {
            return;
        }
        match drag.target {
            ResizeTarget::CommandCenter => self.agents_overview.workspace.width = Some(drag.width),
            ResizeTarget::Sidebar { .. } => {
                let total = drag.screen.width;
                if self
                    .save_sidebar_width(width_percent(drag.width, total))
                    .await
                {
                    self.exact_sidebar_width = Some((total, drag.width));
                }
            }
        }
    }

    pub(super) async fn handle_divider_event(
        &mut self,
        tui: &mut Tui,
        event: &TuiEvent,
    ) -> Result<bool> {
        let viewport: Rect = tui.terminal.last_known_screen_size.into();
        if self
            .divider_drag
            .is_some_and(|drag| !drag.valid(viewport, self, tui))
        {
            // Never apply a stale drag to a different pane or conversation.
            self.divider_drag = None;
            tui.frame_requester().schedule_frame();
        }
        if let Some(mut drag) = self.divider_drag {
            let released = match event {
                TuiEvent::Mouse(mouse) if mouse.kind == Drag(Left) => {
                    let width = drag.width_at(mouse.column);
                    if drag.width != width {
                        drag.width = width;
                        self.divider_drag = Some(drag);
                        tui.frame_requester().schedule_frame();
                    }
                    return Ok(true);
                }
                TuiEvent::Mouse(mouse) if mouse.kind == Up(Left) => {
                    // The release can have a newer position than the last motion report.
                    drag.width = drag.width_at(mouse.column);
                    true
                }
                TuiEvent::Draw if !crate::tui::mouse_capture_disabled() => return Ok(false),
                TuiEvent::FocusGained => return Ok(false),
                TuiEvent::Resize(size) if Rect::from(*size) == viewport => return Ok(false),
                TuiEvent::Key(key) if key.kind == KeyEventKind::Release => return Ok(false),
                TuiEvent::Mouse(mouse) if !matches!(mouse.kind, Down(_)) => return Ok(false),
                // A focus loss or a fresh press can replace a missing release. Keep
                // the last valid width, then route the interrupting event normally.
                TuiEvent::FocusLost
                | TuiEvent::Key(_)
                | TuiEvent::Paste(_)
                | TuiEvent::Resize(_)
                | TuiEvent::Resume
                | TuiEvent::Draw
                | TuiEvent::Mouse(_) => false,
            };
            self.divider_drag = None;
            self.finish_divider_drag(drag).await;
            self.refresh_link_hover(tui)?;
            tui.frame_requester().schedule_frame();
            if released {
                return Ok(true);
            }
        }
        let TuiEvent::Mouse(mouse) = event else {
            return Ok(false);
        };
        if mouse.kind != Down(Left) {
            return Ok(false);
        }
        let point = (mouse.column, mouse.row).into();
        let (target, screen, width) = if let Some(area) = self
            .center_divider_area(viewport)
            .filter(|area| area.contains(point))
        {
            (ResizeTarget::CommandCenter, viewport, area.x - viewport.x)
        } else if let Some(divider) = self
            .conversation_frame
            .divider_area()
            .filter(|area| area.contains(point) && self.conversation_focus_available(tui))
        {
            let screen = tui.prepare_draw_size()?.into();
            if !self.divider_is_settled(tui, screen) {
                // The painted divider still owns this press while it moves.
                return Ok(true);
            }
            let Some(target) = self.sidebar_resize_target() else {
                return Ok(false);
            };
            let screen = self.workspace_chat_area(screen);
            (target, screen, screen.right() - divider.right())
        } else {
            return Ok(false);
        };
        self.divider_drag = Some(DividerDrag {
            target,
            screen,
            press: mouse.column,
            initial_width: width,
            width,
            // Reflow can move terminal-owned image pixels across a divider.
            guide_only: !tui.retained_images.is_empty(),
        });
        self.cancel_pending_key_chord();
        self.refresh_link_hover(tui)?;
        tui.frame_requester().schedule_frame();
        Ok(true)
    }
}

/// Allow up to two-thirds of the pane, or eight rows on short panes when they fit.
pub(super) fn composer_height_limit(pane_height: u16) -> u16 {
    ((u32::from(pane_height) * 2 / 3) as u16)
        .max(8)
        .min(pane_height)
}

impl SidePaneLayout {
    /// Paint the divider, retained transcript and draft without claiming the terminal cursor.
    pub(super) fn paint_companion(
        &self,
        peer: &mut ThreadView,
        frame: &mut Frame<'_>,
        settings: &LocalSettings,
        keymap: &crate::keymap::RuntimeKeymap,
        watch_only: bool,
    ) {
        let area = Rect {
            width: settings.conversation_width(self.passive.width),
            ..self.passive
        };
        peer.resize_owned_conversation(area.width);
        peer.sync_owned_transcript(area.width, settings, keymap);
        let widget = &peer.chat_widget;
        let view = &mut peer.transcript_view;
        // Keep the live composer's bottom hint row blank on the inactive side.
        let hint_rows = 1;
        let composer_height = if watch_only {
            0
        } else {
            area.height.saturating_sub(hint_rows).min(3)
        };
        let available = area.height - composer_height;
        let footer = FooterLayout::new(
            Some(composer_height_limit(area.height)),
            hint_rows,
            /*priority_hint_rows*/ hint_rows,
        );
        let status = widget.status_line_content().filter(|_| !watch_only);
        let wanted_status = status.map_or(0, |status| {
            status.height(footer.status_bounds(area.width, available))
        });
        let footer = footer.allocate(available, wanted_status);
        let above = available - footer.height();
        let mut transcript = Rect {
            height: above.saturating_sub(1),
            ..area
        };
        if let Some((mut indicator, timer)) = widget.side_work() {
            indicator.set_motion_preferences(&settings.tui);
            let row = indicator.with_timer(timer);
            let height = row.desired_height(area.width).min(transcript.height);
            if height > 0 {
                transcript.height -= height;
                let status_area = Rect::new(area.x, transcript.bottom(), area.width, height);
                row.render(status_area, frame.buffer);
            }
        }
        // Keep clicks on the same text when focus restores the composer and wraps around a pet.
        let (cells, mut inset) = (&peer.transcript_cells, 0);
        if !watch_only && view.history.has_unloaded_history() {
            let (width, cap) = (widget.history_wrap_width(area.width), transcript.height);
            if width < area.width && view.dot_content_height(cells, area.width, cap) < cap {
                transcript.width = width;
            }
            let mut gap = bottom_pane::ComposerGap::default();
            if widget.no_modal_or_popup_active() {
                let now = std::time::Instant::now();
                let hint = widget.usage_notice(width.saturating_sub(2)).map(Into::into);
                gap.needs_separator = view.composer_gap_has_content(width, hint.as_ref(), now);
            }
            let cols = bottom_pane::inset_footer_hint_area(area).width;
            let footer = view.footer_with_navigation(cols, crate::motion::MotionMode::Reduced, "");
            let bottom = widget.bottom_pane_renderable(bottom_pane::ComposerRenderOptions {
                footer: footer.as_ref(),
                composer_gap: Some(&gap),
                command_popup_placement: if view.has_active_interaction() {
                    bottom_pane::CommandPopupPlacement::Hidden
                } else {
                    bottom_pane::CommandPopupPlacement::Overlay
                },
                max_height: Some(composer_height_limit(area.height)),
                ..Default::default()
            });
            let reserved = area.height - transcript.height;
            inset = bottom.desired_height(area.width).saturating_sub(reserved);
        }
        view.render_passive(transcript, frame.buffer, cells, inset);
        frame.image_placements.extend(view.image_placements());

        let composer = Rect {
            y: area.y + above,
            height: composer_height,
            ..area
        };
        frame
            .buffer
            .set_style(composer, crate::style::quiet_workspace_style());
        let inset = u16::from(composer_height > 1);
        let text_area = Rect::new(
            composer.x.saturating_add(/*rhs*/ 2),
            composer.y + inset,
            composer.width.saturating_sub(/*rhs*/ 2),
            composer_height - inset,
        );
        let (prompt, textarea) = widget.side_draft();
        if !text_area.is_empty() {
            frame.buffer[(composer.x, text_area.y)].set_symbol(prompt);
        }
        WidgetRef::render_ref(&textarea, text_area, frame.buffer);
        if let Some(status) = status {
            status.render(
                footer.status_area(area),
                frame.buffer,
                StatusLineFocus::Unfocused,
            );
        }
    }
}

pub(super) fn paint_divider(
    frame: &mut Frame<'_>,
    divider: u16,
    drag: Option<DividerDrag>,
    highlight_divider: bool,
) {
    // Draw after both panes registered their images. Clearing a guide to the left
    // of retained pixels can erase the rest of that terminal row.
    let guide = drag
        .filter(|drag| drag.guide_only)
        .map_or(divider, |drag| match drag.target {
            ResizeTarget::CommandCenter => drag.screen.x + drag.width,
            ResizeTarget::Sidebar { .. } => drag.screen.right() - drag.width - GAP,
        });
    let style = if highlight_divider || drag.is_some() {
        crate::style::accent_style()
    } else {
        ratatui::style::Style::default().dim()
    };
    for y in frame.area().y..frame.area().bottom() {
        let x = if guide != divider
            && frame.image_placements.iter().any(|image| {
                (image.area.y..image.area.bottom()).contains(&y) && guide < image.area.right()
            }) {
            divider
        } else {
            guide
        };
        frame.buffer[(x, y)].set_symbol("│").set_style(style);
    }
}
