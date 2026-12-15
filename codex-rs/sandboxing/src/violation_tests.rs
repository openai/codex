use super::*;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use pretty_assertions::assert_eq;
use std::time::Duration;

fn make_exec_output(
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    aggregated: &str,
) -> ExecToolCallOutput {
    ExecToolCallOutput {
        exit_code,
        stdout: StreamOutput::new(stdout.to_string()),
        stderr: StreamOutput::new(stderr.to_string()),
        aggregated_output: StreamOutput::new(aggregated.to_string()),
        duration: Duration::from_millis(1),
        timed_out: false,
    }
}

#[test]
fn classifies_legacy_denial_keywords() {
    for keyword in [
        "operation not permitted",
        "permission denied",
        "read-only file system",
        "seccomp",
        "sandbox",
        "landlock",
        "failed to write file",
    ] {
        let output = make_exec_output(/*exit_code*/ 1, "", keyword, "");

        assert!(
            SandboxDenial::detect(SandboxType::LinuxSeccomp, &output).is_some(),
            "{keyword}"
        );
        assert!(
            is_likely_executor_managed_sandbox_denied(&output),
            "{keyword}"
        );
    }
}

#[test]
fn normalizes_backend_keywords_as_policy_denied() {
    for keyword in ["seccomp", "sandbox", "landlock"] {
        let output = make_exec_output(/*exit_code*/ 1, "", keyword, "");

        let denial = SandboxDenial::detect(SandboxType::LinuxSeccomp, &output)
            .expect("sandbox policy denial");
        assert_eq!(denial.backend, "linux_sandbox");
        assert_eq!(denial.reason, "policy_denied");
        assert_eq!(denial.denied_path(), None);
    }
}

#[test]
fn shell_errors_require_a_denial_message() {
    const COMMAND_NOT_FOUND: i32 = 127;
    let empty = make_exec_output(/*exit_code*/ 1, "", "", "");
    let missing = make_exec_output(COMMAND_NOT_FOUND, "", "command not found", "");
    let denied = make_exec_output(COMMAND_NOT_FOUND, "", "Permission denied", "");
    let success = make_exec_output(/*exit_code*/ 0, "", "Operation not permitted", "");

    for output in [empty, missing, success] {
        assert!(SandboxDenial::detect(SandboxType::LinuxSeccomp, &output).is_none());
        assert!(!is_likely_executor_managed_sandbox_denied(&output));
    }
    assert!(SandboxDenial::detect(SandboxType::LinuxSeccomp, &denied).is_some());
    assert!(is_likely_executor_managed_sandbox_denied(&denied));
}

#[test]
fn ignores_network_policy_text_on_success() {
    let output = make_exec_output(
        /*exit_code*/ 0,
        "",
        "",
        r#"CODEX_NETWORK_POLICY_DECISION {"decision":"ask","reason":"not_allowed","source":"decider","protocol":"http","host":"google.com","port":80}"#,
    );
    assert!(SandboxDenial::detect(SandboxType::None, &output).is_none());
    assert!(SandboxDenial::detect(SandboxType::LinuxSeccomp, &output).is_none());
}

#[test]
fn classifies_filesystem_violation_with_path() {
    for path in ["/private/tmp/denied", "/private/tmp/\u{130}-denied"] {
        let output = make_exec_output(
            /*exit_code*/ 1,
            "",
            &format!("bash: {path}: Operation not permitted"),
            "",
        );

        let denial =
            SandboxDenial::detect(SandboxType::MacosSeatbelt, &output).expect("sandbox denial");
        assert_eq!(denial.backend, "seatbelt");
        assert_eq!(denial.reason, "operation_not_permitted");
        assert_eq!(denial.denied_path(), Some(path));
    }
}

#[test]
fn classifies_filesystem_violation_from_aggregated_output() {
    const CARGO_FAILURE: i32 = 101;
    let output = make_exec_output(
        CARGO_FAILURE,
        "",
        "",
        "cargo failed: Read-only file system when writing target",
    );

    let denial =
        SandboxDenial::detect(SandboxType::MacosSeatbelt, &output).expect("sandbox denial");
    assert_eq!(denial.reason, "read_only_file_system");
    assert_eq!(denial.denied_path(), None);
}

#[test]
fn extracts_the_path_from_the_first_matching_stream() {
    let output = make_exec_output(
        /*exit_code*/ 1,
        "bash: /private/tmp/denied: Permission denied",
        "unrelated warning",
        "bash: /other: Operation not permitted",
    );

    let denial =
        SandboxDenial::detect(SandboxType::MacosSeatbelt, &output).expect("sandbox denial");
    assert_eq!(denial.reason, "permission_denied");
    assert_eq!(denial.denied_path(), Some("/private/tmp/denied"));
}

#[cfg(unix)]
#[test]
fn classifies_linux_sigsys_exit() {
    let output = make_exec_output(
        /*exit_code*/ EXIT_CODE_SIGNAL_BASE + libc::SIGSYS,
        "",
        "",
        "",
    );

    assert!(!is_likely_executor_managed_sandbox_denied(&output));
    assert!(SandboxDenial::detect(SandboxType::MacosSeatbelt, &output).is_none());
    let denial = SandboxDenial::detect(SandboxType::LinuxSeccomp, &output).expect("seccomp signal");
    assert_eq!(denial.backend, "linux_sandbox");
    assert_eq!(denial.reason, "sigsys");
    assert_eq!(denial.denied_path(), None);
}

#[test]
fn does_not_classify_non_sandbox_mode() {
    let output = make_exec_output(/*exit_code*/ 1, "", "Operation not permitted", "");

    assert!(SandboxDenial::detect(SandboxType::None, &output).is_none());
}
