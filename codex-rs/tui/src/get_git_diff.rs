//! Collect staged, unstaged, and untracked patches relative to the worktree root for `/diff`.
//! Both comparisons are needed even when the working tree matches the last commit.

use std::path::Path;
use std::time::Duration;

use crate::workspace_command::WorkspaceCommand;
use crate::workspace_command::WorkspaceCommandExecutor;
use crate::workspace_command::WorkspaceCommandOutput;
use codex_git_utils::FsmonitorOverride;
use codex_git_utils::FsmonitorProbeRunner;
use codex_git_utils::decode_git_path;
use codex_git_utils::detect_fsmonitor_override;

const DIFF_ARGS: &[&str] = &[
    "diff",
    "--no-textconv",
    "--no-ext-diff",
    "--submodule=short",
    "--ignore-submodules=dirty",
    "--color",
];
const DIFF_COMMAND_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 30);
const DISABLE_HOOKS_CONFIG: &str = if cfg!(windows) {
    "core.hooksPath=NUL"
} else {
    "core.hooksPath=/dev/null"
};
const WORKTREE_PROBE: &[&str] = &[
    "rev-parse",
    "--is-inside-work-tree",
    "--show-cdup",
    "--absolute-git-dir",
];
const UNTRACKED_LIST: &[&str] = &[
    "-c",
    "core.quotePath=true",
    "ls-files",
    "--others",
    "--exclude-standard",
];
const EXECUTABLE_FILTER_CONFIG_PATTERN: &str = r"^filter\..*\.(clean|process)$";

// `/diff` may execute Git through a remote workspace, so git-utils owns the
// probe policy while this adapter keeps command execution in the TUI layer.
// WorkspaceCommand bounds each call; `/diff` has no aggregate command deadline.
struct DiffCommands<'a> {
    runner: &'a dyn WorkspaceCommandExecutor,
    cwd: &'a Path,
    root_args: Vec<String>,
    permission_profile: Option<&'a str>,
}

impl DiffCommands<'_> {
    fn command(&self, argv: impl IntoIterator<Item = impl Into<String>>) -> WorkspaceCommand {
        // Keep Git local regardless of the session's network permissions. Deny all
        // transports for older Git versions that ignore GIT_NO_LAZY_FETCH.
        let mut command = WorkspaceCommand::new(argv, self.cwd.to_path_buf())
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "");
        // Keep the session cwd for permission resolution. Only Git changes directory.
        command.argv.splice(1..1, self.root_args.iter().cloned());
        if let Some(profile) = self.permission_profile {
            command.permission_profile = Some(profile.to_owned());
        }
        command
    }
}

impl FsmonitorProbeRunner for DiffCommands<'_> {
    async fn run_probe(&mut self, args: &[&str]) -> Option<Vec<u8>> {
        let argv = ["git", "-c", codex_git_utils::SAFE_BARE_REPOSITORY_CONFIG]
            .into_iter()
            .chain(args.iter().copied());
        let command = self.command(argv);
        match self.runner.run(command).await {
            Ok(output) if output.success() => Some(output.stdout.into_bytes()),
            _ => None,
        }
    }
}

/// Return value of [`get_git_diff`].
///
/// * `bool` – Whether the current working directory is inside a Git repo.
/// * `String` – The concatenated diff (may be empty).
pub(crate) async fn get_git_diff(
    runner: &dyn WorkspaceCommandExecutor,
    cwd: &Path,
    permission_profile: Option<&str>,
) -> Result<(bool, String), String> {
    // A reattached client inherits the ID but not the flags that defined it.
    // Check custom IDs once so all Git commands use the same selection.
    let permission_profile = match permission_profile {
        Some(id) if !id.starts_with(':') => runner
            .has_permission_profile(cwd, id)
            .await
            .map_err(|err| err.to_string())?
            .then_some(id),
        profile => profile,
    };
    let mut commands = DiffCommands {
        runner,
        cwd,
        root_args: Vec::new(),
        permission_profile,
    };
    let Some(root_args) = worktree_root_args(&commands).await? else {
        return Ok((false, String::new()));
    };
    commands.root_args = root_args;

    // Probe once per `/diff` and reuse the result for all subsequent Git commands.
    let fsmonitor = detect_fsmonitor_override(&mut commands).await;

    // Keep `/diff` informational: repository configuration must not select executable diff helpers.
    let diff_config_overrides = diff_filter_config_overrides(&commands, fsmonitor).await?;
    let (unstaged, staged, untracked) = tokio::join!(
        run_git_capture_diff(&commands, fsmonitor, &diff_config_overrides, &[]),
        run_git_capture_diff(&commands, fsmonitor, &diff_config_overrides, &["--cached"]),
        run_git_capture_stdout(&commands, fsmonitor, UNTRACKED_LIST),
    );
    let mut working_tree = unstaged?.stdout;
    let untracked_output = untracked?;

    let mut warnings = String::new();
    // A partial clone may lack a HEAD blob needed only for the staged comparison.
    let staged = match staged {
        Ok(output) => output.stdout,
        Err(_) => {
            warnings.push_str("Warning: incomplete diff. Staged changes are unavailable.\n");
            String::new()
        }
    };
    // The workspace runner decodes stdout as text. Keep the listing ASCII
    // until each pathname can be decoded independently and without loss.
    for line in untracked_output.lines() {
        let Some(file) = decode_git_path(line) else {
            warnings.push_str(&format!(
                "Warning: incomplete diff. Unsupported untracked path {line}.\n"
            ));
            continue;
        };
        // Git lists untracked nested repositories as directories.
        if file.ends_with('/') {
            continue;
        }
        // Git recognizes /dev/null even on Windows. The workspace may be remote.
        let args = ["--no-index", "--", "/dev/null", &file];
        let output =
            run_git_capture_diff(&commands, fsmonitor, &diff_config_overrides, &args).await?;
        // An input can disappear between ls-files and diff. Keep the other patches visible.
        if output.exit_code == 1 && output.stdout.is_empty() && !output.stderr.is_empty() {
            warnings.push_str(&format!(
                "Warning: incomplete diff. Could not compare {file:?}.\n"
            ));
        }
        working_tree.push_str(&output.stdout);
    }

    let mut diff = format_diff(&staged, working_tree);
    diff.insert_str(0, &warnings);
    Ok((true, diff))
}

pub(crate) fn format_diff(staged: &str, working_tree: String) -> String {
    if staged.is_empty() {
        return working_tree;
    }

    let mut diff = format!("\x1b[1mStaged\x1b[0m\n{staged}");
    if !working_tree.is_empty() {
        diff.push_str("\n\x1b[1mUnstaged and untracked\x1b[0m\n");
        diff.push_str(&working_tree);
    }
    diff
}

/// Helper that executes `git` with the given `args` and returns `stdout` as a
/// UTF-8 string. Any non-zero exit status is considered an *error*.
async fn run_git_capture_stdout(
    commands: &DiffCommands<'_>,
    fsmonitor: FsmonitorOverride,
    args: &[&str],
) -> Result<String, String> {
    let output = run_git_command(commands, fsmonitor, &[], args).await?;
    if output.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "git {:?} failed with status {}",
            args, output.exit_code
        ))
    }
}

/// Git returns 1 for differences, but also for unreadable --no-index inputs.
async fn run_git_capture_diff(
    commands: &DiffCommands<'_>,
    fsmonitor: FsmonitorOverride,
    config_overrides: &[(String, String)],
    args: &[&str],
) -> Result<WorkspaceCommandOutput, String> {
    let args = [DIFF_ARGS, args].concat();
    let output = run_git_command(commands, fsmonitor, config_overrides, &args).await?;
    if output.success() || output.exit_code == 1 {
        Ok(output)
    } else {
        Err(format!(
            "git {:?} failed with status {}",
            args, output.exit_code
        ))
    }
}

/// Return Git configuration overrides that prevent configured filter drivers
/// from executing while generating diffs.
async fn diff_filter_config_overrides(
    commands: &DiffCommands<'_>,
    fsmonitor: FsmonitorOverride,
) -> Result<Vec<(String, String)>, String> {
    let args = [
        "config",
        "--null",
        "--name-only",
        "--get-regexp",
        EXECUTABLE_FILTER_CONFIG_PATTERN,
    ];
    let output = run_git_command(commands, fsmonitor, &[], &args).await?;
    if output.exit_code != 0 && output.exit_code != 1 {
        return Err(format!(
            "git {:?} failed with status {}",
            args, output.exit_code
        ));
    }

    let mut drivers = output
        .stdout
        .split('\0')
        .filter_map(|key| {
            key.strip_suffix(".clean")
                .or_else(|| key.strip_suffix(".process"))
        })
        .map(str::to_string)
        .collect::<Vec<_>>();
    drivers.sort();
    drivers.dedup();

    Ok(drivers
        .into_iter()
        .flat_map(|driver| {
            [
                (format!("{driver}.clean"), String::new()),
                (format!("{driver}.process"), String::new()),
                (format!("{driver}.required"), "false".to_string()),
            ]
        })
        .collect())
}

/// Pin the discovered repository when changing Git's directory. Relative
/// GIT_DIR and GIT_WORK_TREE would otherwise be reinterpreted after -C.
async fn worktree_root_args(commands: &DiffCommands<'_>) -> Result<Option<Vec<String>>, String> {
    // `rev-parse` does not inspect the worktree, and probing before this check
    // would also run extra Git commands outside repositories.
    let output =
        run_git_command(commands, FsmonitorOverride::Disabled, &[], WORKTREE_PROBE).await?;
    // Exit 128 also covers inaccessible worktree metadata. Recognize the
    // ordinary discovery miss and preserve other (including localized) diagnostics.
    let stderr = output.stderr.trim_end();
    if commands.permission_profile.is_some()
        && !output.success()
        && !(output.exit_code == 128
            && stderr == "fatal: not a git repository (or any of the parent directories): .git")
    {
        return Err(format!(
            "git rev-parse failed under the session permission profile (exit {}).\n{stderr}",
            output.exit_code,
        ));
    }
    let mut fields = output.stdout.splitn(3, '\n');
    if !output.success() || fields.next() != Some("true") {
        return Ok(None);
    }
    let Some(root) = fields.next() else {
        return Err("git rev-parse did not return the worktree root".to_string());
    };
    if root.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let git_dir = fields
        .next()
        .and_then(|dir| dir.strip_suffix('\n'))
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| "git rev-parse did not return the Git directory".to_string())?;
    Ok(Some(vec![
        "-C".to_string(),
        root.to_string(),
        format!("--git-dir={git_dir}"),
        "--work-tree=.".to_string(),
    ]))
}

async fn run_git_command(
    commands: &DiffCommands<'_>,
    fsmonitor: FsmonitorOverride,
    config_overrides: &[(String, String)],
    args: &[&str],
) -> Result<WorkspaceCommandOutput, String> {
    let argv = [
        "git",
        "-c",
        codex_git_utils::SAFE_BARE_REPOSITORY_CONFIG,
        "-c",
        fsmonitor.git_config_arg(),
        "-c",
        DISABLE_HOOKS_CONFIG,
    ]
    .into_iter()
    .chain(args.iter().copied());
    let mut command = commands
        .command(argv)
        .timeout(DIFF_COMMAND_TIMEOUT)
        .disable_output_cap();
    if !config_overrides.is_empty() {
        command = command.env("GIT_CONFIG_COUNT", config_overrides.len().to_string());
        for (index, (key, value)) in config_overrides.iter().enumerate() {
            command = command
                .env(format!("GIT_CONFIG_KEY_{index}"), key)
                .env(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
    }
    commands
        .runner
        .run(command)
        .await
        .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_command::WorkspaceCommandError;
    use pretty_assertions::assert_eq;
    use std::collections::HashMap;
    use std::collections::VecDeque;
    use std::fs;
    use std::future::Future;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::process::Command as ProcessCommand;
    use std::sync::Mutex;

    const STAGED_ARGS: &[&str] = &[
        "diff",
        "--no-textconv",
        "--no-ext-diff",
        "--submodule=short",
        "--ignore-submodules=dirty",
        "--color",
        "--cached",
    ];

    #[tokio::test]
    async fn diff_profile_after_live_reattachment() -> color_eyre::Result<()> {
        use crate::app_server_session::ResumeModelSettings;
        use crate::legacy_core::config::ConfigBuilder;
        use crate::workspace_command::AppServerWorkspaceCommandRunner;

        let home = tempfile::tempdir()?;
        let repo = tempfile::tempdir()?;
        let cwd = dunce::canonicalize(repo.path())?;
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&cwd)
                .status()?
                .success()
        );
        std::fs::write(
            home.path().join("config.toml"),
            "default_permissions = ':danger-full-access'\n[permissions.disk]\nextends = ':read-only'\n",
        )?;
        let config = || {
            ConfigBuilder::default()
                .codex_home(home.path().into())
                .fallback_cwd(Some(cwd.clone()))
        };
        let disk_config = config().build().await?;
        let mut server = crate::start_embedded_app_server_for_picker(&disk_config).await?;
        let first = config()
            .cli_overrides(vec![
                (
                    "permissions.session-only.extends".into(),
                    ":read-only".into(),
                ),
                ("default_permissions".into(), "session-only".into()),
            ])
            .build()
            .await?;
        let thread_id = server.start_thread(&first).await?.session.thread_id;
        // Materialize history so the thread can be resumed without unloading it.
        server.thread_inject_items(thread_id, vec![serde_json::from_value(serde_json::json!({
            "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "saved history"}]
        }))?]).await?;

        // Rejoin the running thread with a fresh client's settings, without the CLI definition.
        let mut second = server.request_view();
        let resumed = second
            .resume_thread(
                &crate::test_support::client_settings(&disk_config),
                disk_config,
                thread_id,
                ResumeModelSettings::PreserveExistingThread,
            )
            .await?;
        let profile = resumed.session.active_permission_profile.unwrap();
        assert_eq!(profile.id, "session-only");
        let runner = AppServerWorkspaceCommandRunner::new(second.request_handle());
        let cwd = resumed.session.cwd.to_path_buf();
        assert!(runner.has_permission_profile(&cwd, "disk").await?);
        assert_eq!(
            get_git_diff(&runner, &cwd, Some(&profile.id)).await,
            Ok((true, String::new()))
        );
        server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn get_git_diff_returns_not_git_for_non_git_cwd() {
        let cwd = PathBuf::from("/workspace");
        let mut probe = response(
            git_command(FsmonitorOverride::Disabled, WORKTREE_PROBE),
            /*exit_code*/ 128,
            "",
        );
        probe.output.stderr =
            "fatal: not a git repository (or any of the parent directories): .git\n".into();
        let runner = FakeRunner::new(vec![probe]);
        let result = get_git_diff(&runner, &cwd, Some(":workspace")).await;

        assert_eq!(result, Ok((false, String::new())));
        assert_command_metadata(&runner.commands(), &cwd);
    }

    #[tokio::test]
    async fn get_git_diff_preserves_profiled_worktree_discovery_errors() {
        let mut probe = response(
            git_command(FsmonitorOverride::Disabled, WORKTREE_PROBE),
            /*exit_code*/ 128,
            "",
        );
        probe.output.stderr =
            "fatal: gitfile does not point to a valid repository: /linked/.git\n".into();
        let runner = FakeRunner::new(vec![probe]);
        let error = get_git_diff(&runner, Path::new("/linked"), Some(":workspace"))
            .await
            .unwrap_err();
        insta::assert_snapshot!(error, @r"
        git rev-parse failed under the session permission profile (exit 128).
        fatal: gitfile does not point to a valid repository: /linked/.git
        ");
    }

    #[tokio::test]
    async fn get_git_diff_disables_helpers_for_tracked_and_untracked_diffs() {
        let cwd = PathBuf::from("/workspace");
        let runner = FakeRunner::new(vec![
            response(
                git_command(FsmonitorOverride::Disabled, WORKTREE_PROBE),
                /*exit_code*/ 0,
                "true\n\n/workspace/.git\n",
            ),
            response(
                git_probe_command(&["config", "--null", "--get", "core.fsmonitor"]),
                /*exit_code*/ 0,
                "/tmp/fsmonitor-helper\0",
            ),
            response(
                git_probe_command(&[
                    "config",
                    "--null",
                    "--type=bool",
                    "--fixed-value",
                    "--get",
                    "core.fsmonitor",
                    "/tmp/fsmonitor-helper",
                ]),
                /*exit_code*/ 128,
                "",
            ),
            response(
                git_command(
                    FsmonitorOverride::Disabled,
                    &[
                        "config",
                        "--null",
                        "--name-only",
                        "--get-regexp",
                        EXECUTABLE_FILTER_CONFIG_PATTERN,
                    ],
                ),
                /*exit_code*/ 0,
                "filter.evil.clean\0filter.evil.process\0",
            ),
            response(
                git_command(
                    FsmonitorOverride::Disabled,
                    &[
                        "diff",
                        "--no-textconv",
                        "--no-ext-diff",
                        "--submodule=short",
                        "--ignore-submodules=dirty",
                        "--color",
                    ],
                ),
                /*exit_code*/ 1,
                "tracked\n",
            ),
            response(
                git_command(FsmonitorOverride::Disabled, STAGED_ARGS),
                /*exit_code*/ 128,
                "",
            ),
            response(
                git_command(FsmonitorOverride::Disabled, UNTRACKED_LIST),
                /*exit_code*/ 0,
                "new.txt\n",
            ),
            response(
                git_command(
                    FsmonitorOverride::Disabled,
                    &[
                        "diff",
                        "--no-textconv",
                        "--no-ext-diff",
                        "--submodule=short",
                        "--ignore-submodules=dirty",
                        "--color",
                        "--no-index",
                        "--",
                        "/dev/null",
                        "new.txt",
                    ],
                ),
                /*exit_code*/ 1,
                "untracked\n",
            ),
        ]);

        let result = get_git_diff(&runner, &cwd, Some(":workspace")).await;

        let (is_repo, diff) = result.expect("show readable patches even if staged changes fail");
        assert!(is_repo);
        insta::assert_snapshot!(diff, @r#"
        Warning: incomplete diff. Staged changes are unavailable.
        tracked
        untracked
        "#);
        let commands = runner.commands();
        assert_command_metadata(&commands, &cwd);
        assert!(
            commands
                .iter()
                .all(|command| command.permission_profile.as_deref() == Some(":workspace"))
        );
        assert_eq!(commands[4].env, filter_override_env("filter.evil"));
        assert_eq!(commands[5].env, filter_override_env("filter.evil"));
        assert_eq!(commands[7].env, filter_override_env("filter.evil"));
    }

    #[tokio::test]
    async fn get_git_diff_preserves_builtin_fsmonitor_for_diff_workflow() {
        let cwd = PathBuf::from("/workspace");
        let untracked = |file: &str| {
            git_command(
                FsmonitorOverride::BuiltIn,
                &[
                    "diff",
                    "--no-textconv",
                    "--no-ext-diff",
                    "--submodule=short",
                    "--ignore-submodules=dirty",
                    "--color",
                    "--no-index",
                    "--",
                    "/dev/null",
                    file,
                ],
            )
        };
        let mut missing = response(untracked("gone.txt"), /*exit_code*/ 1, "");
        missing.output.stderr = "error: Could not access 'gone.txt'\n".into();
        let mut patch = response(untracked("bad-é"), /*exit_code*/ 1, "untracked\n");
        patch.output.stderr = "warning: LF will be replaced by CRLF\n".into();
        let runner = FakeRunner::new(vec![
            response(
                git_command(FsmonitorOverride::Disabled, WORKTREE_PROBE),
                /*exit_code*/ 0,
                "true\n\n/workspace/.git\n",
            ),
            response(
                git_probe_command(&["config", "--null", "--get", "core.fsmonitor"]),
                /*exit_code*/ 0,
                "true\0",
            ),
            response(
                git_probe_command(&["version", "--build-options"]),
                /*exit_code*/ 0,
                "feature: fsmonitor--daemon\n",
            ),
            response(
                git_command(
                    FsmonitorOverride::BuiltIn,
                    &[
                        "config",
                        "--null",
                        "--name-only",
                        "--get-regexp",
                        EXECUTABLE_FILTER_CONFIG_PATTERN,
                    ],
                ),
                /*exit_code*/ 1,
                "",
            ),
            response(
                git_command(
                    FsmonitorOverride::BuiltIn,
                    &[
                        "diff",
                        "--no-textconv",
                        "--no-ext-diff",
                        "--submodule=short",
                        "--ignore-submodules=dirty",
                        "--color",
                    ],
                ),
                /*exit_code*/ 1,
                "tracked\n",
            ),
            response(
                git_command(FsmonitorOverride::BuiltIn, STAGED_ARGS),
                /*exit_code*/ 0,
                "ready\n",
            ),
            response(
                git_command(FsmonitorOverride::BuiltIn, UNTRACKED_LIST),
                /*exit_code*/ 0,
                "gone.txt\n\"bad-\\351\"\n\"bad-\\303\\251\"\n",
            ),
            missing,
            patch,
        ]);

        let (is_repo, diff) = get_git_diff(&runner, &cwd, /*permission_profile*/ None)
            .await
            .expect("show remaining patches");
        assert!(is_repo);
        insta::assert_snapshot!(codex_ansi_escape::ansi_escape(&diff).to_string(), @r#"
        Warning: incomplete diff. Could not compare "gone.txt".
        Warning: incomplete diff. Unsupported untracked path "bad-\351".
        Staged
        ready

        Unstaged and untracked
        tracked
        untracked
        "#);
        assert_command_metadata(&runner.commands(), &cwd);
    }

    #[tokio::test]
    async fn get_git_diff_accepts_diff_exit_code_one() {
        let cwd = PathBuf::from("/workspace");
        let runner = FakeRunner::new(vec![
            response(
                git_command(FsmonitorOverride::Disabled, WORKTREE_PROBE),
                /*exit_code*/ 0,
                "true\n\n/workspace/.git\n",
            ),
            response(
                git_probe_command(&["config", "--null", "--get", "core.fsmonitor"]),
                /*exit_code*/ 1,
                "",
            ),
            response(
                git_command(
                    FsmonitorOverride::Disabled,
                    &[
                        "config",
                        "--null",
                        "--name-only",
                        "--get-regexp",
                        EXECUTABLE_FILTER_CONFIG_PATTERN,
                    ],
                ),
                /*exit_code*/ 1,
                "",
            ),
            response(
                git_command(
                    FsmonitorOverride::Disabled,
                    &[
                        "diff",
                        "--no-textconv",
                        "--no-ext-diff",
                        "--submodule=short",
                        "--ignore-submodules=dirty",
                        "--color",
                    ],
                ),
                /*exit_code*/ 1,
                "tracked\n",
            ),
            response(
                git_command(FsmonitorOverride::Disabled, STAGED_ARGS),
                /*exit_code*/ 0,
                "",
            ),
            response(
                git_command(FsmonitorOverride::Disabled, UNTRACKED_LIST),
                /*exit_code*/ 0,
                "",
            ),
        ]);

        let result = get_git_diff(&runner, &cwd, /*permission_profile*/ None).await;

        assert_eq!(result, Ok((true, "tracked\n".to_string())));
        assert_command_metadata(&runner.commands(), &cwd);
    }

    #[tokio::test]
    async fn get_git_diff_rejects_unexpected_git_diff_status() {
        let cwd = PathBuf::from("/workspace");
        let runner = FakeRunner::new(vec![
            response(
                git_command(FsmonitorOverride::Disabled, WORKTREE_PROBE),
                /*exit_code*/ 0,
                "true\n\n/workspace/.git\n",
            ),
            response(
                git_probe_command(&["config", "--null", "--get", "core.fsmonitor"]),
                /*exit_code*/ 1,
                "",
            ),
            response(
                git_command(
                    FsmonitorOverride::Disabled,
                    &[
                        "config",
                        "--null",
                        "--name-only",
                        "--get-regexp",
                        EXECUTABLE_FILTER_CONFIG_PATTERN,
                    ],
                ),
                /*exit_code*/ 1,
                "",
            ),
            response(
                git_command(
                    FsmonitorOverride::Disabled,
                    &[
                        "diff",
                        "--no-textconv",
                        "--no-ext-diff",
                        "--submodule=short",
                        "--ignore-submodules=dirty",
                        "--color",
                    ],
                ),
                /*exit_code*/ 2,
                "",
            ),
            response(
                git_command(FsmonitorOverride::Disabled, STAGED_ARGS),
                /*exit_code*/ 0,
                "",
            ),
            response(
                git_command(FsmonitorOverride::Disabled, UNTRACKED_LIST),
                /*exit_code*/ 0,
                "",
            ),
        ]);

        let error = get_git_diff(&runner, &cwd, /*permission_profile*/ None)
            .await
            .expect_err("unexpected git diff status should fail");

        assert_eq!(
            error,
            "git [\"diff\", \"--no-textconv\", \"--no-ext-diff\", \"--submodule=short\", \"--ignore-submodules=dirty\", \"--color\"] failed with status 2"
        );
        assert_command_metadata(&runner.commands(), &cwd);
    }

    #[tokio::test]
    async fn staged_changes_remain_visible_when_reversed_in_the_working_tree() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = tempdir.path();
        run_git_setup(repo, &["init", "-q"]);
        run_git_setup(repo, &["config", "user.name", "test"]);
        run_git_setup(repo, &["config", "user.email", "test@example.com"]);
        let diff = || async {
            let (_, text) = get_git_diff(&LOCAL_RUNNER, repo, /*permission_profile*/ None)
                .await
                .unwrap();
            codex_ansi_escape::ansi_escape(text.trim_end()).to_string()
        };

        fs::write(repo.join("tracked.txt"), "before\n").unwrap();
        run_git_setup(repo, &["add", "tracked.txt"]);
        assert!(diff().await.contains("+before"));
        run_git_setup(repo, &["commit", "--no-gpg-sign", "-qm", "initial"]);

        fs::write(repo.join("tracked.txt"), "after\n").unwrap();
        fs::write(repo.join("new.txt"), "new file\n").unwrap();
        run_git_setup(repo, &["add", "tracked.txt", "new.txt"]);
        let staged = diff().await;
        assert!(staged.starts_with("Staged\n"));
        assert!(staged.contains("+new file"));
        assert!(staged.contains("-before\n+after"));

        fs::write(repo.join("tracked.txt"), "before\n").unwrap();
        let mixed = diff().await;
        let (committing, remaining) = mixed.split_once("\n\nUnstaged and untracked\n").unwrap();
        assert_eq!(committing, staged);
        assert!(remaining.contains("-after\n+before"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subdirectory_diff_matches_worktree_root() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        // The directory prefix must survive untracked path parsing verbatim.
        let src = root.join(" src");
        fs::create_dir(&src).unwrap();
        run_git_setup(root, &["init", "-q"]);
        run_git_setup(root, &["config", "diff.relative", "true"]);
        run_git_setup(root, &["config", "core.quotePath", "false"]);
        fs::write(root.join("same.txt"), "before\n").unwrap();
        fs::write(src.join("tracked.txt"), "before\n").unwrap();
        run_git_setup(root, &["add", "same.txt", " src/tracked.txt"]);

        fs::write(root.join("outside-猫.txt"), "outside\n").unwrap();
        let (_, diff) = get_git_diff(&LOCAL_RUNNER, &src, /*permission_profile*/ None)
            .await
            .unwrap();
        assert!(diff.contains("outside-猫.txt"));

        fs::write(root.join("same.txt"), "edited\n").unwrap();
        fs::write(src.join("tracked.txt"), "edited\n").unwrap();
        fs::write(src.join("same.txt"), "created\n").unwrap();
        let from_root = get_git_diff(&LOCAL_RUNNER, root, /*permission_profile*/ None)
            .await
            .unwrap();
        let from_src = get_git_diff(&LOCAL_RUNNER, &src, /*permission_profile*/ None)
            .await
            .unwrap();
        assert_eq!(from_src, from_root);
        let explicit = LocalRunner {
            explicit_worktree: Some(root.to_path_buf()),
        };
        assert_eq!(
            get_git_diff(&explicit, &src, /*permission_profile*/ None)
                .await
                .unwrap(),
            from_root
        );
        let headers = from_src
            .1
            .lines()
            .map(|line| codex_ansi_escape::ansi_escape_line(line).to_string())
            .filter(|line| {
                line.starts_with("diff --git")
                    || line == "Staged"
                    || line == "Unstaged and untracked"
            })
            .collect::<Vec<_>>()
            .join("\n");
        insta::assert_snapshot!(headers, @r"
        Staged
        diff --git a/ src/tracked.txt b/ src/tracked.txt
        diff --git a/same.txt b/same.txt
        Unstaged and untracked
        diff --git a/ src/tracked.txt b/ src/tracked.txt
        diff --git a/same.txt b/same.txt
        diff --git a/ src/same.txt b/ src/same.txt
        diff --git a/outside-猫.txt b/outside-猫.txt
        ");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn get_git_diff_does_not_fetch_missing_blobs() {
        let tempdir = tempfile::tempdir().unwrap();
        let repo = tempdir.path();
        run_git_setup(repo, &["init", "-q"]);
        run_git_setup(repo, &["config", "remote.origin.promisor", "true"]);
        run_git_setup(repo, &["config", "remote.origin.url", "ext::touch fetched"]);
        run_git_setup(repo, &["config", "protocol.ext.allow", "always"]);
        run_git_setup(
            repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "100644,1111111111111111111111111111111111111111,missing",
            ],
        );
        fs::write(repo.join("missing"), "changed").unwrap();

        for profile in [Some(":workspace"), None] {
            get_git_diff(&LOCAL_RUNNER, repo, profile)
                .await
                .expect_err("missing blob");
            assert!(!repo.join("fetched").exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn get_git_diff_does_not_execute_configured_filters_fsmonitor_or_hooks() {
        let tempdir = tempfile::tempdir().expect("create temp directory");
        let repo = tempdir.path().join("repo");
        fs::create_dir(&repo).expect("create test repository directory");
        run_git_setup(&repo, &["init", "-q"]);
        run_git_setup(&repo, &["config", "user.name", "test"]);
        run_git_setup(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join(".gitattributes"), "*.txt filter=x=y\n").expect("write attributes");
        fs::write(repo.join("tracked.txt"), "before\n").expect("write tracked file");
        fs::write(repo.join("unchanged.txt"), "unchanged\n").expect("write unchanged file");
        run_git_setup(
            &repo,
            &["add", ".gitattributes", "tracked.txt", "unchanged.txt"],
        );
        run_git_setup(&repo, &["commit", "-qm", "initial"]);

        assert_eq!(
            get_git_diff(&LOCAL_RUNNER, &repo, /*permission_profile*/ None).await,
            Ok((true, String::new()))
        );

        let filter_helper = tempdir.path().join("filter-helper.sh");
        let fsmonitor_helper = tempdir.path().join("fsmonitor-helper.sh");
        let hooks_dir = tempdir.path().join("hooks");
        let hook_helper = hooks_dir.join("post-index-change");
        fs::create_dir(&hooks_dir).expect("create hooks directory");
        write_marker_helper(&filter_helper);
        write_marker_helper(&fsmonitor_helper);
        write_marker_helper(&hook_helper);
        run_git_setup(
            &repo,
            &[
                "config",
                "filter.x=y.clean",
                filter_helper.to_str().expect("filter helper path"),
            ],
        );
        run_git_setup(
            &repo,
            &[
                "config",
                "filter.x=y.process",
                filter_helper.to_str().expect("filter helper path"),
            ],
        );
        run_git_setup(&repo, &["config", "filter.x=y.required", "true"]);
        run_git_setup(
            &repo,
            &[
                "config",
                "core.fsmonitor",
                fsmonitor_helper.to_str().expect("fsmonitor helper path"),
            ],
        );
        run_git_setup(
            &repo,
            &[
                "config",
                "core.hooksPath",
                hooks_dir.to_str().expect("hooks directory path"),
            ],
        );
        std::thread::sleep(Duration::from_secs(/*secs*/ 1));
        fs::write(repo.join("unchanged.txt"), "unchanged\n").expect("refresh unchanged file");
        fs::write(repo.join("tracked.txt"), "after\n").expect("modify tracked file");
        fs::write(repo.join(" café.txt"), "new work\n").expect("create untracked file");
        run_git_setup(&repo, &["init", "-q", "nested"]);

        let result = get_git_diff(&LOCAL_RUNNER, &repo, /*permission_profile*/ None)
            .await
            .expect("generate diff without invoking helpers");

        assert_eq!(
            (
                result.1.contains("before"),
                result.1.contains("after"),
                result.1.contains("new work"),
                filter_helper.with_extension("sh.ran").exists(),
                fsmonitor_helper.with_extension("sh.ran").exists(),
                hook_helper.with_extension("sh.ran").exists(),
            ),
            (true, true, true, false, false, false),
            "diff:\n{}",
            result.1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn get_git_diff_does_not_execute_helpers_while_checking_dirty_submodules() {
        let tempdir = tempfile::tempdir().expect("create temp directory");
        let child = tempdir.path().join("child");
        let repo = tempdir.path().join("repo");
        fs::create_dir(&child).expect("create child repository directory");
        fs::create_dir(&repo).expect("create parent repository directory");
        run_git_setup(&child, &["init", "-q"]);
        run_git_setup(&child, &["config", "user.name", "test"]);
        run_git_setup(&child, &["config", "user.email", "test@example.com"]);
        fs::write(child.join(".gitattributes"), "*.txt filter=evil\n")
            .expect("write child attributes");
        fs::write(child.join("tracked.txt"), "before\n").expect("write child tracked file");
        run_git_setup(&child, &["add", ".gitattributes", "tracked.txt"]);
        run_git_setup(&child, &["commit", "-qm", "initial"]);

        run_git_setup(&repo, &["init", "-q"]);
        run_git_setup(&repo, &["config", "user.name", "test"]);
        run_git_setup(&repo, &["config", "user.email", "test@example.com"]);
        run_git_setup(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                child.to_str().expect("child repository path"),
                "child",
            ],
        );
        run_git_setup(&repo, &["commit", "-qm", "add submodule"]);

        let helper = tempdir.path().join("submodule-helper.sh");
        write_marker_helper(&helper);
        let checkout = repo.join("child");
        run_git_setup(
            &checkout,
            &[
                "config",
                "filter.evil.clean",
                helper.to_str().expect("submodule helper path"),
            ],
        );
        run_git_setup(&checkout, &["config", "filter.evil.required", "true"]);
        std::thread::sleep(Duration::from_secs(/*secs*/ 1));
        fs::write(checkout.join("tracked.txt"), "before\n").expect("refresh child tracked file");

        let result = get_git_diff(&LOCAL_RUNNER, &repo, /*permission_profile*/ None)
            .await
            .expect("generate diff without inspecting submodule worktrees");

        assert_eq!(
            (result.1, helper.with_extension("sh.ran").exists()),
            (String::new(), false)
        );
    }

    fn git_command(fsmonitor: FsmonitorOverride, args: &[&str]) -> Vec<String> {
        [
            "git",
            "-c",
            codex_git_utils::SAFE_BARE_REPOSITORY_CONFIG,
            "-c",
            fsmonitor.git_config_arg(),
            "-c",
            DISABLE_HOOKS_CONFIG,
        ]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_string)
        .collect()
    }

    fn git_probe_command(args: &[&str]) -> Vec<String> {
        ["git", "-c", codex_git_utils::SAFE_BARE_REPOSITORY_CONFIG]
            .into_iter()
            .chain(args.iter().copied())
            .map(str::to_string)
            .collect()
    }

    fn filter_override_env(driver: &str) -> HashMap<String, Option<String>> {
        HashMap::from([
            ("GIT_NO_LAZY_FETCH".to_string(), Some("1".to_string())),
            ("GIT_ALLOW_PROTOCOL".to_string(), Some(String::new())),
            ("GIT_CONFIG_COUNT".to_string(), Some("3".to_string())),
            (
                "GIT_CONFIG_KEY_0".to_string(),
                Some(format!("{driver}.clean")),
            ),
            ("GIT_CONFIG_VALUE_0".to_string(), Some(String::new())),
            (
                "GIT_CONFIG_KEY_1".to_string(),
                Some(format!("{driver}.process")),
            ),
            ("GIT_CONFIG_VALUE_1".to_string(), Some(String::new())),
            (
                "GIT_CONFIG_KEY_2".to_string(),
                Some(format!("{driver}.required")),
            ),
            ("GIT_CONFIG_VALUE_2".to_string(), Some("false".to_string())),
        ])
    }

    fn response(argv: Vec<String>, exit_code: i32, stdout: &str) -> FakeResponse {
        FakeResponse {
            argv,
            output: WorkspaceCommandOutput {
                exit_code,
                stdout: stdout.to_string(),
                stderr: String::new(),
            },
        }
    }

    fn run_git_setup(cwd: &Path, args: &[&str]) {
        let output = ProcessCommand::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run git setup command");
        assert_eq!(
            output.status.code(),
            Some(0),
            "git setup command failed: {args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    fn write_marker_helper(path: &Path) {
        codex_utils_cargo_bin::write_executable(
            path,
            "#!/bin/sh\nprintf ran >> \"$0.ran\"\nexit 1\n",
        )
        .expect("write helper script");
    }

    fn assert_command_metadata(commands: &[WorkspaceCommand], cwd: &Path) {
        for command in commands {
            assert_eq!(command.cwd.as_path(), cwd);
            if matches!(
                command.argv.get(3).map(String::as_str),
                Some("config" | "version")
            ) {
                assert!(!command.env.contains_key("GIT_CONFIG_COUNT"));
                assert_eq!(command.timeout, Duration::from_secs(/*secs*/ 5));
                assert_eq!(command.disable_output_cap, false);
            } else {
                assert_eq!(command.timeout, DIFF_COMMAND_TIMEOUT);
                assert_eq!(command.disable_output_cap, true);
            }
        }
    }

    struct FakeResponse {
        argv: Vec<String>,
        output: WorkspaceCommandOutput,
    }

    struct FakeRunner {
        responses: Mutex<VecDeque<FakeResponse>>,
        commands: Mutex<Vec<WorkspaceCommand>>,
    }

    impl FakeRunner {
        fn new(responses: Vec<FakeResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                commands: Mutex::new(Vec::new()),
            }
        }

        fn commands(&self) -> Vec<WorkspaceCommand> {
            assert_eq!(
                self.responses.lock().expect("responses lock").len(),
                0,
                "unused fake responses"
            );
            self.commands.lock().expect("commands lock").clone()
        }
    }

    impl WorkspaceCommandExecutor for FakeRunner {
        fn run(
            &self,
            command: WorkspaceCommand,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<WorkspaceCommandOutput, WorkspaceCommandError>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                let mut responses = self.responses.lock().expect("responses lock");
                let response = responses.pop_front().expect("missing fake response");
                assert_eq!(command.argv, response.argv);
                self.commands.lock().expect("commands lock").push(command);
                Ok(response.output)
            })
        }
    }

    const LOCAL_RUNNER: LocalRunner = LocalRunner {
        explicit_worktree: None,
    };

    struct LocalRunner {
        explicit_worktree: Option<PathBuf>,
    }

    impl WorkspaceCommandExecutor for LocalRunner {
        fn run(
            &self,
            command: WorkspaceCommand,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<WorkspaceCommandOutput, WorkspaceCommandError>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                let mut process = ProcessCommand::new(&command.argv[0]);
                process
                    .args(&command.argv[1..])
                    .current_dir(command.cwd)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null");
                if let Some(root) = &self.explicit_worktree {
                    process.env("GIT_DIR", "../.git").env("GIT_WORK_TREE", root);
                }
                for (key, value) in command.env {
                    match value {
                        Some(value) => {
                            process.env(key, value);
                        }
                        None => {
                            process.env_remove(key);
                        }
                    }
                }
                let output = process.output().expect("run test command");
                Ok(WorkspaceCommandOutput {
                    exit_code: output.status.code().expect("test command exit code"),
                    stdout: String::from_utf8(output.stdout).expect("utf8 stdout"),
                    stderr: String::from_utf8(output.stderr).expect("utf8 stderr"),
                })
            })
        }
    }
}
