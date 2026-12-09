#![cfg(test)]

//! Shell patch interception keeps shell policy checks and the canonical patch hook lifecycle.

use super::*;
use codex_exec_server::CreateDirectoryOptions;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ToolCallOutcome;
use codex_extension_api::ToolFinishInput;
use codex_extension_api::ToolLifecycleContributor;
use codex_extension_api::ToolLifecycleFuture;
use codex_protocol::models::PermissionProfileSnapshot;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::TurnEnvironmentSelections;
use codex_utils_absolute_path::AbsolutePathBuf;
use core_test_support::assert_regex_match;
use core_test_support::exec_server::ExecServerProcess;
use core_test_support::test_codex::environment_config_for_selection;
use core_test_support::test_codex::local;
use pretty_assertions::assert_eq;
use std::collections::HashSet;
use std::sync::Mutex;
use test_case::test_case;

#[derive(Default)]
struct ToolFinishes(Mutex<Vec<(String, ToolCallOutcome)>>);

impl ToolLifecycleContributor for ToolFinishes {
    fn on_tool_finish<'a>(&'a self, input: ToolFinishInput<'a>) -> ToolLifecycleFuture<'a> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("tool finish lock")
                .push((input.call_id.to_string(), input.outcome));
        })
    }
}

#[test_case("allow"; "canonical_lifecycle")]
#[test_case("deny_bash"; "shell_policy_blocks")]
#[test_case("deny_patch"; "patch_policy_blocks")]
#[test_case("rewrite"; "rewrite_uses_effective_cwd")]
#[test_case("rewrite_forbidden_original"; "rewrite_precedes_original_permissions")]
#[test_case("rewrite_missing_original"; "rewrite_precedes_original_file_verification")]
#[test_case("rewrite_forbidden_target"; "rewritten_patch_requires_permissions")]
#[test_case("invalid_rewrite"; "invalid_rewrite_does_not_execute")]
#[test_case("environment_rewrite"; "rewrite_cannot_change_environment")]
#[test_case("post_block"; "post_hook_feedback_reaches_model")]
#[test_case("invalid_patch"; "failed_verification_has_no_post")]
#[test_case("deny_relative_glob"; "verification_retains_environment_policy_cwd")]
#[test_case("rewrite_denied_add"; "rewritten_add_retains_environment_policy_cwd")]
#[tokio::test]
async fn intercepted_patch_hooks(mode: &'static str) -> Result<()> {
    if mode == "rewrite_forbidden_original" {
        skip_if_wine_exec!(
            Ok(()),
            "Wine does not emulate Windows restricted-token and ACL sandbox semantics"
        );
    }
    let uses_relative_glob = matches!(mode, "deny_relative_glob" | "rewrite_denied_add");
    if uses_relative_glob {
        core_test_support::skip_if_target_windows!(
            Ok(()),
            "the default Windows restricted-token test backend cannot enforce denied reads"
        );
    }
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let call_id = "intercepted-patch";
    let patch = match mode {
        "invalid_patch" | "rewrite_missing_original" => {
            "*** Begin Patch\n*** Update File: missing.txt\n@@\n-before\n+after\n*** End Patch"
        }
        "rewrite_forbidden_original" => {
            "*** Begin Patch\n*** Add File: ../../forbidden.txt\n+forbidden\n*** End Patch"
        }
        "deny_relative_glob" => {
            "*** Begin Patch\n*** Update File: ../../hidden/protected.env\n@@\n-before\n+after\n*** End Patch"
        }
        _ => "*** Begin Patch\n*** Add File: original.txt\n+original\n*** End Patch",
    };
    let rewritten_patch = match mode {
        "rewrite_forbidden_target" => {
            "*** Begin Patch\n*** Add File: ../../forbidden.txt\n+forbidden\n*** End Patch"
        }
        "rewrite_denied_add" => {
            "*** Begin Patch\n*** Add File: ../../hidden/protected.env\n+after\n*** End Patch"
        }
        _ => "*** Begin Patch\n*** Add File: rewritten.txt\n+rewritten\n*** End Patch",
    };
    let rewritten = matches!(
        mode,
        "rewrite" | "rewrite_forbidden_original" | "rewrite_missing_original"
    );
    let command = format!("cd inner && apply_patch <<'PATCH'\n{patch}\nPATCH");
    let args = json!({
        "cmd": command, "workdir": "outer", "login": false,
        "environment_id": super::super::rmcp_client::remote_aware_environment_id(),
    });
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "exec_command", &args.to_string()),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let finishes = Arc::new(ToolFinishes::default());
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.tool_lifecycle_contributor(finishes.clone());
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_pre_build_hook(move |home| {
            let script_path = home.join("intercepted_patch_hook.py");
            let log_path = home.join("intercepted_patch_hook.jsonl");
            let script = format!(
                r#"import json
from pathlib import Path
import sys

payload = json.load(sys.stdin)
with Path({log_path}).open("a", encoding="utf-8") as log:
    log.write(json.dumps(payload) + "\n")
mode = {mode}
event = payload["hook_event_name"]
name = payload["tool_name"]
if event == "PreToolUse":
    if (mode == "deny_bash" and name == "Bash") or (mode == "deny_patch" and name == "apply_patch"):
        print(json.dumps({{"hookSpecificOutput": {{"hookEventName": event, "permissionDecision": "deny", "permissionDecisionReason": "denied by " + name}}}}))
    elif name == "apply_patch" and (mode.startswith("rewrite") or mode in ("invalid_rewrite", "environment_rewrite")):
        patch = {rewritten_patch}
        if mode == "invalid_rewrite":
            patch = "not a patch"
        elif mode == "environment_rewrite":
            patch = patch.replace("*** Begin Patch", "*** Begin Patch\n*** Environment ID: another-environment")
        print(json.dumps({{"hookSpecificOutput": {{"hookEventName": event, "permissionDecision": "allow", "updatedInput": {{"command": patch}}}}}}))
elif event == "PostToolUse":
    if mode == "post_block":
        print(json.dumps({{"decision": "block", "reason": "review the intercepted patch"}}))
    else:
        print(json.dumps({{"hookSpecificOutput": {{"hookEventName": event, "additionalContext": "intercepted patch reviewed"}}}}))
"#,
                log_path = serde_json::to_string(&log_path).expect("serialize hook log path"),
                mode = serde_json::to_string(mode).expect("serialize hook mode"),
                rewritten_patch = serde_json::to_string(rewritten_patch)
                    .expect("serialize rewritten patch"),
            );
            fs::write(&script_path, script).expect("write intercepted patch hook");
            let python = if cfg!(windows) { "python" } else { "python3" };
            let hooks = json!([{
                "includeWorkspaceRoots": true,
                "type": "command", "command": format!("{python} \"{}\"", script_path.display()),
            }]);
            let pre = json!({
                "matcher": "Bash|Write",
                "hooks": hooks,
            });
            let post = json!({
                "matcher": "Edit",
                "hooks": hooks,
            });
            fs::write(
                home.join("hooks.json"),
                json!({"hooks": {"PreToolUse": [pre], "PostToolUse": [post]}}).to_string(),
            )
            .expect("write intercepted patch hooks config");
        })
        .with_config(trust_discovered_hooks)
        .build_with_remote_and_local_env(&server)
        .await?;
    // Hooks need a host-local executor and cwd even when the patch executor is remote.
    let local_hook_directory = TempDir::new()?;
    let mut selection = test.executor_environment().selection().clone();
    let root = selection.cwd.clone();
    let outer = root.join("outer")?;
    let inner = outer.join("inner")?;
    if matches!(
        mode,
        "rewrite_forbidden_original" | "rewrite_forbidden_target"
    ) {
        let mut config = environment_config_for_selection(&test.config, &selection);
        config.workspace_roots = vec![inner.clone()];
        config.permission_profile =
            PermissionProfileSnapshot::legacy(restrictive_workspace_write_profile());
        selection.config = EnvironmentConfigState::Ready(config);
    }
    if uses_relative_glob {
        let mut config = environment_config_for_selection(&test.config, &selection);
        let mut file_system = restrictive_workspace_write_profile().file_system_sandbox_policy();
        file_system.entries.push(FileSystemSandboxEntry::new(
            FileSystemPath::GlobPattern {
                pattern: "hidden/*.env".to_string(),
            },
            FileSystemAccessMode::Deny,
        ));
        config.permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::from_runtime_permissions(
                &file_system,
                NetworkSandboxPolicy::Restricted,
            ));
        selection.config = EnvironmentConfigState::Ready(config);
        let hidden = root.join("hidden")?;
        test.fs()
            .create_directory(
                &hidden,
                CreateDirectoryOptions {
                    recursive: true,
                    follow_symlinks: true,
                },
                /*sandbox*/ None,
            )
            .await?;
        test.fs()
            .write_file(
                &hidden.join("protected.env")?,
                b"before\n".to_vec(),
                Default::default(),
                /*sandbox*/ None,
            )
            .await?;
    }
    if mode == "allow" {
        selection.workspace_roots = vec![inner.clone()];
    }
    let mut environments = vec![selection];
    if test.executor_environment().environment().is_remote() {
        environments.push(local(AbsolutePathBuf::try_from(
            local_hook_directory.path(),
        )?));
    }
    test.fs()
        .create_directory(
            &inner,
            CreateDirectoryOptions {
                recursive: true,
                follow_symlinks: true,
            },
            /*sandbox*/ None,
        )
        .await?;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, test.config.cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "apply the patch through the command tool".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(
                    TurnEnvironmentSelections::new(test.config.cwd.clone(), environments)
                        .into_requests(),
                ),
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            }),
        )
        .await?;
    let mut started = Vec::new();
    let mut completed = Vec::new();
    wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::HookStarted(event)
                if matches!(
                    event.run.event_name,
                    HookEventName::PreToolUse | HookEventName::PostToolUse
                ) =>
            {
                started.push(event.run.id.clone());
            }
            EventMsg::HookCompleted(event)
                if matches!(
                    event.run.event_name,
                    HookEventName::PreToolUse | HookEventName::PostToolUse
                ) =>
            {
                completed.push(event.run.id.clone());
            }
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(started, completed);
    assert_eq!(started.len(), started.iter().collect::<HashSet<_>>().len());

    let inputs =
        read_hook_inputs_from_log(&test.codex_home_path().join("intercepted_patch_hook.jsonl"))?;
    let actual = inputs
        .iter()
        .map(|input| {
            json!({
                "event": input["hook_event_name"],
                "tool": input["tool_name"],
                "id": input["tool_use_id"],
                "parent_id": input["parent_tool_use_id"],
                "command": input["tool_input"]["command"],
            })
        })
        .collect::<Vec<_>>();
    let mut expected = vec![json!({
        "event": "PreToolUse", "tool": "Bash", "id": call_id, "parent_id": null, "command": command,
    })];
    let patch_hook_id = if mode == "deny_bash" {
        None
    } else {
        let id = inputs[1]["tool_use_id"].as_str().context("patch hook id")?;
        assert!(!id.is_empty());
        assert_ne!(id, call_id);
        Some(id)
    };
    if mode != "deny_bash" {
        expected.push(json!({
            "event": "PreToolUse", "tool": "apply_patch", "id": patch_hook_id,
            "parent_id": call_id, "command": patch,
        }));
    }
    let applied = matches!(mode, "allow" | "post_block") || rewritten;
    if applied {
        assert_eq!(
            *finishes.0.lock().expect("tool finish lock"),
            vec![(
                call_id.to_string(),
                ToolCallOutcome::Completed { success: true },
            )],
        );
        expected.push(json!({
            "event": "PostToolUse", "tool": "apply_patch", "id": patch_hook_id,
            "parent_id": call_id,
            "command": if rewritten { rewritten_patch } else { patch },
        }));
        let tool_response = inputs.last().context("PostToolUse input")?["tool_response"]
            .as_str()
            .context("patch tool_response")?;
        let filename = if rewritten {
            "rewritten.txt"
        } else {
            "original.txt"
        };
        assert_regex_match(
            &format!(
                r"\AExit code: 0\nWall time: [0-9.]+ seconds\nOutput:\nSuccess\. Updated the following files:\nA {}\n\z",
                regex_lite::escape(filename),
            ),
            tool_response,
        );
    } else if matches!(mode, "deny_bash" | "deny_patch") {
        assert_eq!(
            *finishes.0.lock().expect("tool finish lock"),
            vec![(call_id.to_string(), ToolCallOutcome::Blocked)],
        );
    } else if matches!(mode, "invalid_rewrite" | "environment_rewrite") {
        assert_eq!(
            *finishes.0.lock().expect("tool finish lock"),
            vec![(
                call_id.to_string(),
                ToolCallOutcome::Failed {
                    handler_executed: false,
                },
            )],
        );
    }
    assert_eq!(actual, expected);
    assert_eq!(started.len(), expected.len());
    assert_eq!(inputs[0].get("workspace_cwd"), None);
    let remote = test.executor_environment().environment().is_remote();
    for input in &inputs {
        let marker = (remote || input["tool_name"] == "apply_patch").then_some(json!(remote));
        assert_eq!(input.get("tool_target_is_remote"), marker.as_ref());
    }
    if !remote {
        if uses_relative_glob {
            for input in &inputs {
                assert_eq!(input["workspace_roots"], json!([]));
            }
        }
        if mode == "allow" {
            for input in &inputs {
                assert_eq!(
                    input["workspace_roots"],
                    json!([inner.inferred_native_path_string()])
                );
            }
        }
        assert_eq!(inputs[0]["cwd"], outer.inferred_native_path_string());
        for input in &inputs[1..] {
            assert_eq!(input["cwd"], inner.inferred_native_path_string());
            assert_eq!(input["workspace_cwd"], root.inferred_native_path_string());
        }
    } else {
        for input in &inputs {
            assert_eq!(
                input["cwd"],
                local_hook_directory.path().to_string_lossy().as_ref(),
            );
        }
        for input in &inputs[1..] {
            assert_eq!(input["workspace_cwd"], input["cwd"]);
        }
    }
    let mut expected_files = vec![
        (
            "original.txt",
            matches!(mode, "allow" | "post_block").then_some("original\n"),
        ),
        ("rewritten.txt", rewritten.then_some("rewritten\n")),
        ("../../forbidden.txt", None),
    ];
    if uses_relative_glob {
        expected_files.push(("../../hidden/protected.env", Some("before\n")));
    }
    for (name, expected) in expected_files {
        let content = test
            .fs()
            .read_file_text(
                &inner.join(name)?,
                Default::default(),
                /*sandbox*/ None,
            )
            .await;
        match expected {
            Some(expected) => assert_eq!(content?, expected),
            None => assert_eq!(
                content
                    .expect_err("patch should not create the file")
                    .kind(),
                std::io::ErrorKind::NotFound,
            ),
        }
    }
    let requests = responses.requests();
    let output = requests[1]
        .function_call_output_text(call_id)
        .context("command output")?;
    match mode {
        "deny_bash" => assert!(output.contains("denied by Bash"), "{output}"),
        "deny_patch" => assert!(output.contains("denied by apply_patch"), "{output}"),
        "rewrite_denied_add" => assert!(output.contains("Failed to write file"), "{output}"),
        "invalid_rewrite" | "invalid_patch" | "deny_relative_glob" => {
            assert!(
                output.contains("apply_patch verification failed"),
                "{output}"
            );
            if mode == "deny_relative_glob" {
                assert!(output.contains("Failed to read"), "{output}");
            }
        }
        "environment_rewrite" => assert!(
            output.contains("PreToolUse hook cannot change the tool environment"),
            "{output}"
        ),
        "rewrite_forbidden_target" => {
            assert!(output.contains("patch rejected:"), "{output}");
            assert!(
                output.contains("writing outside of the project"),
                "{output}"
            );
        }
        "post_block" => {
            assert!(output.contains("review the intercepted patch"), "{output}");
            assert!(!output.contains("Success."), "{output}");
        }
        "allow" | "rewrite" | "rewrite_forbidden_original" | "rewrite_missing_original" => {
            assert!(output.contains("Success."), "{output}");
            assert!(
                requests[1]
                    .message_input_texts("developer")
                    .contains(&"intercepted patch reviewed".to_string()),
            );
        }
        _ => unreachable!("unknown test case"),
    }
    Ok(())
}

#[test_case("allow", "dev"; "conflicting_header_allow")]
#[test_case("echo", "dev"; "conflicting_header_identical_update")]
#[test_case("allow", "prod"; "matching_header_allow")]
#[test_case("echo", "prod"; "matching_header_identical_update")]
#[test_case("direct", "prod"; "direct_with_matching_header")]
#[tokio::test]
async fn intercepted_patch_header_matches_selected_environment(
    mode: &'static str,
    header: &'static str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let prod_executor = ExecServerProcess::start().await?;
    let dev_executor = ExecServerProcess::start().await?;
    let prod_root = TempDir::new()?;
    let dev_root = TempDir::new()?;
    for root in [&prod_root, &dev_root] {
        fs::write(root.path().join("original.txt"), "before\n")?;
    }
    let finishes = Arc::new(ToolFinishes::default());
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.tool_lifecycle_contributor(finishes.clone());
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_pre_build_hook(move |home| {
            let script_path = home.join("patch_environment_hook.py");
            let log_path = home.join("patch_environment_hook.jsonl");
            let script = format!(
                r#"import json
from pathlib import Path
import sys

payload = json.load(sys.stdin)
with Path({log_path}).open("a", encoding="utf-8") as log:
    log.write(json.dumps(payload) + "\n")
output = {{"hookEventName": "PreToolUse", "permissionDecision": "allow"}}
if {mode} == "echo":
    output["updatedInput"] = payload["tool_input"]
print(json.dumps({{"hookSpecificOutput": output}}))
"#,
                log_path = serde_json::to_string(&log_path).expect("serialize hook log path"),
                mode = serde_json::to_string(mode).expect("serialize hook mode"),
            );
            fs::write(&script_path, script).expect("write environment hook");
            fs::write(&log_path, "").expect("initialize environment hook log");
            let python = if cfg!(windows) { "python" } else { "python3" };
            fs::write(
                home.join("hooks.json"),
                json!({"hooks": {"PreToolUse": [{
                    "matcher": "^apply_patch$",
                    "hooks": [{
                        "type": "command",
                        "command": format!("{python} \"{}\"", script_path.display()),
                    }],
                }]}})
                .to_string(),
            )
            .expect("write environment hook configuration");
        })
        .with_config(trust_discovered_hooks)
        .build(&server)
        .await?;
    let manager = test.thread_manager.environment_manager();
    let mut environments = Vec::new();
    for (id, executor, root) in [
        ("prod", &prod_executor, &prod_root),
        ("dev", &dev_executor, &dev_root),
    ] {
        manager.upsert_environment(
            id.to_string(),
            executor.websocket_url.clone(),
            /*connect_timeout*/ None,
        )?;
        manager
            .get_environment(id)
            .context("registered environment")?
            .wait_until_ready()
            .await?;
        let mut selection = local(AbsolutePathBuf::try_from(root.path())?);
        selection.environment_id = id.to_string();
        let mut config = environment_config_for_selection(&test.config, &selection);
        config.permission_profile = PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
        config.allow_login_shell = false;
        let log = selection
            .cwd
            .join("owner.jsonl")?
            .inferred_native_path_string();
        config.environment_hooks = serde_json::from_value(owner_patch_hooks(&log))?;
        selection.config = EnvironmentConfigState::Ready(config);
        environments.push(selection);
    }
    environments.push(local(test.config.cwd.clone()));
    let call_id = "selected-environment-patch";
    let patch = format!(
        "*** Begin Patch\n*** Environment ID: {header}\n*** Update File: original.txt\n@@\n-before\n+after\n*** End Patch"
    );
    let args = json!({
        "cmd": format!("apply_patch <<'PATCH'\n{patch}\nPATCH"),
        "environment_id": "prod",
        "login": false,
    });
    let call = if mode == "direct" {
        core_test_support::responses::ev_custom_tool_call(call_id, "apply_patch", &patch)
    } else {
        ev_function_call(call_id, "exec_command", &args.to_string())
    };
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                call,
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    test.submit_turn_with_environments("apply the patch in prod", Some(environments))
        .await?;
    let inputs =
        read_hook_inputs_from_log(&test.codex_home_path().join("patch_environment_hook.jsonl"))?;
    let requests = responses.requests();
    let output = if mode == "direct" {
        requests[1]
            .custom_tool_call_output_content_and_success(call_id)
            .and_then(|(output, _)| output)
    } else {
        requests[1].function_call_output_text(call_id)
    }
    .context("patch output")?;
    let owner_log = prod_root.path().join("owner.jsonl");
    assert!(!dev_root.path().join("owner.jsonl").exists());
    let outcome = if header == "prod" {
        assert!(output.contains("Success."), "{output}");
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0]["tool_input"], json!({"command": patch}));
        assert_eq!(inputs[0]["tool_target_is_remote"], true);
        let owner_inputs = read_hook_inputs_from_log(&owner_log)?;
        assert_eq!(owner_inputs.len(), 2);
        for (input, event) in owner_inputs.iter().zip(["PreToolUse", "PostToolUse"]) {
            assert_eq!(input["hook_event_name"], event);
            assert_eq!(input["tool_target_is_remote"], false);
            assert_eq!(input["tool_input"], json!({"command": patch}));
            assert_eq!(input["cwd"], json!(prod_root.path()));
        }
        ToolCallOutcome::Completed { success: true }
    } else {
        assert!(output.contains("environment"), "{output}");
        assert_eq!(inputs, Vec::<Value>::new());
        assert!(!owner_log.exists());
        ToolCallOutcome::Failed {
            handler_executed: false,
        }
    };
    assert_eq!(
        *finishes.0.lock().expect("tool finish lock"),
        vec![(call_id.to_string(), outcome)],
    );
    assert_eq!(
        fs::read_to_string(prod_root.path().join("original.txt"))?,
        if header == "prod" {
            "after\n"
        } else {
            "before\n"
        },
    );
    assert_eq!(
        fs::read_to_string(dev_root.path().join("original.txt"))?,
        "before\n",
    );
    Ok(())
}

#[tokio::test]
async fn environment_owned_patch_hooks_keep_effective_cwd() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_config(|config| {
            config
                .features
                .enable(Feature::CodexHooks)
                .expect("enable hooks");
        })
        .build_with_auto_env(&server)
        .await?;
    let mut selection = test.executor_environment().selection().clone();
    let root = selection.cwd.clone();
    let selected = root.join("outer")?;
    let inner = selected.join("inner")?;
    test.fs()
        .create_directory(
            &inner,
            CreateDirectoryOptions {
                recursive: true,
                follow_symlinks: true,
            },
            /*sandbox*/ None,
        )
        .await?;
    let root_file = root.join("original.txt")?;
    test.fs()
        .write_file(
            &root_file,
            b"root sentinel\n".to_vec(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    let log_file = root.join("environment_patch_hook.jsonl")?;
    let mut config = environment_config_for_selection(&test.config, &selection);
    assert_ne!(selection.workspace_roots, vec![selected.clone()]);
    config.workspace_roots = vec![selected.clone()];
    config.allow_login_shell = false;
    config.permission_profile = PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
    config.environment_hooks =
        serde_json::from_value(owner_patch_hooks(&log_file.inferred_native_path_string()))?;
    selection.config = EnvironmentConfigState::Ready(config);
    let call_id = "environment-patch-cwd";
    let patch = "*** Begin Patch\n*** Add File: original.txt\n+inner edit\n*** End Patch";
    let command = format!("cd inner/../inner && apply_patch <<'PATCH'\n{patch}\nPATCH");
    let args = json!({"cmd": command, "workdir": "outer", "login": false});
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "exec_command", &args.to_string()),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-1", "done"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    test.submit_turn_with_environments("apply the nested patch", Some(vec![selection]))
        .await?;

    let requests = responses.requests();
    let output = requests[1]
        .function_call_output_text(call_id)
        .context("command output")?;
    assert!(output.contains("Success."), "{output}");
    for (path, expected) in [
        (root_file, "root sentinel\n"),
        (inner.join("original.txt")?, "inner edit\n"),
    ] {
        assert_eq!(
            test.fs()
                .read_file_text(&path, Default::default(), /*sandbox*/ None)
                .await
                .with_context(|| format!("read patch target {path}"))?,
            expected,
        );
    }
    let inputs = test
        .fs()
        .read_file_text(&log_file, Default::default(), /*sandbox*/ None)
        .await
        .context("read environment-owned hook log")?;
    let inputs = inputs
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let patch_hook_id = inputs[0]["tool_use_id"].as_str().context("patch hook id")?;
    assert!(!patch_hook_id.is_empty());
    assert_ne!(patch_hook_id, call_id);
    assert_eq!(
        inputs
            .iter()
            .map(|input| json!({
                "event": input["hook_event_name"],
                "tool": input["tool_name"],
                "id": input["tool_use_id"],
                "parent_id": input["parent_tool_use_id"],
                "tool_target_is_remote": input["tool_target_is_remote"],
                "workspace_cwd": input["workspace_cwd"],
                "workspace_roots": input["workspace_roots"],
                "cwd": input["cwd"],
                "input": input["tool_input"],
                "transcript_path": input["transcript_path"],
            }))
            .collect::<Vec<_>>(),
        ["PreToolUse", "PostToolUse"]
            .map(|event| json!({
                "event": event,
                "tool": "apply_patch",
                "id": patch_hook_id,
                "parent_id": call_id,
                "tool_target_is_remote": false,
                "workspace_cwd": root.inferred_native_path_string(),
                "workspace_roots": [selected.inferred_native_path_string()],
                "cwd": inner.inferred_native_path_string(),
                "input": {"command": patch},
                "transcript_path": null,
            }))
            .to_vec(),
    );
    Ok(())
}

fn owner_patch_hooks(log_path: &str) -> Value {
    let unix_path = log_path.replace('\'', "'\\''");
    let windows_path = log_path.replace('\'', "''");
    let group = json!({
        "matcher": "^apply_patch$",
        "hooks": [{
            "includeWorkspaceRoots": true,
            "type": "command",
            "command": format!("{{ cat; printf '\\n'; }} >> '{unix_path}'"),
            "command_windows": format!("ForEach-Object {{ Add-Content -LiteralPath '{windows_path}' -Value $_ }}"),
        }],
    });
    json!({"PreToolUse": [group], "PostToolUse": [group]})
}
