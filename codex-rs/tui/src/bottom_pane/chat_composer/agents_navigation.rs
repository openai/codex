//! Availability of the empty-prompt agents shortcut and its footer hint.
//!
//! Draft contents, transient input surfaces, and explicit editor remaps take precedence.
//! Vim motions also work in blocked views where the retained editor cannot accept input.

use super::*;

impl ChatComposer {
    pub(crate) fn agents_navigation_key_available(&self, key: KeyEvent) -> bool {
        // A completed chord is a synthetic dispatch key. Keep it in the editor:
        // it cannot guard the physical completion key against held task actions.
        if crate::keymap::is_dispatch_token_event(key)
            || (self.config.shell_commands_enabled
                && self.draft.input_enabled
                && key_hint::plain(KeyCode::Char('!')).is_press(key))
        {
            return false;
        }
        let editor = &self.keymap.editor;
        let left = key_hint::plain(KeyCode::Left).is_press(key);
        let normal = self.draft.textarea.is_vim_normal_mode();
        if !normal && (self.draft.input_enabled || !self.is_vim_enabled()) {
            return left && editor.move_left.is_pressed(key);
        }

        let composer = &self.keymap.composer;
        if [
            &composer.submit,
            &composer.queue,
            &composer.toggle_shortcuts,
            &composer.history_search_previous,
            &composer.history_search_next,
        ]
        .iter()
        .any(|bindings| bindings.is_pressed(key))
        {
            return false;
        }
        let motions = &self.keymap.vim_normal.move_left;
        if normal {
            return motions.is_pressed(key);
        }

        // A frozen Insert editor keeps its arrow bindings. Add only nonconflicting
        // Vim motions, without importing editor-only shortcuts such as Ctrl+B.
        if editor.move_left.is_pressed(key) {
            return left || motions.is_pressed(key);
        }
        motions.iter().any(|binding| {
            binding.is_press(key)
                && !matches!(binding.parts().0, KeyCode::Left | KeyCode::Right)
                && !editor
                    .move_left
                    .iter()
                    .chain(&editor.move_right)
                    .any(|base| base.normalized_parts() == binding.normalized_parts())
        })
    }

    pub(super) fn agents_navigation_hint(&self) -> Option<KeyBinding> {
        if !self.agents_navigation_available() {
            return None;
        }
        let global = KeymapContextSet::new(KeymapContext::Global);
        self.agents_navigation_hint_for(|key| {
            self.agents_navigation_key_available(key)
                && !(key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c' | 'C' | 'd' | 'D')))
                && !self.keymap.has_single_binding(key, global)
        })
    }

    pub(crate) fn agents_navigation_hint_for(
        &self,
        available: impl Fn(KeyEvent) -> bool,
    ) -> Option<KeyBinding> {
        std::iter::once(key_hint::plain(KeyCode::Left))
            .chain(self.keymap.vim_normal.move_left.iter().copied())
            .find(|binding| {
                let (code, modifiers) = binding.parts();
                available(KeyEvent::new(code, modifiers))
            })
    }

    fn agents_navigation_available(&self) -> bool {
        self.command_center_enabled
            && self.has_focus
            && self.draft.input_enabled
            && self.slash_commands_enabled()
            && self.is_empty()
            && !self.is_in_paste_burst()
            && !self.popup_active()
            && !self.draft.textarea.is_vim_operator_pending()
    }

    pub(super) fn handle_agents_navigation(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Press
            && self.agents_navigation_available()
            && self.agents_navigation_key_available(key)
        {
            self.app_event_tx
                .send(AppEvent::OpenAgentsOverviewFromKey(KeyBinding::from_event(
                    key,
                )));
            return true;
        }
        false
    }
}
