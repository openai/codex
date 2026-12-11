use super::*;
use crate::context::world_state::test_support::FragmentSectionTestExt as _;
use crate::context::world_state::test_support::render_section_cases;
use codex_execpolicy::Decision;
use codex_models_manager::model_info::model_info_from_slug;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::models::ContentItem;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ApprovalMessages;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::PermissionMessages;
use codex_protocol::protocol::AskForApproval;
use codex_protocol_test_support::ContentItemTestExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::path::Path;

#[test]
fn snapshots() {
    use PreviousSectionState::Absent;
    use PreviousSectionState::Known;
    use PreviousSectionState::Unknown;

    let read_only = permissions_state(PermissionProfile::read_only(), AskForApproval::OnRequest);
    let full_access = permissions_state(PermissionProfile::Disabled, AskForApproval::OnRequest);
    let never_ask = permissions_state(PermissionProfile::read_only(), AskForApproval::Never);
    let approval_context =
        ApprovalPromptContext::new(ApprovalsReviewer::User, ResolvedModelMessages::bundled());
    let scoped = PermissionsState::new(
        BTreeMap::from([
            (Some("A".to_string()), read_only.descriptions[&None].clone()),
            (
                Some("B".to_string()),
                full_access.descriptions[&None].clone(),
            ),
        ]),
        &Policy::empty(),
        approval_context,
        /*per_environment*/ true,
    );
    let only_a = PermissionsState::new(
        BTreeMap::from([(Some("A".to_string()), read_only.descriptions[&None].clone())]),
        &Policy::empty(),
        approval_context,
        /*per_environment*/ true,
    );
    let fallback = PermissionsState::new(
        read_only.descriptions.clone(),
        &Policy::empty(),
        approval_context,
        /*per_environment*/ true,
    );

    insta::assert_snapshot!(render_section_cases(&[
        (Absent, Absent),
        (Absent, Known(&read_only)),
        (Known(&read_only), Known(&read_only)),
        (Known(&read_only), Known(&full_access)),
        (Known(&read_only), Known(&never_ask)),
        (Unknown, Known(&read_only)),
        (Known(&read_only), Known(&only_a)),
        (Known(&scoped), Known(&only_a)),
        (Known(&only_a), Known(&only_a)),
        (Known(&only_a), Known(&fallback)),
        (Known(&only_a), Known(&read_only)),
    ]));
}

#[cfg(unix)]
#[test]
fn permission_description_survives_unresolvable_workspace_metadata() -> anyhow::Result<()> {
    use codex_protocol::permissions::FileSystemPolicyProjection;
    use codex_protocol::permissions::NetworkSandboxPolicy;
    use codex_utils_absolute_path::AbsolutePathBuf;

    let temp = tempfile::tempdir()?;
    let cwd = temp.path().canonicalize()?;
    let root = AbsolutePathBuf::from_absolute_path(cwd.join("output"))?;
    std::fs::create_dir(&root)?;
    let profile = PermissionProfile::workspace_write_with(
        std::slice::from_ref(&root),
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    let describe = || {
        PermissionDescription::new(
            &profile,
            AskForApproval::OnRequest,
            ApprovalPromptContext::new(ApprovalsReviewer::User, ResolvedModelMessages::bundled()),
            &Policy::empty(),
            &cwd,
            /*paths*/ None,
            /*exec_permission_approvals_enabled*/ false,
            /*request_permissions_tool_enabled*/ false,
        )
    };
    let before = describe();
    // The link chain exceeds the launcher's limit, even though the configured grant is unchanged.
    std::os::unix::fs::symlink("0", root.join(".codex"))?;
    const EXCESSIVE_LINK_COUNT: usize = 41;
    for i in 0..EXCESSIVE_LINK_COUNT {
        std::os::unix::fs::symlink((i + 1).to_string(), root.join(i.to_string()))?;
    }
    assert!(
        profile
            .file_system_sandbox_policy()
            .resolve_for_enforcement(&cwd, FileSystemPolicyProjection::Native)
            .is_err()
    );
    let after = describe();
    assert!(
        after
            .instructions
            .body()
            .expect_text()
            .contains(root.to_str().unwrap())
    );
    assert_eq!(after.instructions.body(), before.instructions.body());
    assert_eq!(after.fingerprint, before.fingerprint);
    assert!(
        profile
            .file_system_sandbox_policy()
            .get_writable_roots_with_cwd(&cwd)
            .iter()
            .any(|grant| grant.root == root)
    );
    Ok(())
}

#[test]
fn approved_prefix_is_rendered_without_reinjecting_permissions() {
    use PreviousSectionState::Known;

    let without_approved_prefix = permissions_state_with_default_messages(&Policy::empty());
    let mut exec_policy = Policy::empty();
    exec_policy
        .add_prefix_rule(
            &["touch".to_string(), "allow-prefix.txt".to_string()],
            Decision::Allow,
        )
        .expect("test prefix should be valid");
    let with_approved_prefix = permissions_state_with_default_messages(&exec_policy);
    let approved_prefix = r#"["touch", "allow-prefix.txt"]"#;
    let without_snapshot = without_approved_prefix
        .render_fragment_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let with_snapshot = with_approved_prefix
        .render_fragment_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let rendered_update = with_approved_prefix
        .render_fragment_diff(Known(&without_snapshot))
        .1
        .expect("approving a prefix should render a world-state update")
        .render()
        .expect_text();

    assert_ne!(without_snapshot, with_snapshot);
    assert_ne!(
        without_approved_prefix.descriptions[&None]
            .instructions
            .body()
            .expect_text(),
        with_approved_prefix.descriptions[&None]
            .instructions
            .body()
            .expect_text()
    );
    assert!(
        !without_approved_prefix.descriptions[&None]
            .instructions
            .body()
            .expect_text()
            .contains(approved_prefix)
    );
    assert!(
        with_approved_prefix.descriptions[&None]
            .instructions
            .body()
            .expect_text()
            .contains(approved_prefix)
    );
    assert_eq!(
        rendered_update,
        "Approved command prefix saved:\n- [\"touch\", \"allow-prefix.txt\"]"
    );
    assert!(!rendered_update.contains("<permissions instructions>"));

    let before_approval_permissions =
        permissions_state(PermissionProfile::read_only(), AskForApproval::OnRequest).descriptions
            [&None]
            .instructions
            .render()
            .expect_text();
    let model_visible_before_and_after = format!(
        "BEFORE APPROVAL — PERMISSIONS ALREADY IN CONTEXT (CONDENSED)\n{before_approval_permissions}\n\nAFTER APPROVAL — WORLD-STATE DIFF APPENDS\n{rendered_update}\n\nFULL PERMISSIONS BLOCK APPENDED AFTER APPROVAL\nNone",
    );
    insta::assert_snapshot!(
        "approved_prefix_is_rendered_without_reinjecting_permissions",
        model_visible_before_and_after
    );
}

#[test]
fn renders_only_newly_approved_prefixes() {
    use PreviousSectionState::Known;

    let scoped = |policy: &Policy| {
        let mut legacy = permissions_state_with_default_messages(policy);
        let description = legacy.descriptions.remove(&None).unwrap();
        PermissionsState::new(
            BTreeMap::from([(Some("A".to_string()), description)]),
            policy,
            ApprovalPromptContext::new(ApprovalsReviewer::User, ResolvedModelMessages::bundled()),
            /*per_environment*/ true,
        )
    };

    let mut exec_policy = Policy::empty();
    exec_policy
        .add_prefix_rule(&["git".to_string(), "pull".to_string()], Decision::Allow)
        .expect("test prefix should be valid");
    let with_existing_prefix = scoped(&exec_policy);
    exec_policy
        .add_prefix_rule(&["cargo".to_string(), "test".to_string()], Decision::Allow)
        .expect("test prefix should be valid");
    let with_new_prefix = scoped(&exec_policy);
    let existing_snapshot = with_existing_prefix
        .render_fragment_diff(PreviousSectionState::Absent)
        .0
        .unwrap();
    let current_snapshot = with_new_prefix
        .render_fragment_diff(PreviousSectionState::Absent)
        .0
        .unwrap();

    assert_eq!(
        with_new_prefix
            .render_fragment_diff(Known(&existing_snapshot))
            .1
            .map(|fragment| fragment.render().expect_text()),
        Some("Approved command prefix saved:\n- [\"cargo\", \"test\"]".to_string())
    );
    let (snapshot, fragment) = with_new_prefix.render_fragment_diff(Known(&current_snapshot));
    assert_eq!(
        (
            snapshot,
            fragment.map(|fragment| fragment.render().expect_text())
        ),
        (None, None)
    );
}

#[test_case::test_case(/*per_environment*/ false; "unscoped")]
#[test_case::test_case(/*per_environment*/ true; "scoped")]
fn initially_blank_permissions_preserve_saved_prefix_updates(per_environment: bool) {
    use super::super::WorldState;

    let mut model = model_info_from_slug("test-model");
    model.model_messages = Some(ModelMessages {
        approvals: Some(ApprovalMessages {
            never: Some("".into()),
            ..Default::default()
        }),
        permissions: Some(PermissionMessages {
            read_only: Some(" \t ".into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    let approval_context = ApprovalPromptContext::new(
        ApprovalsReviewer::User,
        ResolvedModelMessages::from_model(&model),
    );
    let blank = PermissionDescription::new(
        &PermissionProfile::read_only(),
        AskForApproval::Never,
        approval_context,
        &Policy::empty(),
        Path::new("/workspace"),
        /*paths*/ None,
        /*exec_permission_approvals_enabled*/ false,
        /*request_permissions_tool_enabled*/ false,
    );
    let mut with_prefix = Policy::empty();
    with_prefix
        .add_prefix_rule(&["touch".to_string()], Decision::Allow)
        .expect("test prefix should be valid");

    let state = |policy: &Policy| {
        let mut world_state = WorldState::default();
        world_state.add_section(PermissionsState::new(
            BTreeMap::from([(per_environment.then(|| "A".to_string()), blank.clone())]),
            policy,
            approval_context,
            per_environment,
        ));
        world_state
    };

    let (checkpoint, initial) = state(&Policy::empty()).render_full();
    assert!(initial.is_empty());
    let (_, updates) = state(&with_prefix).render_history_fragment_diff(Some(&checkpoint), &[]);
    assert_eq!(
        updates
            .into_iter()
            .map(|fragment| fragment.render().expect_text())
            .collect::<Vec<_>>(),
        ["Approved command prefix saved:\n- [\"touch\"]"],
    );
}

#[test]
fn legacy_snapshot_deserializes_and_only_suppresses_matching_full_permissions() {
    use super::super::WorldState;
    use super::super::WorldStateSnapshot;

    let without_approved_prefix = permissions_state_with_default_messages(&Policy::empty());
    let mut exec_policy = Policy::empty();
    exec_policy
        .add_prefix_rule(&["touch".to_string()], Decision::Allow)
        .expect("test prefix should be valid");
    let with_approved_prefix = permissions_state_with_default_messages(&exec_policy);
    let matching_legacy: WorldStateSnapshot = serde_json::from_value(json!({
        "permissions": WorldStateHash::from_fragment(&with_approved_prefix.descriptions[&None].instructions),
    }))
    .expect("legacy world-state snapshot should deserialize");
    let stale_legacy: WorldStateSnapshot = serde_json::from_value(json!({
        "permissions": WorldStateHash::from_fragment(&without_approved_prefix.descriptions[&None].instructions),
    }))
    .expect("legacy world-state snapshot should deserialize");
    let expected_permissions = with_approved_prefix.descriptions[&None]
        .instructions
        .render()
        .expect_text();
    let retained = ContextualUserFragment::into(
        with_approved_prefix.descriptions[&None]
            .instructions
            .clone(),
    );
    let mut world_state = WorldState::default();
    world_state.add_section(with_approved_prefix);

    assert!(
        world_state
            .render_history_fragment_diff(Some(&matching_legacy), std::slice::from_ref(&retained))
            .1
            .is_empty()
    );
    assert_eq!(
        world_state
            .render_history_fragment_diff(Some(&stale_legacy), &[retained])
            .1
            .into_iter()
            .map(|fragment| fragment.render().expect_text())
            .collect::<Vec<_>>(),
        vec![expected_permissions]
    );
}

#[test]
fn removing_an_approved_prefix_renders_full_permissions() {
    use PreviousSectionState::Known;

    let mut exec_policy = Policy::empty();
    exec_policy
        .add_prefix_rule(&["touch".to_string()], Decision::Allow)
        .expect("test prefix should be valid");
    let with_approved_prefix = permissions_state_with_default_messages(&exec_policy);
    let without_approved_prefix = permissions_state_with_default_messages(&Policy::empty());

    let rendered = without_approved_prefix
        .render_fragment_diff(Known(
            &with_approved_prefix
                .render_fragment_diff(PreviousSectionState::Absent)
                .0
                .unwrap(),
        ))
        .1
        .expect("removing a prefix should refresh permissions")
        .render()
        .expect_text();

    assert_eq!(
        rendered,
        without_approved_prefix.descriptions[&None]
            .instructions
            .render()
            .expect_text()
    );
}

#[test]
fn persisted_permissions_are_detected_inside_bundled_developer_messages() {
    let state = permissions_state(PermissionProfile::read_only(), AskForApproval::OnRequest);
    let retained = ContextualUserFragment::into(state.descriptions[&None].instructions.clone());
    let mut world_state = super::super::WorldState::default();
    world_state.add_section(state);
    let snapshot = world_state.render_full().0;
    let mut bundled_retained = retained.clone();
    let ResponseItem::Message { content, .. } = &mut bundled_retained else {
        panic!("permissions should render as a message");
    };
    content.insert(
        0,
        ContentItem::InputText {
            text: "Other developer instructions.".to_string(),
        },
    );

    assert_eq!(
        world_state
            .render_history_fragment_diff(/*previous*/ None, std::slice::from_ref(&retained))
            .1
            .len(),
        1,
    );
    assert_eq!(
        world_state
            .render_history_fragment_diff(Some(&snapshot), &[])
            .1
            .len(),
        1,
    );
    assert!(
        world_state
            .render_history_fragment_diff(Some(&snapshot), &[bundled_retained])
            .1
            .is_empty()
    );
}

fn permissions_state(
    permission_profile: PermissionProfile,
    approval_policy: AskForApproval,
) -> PermissionsState {
    let approval_messages = ApprovalMessages {
        on_request: Some("Ask for approval.".into()),
        on_request_auto_review: None,
        never: None,
        unless_trusted: None,
        granular: None,
        ..Default::default()
    };
    let permission_messages = PermissionMessages {
        danger_full_access: Some("Full access.".into()),
        workspace_write: Some("Workspace write.".into()),
        read_only: Some("Read only.".into()),
        approved_prefixes: None,
        ..PermissionMessages::default()
    };
    let mut model = model_info_from_slug("test-model");
    model.model_messages = Some(ModelMessages {
        approvals: Some(approval_messages),
        permissions: Some(permission_messages),
        ..Default::default()
    });
    let model_messages = ResolvedModelMessages::from_model(&model);
    let approval_context = ApprovalPromptContext::new(ApprovalsReviewer::User, model_messages);
    let description = PermissionDescription::new(
        &permission_profile,
        approval_policy,
        approval_context,
        &Policy::empty(),
        Path::new("/workspace"),
        /*paths*/ None,
        /*exec_permission_approvals_enabled*/ false,
        /*request_permissions_tool_enabled*/ false,
    );
    PermissionsState::new(
        BTreeMap::from([(None, description)]),
        &Policy::empty(),
        approval_context,
        /*per_environment*/ false,
    )
}

fn permissions_state_with_default_messages(exec_policy: &Policy) -> PermissionsState {
    let model_messages = ResolvedModelMessages::bundled();
    let approval_context = ApprovalPromptContext::new(ApprovalsReviewer::User, model_messages);
    let description = PermissionDescription::new(
        &PermissionProfile::read_only(),
        AskForApproval::OnRequest,
        approval_context,
        exec_policy,
        Path::new("/workspace"),
        /*paths*/ None,
        /*exec_permission_approvals_enabled*/ false,
        /*request_permissions_tool_enabled*/ false,
    );
    PermissionsState::new(
        BTreeMap::from([(None, description)]),
        exec_policy,
        approval_context,
        /*per_environment*/ false,
    )
}
