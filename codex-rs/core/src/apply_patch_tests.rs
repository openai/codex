use super::*;
use crate::safety::PatchSandboxRoute;
use crate::session::tests::make_session_and_context;
use crate::session::tests::update_selected_settings_for_test;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_protocol::protocol::AskForApproval;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::RegisteredPath;
use pretty_assertions::assert_eq;
use std::sync::Arc;

use tempfile::tempdir;

#[test]
fn convert_apply_patch_maps_add_variant() {
    let tmp = tempdir().expect("tmp");
    let path = tmp.path().join("a.txt");
    let path_uri = PathUri::from_host_native_path(&path).expect("absolute test path");
    let action = ApplyPatchAction::new_add_for_test(&path_uri, "hello".to_string());

    let got = convert_apply_patch_to_protocol(&action).expect("representable path");

    assert_eq!(
        got.get(path.to_str().unwrap()),
        Some(&FileChange::Add {
            content: "hello".to_string()
        })
    );
}

#[test]
fn approval_requires_an_exact_native_name() {
    let cwd = RegisteredPath::new("Build".into(), PathUri::parse("file:///work/%FE/").unwrap());
    assert!(cwd.resolve_uri("README.md").is_none());
    let cwd = cwd.path;
    let readme = cwd.join("README.md").unwrap();
    let child = cwd.join("sub").unwrap();
    assert_eq!(approval_path(&readme, &child).unwrap(), "../README.md");
    assert_eq!(approval_path(&readme, &cwd).unwrap(), "README.md");
    assert!(approval_path(&PathUri::parse("file:///work/%FE/%FF").unwrap(), &cwd).is_err());
    let opaque = LegacyAppPathString::from_string("/C:/a")
        .to_path_uri(PathConvention::Posix)
        .unwrap();
    assert_eq!(approval_path(&opaque, &cwd).unwrap(), "/C:/a");
    assert!(approval_path(&PathUri::parse("file:///tmp/%FE").unwrap(), &cwd).is_err());
    let backslash = PathUri::parse("file:///repo/a%5Cb").unwrap();
    assert_eq!(approval_path(&backslash, &cwd).unwrap(), r"/repo/a\b");
}

#[tokio::test]
async fn approval_never_silently_drops_a_patch_entry() {
    // These POSIX files compare equal as PathBuf keys on Windows.
    let args = codex_apply_patch::parse_patch(
        "*** Begin Patch\n*** Add File: a/b\n+first\n*** Add File: a\\b\n+second\n*** End Patch",
    )
    .unwrap();
    let cwd = PathUri::parse("file:///repo").unwrap();
    let action = codex_apply_patch::verify_apply_patch_args(
        args,
        &cwd,
        codex_exec_server::LOCAL_FS.as_ref(),
        /*sandbox*/ None,
    )
    .await
    .unwrap();
    let changes = convert_apply_patch_to_protocol(&action).unwrap();
    assert!(changes.contains_key("/repo/a/b"));
    assert!(changes.contains_key(r"/repo/a\b"));
}

#[tokio::test]
async fn patch_approval_requirement_uses_action_policy_before_turn_policy() {
    let (_, mut turn) = make_session_and_context().await;
    Arc::make_mut(&mut turn.config)
        .permissions
        .approval_policy
        .set(AskForApproval::Never)
        .expect("set admitted turn approval policy");
    let mut step = StepContext::for_test(Arc::new(turn));
    let step_settings = &mut Arc::get_mut(&mut step)
        .expect("unshared test step")
        .settings;
    update_selected_settings_for_test(Arc::make_mut(step_settings), |selected| {
        selected
            .approval_policy
            .set(AskForApproval::OnRequest)
            .expect("set captured approval policy");
    });
    let tmp = tempdir().expect("tmp");
    let path = tmp.path().join("outside.txt");
    let path_uri = PathUri::from_host_native_path(&path).expect("absolute test path");
    let action = ApplyPatchAction::new_add_for_test(&path_uri, "hello".to_string());
    let permission_profile = PermissionProfile::read_only();
    let file_system_policy = permission_profile.file_system_sandbox_policy();
    let mut environment = step
        .environments
        .resolve_env(/*target*/ None)
        .expect("default environment")
        .clone();
    environment.config_mut().permission_profile =
        PermissionProfileSnapshot::legacy(permission_profile);
    let sandbox = environment.sandbox_context(/*additional_permissions*/ None);
    let context = sandbox.policy_context();

    let requirement = patch_approval_requirement(
        &step,
        &environment,
        &PatchSandboxRoute::Platform(codex_protocol::config_types::WindowsSandboxLevel::Disabled)
            .prepare_matching(&file_system_policy, &context)
            .expect("prepare patch matching"),
        &action,
    )
    .expect("issuing action policy should request approval");

    assert!(matches!(
        requirement,
        ExecApprovalRequirement::NeedsApproval { .. }
    ));
}
