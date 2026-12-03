use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use codex_protocol::ThreadId;
use serde::Serialize;
use tokio::process::Command;

use crate::Hook;
use crate::HookEvent;
use crate::HookPayload;
use crate::HookResult;
use crate::registry::command_from_argv;

/// Legacy notify payload appended as the final argv argument for backward compatibility.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum UserNotification {
    #[serde(rename_all = "kebab-case")]
    AgentTurnComplete {
        thread_id: String,
        turn_id: String,
        cwd: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        client: Option<String>,
        input_messages: Vec<String>,
        last_assistant_message: Option<String>,
    },
}

pub fn legacy_notify_json(payload: &HookPayload) -> Result<String, serde_json::Error> {
    match &payload.hook_event {
        HookEvent::AfterAgent { event } => {
            serde_json::to_string(&UserNotification::AgentTurnComplete {
                thread_id: event.thread_id.to_string(),
                turn_id: event.turn_id.clone(),
                cwd: payload.cwd.display().to_string(),
                client: payload.client.clone(),
                input_messages: event.input_messages.clone(),
                last_assistant_message: event.last_assistant_message.clone(),
            })
        }
    }
}

#[derive(Serialize)]
#[serde(
    tag = "type",
    rename = "agent-turn-complete",
    rename_all = "kebab-case"
)]
struct ComputerUseTurnCompletion<'a> {
    thread_id: ThreadId,
    turn_id: &'a str,
}

fn is_computer_use_helper(program: &str) -> bool {
    // The macOS service registers the client inside its app bundle. A custom
    // notifier with the same executable name outside the bundle is unrelated.
    if Path::new(program).ends_with("SkyComputerUseClient.app/Contents/MacOS/SkyComputerUseClient")
    {
        return true;
    }

    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = name.trim_end_matches([' ', '.']);
    // Windows can resolve an executable even when its extension is omitted.
    name.eq_ignore_ascii_case("codex-computer-use.exe")
        || name.eq_ignore_ascii_case("codex-computer-use-arm64.exe")
        || (cfg!(windows)
            && (name.eq_ignore_ascii_case("codex-computer-use")
                || name.eq_ignore_ascii_case("codex-computer-use-arm64")))
}

fn previous_notifier(args: &[String]) -> Option<Vec<String>> {
    let [flag, encoded] = args else {
        return None;
    };
    if flag != "--previous-notify" {
        return None;
    }
    let mut argv: Vec<String> = serde_json::from_str(encoded).ok()?;
    // Older configurations can nest helpers. Only unwrap the exact writer format.
    while is_computer_use_helper(argv.first()?) {
        let [_, action, flag, encoded] = argv.as_slice() else {
            return None;
        };
        if action != "turn-ended" || flag != "--previous-notify" {
            return None;
        }
        argv = serde_json::from_str(encoded).ok()?;
    }
    Some(argv)
}

fn notify_commands(
    argv: &[String],
    environment: &[(OsString, OsString)],
    payload: &HookPayload,
) -> Option<(Command, Option<Command>)> {
    let prepare = |args: &[String], json: String| {
        let mut command = command_from_argv(args, environment.iter().cloned())?;
        #[cfg(windows)]
        let json = windows_notify_arg(args, json);
        command
            .arg(json)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Some(command)
    };

    if let [program, action, args @ ..] = argv
        && action == "turn-ended"
        && is_computer_use_helper(program)
    {
        let HookEvent::AfterAgent { event } = &payload.hook_event;
        let metadata = serde_json::to_string(&ComputerUseTurnCompletion {
            thread_id: event.thread_id,
            turn_id: &event.turn_id,
        })
        .ok()?;
        // Remove forwarding so only Core can launch the user's notifier.
        let helper = prepare(&argv[..2], metadata)?;
        let previous = previous_notifier(args)
            .and_then(|args| prepare(&args, legacy_notify_json(payload).ok()?));
        return Some((helper, previous));
    }
    Some((prepare(argv, legacy_notify_json(payload).ok()?)?, None))
}

// TODO: Remove this hook and its environment plumbing when legacy `notify` support is removed.
pub(crate) fn notify_hook(argv: Vec<String>, environment: Arc<Vec<(OsString, OsString)>>) -> Hook {
    let argv = Arc::new(argv);
    Hook {
        name: "legacy_notify".to_string(),
        func: Arc::new(move |payload: &HookPayload| {
            let argv = Arc::clone(&argv);
            let environment = Arc::clone(&environment);
            Box::pin(async move {
                let Some((mut command, previous)) = notify_commands(&argv, &environment, payload)
                else {
                    return HookResult::Success;
                };
                if let Err(err) = command.spawn() {
                    return HookResult::FailedContinue(err.into());
                }
                // Launch both children before returning so a one-shot CLI can exit.
                // The saved notifier may run before the helper signals cleanup.
                if let Some(mut previous) = previous
                    && let Err(err) = previous.spawn()
                {
                    return HookResult::FailedContinue(err.into());
                }
                HookResult::Success
            })
        }),
    }
}

#[cfg(windows)]
fn windows_notify_arg(argv: &[String], json: String) -> String {
    let program = argv[0].to_ascii_lowercase();
    let batch = program.ends_with(".cmd") || program.ends_with(".bat");
    let cmd = matches!(program.rsplit(['/', '\\']).next(), Some("cmd" | "cmd.exe"));
    let limit = if batch || cmd { 8191 - 30 } else { 32766 };
    let mut len = argv.len() + 260 * usize::from(batch && Path::new(&program).is_relative());
    for part in argv.iter().chain([&json]).flat_map(|arg| arg.split('"')) {
        len += part.encode_utf16().count() + 2 + 7 * usize::from(batch) * part.matches('%').count();
        len += part.len() - part.trim_end_matches('\\').len();
    }
    if len > limit // Windows rejects long commands. cmd.exe can silently skip the script.
        && let Ok(mut event) = serde_json::from_str::<serde_json::Value>(&json)
    {
        event["input-messages"] = serde_json::json!([]);
        event["last-assistant-message"] = serde_json::Value::Null;
        event["messages-omitted"] = true.into();
        return std::cmp::min_by_key(json, event.to_string(), |s| s.encode_utf16().count());
    }
    json
}

#[cfg(test)]
#[path = "legacy_notify_tests.rs"]
mod command_tests;

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use codex_protocol::ThreadId;
    use codex_protocol::shell_environment::CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN_ENV_VAR;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use pretty_assertions::assert_eq;
    use serde_json::Value;
    use serde_json::json;

    use super::*;
    use crate::HookEventAfterAgent;

    pub(super) fn expected_notification_json() -> Value {
        let cwd = test_path_buf("/Users/example/project");
        json!({
            "type": "agent-turn-complete",
            "thread-id": "b5f6c1c2-1111-2222-3333-444455556666",
            "turn-id": "12345",
            "cwd": cwd.display().to_string(),
            "client": "codex-tui",
            "input-messages": ["Rename `foo` to `bar` and update the callsites."],
            "last-assistant-message": "Rename complete and verified `cargo build` succeeds.",
        })
    }

    #[test]
    fn test_user_notification() -> Result<()> {
        let notification = UserNotification::AgentTurnComplete {
            thread_id: "b5f6c1c2-1111-2222-3333-444455556666".to_string(),
            turn_id: "12345".to_string(),
            cwd: test_path_buf("/Users/example/project")
                .display()
                .to_string(),
            client: Some("codex-tui".to_string()),
            input_messages: vec!["Rename `foo` to `bar` and update the callsites.".to_string()],
            last_assistant_message: Some(
                "Rename complete and verified `cargo build` succeeds.".to_string(),
            ),
        };
        let serialized = serde_json::to_string(&notification)?;
        let actual: Value = serde_json::from_str(&serialized)?;
        assert_eq!(actual, expected_notification_json());
        Ok(())
    }

    pub(super) fn sample_hook_payload() -> HookPayload {
        HookPayload {
            session_id: ThreadId::new(),
            cwd: test_path_buf("/Users/example/project").abs(),
            client: Some("codex-tui".to_string()),
            triggered_at: chrono::Utc::now(),
            hook_event: HookEvent::AfterAgent {
                event: HookEventAfterAgent {
                    thread_id: ThreadId::from_string("b5f6c1c2-1111-2222-3333-444455556666")
                        .expect("valid thread id"),
                    turn_id: "12345".to_string(),
                    input_messages: vec![
                        "Rename `foo` to `bar` and update the callsites.".to_string(),
                    ],
                    last_assistant_message: Some(
                        "Rename complete and verified `cargo build` succeeds.".to_string(),
                    ),
                },
            },
        }
    }

    #[test]
    fn legacy_notify_json_matches_historical_wire_shape() -> Result<()> {
        let payload = sample_hook_payload();
        let serialized = legacy_notify_json(&payload)?;
        let actual: Value = serde_json::from_str(&serialized)?;
        assert_eq!(actual, expected_notification_json());

        Ok(())
    }

    #[test]
    fn legacy_notify_command_replays_session_snapshot_and_scrubs_credentials() {
        let argv = vec!["notify-command".to_string()];
        let environment = vec![
            (
                OsString::from("CODEX_LEGACY_NOTIFY_SNAPSHOT"),
                OsString::from("captured"),
            ),
            (
                OsString::from(CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN_ENV_VAR),
                OsString::from("restricted-token"),
            ),
        ];

        let command = command_from_argv(&argv, environment)
            .expect("legacy notification command should be configured");
        let configured_environment = command
            .as_std()
            .get_envs()
            .filter_map(|(name, value)| {
                value.map(|value| (name.to_os_string(), value.to_os_string()))
            })
            .collect::<Vec<_>>();

        assert_eq!(
            configured_environment,
            vec![(
                OsString::from("CODEX_LEGACY_NOTIFY_SNAPSHOT"),
                OsString::from("captured"),
            )]
        );
    }
}
