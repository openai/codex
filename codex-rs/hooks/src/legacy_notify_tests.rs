//! Computer Use cleanup and user notifications must get distinct payloads.
#![cfg(test)]

use anyhow::Result;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

use super::notify_commands;
use super::tests::expected_notification_json;
use super::tests::sample_hook_payload;

const MAC_HELPER: &str = "/Applications/Codex Computer Use.app/Contents/SharedSupport/SkyComputerUseClient.app/Contents/MacOS/SkyComputerUseClient";

fn args(command: &tokio::process::Command) -> Vec<&str> {
    command
        .as_std()
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect()
}

#[test]
fn helpers_receive_only_metadata_and_custom_notifiers_keep_their_arguments() -> Result<()> {
    let payload = sample_hook_payload();
    let custom = [
        r"C:\My Tools\notify.exe",
        "turn-ended",
        "a \"quoted\" argument",
        "",
    ]
    .map(str::to_owned);
    let (direct, previous) = notify_commands(&custom, &[], &payload).unwrap();
    assert!(previous.is_none());
    let direct_args = args(&direct);
    assert_eq!(direct_args[..3], custom[1..]);
    assert_eq!(
        serde_json::from_str::<Value>(direct_args[3])?,
        expected_notification_json()
    );

    let encoded = serde_json::to_string(&custom)?;
    let nested_windows = serde_json::to_string(&[
        "codex-computer-use.exe",
        "turn-ended",
        "--previous-notify",
        &encoded,
    ])?;
    let nested_mac =
        serde_json::to_string(&[MAC_HELPER, "turn-ended", "--previous-notify", &encoded])?;
    for program in [
        r"C:\Program Files\Codex\codex-computer-use.exe",
        "C:/Program Files/Codex/CODEX-COMPUTER-USE-ARM64.EXE",
        MAC_HELPER,
    ] {
        for saved in [
            None,
            Some(&encoded),
            Some(&nested_windows),
            Some(&nested_mac),
        ] {
            let mut argv = vec![program.to_owned(), "turn-ended".to_owned()];
            if let Some(saved) = saved {
                argv.extend(["--previous-notify".to_owned(), saved.clone()]);
            }
            let (helper, previous) = notify_commands(&argv, &[], &payload).unwrap();
            let helper_args = args(&helper);
            assert_eq!(helper_args.len(), 2);
            assert_eq!(helper_args[0], "turn-ended");
            assert_eq!(
                serde_json::from_str::<Value>(helper_args[1])?,
                json!({
                    "type": "agent-turn-complete",
                    "thread-id": "b5f6c1c2-1111-2222-3333-444455556666",
                    "turn-id": "12345",
                })
            );
            assert_eq!(previous.is_some(), saved.is_some());
            if let Some(previous) = previous {
                assert_eq!(
                    previous.as_std().get_program(),
                    direct.as_std().get_program()
                );
                assert_eq!(args(&previous), direct_args);
            }
        }
    }
    Ok(())
}

#[test]
fn unrelated_mac_commands_keep_the_full_notification() -> Result<()> {
    let payload = sample_hook_payload();
    for (program, action) in [
        ("/usr/local/bin/SkyComputerUseClient", "turn-ended"),
        (
            "/tmp/OtherSkyComputerUseClient.app/Contents/MacOS/SkyComputerUseClient",
            "turn-ended",
        ),
        (MAC_HELPER, "other-action"),
    ] {
        let argv = [program.to_owned(), action.to_owned()];
        let (custom, previous) = notify_commands(&argv, &[], &payload).unwrap();
        assert!(previous.is_none());
        let actual = args(&custom);
        assert_eq!(actual[0], action);
        assert_eq!(
            serde_json::from_str::<Value>(actual[1])?,
            expected_notification_json()
        );
    }
    Ok(())
}

#[test]
fn malformed_or_ambiguous_chains_only_run_cleanup() {
    let payload = sample_hook_payload();
    let base = ["codex-computer-use.exe", "turn-ended"].map(str::to_owned);
    let (cleanup, _) = notify_commands(&base, &[], &payload).unwrap();
    for tail in [
        vec![],
        vec!["invalid"],
        vec!["[]"],
        vec![r#"[""]"#],
        vec![r#"["notify", 1]"#],
        vec![r#"["codex-computer-use-arm64.exe", "unexpected"]"#],
        vec![r#"["codex-computer-use.exe", "turn-ended"]"#],
        vec![
            r#"["/tmp/SkyComputerUseClient.app/Contents/MacOS/SkyComputerUseClient","turn-ended","--previous-notify","bad-json"]"#,
        ],
        vec![r#"["a"]"#, "--previous-notify", r#"["b"]"#],
    ] {
        let mut argv = base.to_vec();
        argv.push("--previous-notify".to_owned());
        argv.extend(tail.into_iter().map(str::to_owned));
        let (helper, previous) = notify_commands(&argv, &[], &payload).unwrap();
        assert!(previous.is_none());
        assert_eq!(args(&helper), args(&cleanup));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saved_notifier_and_hook_finish_while_cleanup_is_still_running() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let helper = dir.path().join("codex-computer-use.exe");
    let receipt = dir.path().join("receipt");
    let hold = receipt.with_extension("hold");
    std::fs::write(&hold, "")?;
    let custom = [
        "/bin/sh",
        "-c",
        r#"printf '%s\n' "$1" >> "$RECEIPT"; : > "$RECEIPT.done""#,
        "notify",
    ];
    let hook = super::notify_hook(
        vec![
            helper.to_str().unwrap().to_owned(),
            "turn-ended".to_owned(),
            "--previous-notify".to_owned(),
            serde_json::to_string(&custom)?,
        ],
        Arc::new(vec![("RECEIPT".into(), receipt.clone().into_os_string())]),
    );
    let payload = sample_hook_payload();
    // If the helper cannot start, the previous notifier must not run.
    assert!(matches!(
        hook.execute(&payload).await.result,
        crate::HookResult::FailedContinue(_)
    ));
    std::fs::write(
        &helper,
        r#"#!/bin/sh
printf '%s\n' "$#" "$2" > "$RECEIPT.helper"
while [ -e "$RECEIPT.hold" ]; do sleep 0.02; done
: > "$RECEIPT.finished"
exit 1
"#,
    )?;
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700))?;

    // Keep the helper alive until both dispatch and custom delivery have completed.
    // The timeout only bounds a failing test. The hold file controls ordering.
    tokio::time::timeout(Duration::from_secs(3), async {
        assert!(matches!(
            hook.execute(&payload).await.result,
            crate::HookResult::Success
        ));
        while !receipt.with_extension("helper").exists() || !receipt.with_extension("done").exists()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(!receipt.with_extension("finished").exists());
    std::fs::remove_file(hold)?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !receipt.with_extension("finished").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    let output = std::fs::read_to_string(receipt.with_extension("helper"))?;
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], "2");
    assert_eq!(
        serde_json::from_str::<Value>(lines[1])?,
        json!({
            "type": "agent-turn-complete",
            "thread-id": "b5f6c1c2-1111-2222-3333-444455556666",
            "turn-id": "12345",
        })
    );
    assert_eq!(
        std::fs::read_to_string(receipt)?,
        format!("{}\n", super::legacy_notify_json(&payload)?)
    );
    Ok(())
}
