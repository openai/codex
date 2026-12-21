//! Present pending shortcuts with workspace-specific labels when pane controls are active.
//! Dispatch stays with the originating control, including before the reveal delay elapses.

use super::App;
use crate::bottom_pane::ShortcutHud;
use ratatui::layout::Rect;
use ratatui::style::Stylize;

impl App {
    pub(super) fn workspace_hud(&self, tui: &crate::tui::Tui, area: Rect) -> Option<ShortcutHud> {
        let workspace =
            self.conversation_focus_available(tui) && !self.conversation_frame.has_caller_inset();
        if workspace && self.chat_widget.quick_dial_menu_open() {
            return Some(self.chat_widget.quick_dial_hud());
        }
        let pending = self
            .key_chord_matcher
            .visible_pending(&tui.frame_requester())?;
        if !workspace
            || (self.key_chord_matcher.workspace_leader().is_none()
                && !pending
                    .completions(&self.keymap.chords)
                    .any(|binding| binding.action.is_side_pane()))
        {
            return pending.guide(&self.keymap.chords, |_| true);
        }
        let center = self.workspace_center_owns_input();
        let center_open = self.agents_overview.workspace.is_open();
        let side = !center && self.sidebar_has_focus();
        let panel_open = self.panel_focus().is_some();
        let can_switch = panel_open || self.switchable_side_child().is_some();
        let can_step = self.sidebar().is_some_and(|pane| {
            pane.adjacent_tab(/*step*/ 1).is_some_and(|next| {
                self.chooser_focus().is_some()
                    || Some(next) != pane.recent_tab(/*excluding*/ None)
            })
        });
        let can_size = super::side_pane::split_layout(self, tui, area).is_some();
        let can_resize = can_size && side && self.zoomed_thread.is_none();
        let mut groups = [
            ("Panes", Vec::new()),
            ("Move", Vec::new()),
            ("This pane", Vec::new()),
        ];
        for (action, keys) in pending.actions(&self.keymap.chords) {
            let (group, label) = match action.action {
                "open_agents" => (0, "Command Center"),
                "focus_main_composer" => (0, "Main composer"),
                "focus_sidebar_tabs" => (0, "Open in sidebar"),
                "focus_sidebar_content" if side => (0, "Hide sidebar"),
                "focus_sidebar_content" if self.sidebar_is_hidden() => (0, "Restore sidebar"),
                "focus_sidebar_content" => (0, "Sidebar content"),
                "hide_all_sidebars" if self.can_hide_all_sidebars() => (0, "Conversation only"),
                "hide_all_sidebars" => continue,
                "resize_panes" if can_size => (2, "Resize panes"),
                "resize_panes" => continue,
                "minimize_pane_width" if can_size => (2, "Minimum width"),
                "maximize_pane_width" if can_size => (2, "Maximum width"),
                "equalize_pane_widths" if can_size => (2, "Equal widths"),
                "minimize_pane_width" | "maximize_pane_width" | "equalize_pane_widths" => continue,
                "move_divider_left" if can_resize => (2, "Divider left"),
                "move_divider_right" if can_resize => (2, "Divider right"),
                "toggle_pane_zoom" if self.zoomed_thread.is_some() => (2, "Restore layout"),
                "toggle_pane_zoom" => (2, "Zoom pane"),
                "move_divider_left" | "move_divider_right" => continue,
                "close_sidebar_tab"
                    if self.active_side_parent_thread_id().is_some()
                        || self.focused_document().is_some() =>
                {
                    (2, "Close tab")
                }
                "close_sidebar_tab" => continue,
                "sidebar_up" | "sidebar_down" if !can_step => continue,
                "sidebar_up" => (1, "Previous tab"),
                "sidebar_down" => (1, "Next tab"),
                "hide_pane" if side => (2, "Hide pane"),
                "focus_pane_left" if (side && can_switch) || (!center && !side && center_open) => {
                    (1, "Pane left")
                }
                "focus_pane_right"
                    if center
                        || (!side
                            && (panel_open
                                || (can_switch && self.open_pane_focus().is_some()))) =>
                {
                    (1, "Pane right")
                }
                "hide_pane" | "focus_pane_left" | "focus_pane_right" => continue,
                "choose_cloud_environment" => (2, "Choose environment"),
                "open_presets" => (2, "Presets ›"),
                "find_transcript" => (2, "Find text"),
                "select_transcript" => (2, "Select transcript"),
                "mark_markdown" => (2, "Mark Markdown block"),
                "focus_conversation_composer" => (2, "Composer"),
                other => (2, other),
            };
            let key = keys.join(" / ").fg(crate::style::accent_color());
            groups[group].1.push((key, label.replace('_', " ")));
        }
        if groups.iter().all(|(_, items)| items.is_empty()) {
            return None;
        }
        let origin = if center {
            "Command Center"
        } else if side {
            "Sidebar"
        } else {
            "Conversation"
        };
        Some(ShortcutHud::leader(
            format!("{} · {origin}", pending.prefix.display_label()),
            groups
                .into_iter()
                .filter_map(|(title, items)| {
                    let width = items.iter().map(|(key, _)| key.width()).max()?.max(7);
                    let lines = items
                        .into_iter()
                        .map(|(key, label)| {
                            let gap = " ".repeat(width - key.width() + 1);
                            vec![key, gap.into(), label.into()].into()
                        })
                        .collect();
                    Some((title, lines))
                })
                .collect(),
        ))
    }
}
