//! Verify delegated preview decoding and tool identity filtering.

use super::delegated_output_preview;
use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use pretty_assertions::assert_eq;

#[test]
fn delegated_previews_unwrap_only_recognized_inputs() {
    let wrapped = "<codex_delegation>\n  <source_thread_id>source</source_thread_id>\n  <input>Check &lt;main&gt; &amp; &amp;lt;literal&amp;gt;</input>\n</codex_delegation>";
    for (namespace, name, text, expected) in [
        (
            Some("codex_app"),
            "create_thread",
            wrapped,
            Some("Check <main> & &lt;literal&gt;"),
        ),
        (
            Some("codex_tui"),
            "send_message_to_thread",
            wrapped,
            Some("Check <main> & &lt;literal&gt;"),
        ),
        (
            Some("codex_app"),
            "create_thread",
            "plain &lt;text&gt;",
            Some("plain &lt;text&gt;"),
        ),
        (Some("codex_tui"), "create_thread", "  ", None),
        (Some("other"), "create_thread", wrapped, None),
        (None, "create_thread", wrapped, None),
        (Some("codex_app"), "shell", wrapped, None),
        (
            Some("codex_app"),
            "create_thread",
            "<codex_delegation>incomplete",
            Some("<codex_delegation>incomplete"),
        ),
    ] {
        let mut output = FunctionCallOutputItem {
            kind: None,
            is_steer: false,
            id: "output".to_string(),
            name: name.to_string(),
            namespace: namespace.map(str::to_string),
            output: FunctionCallOutputBody::Text(text.to_string()),
        };
        assert_eq!(delegated_output_preview(&output).as_deref(), expected);
        for kind in [
            FunctionCallOutputKind::Automation,
            FunctionCallOutputKind::ToolResult,
        ] {
            output.kind = Some(kind);
            assert_eq!(delegated_output_preview(&output), None);
        }
    }
}

#[test]
fn explicit_delegations_preview_text_without_requiring_a_known_tool() {
    let content =
        FunctionCallOutputBody::ContentItems(vec![FunctionCallOutputContentItem::InputText {
            text: "Check the build.".into(),
        }]);
    for (body, expected) in [
        (FunctionCallOutputBody::Text("Check the build.".into()), Some("Check the build.")),
        (content, None),
        (FunctionCallOutputBody::Text("  ".into()), None),
        (FunctionCallOutputBody::Text("<codex_delegation><source_thread_id>source</source_thread_id><source_orbit_id>orbit</source_orbit_id><input>Check &lt;main&gt;</input></codex_delegation>".into()), Some("Check <main>")),
    ] {
        let mut output = FunctionCallOutputItem {
            id: "output".into(),
            kind: Some(FunctionCallOutputKind::Delegation),
            is_steer: false,
            name: "assign".into(),
            namespace: None,
            output: body,
        };
        assert_eq!(delegated_output_preview(&output).as_deref(), expected);
        output.kind = None;
        assert_eq!(delegated_output_preview(&output), None);
    }
}
