//! Startup-hook trust must keep physical Ctrl+C cancellation ahead of configured bindings.

#![cfg(test)]

use super::tests::entry;
use super::*;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;

#[test]
fn physical_ctrl_c_cannot_confirm_startup_hook_trust_through_layout_binding() {
    let ambiguous = toml::from_str("[list]\naccept = 'ctrl-с'").unwrap();
    assert!(RuntimeKeymap::from_config(&ambiguous).is_err());
    let config = toml::from_str("[list]\naccept = 'alt-y'").unwrap();
    let keymap = RuntimeKeymap::from_config(&config).unwrap();
    for (code, base_layout, modifiers, expected) in [
        (
            'с',
            Some(('c', KeyModifiers::CONTROL)),
            KeyModifiers::CONTROL,
            Some(StartupHooksReviewSelection::ContinueWithoutTrusting),
        ),
        ('с', None, KeyModifiers::CONTROL, None),
        (
            'y',
            None,
            KeyModifiers::ALT,
            Some(StartupHooksReviewSelection::TrustAllAndContinue),
        ),
        (
            'c',
            None,
            KeyModifiers::CONTROL,
            Some(StartupHooksReviewSelection::ContinueWithoutTrusting),
        ),
        (
            'C',
            None,
            KeyModifiers::CONTROL,
            Some(StartupHooksReviewSelection::ContinueWithoutTrusting),
        ),
    ] {
        let (tx_raw, _rx) = unbounded_channel::<AppEvent>();
        let mut view = selection_view(
            &entry(),
            /*trust_all_error*/ None,
            /*trusting_all*/ false,
            AppEventSender::new(tx_raw),
            &keymap,
        );
        let mut matcher = crate::keymap::KeyChordMatcher::default();
        // Selecting the trust row alone must not confirm it.
        view.handle_key_event(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        assert_eq!(view.selected_index(), Some(1));
        assert!(!view.is_complete());
        handle_review_key(
            &mut view,
            &mut matcher,
            &keymap,
            KeyEvent {
                base_layout,
                ..KeyEvent::new(KeyCode::Char(code), modifiers)
            },
        );
        assert_eq!(selected_choice(&mut view), expected);
        assert!(!matcher.is_pending());
    }
}
