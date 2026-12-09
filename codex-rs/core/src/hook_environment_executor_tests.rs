#![cfg(test)]
//! Hook roots must be readable native paths for the selected executor.

use super::EnvironmentCommandExecutor;
use crate::config::PermissionProfileSnapshot;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::TurnEnvironmentState;
use crate::hook_environment_executor::hook_workspace_roots;
use crate::session::tests::make_session_and_context;
use codex_hooks::HookEnvironmentExecutor;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::Mutex;
use test_case::test_case;

#[test_case("linux", vec!["/repo", "/repo-�", "/work"]; "posix executor")]
#[test_case("windows", vec![r"C:\repo", r"\\server\share\repo"]; "windows executor")]
#[test_case("unknown", vec![]; "unknown executor")]
#[tokio::test]
async fn hook_roots_match_executor_convention(os: &str, expected: Vec<&str>) {
    let (_session, turn) = make_session_and_context().await;
    let mut environment = turn
        .initial_environments
        .turn_environments()
        .next()
        .expect("local environment")
        .clone();
    environment.executor_platform_os = Some(os.to_string());
    environment.selection.workspace_roots =
        vec![PathUri::parse("file:///requested-only").expect("requested root")];
    environment.config_mut().workspace_roots = [
        "file:///repo",
        "file:///C:/repo",
        "file://server/share/repo",
        "file:///repo-%FF",
        "file:///repo-%EF%BF%BD",
        "file:///w%6Frk",
    ]
    .into_iter()
    .map(|uri| PathUri::parse(uri).expect("workspace root"))
    .collect();
    environment.config_mut().permission_profile =
        PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
    assert_eq!(hook_workspace_roots(&turn, &environment), expected);
}

#[tokio::test]
async fn hook_roots_include_only_paths_readable_with_the_owners_grant() {
    let (_session, turn) = make_session_and_context().await;
    let mut owner = turn
        .initial_environments
        .local()
        .expect("local owner")
        .clone();
    owner.executor_platform_os = Some("linux".to_string());
    let repo = PathUri::parse("file:///repo").expect("repo root");
    owner.selection.cwd = PathUri::parse("file:///").expect("cwd");
    owner.config_mut().workspace_roots = vec![
        repo.clone(),
        PathUri::parse("file:///other").expect("other root"),
    ];
    owner.config_mut().permission_profile =
        PermissionProfileSnapshot::legacy(PermissionProfile::default());
    assert!(hook_workspace_roots(&turn, &owner).is_empty());

    let grant = AdditionalPermissionProfile {
        file_system: Some(FileSystemPermissions {
            entries: vec![FileSystemSandboxEntry::new(
                repo.into(),
                FileSystemAccessMode::Read,
            )],
            glob_scan_max_depth: None,
        }),
        ..Default::default()
    };
    turn.record_granted_permissions(
        "other-owner",
        grant.clone(),
        /*strict_auto_review*/ false,
    );
    assert!(hook_workspace_roots(&turn, &owner).is_empty());
    turn.record_granted_permissions(
        &owner.selection.environment_id,
        grant,
        /*strict_auto_review*/ false,
    );
    assert_eq!(hook_workspace_roots(&turn, &owner), ["/repo"]);
}

#[test_case(false; "turn grants")]
#[test_case(true; "session grants")]
#[tokio::test]
async fn hook_roots_use_owner_grants_and_cache_only_within_event(session_grant: bool) {
    let (session, turn) = make_session_and_context().await;
    let session = Arc::new(session);
    let turn = Arc::new(turn);
    let mut owner = turn
        .initial_environments
        .local()
        .expect("local owner")
        .clone();
    owner.executor_platform_os = Some("linux".to_string());
    let root = PathUri::parse("file:///repo").expect("root");
    owner.selection.cwd = root.clone();
    owner.config_mut().workspace_roots = vec![root.clone()];
    owner.config_mut().permission_profile =
        PermissionProfileSnapshot::legacy(PermissionProfile::read_only());
    let owner_id = owner.selection.environment_id.clone();
    let grant = AdditionalPermissionProfile {
        file_system: Some(FileSystemPermissions {
            entries: vec![FileSystemSandboxEntry::new(
                root.clone().into(),
                FileSystemAccessMode::Write,
            )],
            glob_scan_max_depth: None,
        }),
        ..Default::default()
    };
    turn.record_granted_permissions(&owner_id, grant.clone(), /*strict_auto_review*/ false);
    let event = EnvironmentCommandExecutor {
        environments: TurnEnvironmentSnapshot {
            environments: vec![TurnEnvironmentState::Ready(owner.clone())],
        },
        session: Arc::clone(&session),
        turn: Arc::clone(&turn),
        workspace_roots: Mutex::default(),
    };
    assert!(event.workspace_roots.lock().expect("cache").is_empty());
    let roots = event.workspace_roots(/*environment_id*/ None);
    assert_eq!(roots.as_ref(), ["/repo"]);
    assert!(Arc::ptr_eq(&roots, &event.workspace_roots(Some(&owner_id))));
    assert_eq!(event.workspace_roots.lock().expect("cache").len(), 1);
    let mut denied_grant = grant;
    denied_grant
        .file_system
        .as_mut()
        .expect("filesystem grant")
        .entries
        .push(FileSystemSandboxEntry::new(
            root.join("private").expect("denied child").into(),
            FileSystemAccessMode::Deny,
        ));
    turn.record_granted_permissions(
        "other-owner",
        denied_grant.clone(),
        /*strict_auto_review*/ false,
    );
    assert_eq!(hook_workspace_roots(&turn, &owner), ["/repo"]);
    if session_grant {
        session
            .services
            .record_granted_permissions(&owner_id, denied_grant);
    } else {
        turn.record_granted_permissions(&owner_id, denied_grant, /*strict_auto_review*/ false);
    }
    let next_event = EnvironmentCommandExecutor {
        workspace_roots: Mutex::default(),
        ..event
    };
    let empty = next_event.workspace_roots(/*environment_id*/ None);
    assert!(empty.is_empty());
    assert!(Arc::ptr_eq(
        &empty,
        &next_event.workspace_roots(Some(&owner_id))
    ));
    let next_turn = session
        .new_turn_with_default_settings("next-turn".to_string(), Default::default())
        .await;
    assert_eq!(
        hook_workspace_roots(&next_turn, &owner).is_empty(),
        session_grant
    );
    for profile in [
        PermissionProfile::Disabled,
        PermissionProfile::External {
            network: Default::default(),
        },
    ] {
        owner.config_mut().permission_profile = PermissionProfileSnapshot::legacy(profile);
        assert_eq!(hook_workspace_roots(&turn, &owner), ["/repo"]);
    }
}
