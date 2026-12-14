//! Match configured Unicode shortcuts without introducing aliases for ASCII consent keys.

#![cfg(test)]

use super::KeyChordMatch;
use super::KeyChordMatcher;
use super::KeymapContextSet;
use super::ListAction;
use super::RuntimeKeymap;
use super::bindings::KeymapContext;
use crate::key_hint::KeyBinding;
use crate::key_hint::KeyBindingListExt;
use codex_config::types::TuiKeymap;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;

#[test]
fn built_in_aliases_preserve_primary_hints_and_startup_validity() {
    for workspace in [false, true] {
        let runtime = RuntimeKeymap::for_session(&TuiKeymap::default(), workspace)
            .expect("built-in aliases must not prevent startup");
        assert_eq!(
            runtime.vim_search.previous,
            vec![
                KeyBinding::new(KeyCode::Char('N'), KeyModifiers::NONE),
                KeyBinding::new(KeyCode::Char('n'), KeyModifiers::SHIFT),
            ]
        );
        for (ch, modifiers) in [
            ('N', KeyModifiers::NONE),
            ('N', KeyModifiers::SHIFT),
            ('n', KeyModifiers::SHIFT),
        ] {
            assert!(
                runtime
                    .vim_search
                    .previous
                    .is_pressed(KeyEvent::new(KeyCode::Char(ch), modifiers))
            );
        }
        assert!(
            !runtime
                .vim_search
                .previous
                .is_pressed(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
        );
    }
}

#[test]
fn shifted_unicode_config_matches_terminal_events_and_capture() {
    for (spec, other_modifiers) in [
        ("shift-ф", KeyModifiers::NONE),
        (
            "ctrl-alt-shift-ф",
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
    ] {
        let config = toml::from_str(&format!("[list]\nmove_down = '{spec}'")).unwrap();
        let runtime = RuntimeKeymap::from_config(&config).unwrap();
        for (ch, shift) in [
            ('ф', KeyModifiers::SHIFT),
            ('Ф', KeyModifiers::SHIFT),
            ('Ф', KeyModifiers::NONE),
        ] {
            let event = KeyEvent {
                base_layout: Some(('a', other_modifiers | KeyModifiers::SHIFT)),
                ..KeyEvent::new(KeyCode::Char(ch), other_modifiers | shift)
            };
            assert_eq!(runtime.list.action_for(event), Some(ListAction::MoveDown));
            let bindings = std::collections::HashSet::from([runtime.list.move_down[0]]);
            assert!(bindings.contains(&KeyBinding::from_event(event)));
            assert_eq!(
                KeyBinding::from_event(event).normalized_parts(),
                runtime.list.move_down[0].normalized_parts(),
            );
            assert_eq!(
                runtime.list.action_for(KeyEvent {
                    kind: KeyEventKind::Release,
                    ..event
                }),
                None,
            );
        }
        assert_eq!(
            runtime
                .list
                .action_for(KeyEvent::new(KeyCode::Char('ф'), other_modifiers)),
            None,
        );
        if !other_modifiers.is_empty() {
            assert_eq!(
                runtime
                    .list
                    .action_for(KeyEvent::new(KeyCode::Char('Ф'), KeyModifiers::CONTROL,)),
                None,
            );
        }
    }
}

#[test]
fn unicode_matching_aliases_deduplicate_and_conflict_consistently() {
    let config = toml::from_str("[list]\nmove_down = ['Ф', 'shift-ф']").unwrap();
    let runtime = RuntimeKeymap::from_config(&config).unwrap();
    assert_eq!(runtime.list.move_down.len(), 1);
    let config = toml::from_str("[list]\nmove_down = 'Ф'\nmove_up = 'shift-ф'").unwrap();
    let error = RuntimeKeymap::from_config(&config).expect_err("matching aliases conflict");
    assert!(error.contains("Ambiguous `tui.keymap.list`"), "{error}");
}

#[test]
fn reserved_shift_tab_rejects_configured_chords_and_leader() {
    for setting in [
        "open_transcript = 'shift-tab x'",
        "open_transcript = 'ctrl-x shift-tab'",
        "leader = 'shift-tab'",
    ] {
        let config = toml::from_str(&format!("[global]\n{setting}")).unwrap();
        let error = RuntimeKeymap::from_config(&config)
            .expect_err("configured Shift+Tab must remain reserved");
        assert!(
            error.contains("fixed.cycle_collaboration_mode"),
            "{setting}: {error}"
        );
    }
}

#[test]
fn built_in_sidebar_shift_tab_completes_for_both_terminal_encodings() {
    let runtime = RuntimeKeymap::for_session(&TuiKeymap::default(), /*workspace*/ true).unwrap();
    let contexts = KeymapContextSet::new(KeymapContext::Global).with_focused_sidebar();
    for event in [
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
    ] {
        let mut matcher = KeyChordMatcher::default();
        let (code, modifiers) = runtime.chords.leader[0].parts();
        assert!(matches!(
            matcher.advance(KeyEvent::new(code, modifiers), &runtime.chords, contexts),
            KeyChordMatch::Pending(_)
        ));
        let KeyChordMatch::Completed(dispatch) = matcher.advance(event, &runtime.chords, contexts)
        else {
            panic!("the built-in leader Shift+Tab must complete sidebar_up");
        };
        assert!(runtime.app.sidebar_up.is_pressed(dispatch));
    }
}

#[test]
fn unicode_aliases_conflict_across_vim_search_contexts() {
    for (context, action) in [("vim_normal", "move_left"), ("vim_operator", "motion_left")] {
        let config = toml::from_str(&format!(
            "[{context}]\n{action} = 'Ф'\n[vim_search]\nforward = 'shift-ф'"
        ))
        .unwrap();
        let error = RuntimeKeymap::from_config(&config)
            .expect_err("matching Unicode aliases cannot select both a motion and search");
        assert!(
            error.contains("Conflicting `tui.keymap.vim_search.forward`"),
            "{error}"
        );
        assert!(
            error.contains(&format!("tui.keymap.{context}.{action}")),
            "{error}"
        );
    }
}

#[test]
fn unicode_aliases_conflict_in_chord_prefixes_and_completions() {
    for (left, right) in [("Ф x", "shift-ф x"), ("g Ф", "g shift-ф")] {
        let config = toml::from_str(&format!(
            "[vim_normal]\nmove_left = '{left}'\nmove_right = '{right}'"
        ))
        .unwrap();
        let error = RuntimeKeymap::from_config(&config)
            .expect_err("matching Unicode chords cannot select two actions");
        assert!(error.contains("tui.keymap.vim_normal.move_"), "{error}");
    }
}

#[test]
fn unicode_case_folding_preserves_scalar_and_consent_boundaries() {
    // İ expands, K crosses into ASCII, ℂ has no lowercase mapping, and 山 is uncased.
    for ch in ['İ', 'K', 'ℂ', '山'] {
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            let event = KeyEvent::new(KeyCode::Char(ch), modifiers);
            assert_eq!(
                KeyBinding::from_event(event).parts(),
                (event.code, modifiers)
            );
        }
    }
    for (ascii, unicode) in [('i', 'İ'), ('k', 'K')] {
        let binding = KeyBinding::new(KeyCode::Char(ascii), KeyModifiers::SHIFT);
        assert!(!binding.is_press(KeyEvent::new(KeyCode::Char(unicode), KeyModifiers::NONE)));
        assert!(!binding.is_press(KeyEvent::new(KeyCode::Char(unicode), KeyModifiers::SHIFT)));
    }
    for spec in ["Ф", "shift-ф", "K", "shift-K"] {
        let config = toml::from_str(&format!("[approval]\napprove = '{spec}'")).unwrap();
        let error = RuntimeKeymap::from_config(&config).expect_err("Unicode cannot grant consent");
        assert!(error.contains("non-ASCII"), "{spec}: {error}");
    }
}
