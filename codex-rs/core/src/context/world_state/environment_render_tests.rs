use crate::context::environment_context::FileSystemInfo;
use crate::context::world_state::test_support::FragmentSectionTestExt as _;
use crate::shell::ShellType;
use codex_protocol_test_support::ContentItemTestExt;

use super::*;
use codex_environment_id::RegisteredEnvironmentId;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::permissions::project_roots_glob_pattern;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::test_support::PathBufExt;
use core_test_support::test_path_buf;
use pretty_assertions::assert_eq;
use std::path::Path;
use std::path::PathBuf;

fn fake_shell_name() -> String {
    let shell = crate::shell::Shell {
        shell_type: ShellType::Bash,
        shell_path: PathBuf::from("/bin/bash"),
    };
    shell.name().to_string()
}

fn test_abs_path(unix_path: &str) -> AbsolutePathBuf {
    test_path_buf(unix_path).abs()
}

fn environment(
    id: &str,
    cwd: PathUri,
    shell: impl Into<String>,
) -> (RegisteredEnvironmentId, EnvironmentState) {
    (
        RegisteredEnvironmentId::new(id),
        EnvironmentState {
            cwd,
            status: EnvironmentStatus::Available,
            error: None,
            shell: Some(shell.into()),
            legacy_designation: false,
            filesystem: None,
            network_access: None,
        },
    )
}

fn environment_state(
    environments: impl IntoIterator<Item = (RegisteredEnvironmentId, EnvironmentState)>,
    current_date: Option<String>,
    timezone: Option<String>,
    network: Option<NetworkContext>,
    subagents: Option<String>,
) -> EnvironmentsState {
    let environments = environments
        .into_iter()
        .enumerate()
        .map(|(index, (id, mut environment))| {
            environment.legacy_designation = index == 0;
            (id, environment)
        })
        .collect();
    EnvironmentsState {
        environments,
        mode: EnvironmentContextMode::Inline,
        status_mode: EnvironmentStatusMode::Inline,
        per_environment: false,
        shell_version: None,
        current_date,
        current_date_is_utc: false,
        timezone,
        network,
        filesystem: None,
        subagents,
    }
}

#[test]
fn serialize_workspace_write_environment_context() {
    let cwd = test_path_buf("/repo");
    let context = environment_state(
        [environment(
            "local",
            PathUri::from_abs_path(&cwd.abs()),
            fake_shell_name(),
        )],
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        /*network*/ None,
        /*subagents*/ None,
    );

    let expected = format!(
        r#"<environment_context>
  <cwd>{cwd}</cwd>
  <shell>bash</shell>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
</environment_context>"#,
        cwd = cwd.display(),
    );

    assert_eq!(context.render().expect_text(), expected);
}

#[test]
fn serialize_environment_context_with_foreign_windows_cwd() {
    let (id, mut remote) = environment(
        "remote",
        PathUri::parse("file:///C:/windows").expect("Windows cwd URI"),
        "powershell",
    );
    remote.network_access = Some(NetworkAccess::Enabled);
    remote.filesystem = Some(Arc::new(FileSystemContext::from_permission_profile(
        &PermissionProfile::Disabled,
        &[PathUri::parse("file:///D:/workspace").expect("Windows workspace root URI")],
        FileSystemFormat::Full,
    )));
    let mut context = environment_state(
        [(id, remote)],
        /*current_date*/ None,
        /*timezone*/ None,
        /*network*/ None,
        /*subagents*/ None,
    );
    context.per_environment = true;

    assert_eq!(
        context.render().expect_text(),
        r#"<environment_context>
  <environments>
    <environment id="remote">
      <cwd>C:\windows</cwd>
      <shell>powershell</shell>
      <network access="enabled" />
      <filesystem><workspace_roots><root>D:\workspace</root></workspace_roots><permission_profile type="disabled"><file_system type="unrestricted" /></permission_profile></filesystem>
    </environment>
  </environments>
</environment_context>"#
    );
}

#[test]
fn serialize_environment_context_with_network() {
    let network = NetworkContext::new(
        vec!["api.example.com".to_string(), "*.openai.com".to_string()],
        vec!["blocked.example.com".to_string()],
    );
    let context = environment_state(
        [environment(
            "local",
            PathUri::from_abs_path(&test_abs_path("/repo")),
            fake_shell_name(),
        )],
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        Some(network),
        /*subagents*/ None,
    );

    let expected = format!(
        r#"<environment_context>
  <cwd>{}</cwd>
  <shell>bash</shell>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
  <network enabled="true"><allowed>api.example.com,*.openai.com</allowed><denied>blocked.example.com</denied></network>
</environment_context>"#,
        test_path_buf("/repo").display()
    );

    assert_eq!(context.render().expect_text(), expected);
}

fn workspace_write_permission_profile_with_private_denials() -> PermissionProfile {
    PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(vec![
            FileSystemSandboxEntry::new(
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::InheritedMetadata {
                        source: test_abs_path("/parent-only/.codex"),
                    },
                },
                FileSystemAccessMode::Deny,
            ),
            FileSystemSandboxEntry {
                path: FileSystemPath::Special {
                    value: FileSystemSpecialPath::project_roots(/*subpath*/ None),
                },
                access: FileSystemAccessMode::Write,
                missing_path_behavior: None,
            },
            FileSystemSandboxEntry {
                path: FileSystemPath::Special {
                    value: FileSystemSpecialPath::project_roots(Some("private".to_string())),
                },
                access: FileSystemAccessMode::Deny,
                missing_path_behavior: None,
            },
            FileSystemSandboxEntry {
                path: FileSystemPath::GlobPattern {
                    pattern: project_roots_glob_pattern(Path::new("private/**")),
                },
                access: FileSystemAccessMode::Deny,
                missing_path_behavior: None,
            },
        ]),
        NetworkSandboxPolicy::Restricted,
    )
}

#[test]
fn serialize_environment_context_with_full_filesystem_profile() {
    let repo = test_abs_path("/repo");
    let other_repo = test_abs_path("/other-repo");
    let repo_private = repo.join("private");
    let other_repo_private = other_repo.join("private");
    let repo_private_glob =
        AbsolutePathBuf::resolve_path_against_base(Path::new("private/**"), repo.as_path());
    let other_repo_private_glob =
        AbsolutePathBuf::resolve_path_against_base(Path::new("private/**"), other_repo.as_path());
    let mut context = environment_state(
        [environment(
            "local",
            PathUri::from_abs_path(&test_abs_path("/repo")),
            fake_shell_name(),
        )],
        /*current_date*/ None,
        /*timezone*/ None,
        /*network*/ None,
        /*subagents*/ None,
    );
    context.filesystem = Some(FileSystemContext::from_permission_profile(
        &workspace_write_permission_profile_with_private_denials(),
        &[
            PathUri::from_abs_path(&repo),
            PathUri::from_abs_path(&other_repo),
        ],
        FileSystemFormat::Compact,
    ));

    let expected = format!(
        r#"<environment_context>
  <cwd>{}</cwd>
  <shell>bash</shell>
  <filesystem><workspace_roots><root>{repo}</root><root>{other_repo}</root></workspace_roots><permission_profile type="managed"><file_system type="restricted"><entry access="write"><path>{repo}</path></entry><entry access="write"><path>{other_repo}</path></entry><entry access="deny" escalatable="false"><path>{repo_private}</path></entry><entry access="deny" escalatable="false"><path>{other_repo_private}</path></entry><entry access="deny" escalatable="false"><glob>{repo_private_glob}</glob></entry><entry access="deny" escalatable="false"><glob>{other_repo_private_glob}</glob></entry></file_system></permission_profile></filesystem>
</environment_context>"#,
        test_path_buf("/repo").display(),
        repo = repo.to_string_lossy(),
        other_repo = other_repo.to_string_lossy(),
        repo_private = repo_private.to_string_lossy(),
        other_repo_private = other_repo_private.to_string_lossy(),
        repo_private_glob = repo_private_glob.to_string_lossy(),
        other_repo_private_glob = other_repo_private_glob.to_string_lossy(),
    );

    assert_eq!(context.render().expect_text(), expected);
    assert_eq!(
        serde_json::to_value(FileSystemInfo::from(context.filesystem.unwrap())).unwrap(),
        serde_json::json!({
            "type": "managed",
            "access": "restricted",
            "workspace_roots": [repo.to_string_lossy(), other_repo.to_string_lossy()],
            "entries": [
                {"access": "write", "path": repo.to_string_lossy()},
                {"access": "write", "path": other_repo.to_string_lossy()},
                {"access": "deny", "escalatable": false, "path": repo_private.to_string_lossy()},
                {"access": "deny", "escalatable": false, "path": other_repo_private.to_string_lossy()},
                {"access": "deny", "escalatable": false, "glob": repo_private_glob.to_string_lossy()},
                {"access": "deny", "escalatable": false, "glob": other_repo_private_glob.to_string_lossy()},
            ],
        })
    );
}

/// All three profiles without entry rules retain their workspace roots and enforcement.
#[test]
fn filesystem_info_without_entry_rules() {
    let root = test_abs_path("/repo");
    for (profile, enforcement, access) in [
        (
            PermissionProfile::Managed {
                file_system: ManagedFileSystemPermissions::Unrestricted,
                network: NetworkSandboxPolicy::Restricted,
            },
            "managed",
            "unrestricted",
        ),
        (PermissionProfile::Disabled, "disabled", "unrestricted"),
        (
            PermissionProfile::External {
                network: NetworkSandboxPolicy::Restricted,
            },
            "external",
            "external",
        ),
    ] {
        let context = FileSystemContext::from_permission_profile(
            &profile,
            &[PathUri::from_abs_path(&root)],
            FileSystemFormat::Full,
        );
        assert_eq!(
            serde_json::to_value(FileSystemInfo::from(context)).unwrap(),
            serde_json::json!({
                "type": enforcement,
                "access": access,
                "workspace_roots": [root.to_string_lossy()],
            }),
        );
    }
}

#[test]
fn group_default_metadata_reads_across_literal_write_paths() {
    let workspace = PathUri::parse("file:///C:/work").unwrap();
    let extra = PathUri::parse("file:///D:/build&test").unwrap();
    let profile = PermissionProfile::workspace_write_with_path_uris(
        &[extra],
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ false,
        /*exclude_slash_tmp*/ true,
    );
    let mut context = environment_state(
        [environment("local", workspace.clone(), "powershell")],
        /*current_date*/ None,
        /*timezone*/ None,
        /*network*/ None,
        /*subagents*/ None,
    );
    let [full, compact] = [FileSystemFormat::Full, FileSystemFormat::Compact].map(|format| {
        context.filesystem = Some(FileSystemContext::from_permission_profile(
            &profile,
            std::slice::from_ref(&workspace),
            format,
        ));
        context.render().expect_text()
    });
    insta::assert_snapshot!(format!("Control\n{full}\n\nTreatment\n{compact}"));
}

#[test]
fn keep_nonuniform_metadata_reads_explicit() {
    let workspace = PathUri::parse("file:///C:/work").unwrap();
    let extra = PathUri::parse("file:///D:/build").unwrap();
    let mut policy = FileSystemSandboxPolicy::workspace_write_with_path_uris(
        std::slice::from_ref(&extra),
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    let git = extra.join_descendant(".git").unwrap().into();
    let entry = policy
        .entries
        .iter_mut()
        .find(|entry| entry.path == git)
        .unwrap();
    // Windows paths compare case-insensitively. A shared rule would lose this spelling.
    entry.path = extra.join_descendant(".GIT").unwrap().into();
    let profile =
        PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Restricted);
    let rendered = FileSystemContext::from_permission_profile(
        &profile,
        &[workspace],
        FileSystemFormat::Compact,
    )
    .render();
    assert!(rendered.contains(r#"<entry access="read"><path>C:\work\.git</path></entry>"#));
    assert!(rendered.contains(r#"<entry access="read"><path>D:\build\.GIT</path></entry>"#));
}

#[test]
fn keep_an_explicit_metadata_read_even_when_the_paths_match() {
    let roots = [
        PathUri::parse("file:///repo").unwrap(),
        PathUri::parse("file:///cache").unwrap(),
    ];
    let mut policy = FileSystemSandboxPolicy::workspace_write_with_path_uris(
        &roots, /*exclude_tmpdir_env_var*/ false, /*exclude_slash_tmp*/ false,
    );
    let git = roots[1].join_descendant(".git").unwrap();
    policy.entries.push(FileSystemSandboxEntry::new(
        git.into(),
        FileSystemAccessMode::Read,
    ));
    let profile =
        PermissionProfile::from_runtime_permissions(&policy, NetworkSandboxPolicy::Restricted);
    let render =
        |format| FileSystemContext::from_permission_profile(&profile, &roots, format).render();
    assert_eq!(
        render(FileSystemFormat::Compact),
        render(FileSystemFormat::Full)
    );
}

#[test]
fn serialize_read_only_environment_context() {
    let context = environment_state(
        Vec::new(),
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        /*network*/ None,
        /*subagents*/ None,
    );

    let expected = r#"<environment_context>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
</environment_context>"#;

    assert_eq!(context.render().expect_text(), expected);
}

#[test]
fn serialize_environment_context_with_subagents() {
    let context = environment_state(
        [environment(
            "local",
            PathUri::from_abs_path(&test_abs_path("/repo")),
            fake_shell_name(),
        )],
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        /*network*/ None,
        Some("- agent-1: atlas\n- agent-2".to_string()),
    );

    let expected = format!(
        r#"<environment_context>
  <cwd>{}</cwd>
  <shell>bash</shell>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
  <subagents>
    - agent-1: atlas
    - agent-2
  </subagents>
</environment_context>"#,
        test_path_buf("/repo").display()
    );

    assert_eq!(context.render().expect_text(), expected);
}

#[test]
fn serialize_environment_context_with_multiple_selected_environments() {
    let local_cwd = test_path_buf("/repo/local");
    let remote_cwd = test_path_buf("/repo/remote");
    let context = environment_state(
        [
            environment("local", PathUri::from_abs_path(&local_cwd.abs()), "bash"),
            environment("remote", PathUri::from_abs_path(&remote_cwd.abs()), "bash"),
        ],
        Some("2026-02-26".to_string()),
        Some("America/Los_Angeles".to_string()),
        /*network*/ None,
        /*subagents*/ None,
    );

    let expected = format!(
        r#"<environment_context>
  <environments>
    <environment id="local" primary="true">
      <cwd>{}</cwd>
      <shell>bash</shell>
    </environment>
    <environment id="remote" primary="false">
      <cwd>{}</cwd>
      <shell>bash</shell>
    </environment>
  </environments>
  <current_date>2026-02-26</current_date>
  <timezone>America/Los_Angeles</timezone>
</environment_context>"#,
        local_cwd.display(),
        remote_cwd.display()
    );

    assert_eq!(context.render().expect_text(), expected);
}

#[test]
fn serialize_environment_context_prefers_environment_shell_when_present() {
    let local_cwd = test_path_buf("/repo/local");
    let remote_cwd = test_path_buf("/repo/remote");
    let context = environment_state(
        [
            environment(
                "local",
                PathUri::from_abs_path(&local_cwd.abs()),
                "powershell",
            ),
            environment("remote", PathUri::from_abs_path(&remote_cwd.abs()), "cmd"),
        ],
        /*current_date*/ None,
        /*timezone*/ None,
        /*network*/ None,
        /*subagents*/ None,
    );

    let expected = format!(
        r#"<environment_context>
  <environments>
    <environment id="local" primary="true">
      <cwd>{}</cwd>
      <shell>powershell</shell>
    </environment>
    <environment id="remote" primary="false">
      <cwd>{}</cwd>
      <shell>cmd</shell>
    </environment>
  </environments>
</environment_context>"#,
        local_cwd.display(),
        remote_cwd.display()
    );

    assert_eq!(context.render().expect_text(), expected);
}

fn powershell_environment() -> EnvironmentsState {
    let cwd = PathUri::from_abs_path(&test_abs_path("/repo"));
    let (id, mut local) = environment("local", cwd, "powershell");
    local.legacy_designation = true;
    EnvironmentsState {
        environments: Environments::Registered(vec![(id, local)]),
        shell_version: Some("5.1".to_string()),
        ..Default::default()
    }
}

#[test]
fn shell_version_diff_restates_shell_from_legacy_snapshot() {
    let current = powershell_environment();
    let mut previous = current
        .render_fragment_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    previous.shell_version = None;
    previous
        .environments
        .get_mut(&RegisteredEnvironmentId::new("local"))
        .expect("local")
        .shell = None;
    let rendered = current
        .render_fragment_diff(PreviousSectionState::Known(&previous))
        .1
        .expect("shell version update")
        .render()
        .expect_text();
    assert!(
        rendered.contains("<shell>powershell</shell>\n  <shell_version>5.1</shell_version>"),
        "{rendered}"
    );
}

#[test]
fn shell_version_diff_clears_previously_visible_version() {
    let previous = powershell_environment();
    let current = EnvironmentsState {
        shell_version: None,
        ..previous.clone()
    };
    assert_eq!(
        current
            .render_fragment_diff(PreviousSectionState::Known(
                &previous
                    .render_fragment_diff(PreviousSectionState::Absent)
                    .0
                    .unwrap()
            ))
            .1
            .expect("removed shell version")
            .render()
            .expect_text(),
        "<environment_context>\n  <shell_version status=\"unavailable\" />\n</environment_context>"
    );
}

#[test_case::test_case(false; "local")]
#[test_case::test_case(true; "utc")]
fn current_date_diff_clears_once_and_recovers(current_date_is_utc: bool) {
    let available = EnvironmentsState {
        current_date: Some("2026-06-17".to_string()),
        current_date_is_utc,
        ..Default::default()
    };
    let tag = if current_date_is_utc {
        "current_date_utc"
    } else {
        "current_date"
    };
    let unavailable = EnvironmentsState::default();
    assert_eq!(
        unavailable
            .render_fragment_diff(PreviousSectionState::Known(
                &available
                    .render_fragment_diff(PreviousSectionState::Absent)
                    .0
                    .unwrap()
            ))
            .1
            .expect("removed current date")
            .render()
            .expect_text(),
        format!(
            "<environment_context>\n  <{tag} status=\"unavailable\" />\n</environment_context>"
        )
    );
    assert!(
        unavailable
            .render_fragment_diff(PreviousSectionState::Known(
                &unavailable
                    .render_fragment_diff(PreviousSectionState::Absent)
                    .0
                    .unwrap()
            ))
            .1
            .is_none()
    );
    assert_eq!(
        available
            .render_fragment_diff(PreviousSectionState::Known(
                &unavailable
                    .render_fragment_diff(PreviousSectionState::Absent)
                    .0
                    .unwrap()
            ))
            .1
            .expect("restored current date")
            .render()
            .expect_text(),
        format!("<environment_context>\n  <{tag}>2026-06-17</{tag}>\n</environment_context>")
    );
}
