use super::*;
use codex_network_proxy::BlockedRequest;
use codex_network_proxy::BlockedRequestArgs;
use codex_network_proxy::NetworkMode;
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

        assert_eq!(
            SandboxDenial::detect(SandboxType::LinuxSeccomp, &output)
                .map(|denial| denial.to_violation()),
            Some(FileSystemSandboxViolation {
                backend: SandboxViolationBackend::LinuxSandbox,
                reason: FileSystemSandboxViolationReason::PolicyDenied,
                path: None,
                output_snippet: keyword.to_string(),
            })
        );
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
    let output = make_exec_output(
        /*exit_code*/ 1,
        "",
        "bash: /private/tmp/denied: Operation not permitted",
        "",
    );

    assert_eq!(
        SandboxDenial::detect(SandboxType::MacosSeatbelt, &output)
            .map(|denial| denial.to_violation()),
        Some(FileSystemSandboxViolation {
            backend: SandboxViolationBackend::Seatbelt,
            reason: FileSystemSandboxViolationReason::OperationNotPermitted,
            path: Some("/private/tmp/denied".to_string()),
            output_snippet: "bash: /private/tmp/denied: Operation not permitted".to_string(),
        })
    );
}

#[test]
fn classifies_filesystem_violation_with_unicode_before_marker() {
    let output = make_exec_output(
        /*exit_code*/ 1,
        "",
        "bash: /private/tmp/\u{130}-denied: Operation not permitted",
        "",
    );

    assert_eq!(
        SandboxDenial::detect(SandboxType::MacosSeatbelt, &output)
            .map(|denial| denial.to_violation()),
        Some(FileSystemSandboxViolation {
            backend: SandboxViolationBackend::Seatbelt,
            reason: FileSystemSandboxViolationReason::OperationNotPermitted,
            path: Some("/private/tmp/\u{130}-denied".to_string()),
            output_snippet: "bash: /private/tmp/\u{130}-denied: Operation not permitted"
                .to_string(),
        })
    );
}

#[test]
fn classifies_filesystem_violation_from_aggregated_output() {
    let output = make_exec_output(
        /*exit_code*/ 101,
        "",
        "",
        "cargo failed: Read-only file system when writing target",
    );

    assert_eq!(
        SandboxDenial::detect(SandboxType::MacosSeatbelt, &output)
            .map(|denial| denial.to_violation()),
        Some(FileSystemSandboxViolation {
            backend: SandboxViolationBackend::Seatbelt,
            reason: FileSystemSandboxViolationReason::ReadOnlyFileSystem,
            path: None,
            output_snippet: "cargo failed: Read-only file system when writing target".to_string(),
        })
    );
}

#[test]
fn keeps_output_snippet_on_the_stream_that_matched() {
    let output = make_exec_output(
        /*exit_code*/ 1,
        "bash: /private/tmp/denied: Permission denied",
        "unrelated warning",
        "unrelated warning\nbash: /private/tmp/denied: Permission denied",
    );

    assert_eq!(
        SandboxDenial::detect(SandboxType::MacosSeatbelt, &output)
            .map(|denial| denial.to_violation()),
        Some(FileSystemSandboxViolation {
            backend: SandboxViolationBackend::Seatbelt,
            reason: FileSystemSandboxViolationReason::PermissionDenied,
            path: Some("/private/tmp/denied".to_string()),
            output_snippet: "bash: /private/tmp/denied: Permission denied".to_string(),
        })
    );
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
    assert_eq!(
        SandboxDenial::detect(SandboxType::LinuxSeccomp, &output)
            .map(|denial| denial.to_violation()),
        Some(FileSystemSandboxViolation {
            backend: SandboxViolationBackend::LinuxSandbox,
            reason: FileSystemSandboxViolationReason::SignalSyscall,
            path: None,
            output_snippet: String::new(),
        })
    );
}

#[test]
fn does_not_classify_non_sandbox_mode() {
    let output = make_exec_output(/*exit_code*/ 1, "", "Operation not permitted", "");

    assert!(SandboxDenial::detect(SandboxType::None, &output).is_none());
}

#[test]
fn converts_blocked_request_to_network_violation() {
    let blocked = BlockedRequest::new(BlockedRequestArgs {
        host: "example.com".to_string(),
        reason: "not_allowed".to_string(),
        client: Some("curl".to_string()),
        method: Some("CONNECT".to_string()),
        mode: Some(NetworkMode::Limited),
        protocol: "https".to_string(),
        decision: Some("block".to_string()),
        source: Some("policy".to_string()),
        port: Some(443),
    });

    assert_eq!(
        NetworkSandboxViolation::from_blocked_request(&blocked),
        NetworkSandboxViolation {
            backend: SandboxViolationBackend::ManagedNetworkProxy,
            host: "example.com".to_string(),
            reason: "not_allowed".to_string(),
            client: Some("curl".to_string()),
            method: Some("CONNECT".to_string()),
            mode: Some(NetworkMode::Limited),
            protocol: "https".to_string(),
            decision: Some("block".to_string()),
            source: Some("policy".to_string()),
            port: Some(443),
            timestamp: blocked.timestamp,
        }
    );
}
