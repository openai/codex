use crate::SandboxType;
use codex_network_proxy::BlockedRequest;
use codex_protocol::exec_output::ExecToolCallOutput;
use tracing::warn;

#[cfg(unix)]
const EXIT_CODE_SIGNAL_BASE: i32 = 128;

const SANDBOX_DENIED_KEYWORDS: &[(&str, &str)] = &[
    ("operation not permitted", "operation_not_permitted"),
    ("permission denied", "permission_denied"),
    ("read-only file system", "read_only_file_system"),
    ("seccomp", "policy_denied"),
    ("sandbox", "policy_denied"),
    ("landlock", "policy_denied"),
    ("failed to write file", "failed_to_write_file"),
];

/// A likely denial, borrowing the matching stream until the caller opts into diagnostics.
pub struct SandboxDenial<'a> {
    backend: &'static str,
    reason: &'static str,
    output: Option<&'a str>,
}

impl<'a> SandboxDenial<'a> {
    /// Infer a denial without recording output. Shell startup files can also produce
    /// permission errors, so this is a heuristic for deciding whether to offer a retry.
    pub fn detect(sandbox_type: SandboxType, exec_output: &'a ExecToolCallOutput) -> Option<Self> {
        let backend = match sandbox_type {
            SandboxType::None => return None,
            SandboxType::MacosSeatbelt => "seatbelt",
            SandboxType::LinuxSeccomp => "linux_sandbox",
            SandboxType::WindowsRestrictedToken => "windows_sandbox",
            SandboxType::WindowsMxc => "windows_mxc",
        };
        if let Some((reason, output)) = filesystem_reason_from_output(exec_output) {
            return Some(Self {
                backend,
                reason,
                output: Some(output),
            });
        }

        // Only a seccomp SIGSYS is sufficient without a matching message.
        #[cfg(unix)]
        if sandbox_type == SandboxType::LinuxSeccomp
            && exec_output.exit_code == EXIT_CODE_SIGNAL_BASE + libc::SIGSYS
        {
            return Some(Self {
                backend,
                reason: "sigsys",
                output: None,
            });
        }
        None
    }

    /// Record the detected denial only when the caller permits output-derived diagnostics.
    pub fn record(&self) {
        warn!(
            "recorded sandbox violation: resource=filesystem backend={} reason={} path={}",
            self.backend,
            self.reason,
            self.denied_path().unwrap_or("unknown")
        );
    }

    fn denied_path(&self) -> Option<&str> {
        self.output.and_then(extract_denied_path_from_text)
    }
}

/// An executor that did not report its backend only supports text-based detection.
pub fn is_likely_executor_managed_sandbox_denied(exec_output: &ExecToolCallOutput) -> bool {
    filesystem_reason_from_output(exec_output).is_some()
}

/// Record a network sandbox violation from a managed-proxy blocked request.
pub fn record_network_sandbox_violation(blocked: &BlockedRequest) {
    warn!(
        "recorded sandbox violation: resource=network backend=managed_network_proxy protocol={} host={} port={:?} reason={} method={:?} mode={:?} client={:?} decision={:?} source={:?}",
        blocked.protocol,
        blocked.host,
        blocked.port,
        blocked.reason,
        blocked.method,
        blocked.mode,
        blocked.client,
        blocked.decision,
        blocked.source
    );
}

fn filesystem_reason_from_output(exec_output: &ExecToolCallOutput) -> Option<(&'static str, &str)> {
    if exec_output.exit_code == 0 {
        return None;
    }
    [
        exec_output.stderr.text.as_str(),
        exec_output.stdout.text.as_str(),
        exec_output.aggregated_output.text.as_str(),
    ]
    .into_iter()
    .find_map(|section| {
        let lower = section.to_lowercase();
        SANDBOX_DENIED_KEYWORDS
            .iter()
            .find_map(|&(needle, reason)| lower.contains(needle).then_some((reason, section)))
    })
}

fn extract_denied_path_from_text(text: &str) -> Option<&str> {
    const PATH_MARKERS: [&str; 3] = [
        ": operation not permitted",
        ": permission denied",
        ": read-only file system",
    ];

    for line in text.lines() {
        for marker in PATH_MARKERS {
            let Some(marker_start) = line.match_indices(':').find_map(|(marker_start, _)| {
                line.get(marker_start..)
                    .and_then(|suffix| suffix.get(..marker.len()))
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(marker))
                    .then_some(marker_start)
            }) else {
                continue;
            };
            let candidate_prefix = &line[..marker_start];
            let candidate = candidate_prefix
                .rsplit_once(": ")
                .map_or(candidate_prefix, |(_, path)| path)
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if candidate.starts_with('/')
                || candidate.starts_with("./")
                || candidate.starts_with("../")
            {
                return Some(candidate);
            }
        }
    }

    None
}

#[cfg(test)]
#[path = "violation_tests.rs"]
mod tests;
