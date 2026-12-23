use super::*;
use codex_apply_patch::MaybeApplyPatchVerified;
use codex_exec_server::LOCAL_FS;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSandboxPolicyContext;
use codex_protocol::protocol::FileChange;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::PathBufExt;
use core_test_support::PathExt;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::sync::Mutex;

fn local_context(cwd: &PathUri) -> FileSystemSandboxPolicyContext<'_> {
    FileSystemSandboxPolicyContext {
        cwd,
        workspace_roots: std::slice::from_ref(cwd),
        user_home_dir: None,
        temporary_directories: None,
    }
}

use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::tools::context::ToolInvocation;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::turn_diff_tracker::TurnDiffTracker;

fn sample_patch() -> &'static str {
    r#"*** Begin Patch
*** Add File: hello.txt
+hello
*** End Patch"#
}

async fn invocation_for_payload(payload: ToolPayload) -> ToolInvocation {
    let (session, turn) = make_session_and_context().await;
    let turn = Arc::new(turn);
    ToolInvocation {
        session: session.into(),
        step_context: StepContext::for_test(Arc::clone(&turn)),
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        tracker: Arc::new(Mutex::new(TurnDiffTracker::new())),
        call_id: "call-apply-patch".into(),
        tool_name: codex_tools::ToolName::plain("apply_patch"),
        source: crate::tools::context::ToolCallSource::Direct,
        payload,
        native_call: None,
        environments: Default::default(),
    }
}

#[tokio::test]
async fn patch_and_hook_use_the_issuing_steps_environment_name() -> anyhow::Result<()> {
    let mut call = invocation_for_payload(ToolPayload::Custom {
        input: sample_patch().to_string(),
    })
    .await;
    let step = Arc::make_mut(&mut call.step_context);
    let mapping = &call.session.services.model_id_mapping;
    let first = step.environments.environment_ids(mapping).await?.remove(0);
    let name = first.model().to_string();
    let registered = first.registered().to_string();

    // Another executor is registered under the name the model saw for the first.
    let mut other = step.environments.resolve_env(/*target*/ None)?.clone();
    other.selection.environment_id.clone_from(&name);
    step.environments.push_ready(other);
    let pairs = step.environments.environment_ids(mapping).await?;
    step.environment_names = codex_environment_id::EnvironmentNames::Assigned(pairs.into());
    let other_name = step.environment_names.display(&name).unwrap();
    assert!(matches!(
        step.resolve_env(Some(&registered)),
        Err(ResolveEnvError::NotSelected(_))
    ));

    let patch = |id: &str| {
        sample_patch().replace(
            "*** Begin Patch\n",
            &format!("*** Begin Patch\n*** Environment ID: {id}\n"),
        )
    };
    let handler = ApplyPatchHandler::default();
    call.payload = ToolPayload::Custom {
        input: patch(&name),
    };
    call.environments = handler.environments_for_input(&call)?;
    assert_eq!(call.environments.single_id(), Some(registered.as_str()));
    let rewrite = |id: &str| handler.with_updated_hook_input(&call, json!({"command": patch(id)}));
    assert!(rewrite(&name).is_ok());
    assert!(rewrite(&other_name).is_err());
    assert!(rewrite(&registered).is_err());

    let environment = selected_executor(&call.environments, &call.step_context)?;
    let mut tool_ctx = ToolCtx {
        session: call.session,
        step_context: Arc::clone(&call.step_context),
        cancellation_token: call.cancellation_token,
        call_id: call.call_id.to_string(),
        tool_name: ToolName::plain("exec_command"),
    };
    let prepared = prepare_intercepted_patch(
        &["apply_patch".to_string(), patch(&name)],
        environment.cwd(),
        environment,
        &mut tool_ctx,
        PreToolUseContextPolicy::RecordedReview,
    )
    .await?
    .expect("intercepted patch");
    assert_eq!(
        prepared.request.turn_environment.selection.environment_id,
        registered
    );
    Ok(())
}

#[tokio::test]
async fn pre_tool_use_payload_uses_freeform_patch_input() {
    let patch = sample_patch();
    let payload = ToolPayload::Custom {
        input: patch.to_string(),
    };
    let invocation = invocation_for_payload(payload).await;
    let handler = ApplyPatchHandler::default();

    assert_eq!(
        handler.pre_tool_use_payload(&invocation),
        Some(PreToolUsePayload {
            tool_name: HookToolName::apply_patch(),
            tool_input: json!({ "command": patch }),
        })
    );
}

#[tokio::test]
async fn post_tool_use_payload_uses_patch_input_and_tool_output() {
    let patch = sample_patch();
    let payload = ToolPayload::Custom {
        input: patch.to_string(),
    };
    let invocation = invocation_for_payload(payload).await;
    let output = ApplyPatchToolOutput::from_text("Success. Updated files.".to_string());
    let handler = ApplyPatchHandler::default();

    assert_eq!(
        handler.post_tool_use_payload(&invocation, &output),
        Some(PostToolUsePayload {
            tool_cwd: None,
            tool_name: HookToolName::apply_patch(),
            tool_use_id: "call-apply-patch".to_string(),
            parent_tool_use_id: None,
            tool_input: json!({ "command": patch }),
            tool_response: json!("Success. Updated files."),
        })
    );
}

#[tokio::test]
async fn diff_consumer_streams_apply_patch_changes() {
    let (_session, turn) = make_session_and_context().await;
    let step = StepContext::for_test(Arc::new(turn));
    let mut consumer = ApplyPatchArgumentDiffConsumer::default();
    assert!(
        consumer
            .push_delta(&step, "call-1".to_string(), "*** Begin Patch\n")
            .is_none()
    );

    let event = consumer
        .push_delta(
            &step,
            "call-1".to_string(),
            "*** Add File: hello.txt\n+hello",
        )
        .expect("progress event");
    assert_eq!(
        (event.call_id, event.changes),
        (
            "call-1".to_string(),
            HashMap::from([(
                "hello.txt".to_owned(),
                FileChange::Add {
                    content: String::new(),
                },
            )]),
        )
    );

    assert!(
        consumer
            .push_delta(&step, "call-1".to_string(), "\n+world")
            .is_none()
    );
    assert!(
        consumer
            .push_delta(&step, "call-1".to_string(), "\n*** End Patch")
            .is_none()
    );

    let event = consumer
        .finish_update_on_complete()
        .expect("finish parser")
        .expect("progress event");
    assert_eq!(
        (event.call_id, event.changes),
        (
            "call-1".to_string(),
            HashMap::from([(
                "hello.txt".to_owned(),
                FileChange::Add {
                    content: "hello\nworld\n".to_string(),
                },
            )]),
        )
    );
}

#[tokio::test]
async fn diff_consumer_streams_apply_patch_changes_with_environment_header() {
    let (_session, turn) = make_session_and_context().await;
    let step = StepContext::for_test(Arc::new(turn));
    let mut consumer = ApplyPatchArgumentDiffConsumer::default();
    assert!(
        consumer
            .push_delta(
                &step,
                "call-1".to_string(),
                "*** Begin Patch\n*** Environment ID: remote\n",
            )
            .is_none()
    );

    let event = consumer
        .push_delta(
            &step,
            "call-1".to_string(),
            "*** Add File: hello.txt\n+hello",
        )
        .expect("progress event");
    // The header named an unselected environment. Do not use the local cwd.
    assert_eq!(event.environment_cwd, None);
    assert_eq!(
        event.changes,
        HashMap::from([(
            "hello.txt".to_owned(),
            FileChange::Add {
                content: String::new(),
            },
        )])
    );
}

#[tokio::test]
async fn diff_consumer_sends_next_update_after_buffer_interval() {
    let (_session, turn) = make_session_and_context().await;
    let step = StepContext::for_test(Arc::new(turn));
    let mut consumer = ApplyPatchArgumentDiffConsumer::default();
    consumer.push_delta(&step, "call-1".to_string(), "*** Begin Patch\n");
    let first = consumer
        .push_delta(
            &step,
            "call-1".to_string(),
            "*** Add File: hello.txt\n+hello",
        )
        .expect("first progress event");
    assert_eq!(
        first.changes,
        HashMap::from([(
            "hello.txt".to_owned(),
            FileChange::Add {
                content: String::new(),
            },
        )])
    );

    consumer.last_sent_at =
        Some(std::time::Instant::now() - APPLY_PATCH_ARGUMENT_DIFF_BUFFER_INTERVAL);
    let second = consumer
        .push_delta(&step, "call-1".to_string(), "\n+world")
        .expect("second progress event");
    assert_eq!(
        second.changes,
        HashMap::from([(
            "hello.txt".to_owned(),
            FileChange::Add {
                content: "hello\n".to_string(),
            },
        )])
    );
}

#[tokio::test]
async fn approval_keys_include_move_destination() {
    let tmp = TempDir::new().expect("tmp");
    let cwd_path = tmp.path();
    let cwd = cwd_path.abs();
    std::fs::create_dir_all(cwd_path.join("old")).expect("create old dir");
    std::fs::create_dir_all(cwd_path.join("renamed/dir")).expect("create dest dir");
    std::fs::write(cwd_path.join("old/name.txt"), "old content\n").expect("write old file");
    let patch = r#"*** Begin Patch
*** Update File: old/name.txt
*** Move to: renamed/dir/name.txt
@@
-old content
+new content
*** End Patch"#;
    let argv = vec!["apply_patch".to_string(), patch.to_string()];
    // TODO(anp): Keep apply_patch handler test cwd values as PathUri.
    let cwd = PathUri::from_abs_path(&cwd);
    let action = match codex_apply_patch::maybe_parse_apply_patch_verified(
        &argv,
        &cwd,
        LOCAL_FS.as_ref(),
        /*sandbox*/ None,
    )
    .await
    {
        MaybeApplyPatchVerified::Body(action) => action,
        other => panic!("expected patch body, got: {other:?}"),
    };

    let keys = file_paths_for_action(&action);
    assert_eq!(keys.len(), 2);
}

#[test]
fn write_permissions_for_paths_skip_dirs_already_writable_under_workspace_root() {
    let tmp = TempDir::new().expect("tmp");
    let cwd_path = tmp.path();
    let cwd = cwd_path.abs();
    let nested = cwd_path.join("nested");
    std::fs::create_dir_all(&nested).expect("create nested dir");
    let file_path = AbsolutePathBuf::try_from(nested.join("file.txt"))
        .expect("nested file path should be absolute");
    let sandbox_policy = FileSystemSandboxPolicy::workspace_write(
        &[],
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ false,
    );

    let permissions = write_permissions_for_paths(
        &[file_path.into()],
        &PatchSandboxRoute::Platform(WindowsSandboxLevel::Disabled)
            .prepare_matching(&sandbox_policy, &local_context(&cwd.into()))
            .expect("prepare patch matching"),
    )
    .expect("derive write permissions");

    assert_eq!(permissions, None);
}

#[test]
fn write_permissions_for_paths_keep_dirs_outside_workspace_root() {
    let tmp = TempDir::new().expect("tmp");
    let cwd = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&cwd).expect("create cwd");
    std::fs::create_dir_all(&outside).expect("create outside dir");
    let file_path = AbsolutePathBuf::try_from(outside.join("file.txt"))
        .expect("outside file path should be absolute");
    let cwd_abs = cwd.abs();
    let sandbox_policy = FileSystemSandboxPolicy::workspace_write(
        &[],
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );

    let permissions = write_permissions_for_paths(
        &[file_path.into()],
        &PatchSandboxRoute::Platform(WindowsSandboxLevel::Disabled)
            .prepare_matching(&sandbox_policy, &local_context(&cwd_abs.into()))
            .expect("prepare patch matching"),
    )
    .expect("derive write permissions");
    let expected_outside = outside.abs();

    assert_eq!(
        permissions
            .and_then(|profile| profile.file_system)
            .and_then(|fs| fs.legacy_read_write_roots())
            .and_then(|roots| roots.write),
        Some(vec![expected_outside])
    );
}

#[test]
fn write_permissions_for_paths_do_not_widen_workspace_root_target() {
    let tmp = TempDir::new().expect("tmp");
    let cwd = tmp.path().join("workspace").abs();
    std::fs::create_dir_all(&cwd).expect("create workspace");
    let sandbox_policy = FileSystemSandboxPolicy::workspace_write(
        &[],
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    let permissions = write_permissions_for_paths(
        &[cwd.clone().into()],
        &PatchSandboxRoute::Platform(WindowsSandboxLevel::Disabled)
            .prepare_matching(&sandbox_policy, &local_context(&cwd.into()))
            .expect("prepare patch matching"),
    )
    .expect("derive write permissions");

    assert_eq!(permissions, None);
}

#[test]
fn write_permissions_for_paths_do_not_regrant_an_already_writable_parent() {
    let tmp = TempDir::new().expect("tmp");
    let cwd = tmp.path().abs();
    let file_path = cwd.join("protected.txt");
    let sandbox_policy = FileSystemSandboxPolicy::restricted(vec![
        FileSystemSandboxEntry::new(cwd.clone().into(), FileSystemAccessMode::Write),
        FileSystemSandboxEntry::new(file_path.clone().into(), FileSystemAccessMode::Read),
    ]);

    let permissions = write_permissions_for_paths(
        &[file_path.into()],
        &PatchSandboxRoute::Platform(WindowsSandboxLevel::Disabled)
            .prepare_matching(&sandbox_policy, &local_context(&cwd.into()))
            .expect("prepare patch matching"),
    )
    .expect("derive write permissions");

    assert_eq!(permissions, None);
}

#[test]
fn write_permissions_for_windows_paths_uses_executor_uris() {
    let cwd = PathUri::parse("file:///C:/workspace").expect("Windows cwd");
    let context = local_context(&cwd);
    let policy = FileSystemSandboxPolicy::workspace_write(
        &[],
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    let outside = PathUri::parse("file:///C:/outside/out.txt").expect("outside");

    assert_eq!(
        write_permissions_for_paths(
            &[outside],
            &PatchSandboxRoute::ExecutorManaged
                .prepare_matching(&policy, &context)
                .expect("prepare patch matching"),
        )
        .expect("derive write permissions")
        .and_then(|profile| profile.file_system)
        .map(|permissions| permissions.entries),
        Some(vec![FileSystemSandboxEntry::new(
            PathUri::parse("file:///C:/outside")
                .expect("outside parent")
                .into(),
            FileSystemAccessMode::Write,
        )]),
    );
}
