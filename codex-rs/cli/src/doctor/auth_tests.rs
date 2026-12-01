#![cfg(test)]

use codex_core::config::ConfigBuilder;
use pretty_assertions::assert_eq;

use super::HumanOutputOptions;
use super::auth_check;
use super::redacted_json_report;
use super::render_human_report;
use super::report_from_checks;

#[tokio::test]
async fn auth_check_reports_authenticated_workload_identity_without_stored_credentials() {
    let home = tempfile::tempdir().expect("create Codex home");
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .build()
        .await
        .expect("load doctor config");

    let mut check = auth_check(&config, /*workload_identity_authenticated*/ true);
    // Stabilize the host-specific details for the terminal snapshot.
    check
        .details
        .retain(|detail| !detail.starts_with("auth env vars present: "));
    if let Some(auth_file) = check
        .details
        .iter_mut()
        .find(|detail| detail.starts_with("auth file: "))
    {
        *auth_file = "auth file: /codex-home/auth.json".to_string();
    }

    let mut report = report_from_checks(vec![check]);
    report.codex_version = "1.2.3".to_string();
    let rendered = render_human_report(
        &report,
        HumanOutputOptions {
            show_details: true,
            show_all: false,
            ascii: false,
            color_enabled: false,
        },
    );
    insta::assert_snapshot!(rendered, @r"
    Codex Doctor v1.2.3

    Configuration
      ✓ auth         authenticated using workload identity
          auth storage mode        File
          auth.json path (file backend/fallback) /codex-home/auth.json
        · Run codex login status to check the current login.

    ─────────────────────────────────────────────────────────────
    1 ok · 0 warn · 0 fail ok

    --summary compact output           --all expand truncated lists
    --json redacted report
    ");

    let report = serde_json::to_value(redacted_json_report(&report)).expect("serialize report");
    let check = &report["checks"]["auth.credentials"];

    assert_eq!(check["status"], "ok");
    assert_eq!(check["summary"], "authenticated using workload identity");
}
