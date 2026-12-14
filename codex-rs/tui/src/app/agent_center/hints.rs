//! A compact footer advertises primary actions; help lists the configured task shortcuts.

use super::*;
use crate::key_hint;
use crate::shortcut_help::Group;
use crate::shortcut_help::Shortcut;

impl AgentsOverviewView {
    fn center_list_hint(&self, action: ListAction) -> Option<ShortcutHint> {
        self.keymap.primary_hint(action).filter(|hint| {
            !matches!(hint, ShortcutHint::Single(binding) if [
                &self.agents_keymap.next_group,
                &self.agents_keymap.previous_group,
                &self.agents_keymap.resume,
                &self.agents_keymap.search,
                &self.agents_keymap.new_task,
                &self.agents_keymap.new_worktree,
                &self.agents_keymap.fork,
                &self.agents_keymap.rename,
                &self.agents_keymap.stop,
                &self.agents_keymap.archive,
                &self.agents_keymap.delete,
                &self.agents_keymap.hide,
                &self.agents_keymap.toggle_pin,
                &self.agents_keymap.toggle_grouping,
            ].into_iter().any(|bindings| bindings.contains(binding)))
        })
    }

    pub(super) fn center_filter_hint(&self) -> String {
        [key_hint::plain(KeyCode::Tab), key_hint::shift(KeyCode::Tab)]
            .into_iter()
            .filter(|hint| {
                let (code, modifiers) = hint.parts();
                !self
                    .center_shortcut_keys
                    .is_pressed(KeyEvent::new(code, modifiers))
            })
            .map(|hint| hint.display_label())
            .collect::<Vec<_>>()
            .join("/")
    }

    pub(super) fn center_help_lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut navigate = Group {
            title: "Navigate",
            entries: Vec::new(),
        };
        for (action, label) in [
            (ListAction::MoveUp, "Up"),
            (ListAction::MoveDown, "Down"),
            (ListAction::Accept, "Open"),
            (ListAction::PageUp, "Page up"),
            (ListAction::PageDown, "Page down"),
            (ListAction::JumpTop, "First item"),
            (ListAction::JumpBottom, "Last item"),
        ] {
            navigate.push(self.center_list_hint(action), label);
        }
        for (action, bindings, list_action, label) in [
            (
                "next_group",
                &self.agents_keymap.next_group,
                ListAction::MoveDown,
                "Next group",
            ),
            (
                "previous_group",
                &self.agents_keymap.previous_group,
                ListAction::MoveUp,
                "Previous group",
            ),
        ] {
            let primary = self.agents_keymap.primary_hint(action, bindings);
            let hint = match (self.center_list_hint(list_action), primary) {
                (Some(ShortcutHint::Single(row)), Some(ShortcutHint::Single(group)))
                    if matches!(
                        group.parts(),
                        (
                            KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k'),
                            KeyModifiers::SHIFT
                        )
                    ) && row.parts().1.is_empty() =>
                {
                    let shifted = key_hint::shift(row.parts().0);
                    bindings
                        .contains(&shifted)
                        .then_some(shifted.into())
                        .or(primary)
                }
                _ => primary,
            };
            navigate.push(hint, label);
        }
        navigate
            .entries
            .push(Shortcut::new(key_hint::ctrl(KeyCode::Char('c')), "Quit"));
        let mut tasks = Group {
            title: "Tasks",
            entries: Vec::new(),
        };
        for (action, bindings, label) in [
            ("new_task", &self.agents_keymap.new_task, "New"),
            (
                "new_worktree",
                &self.agents_keymap.new_worktree,
                "New worktree",
            ),
            ("resume", &self.agents_keymap.resume, "Resume"),
            ("fork", &self.agents_keymap.fork, "Fork"),
            ("rename", &self.agents_keymap.rename, "Rename"),
            ("stop", &self.agents_keymap.stop, "Stop"),
            ("archive", &self.agents_keymap.archive, "Archive"),
            ("hide", &self.agents_keymap.hide, "Hide"),
            ("delete", &self.agents_keymap.delete, "Delete"),
        ] {
            if action != "new_worktree" || self.worktrees_enabled {
                tasks.push(self.agents_keymap.primary_hint(action, bindings), label);
            }
        }
        if let Some(target) = self.selected_pin_target() {
            let label = match target {
                PinTarget::Shared | PinTarget::SharedAndDevice => "Pin/unpin",
                PinTarget::Device => "Pin/unpin on this device",
            };
            let keys = &self.agents_keymap;
            tasks.push(keys.primary_hint("toggle_pin", &keys.toggle_pin), label);
        }
        let mut view = Group {
            title: "View",
            entries: Vec::new(),
        };
        let filter = self.center_filter_hint();
        if !filter.is_empty() {
            view.entries.push(Shortcut {
                key: filter,
                action: "Filter",
            });
        }
        for (action, bindings, label) in [
            ("search", &self.agents_keymap.search, "Search"),
            (
                "toggle_grouping",
                &self.agents_keymap.toggle_grouping,
                "Group",
            ),
        ] {
            view.push(self.agents_keymap.primary_hint(action, bindings), label);
        }
        let mut lines = vec!["Task shortcuts".bold().into(), Line::default()];
        lines.extend(crate::shortcut_help::group_lines(
            [navigate, tasks, view],
            width,
        ));
        crate::wrapping::word_wrap_lines(lines, usize::from(width.max(/*other*/ 1)))
    }

    pub(super) fn center_footer_hints(&self) -> Vec<(String, String)> {
        let state = self.state();
        let mut hints = Vec::new();
        let help = state.help_top.is_some();
        let hidden = !help && state.selection_offscreen;
        if hidden
            && let Some(hint) = self.center_list_hint(ListAction::Accept)
            && self.editing_allows_hint(&state, hint)
        {
            hints.push((hint.display_label(), "show selection".into()));
        }
        if !help
            && !state.editing_metadata()
            && ![KeyModifiers::NONE, KeyModifiers::SHIFT]
                .into_iter()
                .any(|modifiers| {
                    self.center_shortcut_keys
                        .is_pressed(KeyEvent::new(KeyCode::Char('?'), modifiers))
                })
        {
            hints.push(("?".into(), "help".into()));
        }
        if state.searching
            && state.rename_target.is_none()
            && state.connection_notice.is_none()
            && self.search_sort_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
        {
            hints.push((
                "Tab".into(),
                format!("sort ({})", state.effective_search_sort().label()),
            ));
        }
        let cancel = if help {
            self.keymap.primary_hint(ListAction::Cancel)
        } else if state.editing_metadata() || self.can_return_to_chat {
            self.center_list_hint(ListAction::Cancel)
        } else {
            None
        };
        if let Some(hint) = cancel.filter(|hint| self.editing_allows_hint(&state, *hint)) {
            hints.push((hint.display_label(), "back".into()));
        }
        if !state.editing_metadata() && (!help || state.scroll_limit > 0) {
            let navigation = [ListAction::MoveUp, ListAction::MoveDown]
                .into_iter()
                .filter_map(|action| {
                    if help {
                        self.keymap.primary_hint(action)
                    } else {
                        self.center_list_hint(action)
                    }
                })
                .map(ShortcutHint::display_label)
                .collect::<Vec<_>>()
                .join("/");
            if !navigation.is_empty() {
                hints.push((navigation, if help { "scroll" } else { "move" }.into()));
            }
        }
        if help || hidden {
            return hints;
        }
        if let Some(hint) = self
            .center_list_hint(ListAction::Accept)
            .filter(|hint| self.editing_allows_hint(&state, *hint))
        {
            let action = match self.selected {
                index if self.dot_row(index).is_some() => "open Dot",
                _ if state.rename_target.is_some() => "rename",
                _ => "open",
            };
            hints.push((hint.display_label(), action.into()));
        }
        if !state.editing_metadata()
            && let Some(hint) = self
                .agents_keymap
                .primary_hint("new_task", &self.agents_keymap.new_task)
        {
            hints.push((hint.display_label(), "new".into()));
        }
        hints
    }
}
