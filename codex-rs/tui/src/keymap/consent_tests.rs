//! Consent shortcuts must remain unambiguous across layouts, chords, and expanded leaders.

#![cfg(test)]

use super::RuntimeKeymap;

#[test]
fn consent_actions_reject_ambiguous_unicode_strokes() {
    for (context, action) in [
        ("list", "accept"),
        ("composer", "submit"),
        ("composer", "queue"),
        ("global", "submit"),
        ("global", "queue"),
        ("approval", "approve"),
        ("approval", "approve_for_session"),
        ("approval", "approve_for_prefix"),
        ("chat", "next_permission_mode"),
        ("chat", "previous_permission_mode"),
    ] {
        for spec in [
            "т",
            "shift-т",
            "alt-т",
            "super-т",
            "ctrl-с",
            "ctrl-shift-с",
            "ctrl-alt-с",
            "ctrl-x ctrl-с",
            "ctrl-с x",
            "leader ctrl-с",
        ] {
            let config = toml::from_str(&format!("[{context}]\n{action} = '{spec}'"))
                .expect("Unicode syntax is valid");
            let error = RuntimeKeymap::from_config(&config)
                .expect_err("ambiguous control stroke must not grant consent");
            let resolved_context = if context == "global" {
                "composer"
            } else {
                context
            };
            assert!(error.contains(&format!("tui.keymap.{resolved_context}.{action}")));
            assert!(error.contains("non-ASCII"), "{spec}: {error}");
        }
        let section = if context == "global" {
            String::new()
        } else {
            format!("[{context}]\n")
        };
        let config = toml::from_str(&format!(
            "[global]\nleader = ['ctrl-x', 'ctrl-с']\n{section}{action} = 'leader y'"
        ))
        .expect("valid leader syntax");
        let error = RuntimeKeymap::from_config(&config)
            .expect_err("each expanded consent leader must be safe");
        assert!(error.contains("non-ASCII"), "{error}");
    }
}

#[test]
fn unicode_control_bindings_remain_available_outside_consent() {
    for config in [
        "[list]\nmove_down = 'ctrl-с'",
        "[composer]\nhistory_search_previous = 'ctrl-с'",
        "[global]\ntoggle_raw_output = 'ctrl-с'",
        "[global]\nleader = 'ctrl-с'\n[composer]\nhistory_search_previous = 'leader h'",
        "[list]\naccept = 'alt-y'",
        "[approval]\napprove = 'alt-y'",
    ] {
        let keymap = toml::from_str(config).expect("valid config syntax");
        RuntimeKeymap::from_config(&keymap).expect("unambiguous binding remains available");
    }
}
