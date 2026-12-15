#![cfg(test)]

use super::*;
use codex_exec_server::CODEX_EXEC_SERVER_URL_ENV_VAR;
use codex_login::CODEX_ACCESS_TOKEN_ENV_VAR;
use codex_protocol::shell_environment::OPENAI_FEDERATION_RULE_ID_ENV_VAR;
use codex_tui::DaemonUpdateSource;
use predicates::str::contains;
use pretty_assertions::assert_eq;
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn package_update_runs_outside_the_project() -> anyhow::Result<()> {
    const CHILD: &str = "CODEX_TEST_PACKAGE_UPDATE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return update_cli_and_daemon(
            UpdateAction::PnpmGlobalLatest,
            &CliConfigOverrides::default(),
        )
        .await;
    }

    let project = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    codex_utils_cargo_bin::write_executable(
        &bin.path().join("pnpm"),
        "#!/bin/sh\npwd -P > \"$0.cwd\"\n",
    )?;
    let mut command = assert_cmd::Command::new(std::env::current_exe()?);
    command
        .args([
            "--exact",
            "daemon_update_tests::package_update_runs_outside_the_project",
        ])
        .current_dir(project.path())
        .env_clear()
        .env("CODEX_HOME", project.path().join("missing"))
        .env("TMPDIR", project.path())
        .env("PATH", bin.path())
        .env(CHILD, "1")
        .arg("--nocapture");
    command.assert().success();
    command.env("CODEX_HOME", project.path()).assert().success();

    let cwd = std::fs::read_to_string(bin.path().join("pnpm.cwd"))?;
    assert!(!std::path::Path::new(cwd.trim_end()).starts_with(project.path().canonicalize()?));

    let root = project.path().join("packages/app-server-daemon");
    let release = "1.0.0-aarch64-apple-darwin";
    let selected = root.join("releases").join(release);
    std::fs::create_dir_all(selected.join("bin"))?;
    std::fs::write(selected.join("bin/codex"), "")?;
    std::os::unix::fs::symlink(selected, root.join("current"))?;
    command.assert().success().stderr(contains("pinned"));

    std::fs::write(root.join("auto-update-version"), release)?;
    let state = project.path().join("app-server-daemon");
    std::fs::create_dir_all(&state)?;
    let settings = state.join("settings.json");
    std::fs::write(&settings, r#"{"updater":{"autoUpdateEnabled":false}}"#)?;
    command
        .assert()
        .success()
        .stderr(contains("automatic updates are disabled"));

    // Excluded shells should skip even a broken daemon configuration.
    std::fs::write(&settings, "{invalid")?;
    for (key, value, reason) in [
        (
            CODEX_ACCESS_TOKEN_ENV_VAR,
            "test",
            "CODEX_ACCESS_TOKEN is set",
        ),
        (
            CODEX_EXEC_SERVER_URL_ENV_VAR,
            "none",
            "CODEX_EXEC_SERVER_URL is set",
        ),
        (
            OPENAI_FEDERATION_RULE_ID_ENV_VAR,
            "rule-test",
            "workload identity",
        ),
    ] {
        command
            .env(key, value)
            .assert()
            .success()
            .stdout(contains("Update ran successfully"))
            .stderr(contains(reason));
        command.env_remove(key);
    }

    // Fail configuration loading before any network request.
    std::fs::remove_file(settings)?;
    std::fs::write(project.path().join("config.toml"), "[invalid")?;
    command
        .assert()
        .failure()
        .stderr(contains("CLI update succeeded"))
        .stderr(contains("codex app-server daemon update"))
        .stderr(contains("/daemon"))
        .stderr(contains("codex app-server daemon start"));
    Ok(())
}

#[test]
fn daemon_handoff_uses_selected_executable_and_propagates_failure() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let executable = dir.path().join("launching CLI");
    let receipt = dir.path().join("launching CLI.args");
    codex_utils_cargo_bin::write_executable(
        &executable,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n",
    )?;
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(/*mode*/ 0o700))?;
    for (source, expected) in [
        (
            DaemonUpdateSource::PublicStable,
            "app-server\ndaemon\nupdate\n",
        ),
        (
            DaemonUpdateSource::ThisCli,
            "app-server\ndaemon\nupdate\n--from-cli\n--yes\n",
        ),
    ] {
        run_update_action(UpdateAction::Daemon(source), Some(&executable))?;
        assert_eq!(std::fs::read_to_string(&receipt)?, expected);
    }
    codex_utils_cargo_bin::write_executable(&executable, "#!/bin/sh\nexit 7\n")?;
    let error = run_update_action(
        UpdateAction::Daemon(DaemonUpdateSource::ThisCli),
        Some(&executable),
    )
    .unwrap_err();
    assert!(error.to_string().contains("Daemon update failed"));
    Ok(())
}
