//! Import Vim right motions without overriding the Command Center's own shortcuts.

use super::*;

impl ListKeymap {
    pub(crate) fn with_vim_navigation(
        &self,
        vim: &VimNormalKeymap,
        reserved: &[KeyBinding],
    ) -> Self {
        let mut resolved = self.clone();
        // Only Right opens a task. Never import Left as a no-op over a native shortcut.
        if self.action_for(KeyCode::Right.into()) == Some(ListAction::MoveRight) {
            resolved
                .move_right
                .extend(vim.move_right.iter().copied().filter(|binding| {
                    let (code, modifiers) = binding.parts();
                    let key = KeyEvent::new(code, modifiers);
                    !matches!(code, KeyCode::Left | KeyCode::Right)
                        && !(matches!(
                            code,
                            KeyCode::Tab
                                | KeyCode::BackTab
                                | KeyCode::Char('?')
                                | KeyCode::Backspace
                        ) && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT))
                        && !is_dispatch_token_event(key)
                        && !reserved.is_pressed(key)
                        && self.action_for(key).is_none()
                }));
        }
        resolved
    }
}

#[cfg(test)]
#[path = "navigation_tests.rs"]
mod tests;
