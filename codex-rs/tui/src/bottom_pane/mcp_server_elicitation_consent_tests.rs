//! MCP text forms preserve drafts until an unambiguous configured shortcut grants consent.

#![cfg(test)]

use super::tests::form_request;
use super::tests::from_form_request;
use super::tests::test_sender;
use super::*;
use crate::app_event::AppEvent;

#[test]
fn text_fields_cannot_accept_through_ambiguous_control_bindings() {
    for action in ["submit", "queue"] {
        let ambiguous = toml::from_str(&format!("[composer]\n{action} = 'ctrl-с'")).unwrap();
        assert!(RuntimeKeymap::from_config(&ambiguous).is_err());
        let config = toml::from_str(&format!("[composer]\n{action} = 'alt-y'")).unwrap();
        let keymap = RuntimeKeymap::from_config(&config).unwrap();
        let (tx, mut events) = test_sender();
        let request = from_form_request(
            ThreadId::default(),
            form_request(
                "Enter a name",
                serde_json::json!({
                    "type": "object",
                    "properties": {"name": {"type": "string"}},
                    "required": ["name"],
                }),
                /*meta*/ None,
            ),
        )
        .unwrap();
        let mut overlay = McpServerElicitationOverlay::new_with_keymap(
            request, tx, /*has_input_focus*/ true, /*enhanced_keys_supported*/ true,
            /*disable_paste_burst*/ true, keymap,
        );
        overlay.handle_paste("Alice".to_string());
        assert!(overlay.keymap_contexts().contains(KeymapContext::Composer));
        overlay.handle_key_event(KeyEvent::new(KeyCode::Char('с'), KeyModifiers::CONTROL));
        assert!(!overlay.is_complete());
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
                event,
                AppEvent::SubmitThreadOp {
                    op: Op::ResolveElicitation {
                        decision: McpServerElicitationAction::Accept,
                        ..
                    },
                    ..
                }
            )),
            "metadata-free Ctrl+с must not accept the form"
        );
        overlay.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT));
        assert!(overlay.is_complete());
        assert!(
            std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
                event,
                AppEvent::SubmitThreadOp {
                    op: Op::ResolveElicitation { decision: McpServerElicitationAction::Accept, content: Some(content), .. },
                    ..
                } if content == serde_json::json!({"name": "Alice"})
            )),
            "safe Alt binding must accept the exact form content"
        );
    }
}
