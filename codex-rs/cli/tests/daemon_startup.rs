//! Exercises daemon startup and excluded resume/fork pickers with Cargo's CLI executable.

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use codex_protocol::config_types::WebSearchMode;
use pretty_assertions::assert_eq;
use std::collections::VecDeque;
use std::fs;
use std::process::Command;
use std::time::Duration;

const LEGACY_RESUME_TOKEN: &str = "test-legacy-pane-token-0123456789";

#[cfg(target_os = "linux")]
fn check_terminal_resume_procfs(
    pid: u32,
    executable: &std::path::Path,
    cwd: &std::path::Path,
    token: &str,
) -> Result<()> {
    let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
    assert_eq!(fs::read_link(proc.join("exe"))?, executable.canonicalize()?);
    assert_eq!(fs::read_link(proc.join("cwd"))?, cwd.canonicalize()?);
    let environment = fs::read(proc.join("environ"))?;
    // Check the full mask, including the first and last bytes of each value.
    // A similarly named variable must survive the exact-key match.
    for (key, value) in [
        ("OSC7577_TOKEN", "*".repeat(token.len())),
        (
            "PROGRAM_RESUME_TOKEN",
            "*".repeat(LEGACY_RESUME_TOKEN.len()),
        ),
        ("OSC7577_TOKEN_CONTROL", "unchanged".to_string()),
    ] {
        let expected = format!("{key}={value}");
        ensure!(
            environment
                .split(|byte| *byte == 0)
                .any(|entry| entry == expected.as_bytes()),
            "unexpected procfs value for {key}"
        );
    }
    Ok(())
}

#[tokio::test]
#[cfg(unix)]
async fn auto_daemon_start_attaches_to_shared_server() -> Result<()> {
    daemon_startup("start").await
}

#[tokio::test]
#[cfg(unix)]
async fn terminal_resume_reports_the_native_executable_and_clears_on_quit() -> Result<()> {
    daemon_startup("restore").await
}

#[tokio::test]
#[cfg(unix)]
async fn agents_can_offer_restart_for_managed_daemon() -> Result<()> {
    daemon_startup("agents").await
}

#[tokio::test]
#[cfg(unix)]
async fn agents_no_daemon_uses_embedded_even_with_a_running_daemon() -> Result<()> {
    daemon_startup("agents-no-daemon").await
}

#[tokio::test]
#[cfg(unix)]
async fn signed_out_custom_oss_provider_skips_a_running_daemon() -> Result<()> {
    daemon_startup("oss-custom-cli").await
}

#[tokio::test]
#[cfg(unix)]
async fn signed_out_configured_oss_provider_skips_daemon_auto_start() -> Result<()> {
    daemon_startup("oss-custom-config").await
}

#[tokio::test]
#[cfg(unix)]
async fn agents_defers_launch_directory_trust_until_starting_a_task() -> Result<()> {
    daemon_startup("agents-untrusted").await
}

#[tokio::test]
#[cfg(unix)]
async fn agents_cancels_folder_consent_when_daemon_restarts() -> Result<()> {
    daemon_startup("agents-trust-restart").await
}

#[tokio::test]
#[cfg(unix)]
async fn startup_folder_consent_explains_connection_loss() -> Result<()> {
    daemon_startup("startup-trust-restart").await
}

#[tokio::test]
#[cfg(unix)]
async fn discovered_managed_daemon_can_restart_with_auto_start_disabled() -> Result<()> {
    daemon_startup("discovered").await
}

#[tokio::test]
#[cfg(unix)]
async fn incompatible_daemon_can_cancel() -> Result<()> {
    daemon_startup("mismatch-cancel").await
}

#[tokio::test]
#[cfg(unix)]
async fn incompatible_daemon_can_run_embedded() -> Result<()> {
    daemon_startup("mismatch-embedded").await
}

#[tokio::test]
#[cfg(unix)]
async fn incompatible_daemon_can_restart_with_confirmed_settings() -> Result<()> {
    daemon_startup("mismatch-restart").await
}

#[tokio::test]
#[cfg(unix)]
async fn fresh_daemon_requires_confirmation_to_disable_shared_features() -> Result<()> {
    daemon_startup("mismatch-disable").await
}

#[tokio::test]
#[cfg(unix)]
async fn stopped_daemon_requires_confirmation_to_disable_persisted_features() -> Result<()> {
    daemon_startup("mismatch-disable-persisted").await
}

#[tokio::test]
async fn daemon_exclusion_survives_resume_picker() -> Result<()> {
    daemon_startup("resume").await
}

#[tokio::test]
async fn missing_resume_prints_the_migration_hint_once_before_the_error() -> Result<()> {
    daemon_startup("missing-resume").await
}

#[tokio::test]
async fn database_recovery_prints_the_migration_hint_once_across_attempts() -> Result<()> {
    daemon_startup("db-recovery").await
}

#[tokio::test]
async fn add_dir_failure_prints_the_migration_hint_once_before_exiting() -> Result<()> {
    daemon_startup("invalid-add-dir").await
}

#[tokio::test]
async fn resume_picker_escape_preserves_approve_for_me() -> Result<()> {
    daemon_startup("resume-fresh").await
}

#[tokio::test]
async fn daemon_exclusion_survives_fork_picker() -> Result<()> {
    daemon_startup("fork").await
}

#[tokio::test]
async fn daemon_auto_start_preserves_bedrock_onboarding() -> Result<()> {
    daemon_startup("bedrock").await
}

#[tokio::test]
#[cfg(windows)]
async fn elevated_local_tui_uses_embedded_without_starting_daemon() -> Result<()> {
    if !codex_app_server_daemon::is_elevated()? {
        eprintln!("requires an elevated Windows runner");
        return Ok(());
    }
    for command in ["elevated", "elevated-resume", "elevated-fork"] {
        daemon_startup(command).await?;
    }
    let codex = codex_utils_cargo_bin::cargo_bin("codex")?;
    let home = tempfile::tempdir()?;
    for operation in ["start", "restart"] {
        let output = Command::new(&codex)
            .env("CODEX_HOME", home.path())
            .args(["app-server", "daemon", operation])
            .output()?;
        ensure!(
            !output.status.success(),
            "{operation} must reject elevation"
        );
        ensure!(
            String::from_utf8_lossy(&output.stderr).contains("non-elevated terminal"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    ensure!(!home.path().join("app-server-daemon").exists());
    Ok(())
}

#[tokio::test]
#[cfg(windows)]
async fn restrictive_launcher_uses_embedded_if_daemon_cannot_start() -> Result<()> {
    const CHILD: &str = "CODEX_TEST_RESTRICTIVE_DAEMON_START";
    if std::env::var_os(CHILD).is_some() {
        // The PTY creates its own breakaway-permitted job. Add Cargo's
        // restriction *inside* the PTY so it is the CLI's innermost job.
        let job = codex_utils_pty::JobObject::create_without_breakaway()?;
        let codex = codex_utils_cargo_bin::cargo_bin("codex")?;
        let mut command = tokio::process::Command::new(codex);
        command
            .arg("--no-alt-screen")
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            // This interactive CLI must inherit the PTY console rather than use
            // the background helper's CREATE_NO_WINDOW launch policy.
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED)
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        ensure!(
            job.assign_and_resume_process(child.id().context("missing CLI pid")?)?
                .is_some(),
            "CLI job assignment failed"
        );
        let status = child.wait().await?;
        ensure!(status.success(), "CLI exited: {status}");
        return Ok(());
    }
    daemon_startup("restrictive-job").await
}

#[tokio::test]
#[cfg(unix)]
async fn bedrock_onboarding_starts_runtime_thread_with_running_daemon_credentials() -> Result<()> {
    daemon_startup("bedrock-running").await
}

async fn daemon_startup(command: &str) -> Result<()> {
    #[cfg(windows)]
    let elevated = codex_app_server_daemon::is_elevated()?;
    #[cfg(not(windows))]
    let elevated = false;
    let elevated_launch = command.starts_with("elevated");
    let custom_oss = command.starts_with("oss-custom-");
    let codex = codex_utils_cargo_bin::cargo_bin("codex")?.canonicalize()?;
    let workspace = tempfile::tempdir()?;
    let workspace_path = workspace.path().canonicalize()?;
    #[cfg(unix)]
    let home = tempfile::Builder::new().tempdir_in("/tmp")?;
    #[cfg(not(unix))]
    let home = tempfile::tempdir()?;
    // Keep cold Rosetta translation outside the timed startup assertions.
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    anyhow::ensure!(
        Command::new(&codex)
            .env("CODEX_HOME", home.path())
            .arg("--version")
            .output()?
            .status
            .success(),
        "failed to prepare CLI test executable"
    );
    let mismatch = command.starts_with("mismatch-");
    let bedrock_onboarding = matches!(command, "bedrock" | "bedrock-running");
    let trust_restart = matches!(command, "agents-trust-restart" | "startup-trust-restart");
    if trust_restart {
        fs::create_dir(workspace_path.join(".codex"))?;
        fs::write(
            workspace_path.join(".codex/config.toml"),
            "# project settings\n",
        )?;
    }
    let model = if command == "discovered" {
        Some(
            app_test_support::create_mock_responses_server_sequence_unchecked(vec![
                app_test_support::create_final_assistant_message_sse_response(
                    "Before restart reply",
                )?,
                app_test_support::create_final_assistant_message_sse_response(
                    "After restart reply",
                )?,
            ])
            .await,
        )
    } else {
        None
    };
    fs::write(
        home.path().join("config.toml"),
        format!(
            "{}\n\
         cli_auth_credentials_store = \"file\"\n\
         suppress_unstable_features_warning = true\nanalytics.enabled = false\n\
         windows.sandbox = \"unelevated\"\n\
         tui.disable_paste_burst = true\n\
         {}\n\
         notice.model_migrations.\"gpt-5.6-terra\" = \"gpt-6-sol\"\n\
         [projects.{}]\n{}\n",
            if command == "oss-custom-config" {
                "oss_provider = 'local'"
            } else if command == "bedrock-running" {
                // Let the first thread use the model from the selected provider's catalog.
                "tui.status_line=[\"provider\"]"
            } else if command == "discovered" {
                "model = \"test-model\""
            } else {
                "model = \"gpt-5.6-terra\""
            },
            if custom_oss {
                "tui.status_line=['provider']\n\
                 model_providers.local.name = 'Local'\n\
                 model_providers.local.base_url = 'http://127.0.0.1:9/v1'\n\
                 model_providers.local.requires_openai_auth = false"
                    .to_string()
            } else if let Some(model) = &model {
                format!(
                    r#"tui.status_line = ["model", "thread-id", "thread-name"]
features.daemon_auto_start = false
otel.metrics_exporter = "none"
check_for_update_on_startup = false
web_search = "disabled"
model_provider = "local"
model_providers.local = {{ name = "local", base_url = "{}/v1", wire_api = "responses" }}"#,
                    model.uri(),
                )
            } else if command == "restore" {
                // Bazel may stage the native executable inside the default temporary write grant.
                "default_permissions=\":read-only\"\ntui.status_line=[\"model\",\"thread-id\",\"thread-name\"]".to_string()
            } else if matches!(command, "start" | "resume-fresh")
                || (mismatch && command != "mismatch-cancel")
            {
                "tui.status_line = ['model', 'thread-id']".to_string()
            } else if bedrock_onboarding {
                "features.gcp_setup_wizard=false\nfeatures.gateway_setup_wizard=false".to_string()
            } else {
                String::new()
            },
            serde_json::to_string(&workspace_path)?,
            if trust_restart {
                ""
            } else if command == "agents-untrusted" {
                "trust_level = \"untrusted\""
            } else {
                "trust_level = \"trusted\""
            },
        ),
    )?;
    let persisted = command == "mismatch-disable-persisted";
    let disabling = matches!(command, "mismatch-disable" | "mismatch-disable-persisted");
    let restart = command == "mismatch-restart" || disabling;
    if !bedrock_onboarding && !custom_oss {
        fs::write(
            home.path().join("auth.json"),
            r#"{"OPENAI_API_KEY":"daemon-startup-test","tokens":null,"last_refresh":null}"#,
        )?;
    }
    let mut env = std::env::vars().collect::<std::collections::HashMap<_, _>>();
    for key in [
        "CODEX_EXEC_SERVER_URL",
        "CODEX_OSS_BASE_URL",
        "CODEX_OSS_PORT",
        "CODEX_ACCESS_TOKEN",
        "CODEX_API_KEY",
        "OPENAI_API_KEY",
        "OPENAI_FEDERATION_RULE_ID",
        "OPENAI_IDENTITY_TOKEN_FILE",
        "OPENAI_WORKLOAD_IDENTITY_CONTEXT",
    ] {
        env.remove(key);
    }
    // Keep the restore case on the default home, including a symlinked ~/.codex.
    #[cfg(unix)]
    let user_home = tempfile::tempdir()?;
    #[cfg(unix)]
    if command == "restore" {
        std::os::unix::fs::symlink(home.path(), user_home.path().join(".codex"))?;
        env.insert("HOME".into(), user_home.path().display().to_string());
        // A project first on PATH must not redirect the absolute resume command.
        let path = env.entry("PATH".into()).or_default();
        *path = format!("{}:{path}", workspace_path.display());
    }
    env.insert("CODEX_HOME".into(), home.path().display().to_string());
    env.insert(
        "CODEX_SQLITE_HOME".into(),
        home.path().display().to_string(),
    );
    env.insert("TERM".into(), "xterm-256color".into());
    env.remove("OSC7577_TOKEN");
    env.remove("PROGRAM_RESUME_TOKEN");
    let token = "test-pane-token-0123456789";
    if matches!(command, "restore" | "resume") {
        env.retain(|key, _| {
            !key.starts_with("TMUX")
                && !key.starts_with("ZELLIJ")
                && !matches!(key.as_str(), "STY" | "SSH_TTY" | "SSH_CONNECTION")
        });
        env.insert("OSC7577_TOKEN".into(), token.into());
        env.insert("PROGRAM_RESUME_TOKEN".into(), LEGACY_RESUME_TOKEN.into());
        env.insert("OSC7577_TOKEN_CONTROL".into(), "unchanged".into());
    }
    let mut args = vec!["--no-alt-screen".to_string()];
    let mut steps: VecDeque<(&str, &[u8])> = VecDeque::new();
    if matches!(
        command,
        "start"
            | "restore"
            | "agents"
            | "agents-no-daemon"
            | "agents-untrusted"
            | "discovered"
            | "bedrock"
            | "bedrock-running"
            | "restrictive-job"
    ) || mismatch
        || custom_oss
        || trust_restart
    {
        // A selected package with a stopped daemon avoids installing a release.
        let managed = home
            .path()
            .join("packages/app-server-daemon/current/bin")
            .join(if cfg!(windows) { "codex.exe" } else { "codex" });
        fs::create_dir_all(home.path().join("packages/app-server-daemon/current/bin"))?;
        // Hard links change the executable's ctime and invalidate Rosetta's translation cache.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&codex, &managed)?;
        #[cfg(not(unix))]
        fs::hard_link(&codex, &managed)
            .or_else(|_| codex_utils_cargo_bin::copy_executable(&codex, &managed))?;
        if command != "restrictive-job" {
            codex_uds::prepare_private_socket_directory(&home.path().join("app-server-daemon"))
                .await?;
            fs::write(
                home.path().join("app-server-daemon/settings.json"),
                if persisted {
                    r#"{"shutdownGraceSeconds":0,"updater":{"autoUpdateEnabled":false},"featureOverrides":{"api_key_model_discovery":true}}"#
                } else {
                    r#"{"shutdownGraceSeconds":0,"updater":{"autoUpdateEnabled":false}}"#
                },
            )?;
        }
    }
    let pid_file = home.path().join("app-server-daemon/daemon.pid");
    let result = async {
        let mut existing_daemon = if matches!(command, "bedrock-running" | "discovered" | "agents-no-daemon")
            || command == "oss-custom-cli"
            || (mismatch && !disabling)
        {
            if command == "bedrock-running" {
                // This Unix-only case uses a daemon-only token and no ambient profiles.
                env.insert("AWS_CONFIG_FILE".into(), "/dev/null".into());
                env.insert("AWS_SHARED_CREDENTIALS_FILE".into(), "/dev/null".into());
                env.remove("AWS_ACCESS_KEY_ID");
                env.remove("AWS_SECRET_ACCESS_KEY");
                env.insert("AWS_REGION".into(), "us-west-2".into());
                env.insert("AWS_BEARER_TOKEN_BEDROCK".into(), "daemon-only-test-token".into());
            }
            let started = Command::new(&codex)
                .env_clear()
                .envs(&env)
                .current_dir(&workspace_path)
                .args(["app-server", "daemon", "start"])
                .output()?;
            ensure!(
                started.status.success(),
                "{}",
                String::from_utf8_lossy(&started.stderr)
            );
            Some(fs::read(&pid_file)?)
        } else {
            None
        };
        let expected = if command == "restore" {
            "GPT-5.6-Terra"
        } else if matches!(command, "missing-resume" | "db-recovery") {
            if command == "db-recovery" {
                let sqlite = codex_state::SqliteConfig::new_for_testing(
                    home.path().to_path_buf().try_into()?,
                );
                fs::write(sqlite.state_db_path(), b"not a SQLite database")?;
                steps.push_back(("PressEntertocontinue.", b"\r"));
            }
            let missing_id = "00000000-0000-0000-0000-000000000001";
            args.extend(["-c", "log_dir=logs", "resume", missing_id].map(str::to_owned));
            "NosavedsessionfoundwithID"
        } else if command == "invalid-add-dir" {
            args.extend(["--config", "log_dir=logs", "--sandbox", "read-only", "--add-dir", "."].map(str::to_owned));
            "Erroraddingdirectories:"
        } else if command == "start" {
            args.extend(["--search".into(), "--approve-for-me".into()]);
            steps.push_back(("GPT-5.6-Terra", b"/status\r"));
            "Server:Localbackgroundserver"
        } else if command == "resume-fresh" {
            args.extend(["--sandbox", "read-only", "resume", "--approve-for-me", "--add-dir", ".", "--strict-config"].map(String::from));
            steps.push_back(("Nosessionsyet", b"\x1b"));
            steps.push_back(("GPT-5.6-Terra", b"/status\r"));
            steps.push_back(("Sessionstatus", b"\x1b[C"));
            "Approveforme"
        } else if custom_oss {
            args.extend(["--oss".into(), "-m".into(), "gpt-5.6-terra".into()]);
            if command == "oss-custom-cli" {
                args.extend(["--local-provider".into(), "local".into()]);
            }
            steps.push_back(("provider:local", b"/daemon\r"));
            "Notconnectedtothelocalbackgroundserver"
        } else if command == "agents-no-daemon" {
            args.extend(["agents".into(), "--no-daemon".into()]);
            steps.push_back(("Notasksyet", b"n"));
            steps.push_back(("GPT-5.6-Terra", b"/daemon\r"));
            "Notconnectedtothelocalbackgroundserver"
        } else if command == "agents" {
            args.push("agents".into());
            steps.push_back(("Notasksyet", b"n"));
            steps.push_back(("GPT-5.6-Terra", b"/daemon\r"));
            steps.push_back(("Restartbackgroundserver", b"\x1b[F\r"));
            "Restartbackgroundserver?"
        } else if trust_restart {
            steps.push_back(("Trustandcontinue", b""));
            if command == "agents-trust-restart" {
                args.push("agents".into());
                steps.push_front(("Notasksyet", b"n"));
                "Notasksyet"
            } else {
                "RestartCodextocontinue."
            }
        } else if command == "agents-untrusted" {
            args.push("agents".into());
            steps.push_back(("Notasksyet", b"n"));
            "entercontinue·escback"
        } else if command == "discovered" {
            args.extend(["--search".into(), "--disable".into(), "daemon_auto_start".into()]);
            // A confirmed name prevents automatic title requests from consuming the
            // mock responses reserved for the two user turns.
            steps.push_back(("test-model", b"/rename daemon-restart-test\r"));
            steps.push_back(("·daemon-restart-test", b"first prompt\r"));
            steps.push_back(("Beforerestartreply", b"/daemon\r"));
            steps.push_back(("Restartbackgroundserver", b"2"));
            steps.push_back(("Restartbackgroundserver?", b"2\r"));
            // Offline editing preserves text but suppresses Enter. Observe the command
            // popup in a complete connected frame before submitting the retained draft.
            steps.push_back(("test-model", b"/status"));
            steps.push_back(("/statusshowcurrentsessionconfigurationandtokenusage", b"\r"));
            // Close the status dialog and wait for the conversation footer to return.
            steps.push_back(("Server:Localbackgroundserver", b"\x1b"));
            steps.push_back(("·daemon-restart-test", b"second prompt\r"));
            "Afterrestartreply"
        } else if elevated_launch || command == "restrictive-job" && elevated {
            if let Some(action) = command.strip_prefix("elevated-") {
                args.push(action.into());
                steps.push_back(("Nosessionsyet", b"\x1b"));
            }
            steps.push_back(("GPT-5.6-Terra", b"\x14"));
            "Runningasadministrator:sharedbackgroundserverdisabled."
        } else if command == "restrictive-job" {
            steps.push_back(("GPT-5.6-Terra", b"\x14"));
            "Runningwithoutthesharedbackgroundserver:thisWindowslauncher"
        } else if mismatch {
            args.extend(if disabling && !persisted {
                ["--disable".into(), "auth_elicitation".into()]
            } else {
                ["--disable".into(), "api_key_model_discovery".into()]
            });
            let input: &[u8] = match command {
                "mismatch-cancel" => b"\x03",
                "mismatch-embedded" => b"1",
                "mismatch-restart" | "mismatch-disable" | "mismatch-disable-persisted" => b"2\r",
                _ => unreachable!(),
            };
            steps.push_back(("Backgroundserverhasincompatiblefeaturesettings", input));
            if command == "mismatch-cancel" {
                "--no-daemon"
            } else {
                steps.push_back(("GPT-5.6-Terra", b"/status\r"));
                if restart { "Server:Localbackgroundserver" } else { "Model:" }
            }
        } else if command == "bedrock-running" {
            env.remove("AWS_BEARER_TOKEN_BEDROCK");
            steps.push_back(("UseanAPIkeyoranotherprovider", b"3"));
            steps.push_back(("UseAmazonBedrock", b"2"));
            steps.push_back(("Continuewithdetectedcredentials", b"\r"));
            "provider:amazon-bedrock-runtime"
        } else if bedrock_onboarding {
            // Only Bedrock should make the sign-in menu advertise another provider in this test.
            "UseanAPIkeyoranotherprovider"
        } else {
            args.extend([command.into(), "--strict-config".into()]);
            if command == "resume" {
                let thread_id = "00000000-0000-0000-0000-000000000001";
                let sessions = home.path().join("sessions/2025/01/05");
                fs::create_dir_all(&sessions)?;
                let metadata = serde_json::json!({
                    "timestamp": "2025-01-05T12:00:00Z",
                    "type": "session_meta",
                    "payload": {
                        "session_id": thread_id, "id": thread_id,
                        "timestamp": "2025-01-05T12:00:00Z", "cwd": workspace_path,
                        "originator": "codex", "cli_version": "0.0.0",
                        "source": "cli", "model_provider": "openai"
                    }
                });
                let message = serde_json::json!({
                    "timestamp": "2025-01-05T12:00:00Z",
                    "type": "event_msg",
                    "payload": {"type": "user_message", "message": "Saved resume session", "kind": "plain"}
                });
                fs::write(
                    sessions.join(format!("rollout-2025-01-05T12-00-00-{thread_id}.jsonl")),
                    format!("{metadata}\n{message}\n"),
                )?;
                steps.push_back(("Savedresumesession", b"\r"));
            } else {
                steps.push_back(("Nosessionsyet", b"\x1b"));
            }
            steps.push_back(("GPT-5.6-Terra", b"\x14"));
            if elevated {
                "Runningasadministrator:sharedbackgroundserverdisabled."
            } else {
                "Runningwithoutthesharedbackgroundserver:--strict-config"
            }
        };
        let program = if cfg!(windows) && command == "restrictive-job" {
            env.insert("CODEX_TEST_RESTRICTIVE_DAEMON_START".into(), "1".into());
            args = vec![
                "--exact".into(),
                "restrictive_launcher_uses_embedded_if_daemon_cannot_start".into(),
                "--nocapture".into(),
            ];
            std::env::current_exe()?
        } else {
            codex.clone()
        };
        let spawned = codex_utils_pty::spawn_pty_process(
            program.as_os_str(),
            &args,
            &workspace_path,
            &env,
            /*arg0*/ &None,
            codex_utils_pty::TerminalSize {
                rows: 40,
                cols: 120,
            },
            codex_utils_pty::ChildFds::Inherited(&[]),
        )
        .await?;
        let exit = spawned.exit_rx;
        let session = spawned.session;
        let writer = session.writer_sender();
        let mut stdout = spawned.stdout_rx;
        let mut output = String::new();
        let mut initial_agents_screen = String::new();
        let mut screen = vt100::Parser::new(
            /*rows*/ 40, /*cols*/ 120, /*scrollback_len*/ 0,
        );
        let mut queries: Vec<(&str, &[u8])> = vec![
            ("\x1b[6n", b"\x1b[1;1R"),
            ("\x1b[?u", b"\x1b[?0u\x1b[?1;2c"),
            ("\x1b[c", b"\x1b[?1;2c"),
            ("\x1b]10;?", b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\"),
            ("\x1b]11;?", b"\x1b]11;rgb:0000/0000/0000\x1b\\"),
        ];
        // A fresh disable request includes both cold daemon startup and its confirmed restart.
        let timeout = Duration::from_secs(if disabling { 90 } else { 45 });
        let result = tokio::time::timeout(timeout, async {
            loop {
                let bytes = tokio::select! {
                    bytes = stdout.recv() => bytes,
                    // The first onboarding draw precedes its typeahead drain. Retry the
                    // main menu shortcut until the submenu appears (it has no option 3).
                    () = tokio::time::sleep(Duration::from_millis(/*millis*/ 250)),
                        if steps.front().is_some_and(|(ready, _)| *ready == "UseAmazonBedrock") => {
                            writer.send(b"3".to_vec()).await?;
                            continue;
                        }
                };
                let Some(bytes) = bytes else { break };
                output.push_str(&String::from_utf8_lossy(&bytes));
                screen.process(&bytes);
                if command == "resume" {
                    // The picker requires --strict-config, which a plain restore would drop.
                    ensure!(!output.contains("\x1b]7577;"));
                }
                for (query, reply) in &mut queries {
                    if !query.is_empty() && output.contains(*query) {
                        writer.send(reply.to_vec()).await?;
                        *query = "";
                    }
                }
                // PTY reads can split a redraw after the reconnect notice is erased but
                // before it is repainted. Only inspect completed synchronized updates.
                if command == "discovered"
                    && output
                        .rfind("\x1b[?2026l")
                        .is_none_or(|end| output[end..].contains("\x1b[?2026h"))
                {
                    continue;
                }
                let text: String = screen
                    .screen()
                    .contents()
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                if let Some((ready, input)) = steps.front()
                    && text.contains(ready)
                {
                    if command == "db-recovery" {
                        ensure!(
                            text.matches("-c/--configisdeprecatedforlog_dir.").count() == 1,
                            "expected one hint before the recovery prompt: {text}"
                        );
                    }
                    if command == "agents-untrusted" && *ready == "Notasksyet" {
                        initial_agents_screen = screen.screen().contents();
                        if !initial_agents_screen.contains("n new") {
                            continue;
                        }
                    }
                    // The model is visible before the thread attaches. Attachment dismisses
                    // an open status panel, so wait for the thread ID in the footer.
                    if (*ready == "test-model" || *input == b"/status\r")
                        && !screen.screen().contents().split_whitespace().any(|part| {
                            codex_protocol::ThreadId::from_string(part).is_ok()
                        })
                    {
                        continue;
                    }
                    if command == "discovered" {
                        if *ready == "Restartbackgroundserver?" {
                            existing_daemon = Some(fs::read(&pid_file)?);
                        }
                        // A replacement PID can appear before the TUI observes the disconnect.
                        // Wait for reconnect to clear/rebuild the transcript, so the old
                        // composer's command popup cannot make the status probe look ready.
                        if *input == b"/status" && !output.contains("\x1b[3J") {
                            continue;
                        }
                        // The old header can linger while the daemon stops. Check both
                        // the draft and its Enter against the replacement process and UI.
                        if (*input == b"/status" || *input == b"\r")
                            && (!fs::read(&pid_file).is_ok_and(|pid| Some(pid) != existing_daemon)
                                || text.contains("Reconnecting"))
                        {
                            continue;
                        }
                    }
                    if disabling && *ready == "Backgroundserverhasincompatiblefeaturesettings" {
                        existing_daemon = Some(fs::read(&pid_file)?);
                        let settings: serde_json::Value = serde_json::from_slice(&fs::read(home.path().join("app-server-daemon/settings.json"))?)?;
                        if persisted {
                            ensure!(settings["featureOverrides"]["api_key_model_discovery"] == true);
                        } else {
                            ensure!(settings["featureOverrides"]["auth_elicitation"].is_null());
                        }
                    }
                    if trust_restart && *ready == "Trustandcontinue" {
                        let restarted = tokio::process::Command::new(&codex)
                            .env_clear()
                            .envs(&env)
                            .current_dir(&workspace_path)
                            .args(["app-server", "daemon", "restart"])
                            .kill_on_drop(true)
                            .output()
                            .await?;
                        ensure!(restarted.status.success(), "{}", String::from_utf8_lossy(&restarted.stderr));
                    } else {
                        writer.send(input.to_vec()).await?;
                    }
                    steps.pop_front();
                    output.clear();
                } else if steps.is_empty() && text.contains(expected) {
                    if command == "db-recovery" {
                        // The raw output starts over when we answer the recovery prompt.
                        ensure!(
                            !output.contains("-c/--config"),
                            "repeated hint after recovery: {text}"
                        );
                    }
                    if matches!(command, "missing-resume" | "invalid-add-dir") {
                        let hint = "-c/--configisdeprecatedforlog_dir.";
                        ensure!(
                            text.matches(hint).count() == 1
                                && text.split_once(expected).is_some_and(|(before, _)| before.contains(hint)),
                            "expected one migration hint before the {command} error: {}",
                            screen.screen().contents()
                        );
                    }
                    if trust_restart {
                        let config = fs::read_to_string(home.path().join("config.toml"))?;
                        ensure!(!config.contains("trust_level"), "restart must not grant trust");
                    }
                    if command == "agents-untrusted" {
                        let transition = format!(
                            "{initial_agents_screen}\n\n--- Start a task ---\n\n{}",
                            screen.screen().contents()
                        )
                        .replace(&*workspace_path.to_string_lossy(), "[WORKSPACE]")
                        .replace(&*home.path().to_string_lossy(), "[CODEX_HOME]")
                        .replace("⌃g", "^g")
                        .replace("ctrl+g", "^g")
                        .replace("     tab/⇧tab filter", "tab/shift+tab filter");
                        let transition = transition.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
                        let snapshot = codex_utils_cargo_bin::find_resource!(
                            "tests/snapshots/daemon_startup__agents_overview_before_folder_consent.snap"
                        )?;
                        insta::with_settings!({snapshot_path => snapshot.parent().context("snapshot has no parent")?}, {
                            insta::assert_snapshot!("agents_overview_before_folder_consent", transition);
                        });
                    }
                    if mismatch {
                        let previous_pid = existing_daemon.as_ref().context("missing original daemon PID")?;
                        ensure!((fs::read(&pid_file)? != *previous_pid) == restart);
                        if command == "mismatch-cancel" {
                            ensure!(text.contains("Cannotusethesharedbackgroundserver:Thissessionrequiresapi_key_model_discoverytobedisabled."));
                        } else {
                            ensure!(text.contains("Server:Localbackgroundserver") == restart);
                            if restart {
                                let settings: serde_json::Value = serde_json::from_slice(
                                    &fs::read(home.path().join("app-server-daemon/settings.json"))?
                                )?;
                                let flag = if disabling && !persisted {
                                    "auth_elicitation"
                                } else {
                                    "api_key_model_discovery"
                                };
                                assert_eq!(settings["featureOverrides"], serde_json::json!({(flag): false}));
                            }
                        }
                    } else if command == "start" {
                        ensure!(text.contains("Server:Localbackgroundserver"));
                        ensure!(home.path().join("app-server-daemon/daemon.pid").exists());
                    } else if command == "restore" {
                        use base64::{Engine, engine::general_purpose::STANDARD};
                        use sha2::Digest;
                        // A provisional composer can show the model before the thread exists.
                        let status = screen.screen().contents();
                        let Some(id) = status.split_whitespace().find(|s| codex_protocol::ThreadId::from_string(s).is_ok()) else {
                            continue;
                        };
                        ensure!(pid_file.exists());
                        let executable = codex.to_str().context("executable is not UTF-8")?;
                        let argv = [executable, "resume", id].map(|arg| STANDARD.encode(arg)).join(",");
                        let cwd = STANDARD.encode(workspace_path.to_str().context("workspace path is not UTF-8")?);
                        let restore = format!("argv={argv}:cwd={cwd}");
                        // Renaming a draft saves it. Its pane can then restore it until /quit.
                        for (input, action) in [("/rename saved-chat\r", restore.as_str()), ("/quit\r", "clear=1")] {
                            writer.send(input.as_bytes().to_vec()).await?;
                            loop {
                                if let Some((_, tail)) = output.split_once("\x1b]7577;")
                                    && let Some((frame, _)) = tail.split_once("\x1b\\")
                                {
                                    let (body, mac) = frame.rsplit_once(":mac=").context("missing MAC")?;
                                    let digest = sha2::Sha256::digest(format!("{body}:{token}"));
                                    ensure!(mac == format!("{digest:x}"), "invalid signature");
                                    let (owner, time) = body.split_once(":time=").context("missing time")?;
                                    let pid = owner.strip_prefix("pid=").context("missing PID")?.parse::<u32>()?;
                                    ensure!(pid > 0);
                                    #[cfg(target_os = "linux")]
                                    if action == restore {
                                        check_terminal_resume_procfs(pid, &codex, &workspace_path, token)?;
                                    }
                                    let (time, actual) = time.split_once(':').context("missing action")?;
                                    ensure!(chrono::Utc::now().timestamp().abs_diff(time.parse::<i64>()?) <= 60);
                                    ensure!(actual == action, "expected {action}, got {actual}");
                                    output.clear();
                                    break;
                                }
                                let bytes = stdout.recv().await.context("missing restore report")?;
                                screen.process(&bytes);
                                output.push_str(&String::from_utf8_lossy(&bytes));
                            }
                        }
                    } else if command == "oss-custom-config" {
                        ensure!(!pid_file.exists(), "custom provider started a daemon");
                    } else if command == "discovered" {
                        let previous_pid = existing_daemon.as_ref().context("missing original daemon PID")?;
                        ensure!(fs::read(&pid_file)? != *previous_pid, "daemon PID did not change");
                    } else if let Some(existing_daemon) = &existing_daemon {
                        ensure!(fs::read(&pid_file)? == *existing_daemon);
                    } else if elevated_launch {
                        ensure!(!home.path().join("app-server-daemon").exists());
                        ensure!(!home.path().join("packages/app-server-daemon").exists());
                    } else if bedrock_onboarding {
                        ensure!(pid_file.exists() != elevated);
                    } else if command == "restrictive-job" {
                        ensure!(!pid_file.exists());
                        if !elevated {
                            let contents = screen.screen().contents();
                            let warning = contents.lines()
                                .find(|line| line.contains("Running without the shared background server:"))
                                .context("missing rendered fallback warning")?;
                            insta::assert_snapshot!("restrictive_launcher_warning", warning.trim());
                        }
                    }
                    return Ok::<_, anyhow::Error>(());
                }
            }
            anyhow::bail!(
                "TUI exited before {expected}: {}",
                screen.screen().contents()
            )
        })
        .await;
        if matches!(
            command,
            "restore" | "mismatch-cancel" | "missing-resume" | "db-recovery" | "invalid-add-dir"
        ) && matches!(result, Ok(Ok(())))
        {
            let status = tokio::time::timeout(Duration::from_secs(/*secs*/ 5), exit).await??;
            ensure!((status == 0) == (command == "restore"), "{command} exited with {status}");
        }
        Ok::<_, anyhow::Error>((
            session,
            result.with_context(|| format!("{command} timed out waiting for {}: {}", steps.front().map_or(expected, |(ready, _)| *ready), screen.screen().contents())),
        ))
    }
    .await;
    // Elevated fresh Bedrock onboarding already verified that no daemon started.
    if elevated
        && command == "bedrock"
        && let Ok((session, Ok(Ok(())))) = &result
    {
        session.terminate();
        return Ok(());
    }
    // Stop the detached daemon, including on timeout or failed assertions.
    let stopped = Command::new(&codex)
        .env_clear()
        .envs(&env)
        .args(["app-server", "daemon", "stop"])
        .output()?;
    let (session, result) = result?;
    session.terminate();
    result??;
    if let Some(model) = &model {
        let requests = core_test_support::responses::received_responses_requests(model).await;
        let [before, after] = requests.as_slice() else {
            anyhow::bail!(
                "expected one model request before and after restart, got {}",
                requests.len()
            );
        };
        assert!(
            after
                .message_input_texts("user")
                .iter()
                .any(|text| text == "first prompt")
        );
        // A host policy can restrict --search to cached or disabled.
        let mode = codex_core::config::ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .cli_overrides(vec![("web_search".into(), "live".into())])
            .build()
            .await?
            .web_search_mode
            .value();
        let expected = match mode {
            WebSearchMode::Disabled => None,
            WebSearchMode::Cached => Some(serde_json::Value::Bool(false)),
            WebSearchMode::Live | WebSearchMode::Indexed => Some(serde_json::Value::Bool(true)),
        };
        for (phase, request) in [("before restart", before), ("after restart", after)] {
            let body = request.body_json();
            let search = body["tools"]
                .as_array()
                .context("request tools")?
                .iter()
                .find(|tool| tool["type"] == "web_search");
            assert_eq!(
                search.map(|tool| &tool["external_web_access"]),
                expected.as_ref(),
                "{phase}"
            );
        }
    }
    ensure!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    Ok(())
}
