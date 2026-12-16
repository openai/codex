//! Exercises interactive destination policy, startup and fork, and ownership before the first turn.

use anyhow::Context as _;
use codex_protocol::config_types::WebSearchMode;
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;
#[cfg(not(unix))]
use tempfile::TempDir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;

fn git(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "user.name=Worktree Test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

// Retain only the unfinished terminal query, never the full output stream.
#[derive(Default)]
struct TerminalQueries(Vec<u8>);

impl TerminalQueries {
    fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut replies = Vec::new();
        for &byte in bytes {
            self.0.push(byte);
            if self.0 == b"\x1b[6n" {
                replies.extend_from_slice(b"\x1b[1;1R");
                self.0.clear();
            } else if self.0 == b"\x1b[c" {
                replies.extend_from_slice(b"\x1b[?1;2c");
                self.0.clear();
            } else {
                while !b"\x1b[6n".starts_with(&self.0) && !b"\x1b[c".starts_with(&self.0) {
                    self.0.remove(0);
                }
            }
        }
        replies
    }
}

#[test]
fn terminal_queries_reply_once_across_every_split() {
    let input = b"noise\x1b[6n\x1b[c\x1b[6n";
    let expected = b"\x1b[1;1R\x1b[?1;2c\x1b[1;1R";
    for split in 0..=input.len() {
        let mut queries = TerminalQueries::default();
        let mut replies = queries.feed(&input[..split]);
        replies.extend(queries.feed(&input[split..]));
        assert_eq!(replies, expected);
        assert_eq!(queries.feed(b"more output"), Vec::<u8>::new());
    }
}

async fn rejected_start(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    expected: &str,
) -> anyhow::Result<String> {
    let spawned = codex_utils_pty::spawn_pty_process(
        program.as_os_str(),
        args,
        cwd,
        env,
        /*arg0*/ &None,
        codex_utils_pty::TerminalSize {
            rows: 40,
            cols: 120,
        },
        codex_utils_pty::ChildFds::Inherited(&[]),
    )
    .await?;
    let mut stdout = spawned.stdout_rx;
    let mut exit = spawned.exit_rx;
    let mut output = String::new();
    let mut queries = TerminalQueries::default();
    let result = tokio::time::timeout(Duration::from_secs(/*secs*/ 45), async {
        loop {
            tokio::select! {
                status = &mut exit, if output.contains(expected) => return Ok::<_, anyhow::Error>(status?),
                bytes = stdout.recv() => {
                    let Some(bytes) = bytes else {
                        anyhow::ensure!(output.contains(expected), "TUI exited before rejection: {output}");
                        return Ok(exit.await?);
                    };
                    output.push_str(&String::from_utf8_lossy(&bytes));
                    let replies = queries.feed(&bytes);
                    if !replies.is_empty() { spawned.session.writer_sender().send(replies).await?; }
                }
            }
        }
    }).await;
    if !matches!(&result, Ok(Ok(code)) if *code != 0) {
        let _ = writeln!(
            std::io::stderr(),
            "worktree rejection failed (timeout={}): expected {:?}; output prefix: {:?}",
            result.is_err(),
            expected.chars().take(/*n*/ 200).collect::<String>(),
            output.chars().take(/*n*/ 4000).collect::<String>()
        );
    }
    if result.is_err() {
        spawned.session.terminate();
    }
    assert_ne!(
        result.with_context(|| format!("rejection timed out: {output}"))??,
        0,
        "{output}"
    );
    Ok(output)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_worktree_start_and_fork_bind_owner_before_turn() -> anyhow::Result<()> {
    worktree_start_and_fork("embedded").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    windows,
    ignore = "requires a non-elevated terminal with daemon breakaway support"
)]
async fn daemon_worktree_start_and_fork_bind_owner_before_turn() -> anyhow::Result<()> {
    worktree_start_and_fork("daemon").await
}

async fn worktree_start_and_fork(backend: &str) -> anyhow::Result<()> {
    // Leave room for the local control socket on Unix platforms with short sun_path limits.
    #[cfg(unix)]
    let root = tempfile::Builder::new().tempdir_in("/tmp")?;
    #[cfg(not(unix))]
    let root = TempDir::new()?;
    let root = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(root.path())?
        .canonicalize()?
        .into_path_buf();
    let home = root.join("home");
    let source = root.join("source");
    let launcher = root.join("launcher");
    for path in [&home, &source, &launcher, &launcher.join("extra")] {
        fs::create_dir(path)?;
    }
    // Forking without --cd must select the daemon using the resolved project, not this launcher.
    fs::create_dir(launcher.join(".codex"))?;
    fs::write(
        launcher.join(".codex/config.toml"),
        "features.auth_elicitation = false\n",
    )?;
    fs::write(
        source.join("AGENTS.md"),
        "committed destination instructions",
    )?;
    let server = MockServer::start().await;
    fs::create_dir(source.join(".codex"))?;
    fs::write(
        source.join(".codex/config.toml"),
        "model = \"destination-model\"\nanalytics.enabled = false\ncli_auth_credentials_store = \"file\"\n",
    )?;
    git(&source, &["init", "--quiet"])?;
    git(&source, &["add", "."])?;
    git(
        &source,
        &["commit", "--quiet", "--no-gpg-sign", "-m", "initial"],
    )?;
    fs::write(
        home.join("config.toml"),
        format!(
            r#"
cli_auth_credentials_store = "file"
chatgpt_base_url = "{}/source/backend-api"
analytics.enabled = false
check_for_update_on_startup = false
features.daemon_auto_start = {}
features.mcp_oauth_refresh_coordination = true
model_provider = "local"
model = "test-model"
web_search = "disabled"
sandbox_mode = "workspace-write"
windows.sandbox = "unelevated"
tui.disable_paste_burst = true
[otel]
metrics_exporter = "none"
[model_providers.local]
name = "local test"
base_url = "{}/v1"
wire_api = "responses"
[projects.{}]
trust_level = "trusted"
[projects.{}]
trust_level = "trusted"
"#,
            server.uri(),
            backend == "daemon",
            server.uri(),
            serde_json::to_string(&source)?,
            serde_json::to_string(&launcher)?
        ),
    )?;
    fs::write(
        source.join("AGENTS.md"),
        "uncommitted launcher instructions",
    )?;
    fs::write(
        source.join(".codex/config.toml"),
        "model = \"source-model\"\nanalytics.enabled = true\n",
    )?;
    app_test_support::write_chatgpt_auth(
        &home,
        app_test_support::ChatGptAuthFixture::new("test-token")
            .account_id("workspace-123")
            .chatgpt_account_id("workspace-123")
            .chatgpt_user_id("user-123")
            .plan_type("enterprise"),
        codex_config::types::AuthCredentialsStoreMode::File,
    )?;
    let program = codex_utils_cargo_bin::cargo_bin("codex")?;
    // Keep cold Rosetta translation outside the timed startup assertions.
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    anyhow::ensure!(
        Command::new(&program)
            .env("CODEX_HOME", &home)
            .arg("--version")
            .output()?
            .status
            .success(),
        "failed to prepare CLI test executable"
    );
    let mut env: HashMap<String, String> = std::env::vars().collect();
    env.insert("CODEX_HOME".into(), home.display().to_string());
    env.insert("CODEX_SQLITE_HOME".into(), home.display().to_string());
    env.insert("NO_PROXY".into(), "127.0.0.1,localhost".into());
    env.insert("no_proxy".into(), "127.0.0.1,localhost".into());
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("TERM_PROGRAM".into(), "unrecognized-terminal".into());
    env.insert("OTEL_METRIC_EXPORT_INTERVAL".into(), "100".into());
    env.insert(
        "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE".into(),
        "delta".into(),
    );
    for key in [
        "CODEX_EXEC_SERVER_URL",
        "CODEX_ACCESS_TOKEN",
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "TMUX",
        "TMUX_PANE",
        "ZELLIJ",
        "ZELLIJ_SESSION_NAME",
        "ZELLIJ_VERSION",
    ] {
        env.remove(key);
    }
    // Keep the managed package local; no installer or updater participates in this test.
    struct StopDaemon(Command);
    impl Drop for StopDaemon {
        fn drop(&mut self) {
            let _ = self.0.output();
        }
    }
    let _daemon = if backend == "daemon" {
        let bin = home.join("packages/app-server-daemon/current/bin");
        fs::create_dir_all(&bin)?;
        let managed = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        // Hard links change the executable's ctime and invalidate Rosetta's translation cache.
        #[cfg(unix)]
        std::os::unix::fs::symlink(program.canonicalize()?, &managed)?;
        #[cfg(not(unix))]
        fs::hard_link(&program, &managed)
            .or_else(|_| codex_utils_cargo_bin::copy_executable(&program, &managed))?;
        fs::create_dir(home.join("app-server-daemon"))?;
        fs::write(
            home.join("app-server-daemon/settings.json"),
            r#"{"shutdownGraceSeconds":0,"updater":{"autoUpdateEnabled":false}}"#,
        )?;
        let mut daemon_stop = Command::new(&program);
        daemon_stop
            .envs(&env)
            .args(["app-server", "daemon", "stop"]);
        Some(StopDaemon(daemon_stop))
    } else {
        None
    };
    // Every launch, including rejection cases, exercises the same CLI feature opt-in.
    let worktree_args: Vec<String> = vec![
        "--worktree".into(),
        "--enable".into(),
        "worktrees".into(),
        "--no-alt-screen".into(),
        "-c".into(),
        "suppress_unstable_features_warning=true".into(),
    ];
    // The CLI and daemon both honor machine-wide search restrictions.
    let requested_search = codex_core::config::ConfigBuilder::default()
        .codex_home(home.clone())
        .cli_overrides(vec![("web_search".into(), "live".into())])
        .build()
        .await?
        .web_search_mode
        .value();
    let mut owner = None;
    let mut previous: Vec<String> = Vec::new();
    let prompt = "describe checkout";
    for (fork, explicit_cd, analytics, auth_failure) in [
        (false, false, false, false),
        (true, false, false, false),
        (true, true, false, false),
        (false, false, true, false),
        (false, false, false, true),
    ] {
        if auth_failure {
            fs::write(
                source.join(".codex/config.toml"),
                "forced_login_method = \"api\"\n",
            )?;
            git(
                &source,
                &[
                    "commit",
                    "--quiet",
                    "--no-gpg-sign",
                    "-am",
                    "require API login",
                ],
            )?;
            fs::write(source.join(".codex/config.toml"), "")?;
        }
        let (metric_tx, mut metric_rx) = tokio::sync::mpsc::unbounded_channel();
        Mock::given(wiremock::matchers::path("/metrics"))
            .respond_with(move |request: &wiremock::Request| {
                let _ = metric_tx.send(request.body.clone());
                ResponseTemplate::new(200).set_body_json(serde_json::json!({}))
            })
            .mount(&server)
            .await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/source/backend-api/wham/config/bundle",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "config_toml": { "enterprise_managed": [{ "id": "test", "name": "test",
                    "contents": "developer_instructions = \"managed cloud instructions\"" }] }
            })))
            .mount(&server)
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let response = app_test_support::create_final_assistant_message_sse_response("done")?;
        let observed_source = source.clone();
        let observed_pool = home.join("worktrees");
        let observed_previous = previous.clone();
        Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/responses"))
            .respond_with(move |request: &wiremock::Request| {
                let observed = (|| {
                    let checkouts = git(&observed_source, &["worktree", "list", "--porcelain"])?;
                    let checkout = checkouts
                        .lines()
                        .filter_map(|line| line.strip_prefix("worktree "))
                        .find(|path| {
                            Path::new(path).starts_with(&observed_pool)
                                && !observed_previous.contains(&path.to_string())
                        })
                        .context("new managed checkout")?
                        .to_owned();
                    let metadata = git(
                        Path::new(&checkout),
                        &["rev-parse", "--git-path", "codex-thread.json"],
                    )?;
                    let metadata: Value =
                        serde_json::from_slice(&fs::read(Path::new(&checkout).join(metadata))?)?;
                    Ok::<_, anyhow::Error>((request.body.clone(), checkout, metadata))
                })();
                let _ = tx.send(observed);
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(response.clone())
            })
            .mount(&server)
            .await;
        let mut args = worktree_args.clone();
        let live_search = previous.is_empty() || explicit_cd;
        if live_search {
            args.push("--search".into());
        }
        if backend == "daemon" && previous.is_empty() {
            args.extend(["-c".into(), "features.auth_elicitation=true".into()]);
        }
        if fork {
            args.extend([
                "--add-dir".into(),
                "extra".into(),
                "fork".into(),
                if explicit_cd {
                    owner.clone().context("previous fork owner")?
                } else {
                    "managed-source".to_owned()
                },
            ]);
        } else {
            args.extend(["--cd".into(), source.display().to_string()]);
        }
        if explicit_cd {
            args.extend(["--cd".into(), source.join(".codex").display().to_string()]);
        }
        if analytics {
            args.extend([
                "-c".into(),
                // An explicit collector is independent of built-in analytics consent.
                "analytics.enabled=false".into(),
                "-c".into(),
                format!(
                    "otel.metrics_exporter={{otlp-http={{endpoint=\"{}/metrics\",protocol=\"json\"}}}}",
                    server.uri()
                ),
            ]);
        }
        args.push(prompt.into());
        if previous.is_empty() {
            if backend == "embedded" {
                // Source lookup fails after backing up state. Keep the error and backup location.
                let storage = tempfile::tempdir()?;
                let sqlite = codex_state::SqliteConfig::new_for_testing(storage.path().try_into()?);
                fs::write(sqlite.state_db_path(), "damaged sqlite file")?;
                fs::create_dir(sqlite.goals_db_path())?;
                let mut fork = worktree_args.clone();
                fork.extend(["fork".into(), "missing-session".into()]);
                let mut isolated = env.clone();
                isolated.insert(
                    "CODEX_SQLITE_HOME".into(),
                    storage.path().display().to_string(),
                );
                let output = rejected_start(
                    &program,
                    &fork,
                    &source,
                    &isolated,
                    "failed to initialize sqlite local db",
                )
                .await?;
                assert!(output.contains("db-backups"), "{output}");
            }
            let mut untrusted_args = args.clone();
            untrusted_args.extend([
                "-c".into(),
                format!(
                    "projects={{{}={{trust_level=\"untrusted\"}}}}",
                    serde_json::to_string(&source)?
                ),
            ]);
            rejected_start(
                &program,
                &untrusted_args,
                &launcher,
                &env,
                "cannot create a checkout from an explicitly untrusted source",
            )
            .await?;
            assert!(!home.join("worktrees").exists());
        }
        let mut client_env = env.clone();
        let client_home = root.join("fork-sqlite");
        let client_db =
            codex_state::SqliteConfig::new_for_testing(client_home.as_path().try_into()?)
                .state_db_path();
        if backend == "daemon" && fork {
            fs::create_dir_all(&client_home)?;
            fs::write(&client_db, "damaged sqlite file")?;
            client_env.insert(
                "CODEX_SQLITE_HOME".into(),
                client_home.display().to_string(),
            );
        }
        let spawned = codex_utils_pty::spawn_pty_process(
            program.as_os_str(),
            &args,
            &launcher,
            &client_env,
            /*arg0*/ &None,
            codex_utils_pty::TerminalSize {
                rows: 40,
                cols: 120,
            },
            codex_utils_pty::ChildFds::Inherited(&[]),
        )
        .await?;
        let session = spawned.session;
        let mut stdout = spawned.stdout_rx;
        let mut output = String::new();
        let mut queries = TerminalQueries::default();
        let observed = tokio::time::timeout(Duration::from_secs(/*secs*/ 45), async {
            loop {
                tokio::select! {
                    body = rx.recv() => {
                        let (body, checkout, metadata) = body.context("model request")??;
                        let body: Value = serde_json::from_slice(&body)?;
                        // Background title generation can reach the model before the user turn.
                        let is_user_turn = body["input"].as_array().is_some_and(|input| {
                            input.iter().any(|item| {
                                item["role"] == "user"
                                    && item["content"].as_array().is_some_and(|content| {
                                        content.iter().any(|part| part["text"] == prompt)
                                    })
                            })
                        });
                        if !is_user_turn {
                            continue;
                        }
                        return Ok::<_, anyhow::Error>((body, checkout, metadata));
                    }
                    bytes = stdout.recv() => {
                        let bytes = bytes.context("TUI exited before model request")?;
                        let text = String::from_utf8_lossy(&bytes);
                        output.push_str(&text);
                        if auth_failure && output.contains("API key login is required") && output.contains("Do not use --force.") {
                            anyhow::bail!("observed required API login rejection");
                        }
                        let replies = queries.feed(&bytes);
                        if !replies.is_empty() { session.writer_sender().send(replies).await?; }
                    }
                }
            }
        }).await;
        if auth_failure {
            assert!(observed.is_ok_and(|result| result.is_err()), "{output}");
            let exit =
                tokio::time::timeout(Duration::from_secs(/*secs*/ 10), spawned.exit_rx).await??;
            assert_ne!(exit, 0);
            assert!(output.contains("API key login is required"), "{output}");
            assert!(!home.join("auth.json").exists());
            assert!(output.contains("The checkout was kept"), "{output}");
            continue;
        }
        let renamed = if !fork && let Ok(Ok((_, _, metadata))) = &observed {
            tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
                session
                    .writer_sender()
                    .send(b"/rename managed-source\r".to_vec())
                    .await?;
                let thread_id = codex_protocol::ThreadId::from_string(
                    metadata["ownerThreadId"].as_str().context("owner id")?,
                )?;
                loop {
                    if codex_rollout::find_thread_name_by_id(&home, &thread_id)
                        .await?
                        .as_deref()
                        == Some("managed-source")
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::select! {
                        bytes = stdout.recv() => {
                            let bytes = bytes.context("TUI exited before rename confirmation")?;
                            output.push_str(&String::from_utf8_lossy(&bytes));
                            let replies = queries.feed(&bytes);
                            if !replies.is_empty() { session.writer_sender().send(replies).await?; }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(/*millis*/ 25)) => {}
                    }
                }
            })
            .await
            .context("rename timed out")
            .and_then(std::convert::identity)
        } else {
            Ok(())
        };
        if backend == "daemon" && !analytics && matches!(observed, Ok(Ok(_))) {
            session.writer_sender().send(b"/status\r".to_vec()).await?;
            tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
                while !output.contains("Local background server") {
                    let bytes = stdout
                        .recv()
                        .await
                        .context("TUI exited before daemon status")?;
                    output.push_str(&String::from_utf8_lossy(&bytes));
                    let replies = queries.feed(&bytes);
                    if !replies.is_empty() {
                        session.writer_sender().send(replies).await?;
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await
            .with_context(|| format!("daemon status timed out: {output}"))??;
            if fork {
                assert_eq!(fs::read(&client_db)?, b"damaged sqlite file");
            }
            // Dismiss the status modal before sending /quit to the composer.
            session.writer_sender().send(b"\x03".to_vec()).await?;
        }
        if analytics {
            for reason in ["turn_start", "resize"] {
                let started = Instant::now();
                let wait = if reason == "resize" {
                    session.resize(codex_utils_pty::TerminalSize {
                        rows: 80,
                        cols: 240,
                    })?;
                    Duration::from_secs(/*secs*/ 30)
                } else {
                    Duration::from_secs(/*secs*/ 10)
                };
                tokio::time::timeout(wait, async {
                    loop {
                        tokio::select! {
                            body = metric_rx.recv() => {
                                let payload: Value = serde_json::from_slice(&body.context("metric body")?)?;
                                let found = payload["resourceMetrics"].as_array().into_iter().flatten()
                                    .flat_map(|resource| resource["scopeMetrics"].as_array().into_iter().flatten())
                                    .flat_map(|scope| scope["metrics"].as_array().into_iter().flatten())
                                    .filter(|metric| metric["name"] == "codex.tui.terminal_size")
                                    .flat_map(|metric| metric["sum"]["dataPoints"].as_array().into_iter().flatten())
                                    .any(|point| point["attributes"].as_array().into_iter().flatten().any(|attribute|
                                        attribute["key"] == "observation_reason" && attribute["value"]["stringValue"] == reason));
                                if found { return Ok::<_, anyhow::Error>(()); }
                            }
                            bytes = stdout.recv() => {
                                let bytes = bytes.context("TUI exited before size observation")?;
                                output.push_str(&String::from_utf8_lossy(&bytes));
                                let replies = queries.feed(&bytes);
                                if !replies.is_empty() { session.writer_sender().send(replies).await?; }
                            }
                        }
                    }
                }).await.with_context(|| format!("waiting for {reason} observation"))??;
                if reason == "resize" {
                    assert!(started.elapsed() >= Duration::from_secs(/*secs*/ 15));
                }
            }
        }
        let startup_result = observed.as_ref().map(|result| result.as_ref().map(|_| ()));
        assert!(
            !output.contains("Under-development features enabled:"),
            "{output}"
        );
        if !matches!(startup_result, Ok(Ok(()))) || renamed.is_err() {
            // Bypass libtest capture and report before tearing down the Windows PTY.
            let _ = writeln!(
                std::io::stderr(),
                "worktree failure (fork={fork}, explicit_cd={explicit_cd}): startup={startup_result:?}, rename={renamed:?}\nTUI output: {:?}",
                output.chars().take(/*n*/ 4000).collect::<String>()
            );
        }
        if matches!(startup_result, Ok(Ok(()))) && renamed.is_ok() {
            if !fork && backend == "embedded" {
                for (input, expected) in [
                    ("/daemon\r", "Install latest public stable"),
                    ("\r", "Update and exit"),
                    ("\x1b[B\r", "Updating the local background server..."),
                ] {
                    session
                        .writer_sender()
                        .send(input.as_bytes().to_vec())
                        .await?;
                    tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
                        while !output.contains(expected) {
                            let bytes = stdout.recv().await.context("TUI exited before handoff")?;
                            output.push_str(&String::from_utf8_lossy(&bytes));
                        }
                        Ok::<_, anyhow::Error>(())
                    })
                    .await
                    .with_context(|| format!("waiting for {expected}: {output}"))??;
                }
            } else {
                session.writer_sender().send(b"/quit\r".to_vec()).await?;
            }
        } else {
            session.terminate();
        }
        let exit = tokio::time::timeout(Duration::from_secs(/*secs*/ 30), spawned.exit_rx)
            .await
            .context("timed out waiting for the worktree TUI to exit")??;
        // Include shutdown output: ConPTY can retain the channel after process exit.
        let _ = tokio::time::timeout(Duration::from_secs(/*secs*/ 1), async {
            while let Some(bytes) = stdout.recv().await {
                output.push_str(&String::from_utf8_lossy(&bytes));
            }
        })
        .await;
        let elevated_handoff = cfg!(windows)
            && output.contains("start the Windows daemon from a non-elevated terminal");
        assert_eq!(exit, i32::from(elevated_handoff), "{output}");
        assert!(!output.contains("The checkout was kept"), "{output}");
        let metrics = server
            .received_requests()
            .await
            .context("requests")?
            .into_iter()
            .filter(|request| request.url.path() == "/metrics")
            .map(|request| serde_json::from_slice::<Value>(&request.body))
            .collect::<serde_json::Result<Vec<_>>>()?;
        if analytics {
            let exported = metrics
                .iter()
                .flat_map(|payload| payload["resourceMetrics"].as_array().into_iter().flatten())
                .flat_map(|resource| resource["scopeMetrics"].as_array().into_iter().flatten())
                .flat_map(|scope| scope["metrics"].as_array().into_iter().flatten())
                .collect::<Vec<_>>();
            if backend == "embedded" {
                let update = exported
                    .iter()
                    .find(|metric| metric["name"] == "codex.daemon.update")
                    .context("handoff metric")?;
                let update_point = &update["sum"]["dataPoints"][0];
                assert_eq!(update_point["asInt"], 1);
            }
            let point = exported
                .iter()
                .filter(|metric| metric["name"] == "codex.tui.start")
                .flat_map(|metric| metric["sum"]["dataPoints"].as_array().into_iter().flatten())
                .next()
                .context("codex.tui.start data point")?;
            assert_eq!(point["asInt"], 1);
            let tags = point["attributes"]
                .as_array()
                .context("codex.tui.start attributes")?
                .iter()
                .map(|attribute| {
                    Ok((
                        attribute["key"].as_str().context("metric tag key")?,
                        attribute["value"]["stringValue"]
                            .as_str()
                            .context("metric tag value")?,
                    ))
                })
                .collect::<anyhow::Result<HashMap<_, _>>>()?;
            let mut expected_tags = HashMap::from([
                ("app_server_mode", "in_process"),
                ("terminal_name", "unknown"),
                ("terminal_columns", "120-239"),
                ("terminal_rows", "40-79"),
                ("multiplexer", "none"),
                ("daemon_selection_reason", "incompatible_option"),
                (
                    "daemon_auto_start",
                    if backend == "daemon" {
                        "enabled"
                    } else {
                        "disabled"
                    },
                ),
                ("auto_update", "enabled"),
                ("auto_update_setting", "default"),
                ("update_interval_setting", "default"),
                ("shutdown_grace_setting", "default"),
            ]);
            #[cfg(windows)]
            if codex_app_server_daemon::is_elevated()? {
                expected_tags.insert("daemon_selection_reason", "elevated_windows");
            }
            if backend == "daemon" {
                expected_tags.extend([
                    ("auto_update", "disabled"),
                    ("auto_update_setting", "configured"),
                    ("shutdown_grace_setting", "configured"),
                ]);
            }
            assert_eq!(tags, expected_tags);
            let observations = exported
                .iter()
                .filter(|metric| metric["name"] == "codex.tui.terminal_size")
                .flat_map(|metric| metric["sum"]["dataPoints"].as_array().into_iter().flatten())
                .collect::<Vec<_>>();
            assert_eq!(observations.len(), 2);
            for observation in observations {
                assert_eq!(observation["asInt"], 1);
                let observation_tags = observation["attributes"]
                    .as_array()
                    .context("observation attributes")?
                    .iter()
                    .map(|attribute| {
                        Ok((
                            attribute["key"].as_str().context("observation key")?,
                            attribute["value"]["stringValue"]
                                .as_str()
                                .context("observation value")?,
                        ))
                    })
                    .collect::<anyhow::Result<HashMap<_, _>>>()?;
                let reason = observation_tags["observation_reason"];
                let mut expected = expected_tags.clone();
                expected.insert("observation_reason", reason);
                match reason {
                    "turn_start" => {}
                    "resize" => {
                        expected.insert("terminal_columns", "240-479");
                        expected.insert("terminal_rows", "80-119");
                    }
                    other => anyhow::bail!("unexpected observation: {other}"),
                }
                assert_eq!(observation_tags, expected);
            }
        } else {
            assert!(metrics.is_empty(), "metrics exporter disabled");
        }
        let (body, checkout, metadata) = observed
            .with_context(|| {
                format!(
                    "startup timed out: {}",
                    output.chars().take(/*n*/ 4000).collect::<String>()
                )
            })?
            .with_context(|| {
                format!(
                    "startup output: {}",
                    output.chars().take(/*n*/ 4000).collect::<String>()
                )
            })?;
        renamed.with_context(|| {
            format!(
                "rename output: {}",
                output.chars().take(/*n*/ 4000).collect::<String>()
            )
        })?;
        let next_owner = metadata["ownerThreadId"]
            .as_str()
            .context("owner bound before request")?
            .to_owned();
        assert_ne!(owner.as_ref(), Some(&next_owner));
        assert_eq!(
            git(Path::new(&checkout), &["show", "HEAD:AGENTS.md"])?,
            "committed destination instructions"
        );
        let context = body["input"]
            .as_array()
            .context("message input")?
            .iter()
            .filter_map(|item| item["content"].as_array())
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if explicit_cd {
            let expected = format!("{checkout}/.codex").replace('\\', "/");
            assert!(context.replace('\\', "/").contains(&expected), "{context}");
        }
        assert!(
            context.contains("committed destination instructions"),
            "{context}"
        );
        assert!(
            !context.contains("uncommitted launcher instructions"),
            "{context}"
        );
        if fork {
            assert!(
                context.contains(&launcher.join("extra").display().to_string()),
                "{context}"
            );
        }
        assert_eq!(body["model"], "destination-model");
        let search = body["tools"]
            .as_array()
            .context("request tools")?
            .iter()
            .find(|tool| tool["type"] == "web_search");
        let mode = if live_search {
            requested_search
        } else {
            WebSearchMode::Disabled
        };
        let expected = match mode {
            WebSearchMode::Disabled => None,
            WebSearchMode::Cached => Some((Value::Bool(false), false)),
            WebSearchMode::Live => Some((Value::Bool(true), false)),
            WebSearchMode::Indexed => Some((Value::Bool(true), true)),
        };
        assert_eq!(
            search.map(|tool| (
                tool["external_web_access"].clone(),
                tool["indexed_web_access"] == true
            )),
            expected,
        );
        assert!(context.contains("managed cloud instructions"), "{context}");
        if previous.is_empty() {
            // A legacy summary still says launcher A, but persisted turns use checkout B.
            let sqlite = codex_state::SqliteConfig::new_for_testing(
                codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&home)?,
            );
            let db = sqlite.open_read_write_pool(&sqlite.state_db_path()).await?;
            sqlx::query("UPDATE threads SET cwd = ? WHERE id = ?")
                .bind(launcher.to_string_lossy().as_ref())
                .bind(&next_owner)
                .execute(&db)
                .await?;
            db.close().await;
            // B inherits trust from its primary repository; no exact trusted entry masks cloud distrust.
            let home_config = home.join("config.toml");
            let launcher_config = fs::read_to_string(&home_config)?;
            fs::write(
                &home_config,
                launcher_config.replace(
                    "cli_auth_credentials_store = \"file\"",
                    "cli_auth_credentials_store = \"ephemeral\"",
                ),
            )?;
            let cache = home.join("cloud-config-bundle-cache.json");
            if cache.exists() {
                fs::remove_file(&cache)?;
            }
            let request_count = server.received_requests().await.context("requests")?.len();
            Mock::given(wiremock::matchers::path("/source/backend-api/wham/config/bundle"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "config_toml": {"enterprise_managed": [{"id":"distrust", "name":"distrust",
                        "contents": format!("[projects.{}]\ntrust_level = \"untrusted\"\n", serde_json::to_string(&codex_config::loader::project_trust_key(Path::new(&checkout)))?)}]}
                }))).with_priority(/*priority*/ 1).mount(&server).await;
            let before = git(&source, &["worktree", "list", "--porcelain"])?;
            rejected_start(
                &program,
                &[
                    "--worktree".into(),
                    "--enable".into(),
                    "worktrees".into(),
                    "--no-alt-screen".into(),
                    "fork".into(),
                    next_owner.clone(),
                ],
                &launcher,
                &env,
                "cannot create a checkout from an explicitly untrusted source",
            )
            .await?;
            assert!(
                server
                    .received_requests()
                    .await
                    .context("requests")?
                    .iter()
                    .skip(request_count)
                    .any(|request| request.url.path() == "/source/backend-api/wham/config/bundle")
            );
            assert_eq!(git(&source, &["worktree", "list", "--porcelain"])?, before);
            server.reset().await;
            if cache.exists() {
                fs::remove_file(&cache)?;
            }
            let count = server.received_requests().await.context("requests")?.len();
            Mock::given(wiremock::matchers::path("/source/backend-api/wham/config/bundle"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "config_toml": {"enterprise_managed": [{"id":"distrust-source", "name":"distrust-source",
                        "contents": format!("[projects.{}]\ntrust_level = \"untrusted\"\n", serde_json::to_string(&codex_config::loader::project_trust_key(&source.join(".codex")))?)}]}
                }))).mount(&server).await;
            let output = rejected_start(
                &program,
                &[
                    "--worktree".into(),
                    "--enable".into(),
                    "worktrees".into(),
                    "--no-alt-screen".into(),
                    "--cd".into(),
                    source.join(".codex").display().to_string(),
                ],
                &launcher,
                &env,
                "cannot create a checkout from an explicitly untrusted source",
            )
            .await?;
            let requests = server.received_requests().await.context("requests")?;
            let paths = requests
                .iter()
                .skip(count)
                .map(|r| r.url.path())
                .collect::<Vec<_>>();
            assert!(paths.contains(&"/source/backend-api/wham/config/bundle"));
            assert!(!paths.contains(&"/v1/responses"));
            let after = git(&source, &["worktree", "list", "--porcelain"])?;
            let retained = after
                .lines()
                .filter_map(|line| line.strip_prefix("worktree "))
                .find(|path| {
                    !before
                        .lines()
                        .any(|line| line.strip_prefix("worktree ") == Some(*path))
                })
                .context("retained untrusted checkout")?;
            assert!(output.contains("The checkout was kept"), "{output}");
            let metadata = git(
                Path::new(retained),
                &["rev-parse", "--git-path", "codex-thread.json"],
            )?;
            assert!(!Path::new(retained).join(metadata).exists());
            previous.push(retained.to_owned());
            fs::write(&home_config, launcher_config)?;
            if cache.exists() {
                fs::remove_file(&cache)?;
            }
        }
        previous.push(checkout);
        owner = Some(next_owner);
        server.reset().await;
    }
    // Source loads its healthy uncommitted config, but the new checkout loads malformed HEAD.
    fs::write(source.join(".codex/config.toml"), "not = [valid toml")?;
    git(
        &source,
        &[
            "commit",
            "--quiet",
            "--no-gpg-sign",
            "-am",
            "invalid destination",
        ],
    )?;
    fs::write(source.join(".codex/config.toml"), "")?;
    let before = git(&source, &["worktree", "list", "--porcelain"])?;
    let output = rejected_start(
        &program,
        &[
            "--worktree".into(),
            "--enable".into(),
            "worktrees".into(),
            "--no-alt-screen".into(),
            "--cd".into(),
            source.display().to_string(),
        ],
        &launcher,
        &env,
        "Do not use --force.",
    )
    .await?;
    let after = git(&source, &["worktree", "list", "--porcelain"])?;
    let retained = after
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .find(|path| {
            !before
                .lines()
                .any(|line| line.strip_prefix("worktree ") == Some(*path))
        })
        .context("retained failed checkout")?;
    assert!(
        output.contains(&format!(
            "{:?}",
            Path::new(&retained.replace('/', std::path::MAIN_SEPARATOR_STR))
        )),
        "{output}"
    );
    assert!(output.contains("The checkout was kept"), "{output}");
    assert!(
        output.contains("worktree remove <checkout-path>"),
        "{output}"
    );
    Ok(())
}
