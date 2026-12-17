#![cfg(test)]

//! Verify prompt decoding and tool identity filtering.

use super::automation_instructions;
use super::delivered_prompt_preview;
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
        assert_eq!(delivered_prompt_preview(&output).as_deref(), expected);
        for kind in [
            FunctionCallOutputKind::Automation,
            FunctionCallOutputKind::ToolResult,
        ] {
            output.kind = Some(kind);
            assert_eq!(delivered_prompt_preview(&output), None);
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
        assert_eq!(delivered_prompt_preview(&output).as_deref(), expected);
        output.kind = None;
        assert_eq!(delivered_prompt_preview(&output), None);
    }
}

#[test]
fn automation_instructions_preserve_verbatim_prompts() {
    let prompt = "    git status\n    git diff\n\nCheck `&lt;main&gt;`.\n\n- Report <changes>";
    let cron = format!(
        "Automation: Review\r\nAutomation ID: review\r\nAutomation memory: /private/path\r\nLast run: never\r\n\r\n{prompt}"
    );
    let heartbeat = format!(
        "<heartbeat>\r\n<current_time_iso>2026-12-14T12:00:00Z</current_time_iso>\r\n<instructions>\r\n{prompt}\r\n</instructions>\r\n</heartbeat>"
    );
    let desktop_heartbeat = format!(
        "<heartbeat>\n  <automation_id>review</automation_id>\n  <current_time_iso>2026-12-14T12:00:00Z</current_time_iso>\n  <instructions>\n{prompt}\n  </instructions>\n</heartbeat>\n"
    );
    let compact_heartbeat = format!(
        "<heartbeat><current_time_iso>now</current_time_iso><instructions>{prompt}</instructions></heartbeat>"
    );
    for output in
        [cron, heartbeat, desktop_heartbeat, compact_heartbeat].map(FunctionCallOutputBody::Text)
    {
        assert_eq!(
            automation_instructions(
                Some(FunctionCallOutputKind::Automation),
                Some("tasks"),
                "assign",
                &output
            ),
            Some(prompt)
        );
        assert_eq!(
            automation_instructions(/*kind*/ None, Some("tasks"), "assign", &output),
            None
        );
        assert_eq!(
            automation_instructions(
                Some(FunctionCallOutputKind::ToolResult),
                Some("agent"),
                "automation_run",
                &output
            ),
            None
        );
    }
}

#[test]
fn automation_instructions_reject_incomplete_or_empty_envelopes() {
    for text in [
        "Automation: Daily\nAutomation ID: daily\nAutomation memory: /private/path\nLast run: never\n\n   ",
        "Automation: Daily\nAutomation ID: daily\n\nAutomation memory: /private/path\nLast run: never\n\nCheck the build.",
        "Automation: Daily\nAutomation ID: x\nAutomation memory: x\nLast run: never\n\nNotes\nAutomation ID: daily\nAutomation memory: /private/path\nLast run: never\n\nCheck the build.",
        "<heartbeat><instructions>Check the build.</instructions></heartbeat>",
        "<heartbeat><current_time_iso>now</current_time_iso><instructions>Check the build.</heartbeat>",
        "<heartbeat><current_time_iso>now</current_time_iso><instructions> </instructions></heartbeat>",
    ] {
        let output = FunctionCallOutputBody::Text(text.into());
        assert_eq!(
            automation_instructions(
                Some(FunctionCallOutputKind::Automation),
                Some("agent"),
                "automation_run",
                &output
            ),
            None,
            "{text}"
        );
    }
}
