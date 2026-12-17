use super::*;
use pretty_assertions::assert_eq;

#[test]
fn cloud_exec_rejects_unsupported_options_before_starting_a_thread() {
    for args in [
        vec!["--cloud", "--ephemeral", "hello"],
        vec!["review", "--cloud", "--uncommitted"],
        vec!["fork", "--cloud", "thread", "hello"],
        vec!["resume", "--cloud", "--env", "saved", "thread", "hello"],
        vec!["--cloud", "--remote", "unix://", "hello"],
    ] {
        let cli = Cli::try_parse_from(std::iter::once("codex-exec").chain(args)).unwrap();
        assert!(cli.cloud.enabled);
        assert!(crate::remote::validate_cloud(&cli).is_err());
    }
}

#[test]
fn cloud_exec_keeps_explicit_effort_out_of_config_overrides() {
    let thread = uuid::Uuid::nil().to_string();
    for (cmd, level) in [(vec![], "high"), (vec!["resume", &thread], "disabled")] {
        let args = ["codex-exec", "--cloud", "--effort", level];
        let mut cli = Cli::parse_from(args.into_iter().chain(cmd).chain(["hello"]));
        cli.apply_conversation_options().unwrap();
        crate::remote::validate_cloud(&cli).unwrap();
        assert_eq!(cli.conversation.effort.as_ref().unwrap().as_str(), level);

        cli.config_overrides.raw_overrides = vec!["model_reasoning_effort=low".into()];
        cli.apply_conversation_options().unwrap();
        assert!(crate::remote::validate_cloud(&cli).is_err());
    }
    let mut typo = Cli::parse_from(["codex-exec", "--cloud", "--effort", "hgh"]);
    assert!(typo.apply_conversation_options().is_err());
}

#[test]
fn resume_parses_prompt_after_global_flags() {
    const PROMPT: &str = "echo resume-with-global-flags-after-subcommand";
    let cli = Cli::parse_from([
        "codex-exec",
        "resume",
        "--last",
        "--json",
        "--model",
        "gpt-5.2-codex",
        "--cyber-access-program",
        "daybreak_blue",
        "--dangerously-bypass-approvals-and-sandbox",
        "--skip-git-repo-check",
        "--ephemeral",
        "--ignore-user-config",
        "--ignore-rules",
        PROMPT,
    ]);

    assert!(cli.ephemeral);
    assert!(cli.ignore_user_config);
    assert!(cli.ignore_rules);
    assert_eq!(
        cli.cyber_access_program,
        Some(CyberAccessProgramCliArg::DaybreakBlue)
    );
    let Some(Command::Resume(args)) = cli.command else {
        panic!("expected resume command");
    };
    let effective_prompt = args.prompt.clone().or_else(|| {
        if args.last {
            args.session_id.clone()
        } else {
            None
        }
    });
    assert_eq!(effective_prompt.as_deref(), Some(PROMPT));
}

#[test]
fn resume_accepts_output_flags_after_subcommand() {
    const PROMPT: &str = "echo resume-with-output-file";
    let cli = Cli::parse_from([
        "codex-exec",
        "resume",
        "session-123",
        "-o",
        "/tmp/resume-output.md",
        "--output-schema",
        "/tmp/schema.json",
        PROMPT,
    ]);

    assert_eq!(
        cli.last_message_file,
        Some(PathBuf::from("/tmp/resume-output.md"))
    );
    assert_eq!(cli.output_schema, Some(PathBuf::from("/tmp/schema.json")));
    let Some(Command::Resume(args)) = cli.command else {
        panic!("expected resume command");
    };
    assert_eq!(args.session_id.as_deref(), Some("session-123"));
    assert_eq!(args.prompt.as_deref(), Some(PROMPT));
}

#[test]
fn fork_parses_prompt_after_global_flags() {
    const PROMPT: &str = "continue on the fork";
    let cli = Cli::parse_from([
        "codex-exec",
        "fork",
        "session-123",
        "--json",
        "--model",
        "gpt-5.2-codex",
        "--thread-source",
        "automated_review",
        "--skip-git-repo-check",
        "--ephemeral",
        PROMPT,
    ]);

    assert!(cli.json);
    assert!(cli.ephemeral);
    assert_eq!(
        cli.thread_source,
        Some(ThreadSource::Feature("automated_review".to_string()))
    );
    let Some(Command::Fork(args)) = cli.command else {
        panic!("expected fork command");
    };
    assert_eq!(args.session_id, "session-123");
    assert_eq!(args.prompt.as_deref(), Some(PROMPT));
}

#[test]
fn parses_config_isolation_flags() {
    let cli = Cli::parse_from([
        "codex-exec",
        "--ignore-user-config",
        "--ignore-rules",
        "summarize",
    ]);

    assert!(cli.ignore_user_config);
    assert!(cli.ignore_rules);
}

#[test]
fn approve_for_me_flag_applies_to_resume_when_passed_at_exec_root() {
    for flag in ["--approve-for-me", "--not-so-yolo"] {
        let cli = Cli::parse_from(["codex-exec", flag, "resume", "--last"]);

        assert!(cli.auto_review);
    }
}

#[test]
fn approve_for_me_flag_conflicts_with_other_sandbox_modes() {
    for conflicting_args in [
        vec!["--sandbox", "read-only"],
        vec!["--dangerously-bypass-approvals-and-sandbox"],
    ] {
        let mut args = vec!["codex-exec", "--approve-for-me"];
        args.extend(conflicting_args);
        args.push("summarize");

        let error = Cli::try_parse_from(args).expect_err("flags should conflict");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}

#[test]
fn worktree_flag_is_accepted_after_fork_subcommand() {
    let cli = Cli::try_parse_from(["codex-exec", "fork", "session-id", "--worktree"])
        .expect("worktree should be a global exec argument");

    assert!(cli.worktree);
    assert!(matches!(cli.command, Some(Command::Fork(_))));
}

#[test]
fn worktree_flag_is_accepted_before_fork_subcommand() {
    let cli = Cli::try_parse_from(["codex-exec", "--worktree", "fork", "session-id"])
        .expect("worktree should be accepted before the fork subcommand");

    assert!(cli.worktree);
    assert!(matches!(cli.command, Some(Command::Fork(_))));
}

#[test]
fn prompt_options_require_a_local_exec_prompt_resume_or_fork() {
    let message = |flag, value| {
        let [cloud, remote, review] = [
            vec!["--cloud", flag, value, "hello"],
            vec!["--remote", "unix://", "resume", "--last", flag, value],
            vec![flag, value, "review", "--uncommitted"],
        ]
        .map(|args| {
            let mut cli = Cli::parse_from(std::iter::once("codex-exec").chain(args));
            cli.apply_launch_flags().unwrap_err().to_string()
        });
        assert_eq!(remote, cloud);
        assert_eq!(review, cloud);
        cloud
    };
    insta::assert_snapshot!(message("--approvals-reviewer", "user"), @"--approvals-reviewer requires a local exec prompt, resume, or fork");
    insta::assert_snapshot!(message("--web-search", "disabled"), @"--web-search requires a local exec prompt, resume, or fork");
}

#[test]
fn reviewer_option_rejects_the_auto_review_preset() {
    let mut cli = Cli::try_parse_from([
        "codex-exec",
        "--approve-for-me",
        "fork",
        "session-id",
        "--approvals-reviewer",
        "user",
    ])
    .unwrap();
    assert!(cli.apply_launch_flags().is_err());
}

#[test]
fn subagent_preference_follows_the_last_flag_on_local_prompts() {
    for (args, expected) in [
        (vec!["hello"], None),
        (vec!["--", "--subagents"], None),
        (vec!["--", "--no-subagents"], None),
        (vec!["--subagents", "--no-subagents", "hello"], Some(false)),
        (vec!["--no-subagents", "--subagents", "hello"], Some(true)),
    ] {
        let prompt = args.last().copied();
        let mut cli = Cli::try_parse_from(std::iter::once("codex-exec").chain(args)).unwrap();
        cli.apply_launch_flags().unwrap();
        assert_eq!(cli.prompt.as_deref(), prompt);
        let expected = expected.map(|v| format!("agents.enabled={v}"));
        assert_eq!(cli.config_overrides.raw_overrides, expected.as_slice());
    }
}

#[test]
fn subagent_flags_require_a_fresh_local_exec_prompt() {
    for args in [
        vec!["--subagents", "review", "--uncommitted"],
        vec!["--no-subagents", "resume", "--last"],
        vec!["--subagents", "fork", "id"],
        vec!["--remote", "unix://", "--no-subagents"],
        vec!["--cloud", "--no-subagents", "hello"],
    ] {
        let mut cli = Cli::try_parse_from(std::iter::once("codex-exec").chain(args)).unwrap();
        assert!(cli.apply_launch_flags().is_err());
    }
}
