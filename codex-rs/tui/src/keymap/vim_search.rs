//! Fallback shortcuts yield to explicit bindings in overlapping contexts.

use super::bindings::configured_binding_for_action;
use super::*;

#[derive(Clone, Debug)]
pub(crate) struct VimSearchKeymap {
    pub(crate) forward: Vec<KeyBinding>,
    pub(crate) backward: Vec<KeyBinding>,
    pub(crate) next: Vec<KeyBinding>,
    pub(crate) previous: Vec<KeyBinding>,
}

impl Default for VimSearchKeymap {
    fn default() -> Self {
        use key_hint::plain;
        use key_hint::shift;
        Self {
            forward: vec![plain(KeyCode::Char('/'))],
            backward: vec![plain(KeyCode::Char('?')), shift(KeyCode::Char('?'))],
            next: vec![plain(KeyCode::Char('n'))],
            previous: vec![plain(KeyCode::Char('N')), shift(KeyCode::Char('n'))],
        }
    }
}

impl RuntimeKeymapData {
    pub(super) fn configure_fallback_bindings(
        &mut self,
        config: &TuiKeymap,
        pane_chords: &[chords::RuntimeChordBinding],
    ) -> Result<(), String> {
        for (context, name) in [
            (KeymapContext::Global, "back"),
            (KeymapContext::Global, "forward"),
            (KeymapContext::Global, "find_transcript"),
            (KeymapContext::Pager, "find"),
            (KeymapContext::Pager, "mark_markdown"),
        ] {
            let target = bindings::KeymapActionId {
                context,
                action: name,
            };
            if configured_binding_for_action(config, target).is_some_and(Option::is_some) {
                continue;
            }
            let conflicts = |action: bindings::KeymapActionId| {
                action.overlaps(target)
                    || name == "mark_markdown"
                        && KeymapContextSet::transcript().contains_action(action)
                    || name == "find_transcript" && action.context == KeymapContext::Approval
            };
            // Back and Forward must also yield to existing workspace prefixes.
            let pane_chords = if target.is_view_navigation() {
                pane_chords
            } else {
                &[]
            };
            let configured: Vec<_> = runtime_action_bindings(self)
                .filter(|action| {
                    conflicts(action.id)
                        && bindings::configured_binding_for_action(config, action.id)
                            .is_some_and(Option::is_some)
                })
                .flat_map(|action| action.bindings.iter().copied())
                .chain(
                    self.chords
                        .bindings
                        .iter()
                        .chain(pane_chords)
                        .filter(|chord| conflicts(chord.action))
                        .map(|chord| chord.chord.prefix),
                )
                .collect();
            let bindings = match name {
                "back" => &mut self.app.back,
                "forward" => &mut self.app.forward,
                "find_transcript" => &mut self.app.find_transcript,
                "mark_markdown" => &mut self.pager.mark_markdown,
                _ => &mut self.pager.find,
            };
            bindings.retain(|binding| {
                let (code, modifiers) = binding.parts();
                let event = KeyEvent::new(code, modifiers);
                !configured.is_pressed(event)
                    && !(target.is_view_navigation() && self.chords.leader.is_pressed(event))
            });
        }
        let others: Vec<_> = runtime_action_bindings(self)
            .filter(|binding| {
                matches!(
                    binding.id.context,
                    KeymapContext::VimNormal | KeymapContext::VimOperator
                )
            })
            .collect();
        let mut search = self.vim_search.clone();
        let config_search = &config.vim_search;
        let mut actions = [
            ("forward", &config_search.forward, &mut search.forward),
            ("backward", &config_search.backward, &mut search.backward),
            ("next", &config_search.next, &mut search.next),
            ("previous", &config_search.previous, &mut search.previous),
        ];
        for (action, configured, bindings) in &mut actions {
            let path = format!("tui.keymap.vim_search.{action}");
            if configured.is_none() {
                bindings.retain(|key| {
                    !others.iter().any(|other| {
                        other.bindings.contains(key)
                            && configured_binding_for_action(config, other.id)
                                .is_some_and(Option::is_some)
                    }) && !self.chords.bindings.iter().any(|chord| {
                        chord.action.context.overlaps(KeymapContext::VimSearch)
                            && chord.chord.prefix.parts() == key.parts()
                    })
                });
            }
            if let Some(other) = others
                .iter()
                .find(|other| other.bindings.iter().any(|key| bindings.contains(key)))
            {
                return Err(format!(
                    "Conflicting `{path}` and `{}` bindings",
                    other.id.config_path()
                ));
            }
        }
        validate_unique(
            "vim_search",
            actions.map(|(action, _, bindings)| (action, bindings.as_slice())),
        )?;
        self.vim_search = search;
        Ok(())
    }
}
