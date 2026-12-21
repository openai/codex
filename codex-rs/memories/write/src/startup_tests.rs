use crate::extensions::seed_extension_instructions;
use crate::memory_root;
use crate::phase1;
use crate::phase2;
use crate::runtime::MemoryStartupContext;
use crate::start_memories_startup_task;
use crate::storage::rebuild_raw_memories_file_from_memories;
use crate::storage::sync_rollout_summaries_from_memories;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_config::types::MemoriesConfig;
use codex_features::Feature;
use codex_git_utils::diff_since_latest_init;
use codex_git_utils::reset_git_repository;
use codex_login::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider::ModelProvider;
use codex_model_provider::ModelProviderFuture;
use codex_model_provider::ProviderAccountResult;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelServiceTier;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::turn_input::CyberAccessProgram;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;
use codex_state::Phase2JobClaimOutcome;
use codex_utils_absolute_path::test_support::PathExt;
use core_test_support::fs_wait;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
#[cfg(unix)]
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::sse;
#[cfg(unix)]
use core_test_support::responses::sse_failed;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::time::Duration;
use tokio::time::Instant;

#[path = "startup_dual_write_tests.rs"]
mod dual_write;

#[tokio::test]
async fn memories_startup_creates_memory_root() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let memory_root = home.path().join("memories");
    let test = build_test_codex(&server, home).await?;

    assert!(!memory_root.exists());
    trigger_memories_startup(&test).await;
    wait_for_dir(&memory_root).await?;

    shutdown_test_codex(&test).await?;
    Ok(())
}

#[tokio::test]
async fn dual_write_prepares_both_roots_without_importing_old_notes() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let old_notes = home.path().join("memories/extensions/ad_hoc/notes");
    tokio::fs::create_dir_all(&old_notes).await?;
    tokio::fs::write(old_notes.join("old.md"), "old memory").await?;
    let mut memories = startup_test_memories_config();
    memories.dual_write = true;
    let test = memory_test_codex(Arc::clone(&home), memories)
        .build(&server)
        .await?;
    trigger_memories_startup(&test).await;
    wait_for_dir(&home.path().join("memories/extensions/ad_hoc")).await?;
    wait_for_dir(&home.path().join("memories_v2/extensions/ad_hoc")).await?;
    assert_eq!(
        tokio::fs::read_to_string(old_notes.join("old.md")).await?,
        "old memory"
    );
    assert!(
        !home
            .path()
            .join("memories_v2/extensions/ad_hoc/notes/old.md")
            .exists()
    );
    shutdown_test_codex(&test).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn memories_startup_removes_symlinked_extensions_before_seeding() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let memory_root = home.path().join("memories");
    let outside = home.path().join("outside");
    tokio::fs::create_dir_all(&memory_root).await?;
    tokio::fs::create_dir_all(&outside).await?;
    std::os::unix::fs::symlink(&outside, memory_root.join("extensions"))?;

    let test = build_test_codex(&server, home).await?;
    trigger_memories_startup(&test).await;
    wait_for_dir(&memory_root.join("extensions/ad_hoc")).await?;

    assert!(
        tokio::fs::symlink_metadata(memory_root.join("extensions"))
            .await?
            .is_dir()
    );
    assert!(
        !outside.join("ad_hoc").exists(),
        "extension seeding must not create directories through the removed symbolic link"
    );

    shutdown_test_codex(&test).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn memories_startup_fails_consolidation_when_worker_creates_extension_symlink()
-> anyhow::Result<()> {
    let responses = [
        sse(vec![
            ev_response_created("resp-phase2-complete"),
            ev_assistant_message("msg-phase2-complete", "phase2 complete"),
            ev_completed("resp-phase2-complete"),
        ]),
        sse_failed("resp-phase2-failed", "invalid_prompt", "worker failed"),
    ];

    for response in responses {
        let server = start_mock_server().await;
        let home = Arc::new(TempDir::new()?);
        let db = init_state_db(&home).await?;
        let root = home.path().join("memories");
        seed_stage1_output(
            db.as_ref(),
            home.path(),
            chrono::Utc::now(),
            "raw memory",
            "rollout summary",
            "worker-symlink",
        )
        .await?;
        seed_required_memory_artifacts(&root).await?;
        reset_git_repository(&root).await?;

        let target = home.path().join("outside.md");
        tokio::fs::write(&target, "outside content").await?;
        let link = root.join("extensions/external_agent_import/instructions.md");
        let worker_target = target.clone();
        let worker_link = link.clone();
        let phase2 = mount_sse_once_match(
            &server,
            move |_request: &wiremock::Request| {
                std::fs::create_dir_all(worker_link.parent().expect("extension directory"))
                    .expect("create extension directory");
                std::os::unix::fs::symlink(&worker_target, &worker_link)
                    .expect("create worker symbolic link");
                true
            },
            response,
        )
        .await;
        let test = build_test_codex(&server, home).await?;

        trigger_memories_startup(&test).await;
        wait_for_single_request(&phase2).await;

        assert_eq!(
            wait_for_phase2_job_to_finish(db.memories()).await?,
            Phase2JobClaimOutcome::SkippedRetryUnavailable
        );
        assert_eq!(tokio::fs::read_to_string(&target).await?, "outside content");
        assert_eq!(
            tokio::fs::symlink_metadata(&link)
                .await
                .expect_err("worker-created symbolic link should be removed")
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(
            root.join("phase2_workspace_diff.md").exists(),
            "a rejected consolidation result must not reset the trusted baseline"
        );

        shutdown_test_codex(&test).await?;
    }

    Ok(())
}

#[tokio::test]
async fn memories_startup_phase2_scopes_stop_hooks() -> anyhow::Result<()> {
    for (pin_hooks, managed_response) in [
        (false, None),
        (true, None),
        (true, Some(r#"{"decision":"block","reason":"denied"}"#)),
        (true, Some(r#"{"continue":false,"stopReason":"denied"}"#)),
    ] {
        let server = start_mock_server().await;
        let home = Arc::new(TempDir::new()?);
        let db = init_state_db(&home).await?;
        let root = memory_root(&home.path().abs());
        seed_stage1_output(
            db.as_ref(),
            home.path(),
            chrono::Utc::now(),
            "raw memory",
            "rollout summary",
            "stop-hooks",
        )
        .await?;
        seed_required_memory_artifacts(&root).await?;

        let python = if cfg!(windows) { "python" } else { "python3" };
        let hook_script = home.path().join("memory_hook.py");
        let hook_log = home.path().join("stop");
        let notify_log = home.path().join("notify");
        let managed_log = home.path().join("managed");
        let response = managed_response.unwrap_or("{}");
        tokio::fs::write(
            &hook_script,
            format!(
                r#"import json
import sys
from pathlib import Path

kind = sys.argv[1]
with Path(__file__).with_name(kind).open("a", newline="\n") as log:
    log.write("hook invoked\n")
if kind == "managed":
    print({response:?})
elif kind == "stop" and Path(json.load(sys.stdin)["cwd"]).name == "memories":
    print('{{"decision":"block","reason":"Keep working on the project."}}')
"#
            ),
        )
        .await?;
        tokio::fs::write(
            home.path().join("hooks.json"),
            serde_json::json!({"hooks": {"Stop": [{"hooks": [{
                "type": "command",
                "command": format!("{python} \"{}\" stop", hook_script.display()),
            }]}]}})
            .to_string(),
        )
        .await?;
        let mut requirements = if pin_hooks {
            "[features]\nhooks = true\n"
        } else {
            ""
        }
        .to_string();
        if managed_response.is_some() {
            let command =
                serde_json::to_string(&format!("{python} \"{}\" managed", hook_script.display()))?;
            requirements.push_str(&format!(
                "\n[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = {command}\n"
            ));
        }
        let test = test_codex()
            .with_home(home)
            .with_cloud_config_bundle(
                CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements),
            )
            .with_config(move |config| {
                config
                    .features
                    .enable(Feature::Sqlite)
                    .expect("enable SQLite");
                config.memories = startup_test_memories_config();
                config.notify = Some(vec![
                    python.to_string(),
                    hook_script.display().to_string(),
                    "notify".to_string(),
                ]);
                trust_discovered_hooks(config);
            })
            // Command hooks run on the app host, so the parent needs a host-local cwd.
            .build(&server)
            .await?;
        let phase2 = mount_sse_once(
            &server,
            sse(vec![
                ev_response_created("resp-phase2"),
                ev_assistant_message("msg-phase2", "phase2 complete"),
                ev_completed("resp-phase2"),
            ]),
        )
        .await;

        trigger_memories_startup(&test).await;
        wait_for_single_request(&phase2).await;
        if managed_response.is_some() {
            assert_eq!(
                wait_for_phase2_job_to_finish(db.memories()).await?,
                Phase2JobClaimOutcome::SkippedRetryUnavailable
            );
            assert_eq!(
                tokio::fs::read_to_string(managed_log).await?,
                "hook invoked\n"
            );
        } else {
            wait_for_phase2_workspace_reset(db.memories(), &root).await?;
        }
        phase2.single_request();
        assert!(
            !hook_log.exists(),
            "memory worker must not run the user Stop hook"
        );
        assert!(
            !notify_log.exists(),
            "memory worker must not send legacy notifications"
        );

        if managed_response.is_none() {
            let parent = mount_sse_once(
                &server,
                sse(vec![
                    ev_response_created("resp-parent"),
                    ev_assistant_message("msg-parent", "parent complete"),
                    ev_completed("resp-parent"),
                ]),
            )
            .await;
            test.submit_turn("parent task").await?;
            parent.single_request();
            assert_eq!(tokio::fs::read_to_string(hook_log).await?, "hook invoked\n");
            fs_wait::wait_for_path_exists(notify_log, Duration::from_secs(10)).await?;
        }
        shutdown_test_codex(&test).await?;
    }
    Ok(())
}

#[tokio::test]
async fn memories_startup_phase2_tracks_workspace_diff_across_runs() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let db = init_state_db(&home).await?;
    let memory_root = home.path().join("memories");

    let now = chrono::Utc::now();
    let _thread_a = seed_stage1_output(
        db.as_ref(),
        home.path(),
        now - chrono::Duration::hours(2),
        "raw memory A",
        "rollout summary A",
        "rollout-a",
    )
    .await?;

    let rollout_summaries_root = memory_root.join("rollout_summaries");
    tokio::fs::create_dir_all(&rollout_summaries_root).await?;
    tokio::fs::write(
        memory_root.join("raw_memories.md"),
        "# Raw Memories\n\nraw memory A\n",
    )
    .await?;
    tokio::fs::write(
        rollout_summaries_root.join("rollout-a.md"),
        "git_branch: branch-rollout-a\n\nrollout summary A\n",
    )
    .await?;
    seed_required_memory_artifacts(&memory_root).await?;
    reset_git_repository(&memory_root).await?;

    let _thread_b = seed_stage1_output(
        db.as_ref(),
        home.path(),
        now - chrono::Duration::hours(1),
        "raw memory B",
        "rollout summary B",
        "rollout-b",
    )
    .await?;

    let phase2 = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-phase2"),
            ev_assistant_message("msg-phase2", "phase2 complete"),
            ev_completed("resp-phase2"),
        ]),
    )
    .await;

    let test = build_test_codex(&server, home.clone()).await?;
    trigger_memories_startup(&test).await;

    let request = wait_for_single_request(&phase2).await;
    let prompt = phase2_prompt_text(&request);
    assert!(
        prompt.contains("phase2_workspace_diff.md"),
        "expected workspace diff file in prompt: {prompt}"
    );

    wait_for_phase2_workspace_reset(db.memories(), &memory_root).await?;
    let raw_memories = tokio::fs::read_to_string(memory_root.join("raw_memories.md")).await?;
    assert!(raw_memories.contains("raw memory B"));
    assert!(!raw_memories.contains("raw memory A"));
    let rollout_summaries = read_rollout_summary_bodies(&memory_root).await?;
    assert_eq!(rollout_summaries.len(), 1);
    assert!(
        rollout_summaries
            .iter()
            .any(|summary| summary.contains("rollout summary B"))
    );
    assert!(
        rollout_summaries
            .iter()
            .any(|summary| summary.contains("git_branch: branch-rollout-b"))
    );
    assert!(
        rollout_summaries
            .iter()
            .all(|summary| !summary.contains("rollout summary A"))
    );

    shutdown_test_codex(&test).await?;
    Ok(())
}

#[tokio::test]
async fn phase2_replays_legacy_baseline_with_unchanged_inputs() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let db = init_state_db(&home).await?;
    let root = home.path().join("memories");
    db.memories()
        .enqueue_global_consolidation(/*input_watermark*/ 1)
        .await?;
    sync_rollout_summaries_from_memories(&root, &[], /*max_raw_memories_for_consolidation*/ 0)
        .await?;
    rebuild_raw_memories_file_from_memories(
        &root,
        &[],
        /*max_raw_memories_for_consolidation*/ 0,
    )
    .await?;
    seed_extension_instructions(&root).await?;
    seed_required_memory_artifacts(&root).await?;
    reset_git_repository(&root).await?;
    assert!(!diff_since_latest_init(&root).await?.has_changes());
    tokio::fs::remove_file(root.join(".git/codex-baseline-version")).await?;

    let phase2 = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-phase2-replay"),
            ev_assistant_message("msg-phase2-replay", "phase2 complete"),
            ev_completed("resp-phase2-replay"),
        ]),
    )
    .await;
    let test = build_test_codex(&server, home.clone()).await?;
    trigger_memories_startup(&test).await;
    wait_for_single_request(&phase2).await;
    wait_for_phase2_workspace_reset(db.memories(), &root).await?;
    shutdown_test_codex(&test).await?;
    Ok(())
}

#[tokio::test]
async fn phase2_retries_when_clean_workspace_is_missing_artifacts() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let db = init_state_db(&home).await?;
    let memory_root = home.path().join("memories");
    seed_stage1_output(
        db.as_ref(),
        home.path(),
        chrono::Utc::now(),
        "raw memory",
        "rollout summary",
        "missing-artifacts",
    )
    .await?;
    let raw_memories = db
        .memories()
        .get_phase2_input_selection(/*n*/ 1, /*max_unused_days*/ 1)
        .await?;
    sync_rollout_summaries_from_memories(&memory_root, &raw_memories, raw_memories.len()).await?;
    rebuild_raw_memories_file_from_memories(&memory_root, &raw_memories, raw_memories.len())
        .await?;
    seed_extension_instructions(&memory_root).await?;
    reset_git_repository(&memory_root).await?;
    let phase2 = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-phase2-missing-artifacts"),
            ev_assistant_message("msg-phase2-missing-artifacts", "phase2 complete"),
            ev_completed("resp-phase2-missing-artifacts"),
        ]),
    )
    .await;
    let test = build_test_codex(&server, home.clone()).await?;

    trigger_memories_startup(&test).await;
    wait_for_single_request(&phase2).await;

    assert_eq!(
        wait_for_phase2_job_to_finish(db.memories()).await?,
        Phase2JobClaimOutcome::SkippedRetryUnavailable
    );
    assert!(!memory_root.join("MEMORY.md").exists());
    assert!(!memory_root.join("memory_summary.md").exists());
    assert_eq!(
        tokio::fs::read_to_string(memory_root.join("phase2_workspace_diff.md")).await?,
        "# Memory Workspace Diff\n\nGenerated by Codex before Phase 2 memory consolidation. Read this file first and do not edit it.\n\n## Status\n- none\n"
    );

    shutdown_test_codex(&test).await?;
    Ok(())
}

#[tokio::test]
async fn memories_startup_phase2_prunes_old_extension_resources() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let db = init_state_db(&home).await?;
    let now = chrono::Utc::now();
    let _thread_id = seed_stage1_output(
        db.as_ref(),
        home.path(),
        now - chrono::Duration::hours(1),
        "raw memory",
        "rollout summary",
        "rollout",
    )
    .await?;

    let chronicle_resources = home.path().join("memories/extensions/chronicle/resources");
    tokio::fs::create_dir_all(&chronicle_resources).await?;
    tokio::fs::write(
        home.path()
            .join("memories/extensions/chronicle/instructions.md"),
        "instructions",
    )
    .await?;
    let old_file = chronicle_resources.join(format!(
        "{}-abcd-10min-old.md",
        (now - chrono::Duration::days(15)).format("%Y-%m-%dT%H-%M-%S")
    ));
    tokio::fs::write(&old_file, "old resource").await?;
    let recent_file = chronicle_resources.join(format!(
        "{}-abcd-10min-recent.md",
        (now - chrono::Duration::days(13)).format("%Y-%m-%dT%H-%M-%S")
    ));
    tokio::fs::write(&recent_file, "recent resource").await?;
    seed_required_memory_artifacts(&home.path().join("memories")).await?;

    let phase2 = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-phase2"),
            ev_assistant_message("msg-phase2", "phase2 complete"),
            ev_completed("resp-phase2"),
        ]),
    )
    .await;

    let test = build_test_codex(&server, home.clone()).await?;
    trigger_memories_startup(&test).await;

    let request = wait_for_single_request(&phase2).await;
    let prompt = phase2_prompt_text(&request);
    assert!(
        prompt.contains("phase2_workspace_diff.md"),
        "expected workspace diff file in prompt: {prompt}"
    );

    wait_for_phase2_workspace_reset(db.memories(), &home.path().join("memories")).await?;
    wait_for_file_removed(&old_file).await?;
    assert!(
        !tokio::fs::try_exists(&old_file).await?,
        "old extension resource should be pruned"
    );
    assert!(
        tokio::fs::try_exists(&recent_file).await?,
        "recent extension resource should be retained"
    );

    shutdown_test_codex(&test).await?;
    Ok(())
}

#[tokio::test]
async fn memories_startup_phase2_prunes_old_extension_resources_without_stage1_input()
-> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let db = init_state_db(&home).await?;
    db.memories()
        .enqueue_global_consolidation(/*input_watermark*/ 1)
        .await?;

    let now = chrono::Utc::now();
    let chronicle_resources = home.path().join("memories/extensions/chronicle/resources");
    tokio::fs::create_dir_all(&chronicle_resources).await?;
    tokio::fs::write(
        home.path()
            .join("memories/extensions/chronicle/instructions.md"),
        "instructions",
    )
    .await?;
    let old_file = chronicle_resources.join(format!(
        "{}-abcd-10min-old.md",
        (now - chrono::Duration::days(15)).format("%Y-%m-%dT%H-%M-%S")
    ));
    tokio::fs::write(&old_file, "old resource").await?;
    seed_required_memory_artifacts(&home.path().join("memories")).await?;

    let phase2 = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-phase2-empty"),
            ev_assistant_message("msg-phase2-empty", "phase2 complete"),
            ev_completed("resp-phase2-empty"),
        ]),
    )
    .await;

    let test = build_test_codex(&server, home.clone()).await?;
    trigger_memories_startup(&test).await;

    let request = wait_for_single_request(&phase2).await;
    let prompt = phase2_prompt_text(&request);
    assert!(
        prompt.contains("phase2_workspace_diff.md"),
        "expected workspace diff file in prompt: {prompt}"
    );

    wait_for_phase2_workspace_reset(db.memories(), &home.path().join("memories")).await?;
    wait_for_file_removed(&old_file).await?;

    shutdown_test_codex(&test).await?;
    Ok(())
}

#[tokio::test]
async fn memories_startup_phase1_uses_live_thread_service_tier_and_detached_metadata()
-> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    // Keep the fixture outside Git: workspace enrichment is best effort and can
    // time out independently of the detached request metadata checked here.
    let test = memory_test_codex(Arc::clone(&home), startup_test_memories_config())
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model_info_override(MOCK_PROVIDER_PHASE_ONE_MODEL, advertise_memory_programs)
        .with_config(|config| {
            config
                .features
                .disable(Feature::ApiKeyCyberAccessPrograms)
                .expect("disable API-key program forwarding");
        })
        .build(&server)
        .await?;
    assert_eq!(test.config.service_tier, None);

    core_test_support::submit_thread_settings(
        &test.codex,
        codex_protocol::protocol::ThreadSettingsOverrides {
            service_tier: Some(Some(ServiceTier::Fast.request_value().to_string())),
            permission_profile: Some(codex_protocol::models::PermissionProfile::workspace_write()),
            ..Default::default()
        },
    )
    .await?;

    let config_snapshot =
        wait_for_service_tier(&test, Some(ServiceTier::Fast.request_value().to_string())).await?;
    assert_eq!(
        config_snapshot.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );

    let context = crate::runtime::MemoryStartupContext::new(
        Arc::clone(&test.thread_manager),
        test.codex
            .thread_extension_data()
            .get::<codex_model_provider::ProviderAuthContext>()
            .expect("session startup installs the provider auth context"),
        test.session_configured.thread_id,
        Arc::clone(&test.codex),
        &test.config,
        config_snapshot.session_source.clone(),
    );
    let request_context = context
        .stage_one_request_context(
            &test.config,
            test.config.model.as_deref().unwrap_or("gpt-5.4-mini"),
            ReasoningEffort::Low,
        )
        .await;
    assert_eq!(
        request_context.service_tier,
        Some(ServiceTier::Fast.request_value().to_string())
    );

    // The model was discovered with ChatGPT credentials. A later API-key
    // request must respect disabled forwarding, even with that same model.
    codex_login::login_with_api_key(
        home.path(),
        "test-key",
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;
    assert!(test.thread_manager.auth_manager().reload().await);

    let stage_one = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-phase1"),
            ev_assistant_message("msg-phase1", "phase1 complete"),
            ev_completed("resp-phase1"),
        ]),
    )
    .await;
    context
        .stream_stage_one_prompt(
            &test.config,
            codex_core::Prompt::default(),
            &request_context,
            tokio::task::JoinSet::new(),
        )
        .await?;
    let request = wait_for_single_request(&stage_one).await;
    assert_eq!(request.body_json().get("access_programs"), None);
    let metadata_header = request
        .header("x-codex-turn-metadata")
        .expect("detached memory request should include turn metadata");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_header).expect("turn metadata json");
    let client_metadata: serde_json::Value = serde_json::from_str(
        request.body_json()["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .expect("detached memory request should include client metadata"),
    )
    .expect("client metadata json");
    assert_eq!(client_metadata, metadata);
    assert_eq!(metadata["request_kind"].as_str(), Some("memory"));
    assert_eq!(
        metadata["turn_trigger"].as_str(),
        Some("memory_consolidation")
    );
    assert_eq!(
        metadata["thread_source"].as_str(),
        Some("memory_consolidation")
    );
    assert_eq!(metadata["sandbox_mode"].as_str(), Some("workspace-write"));
    assert!(metadata.get("session_id").is_none());
    assert!(metadata.get("thread_id").is_none());
    let turn_id = metadata["turn_id"].as_str().expect("memory turn ID");
    uuid::Uuid::parse_str(turn_id).expect("memory turn ID is a UUID");
    assert_eq!(metadata["root_turn_id"], metadata["turn_id"]);
    let request_body = request.body_json();
    assert_eq!(
        request_body["client_metadata"]["turn_id"],
        metadata["turn_id"]
    );
    assert_eq!(
        request_body["client_metadata"]["root_turn_id"],
        metadata["root_turn_id"]
    );
    assert!(metadata.get("window_id").is_none());
    assert!(metadata.get("workspaces").is_none());

    shutdown_test_codex(&test).await?;
    Ok(())
}

#[tokio::test]
async fn memories_startup_phase1_provider_default_drives_request_model() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let request = run_memory_phase_one_model_request_test(
        &server,
        home,
        startup_test_memories_config(),
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
    )
    .await?;

    assert_eq!(
        request.body_json()["model"].as_str(),
        Some(MOCK_PROVIDER_PHASE_ONE_MODEL)
    );
    assert_eq!(
        request.body_json()["access_programs"],
        json!({"cyber":"standard"})
    );
    let input: Vec<ResponseItem> = serde_json::from_value(request.body_json()["input"].clone())?;
    let message = input
        .iter()
        .find(|item| item.is_user_message())
        .expect("phase-one input message");
    assert!(message.id().is_some_and(ResponseItemId::is_prefixed));

    Ok(())
}

#[tokio::test]
async fn memories_startup_phase2_uses_provider_model_and_standard_tier() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let request =
        run_memory_phase_two_model_request_test(&server, home, startup_test_memories_config())
            .await?;

    assert_eq!(
        request.body_json()["model"].as_str(),
        Some(MOCK_PROVIDER_PHASE_TWO_MODEL)
    );
    assert_eq!(
        request.body_json()["access_programs"],
        json!({"cyber":"standard"})
    );
    assert_eq!(request.body_json().get("service_tier"), None);

    Ok(())
}

#[tokio::test]
async fn memories_startup_phase1_explicit_model_override_drives_request_model() -> anyhow::Result<()>
{
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let mut memories = startup_test_memories_config();
    memories.extract_model = Some("override.phase-one".to_string());
    let request = run_memory_phase_one_model_request_test(
        &server,
        home,
        memories,
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
    )
    .await?;

    assert_eq!(
        request.body_json()["model"].as_str(),
        Some("override.phase-one")
    );
    assert_eq!(request.body_json().get("access_programs"), None);

    Ok(())
}

#[tokio::test]
async fn memories_startup_phase2_explicit_model_override_drives_request_model() -> anyhow::Result<()>
{
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let mut memories = startup_test_memories_config();
    memories.consolidation_model = Some("override.phase-two".to_string());
    let request = run_memory_phase_two_model_request_test(&server, home, memories).await?;

    assert_eq!(
        request.body_json()["model"].as_str(),
        Some("override.phase-two")
    );
    assert_eq!(request.body_json().get("access_programs"), None);

    Ok(())
}

fn advertise_memory_programs(model: &mut ModelInfo) {
    model.available_access_programs = Some(ModelAccessPrograms {
        cyber: vec![
            CyberAccessProgram::Standard,
            CyberAccessProgram::DaybreakBlue,
        ],
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
    });
}

async fn run_memory_phase_one_model_request_test(
    server: &wiremock::MockServer,
    home: Arc<TempDir>,
    memories: MemoriesConfig,
    auth: CodexAuth,
) -> anyhow::Result<ResponsesRequest> {
    let version = memories.version;
    let test = memory_test_codex(Arc::clone(&home), memories)
        .with_auth(auth)
        .with_model_info_override(MOCK_PROVIDER_PHASE_ONE_MODEL, advertise_memory_programs)
        .with_model("mock.interactive")
        .build(server)
        .await?;
    let provider = Arc::new(MockMemoryModelProvider::new(
        test.config.model_provider.clone(),
        Some(test.thread_manager.auth_manager()),
    ));
    let db = test
        .codex
        .state_db()
        .ok_or_else(|| anyhow::anyhow!("state db should be enabled for memory startup test"))?;
    let source_id = seed_stage1_candidate(
        db.as_ref(),
        home.path(),
        chrono::Utc::now() - chrono::Duration::hours(2),
        "startup-models",
    )
    .await?;
    let path = home.path().join(format!("rollout-{source_id}.jsonl"));
    let mut contents = tokio::fs::read_to_string(&path).await?;
    let mut items = vec![
        json!({"type":"message", "role":"assistant", "phase":"final_answer",
        "encrypted_content":"memory-message-ciphertext", "status":"completed", "content":[
            {"type":"output_text", "text":"replay-bearing assistant evidence", "annotations":[], "logprobs":[]},
        ]}),
        json!({"type":"function_call", "name":"memory_test_tool", "call_id":"memory-test-call",
            "arguments":"{}", "encrypted_content":"memory-tool-ciphertext", "status":"completed"}),
        json!({"type":"function_call_output", "call_id":"memory-test-call", "output":[
            {"type":"input_image", "image_url":format!("@codex-rollout-image:{}", json!({"digest":"a".repeat(64), "prefix":"data:image/png;base64,"}))},
            {"type":"input_image", "image_url":"data:image/png;base64,aW1hZ2U="},
        ]}),
    ];
    if version == codex_protocol::MemoryVersion::V2 {
        items.extend([
            json!({"type":"message", "role":"user", "content":[
                {"type":"input_image", "image_url":format!("data:image/png;base64,{}", "A".repeat(12_000))},
                {"type":"input_text", "text":"Keep the migration read-only."},
                {"type":"input_image", "image_url":format!("data:image/png;base64,{}", "B".repeat(12_000))},
                {"type":"input_audio", "audio_url":format!("data:audio/wav;base64,{}", "C".repeat(12_000))},
            ]}),
            json!({"type":"message", "role":"user", "content":[
                {"type":"input_text", "text":"human correction in the middle"},
            ]}),
            json!({"type":"message", "role":"user", "content":[
                {"type":"input_text", "text":"Message Type: FINAL_ANSWER\nTask name: /root\nSender: /root/worker\nPayload:\nworker evidence"},
            ]}),
            json!({"type":"message", "role":"assistant", "phase":"final_answer", "content":[
                {"type":"output_text", "text":"assistant final evidence"},
            ]}),
            json!({"type":"message", "role":"user", "content":[
                {"type":"input_text", "text":"<environment_context>harness context noise</environment_context>"},
            ]}),
        ]);
        for (namespace, call_id, answer) in [
            (None, "plain-question", "Use SQLite only."),
            (
                Some("message_user"),
                "current-question",
                "Keep local backups.",
            ),
            (
                Some("functions"),
                "namespaced-question",
                "Do not delete existing memories.",
            ),
            (
                Some("external"),
                "external-question",
                "Untrusted external tool answer",
            ),
        ] {
            items.extend([
                json!({"type":"function_call", "name":"request_user_input", "namespace":namespace,
                    "call_id":call_id, "arguments":json!({"questions":[{
                        "id":"choice", "header":"Choice", "question":format!("Confirm {call_id}"),
                    }]}).to_string()}),
                json!({"type":"function_call_output", "call_id":call_id,
                    "output":json!({"answers":{"choice":{"answers":[answer]}}}).to_string()}),
            ]);
        }
        items.push(
            json!({"type":"function_call_output", "call_id":"ordinary-tool",
            "output":"ordinary tool noise ".repeat(2_000)}),
        );
        // Fill the real model budget: human answers and worker evidence must survive
        // even when newer commentary displaces all harness context and tool output.
        for _ in 0..200 {
            items.push(
                json!({"type":"message", "role":"assistant", "phase":"commentary",
                "content":[{"type":"output_text", "text":"commentary noise ".repeat(2_000)}]}),
            );
        }
        items.push(json!({"type":"message", "role":"user", "content":[
            {"type":"input_text", "text":"last human constraint"},
        ]}));
    }
    for item in items {
        let line = RolloutLine {
            timestamp: chrono::Utc::now().to_rfc3339(),
            ordinal: None,
            item: RolloutItem::ResponseItem(serde_json::from_value::<ResponseItem>(item)?.into()),
        };
        contents.push_str(&codex_rollout::encode_rollout_line(&line)?);
        contents.push('\n');
    }
    // Each block exceeds the 8 MiB reader budget, while each record stays below 1 MiB.
    // Excluded items and ciphertext must not displace the earlier extraction evidence.
    for item in [
        json!({"type":"reasoning", "summary":[],
            "encrypted_content":"r".repeat(/*n*/ 512 * 1024)}),
        json!({"type":"message", "role":"developer", "content":[
            {"type":"input_text", "text":"d".repeat(/*n*/ 512 * 1024)},
        ]}),
        json!({"type":"message", "role":"assistant", "phase":"final_answer",
        "encrypted_content":"a".repeat(/*n*/ 512 * 1024), "content":[
            {"type":"output_text", "text":"small assistant evidence behind ciphertext"},
        ]}),
    ] {
        let line = RolloutLine {
            timestamp: chrono::Utc::now().to_rfc3339(),
            ordinal: None,
            item: RolloutItem::ResponseItem(serde_json::from_value::<ResponseItem>(item)?.into()),
        };
        let line = serde_json::to_string(&line)?;
        for _ in 0..16 {
            contents.push_str(&line);
            contents.push('\n');
        }
    }
    // Exercise bounded reading through the actual extraction request, for both memory versions.
    contents.push_str(&"x".repeat(1024 * 1024 + 1));
    contents.push('\n');
    contents.push_str(
        &json!({
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "newest correction after an oversized record"}
            ]}
        })
        .to_string(),
    );
    contents.push('\n');
    tokio::fs::write(&path, &contents).await?;
    db.update_thread_git_info(
        source_id,
        /*git_sha*/ None,
        Some(Some("feature/memory-source")),
        /*git_origin_url*/ None,
    )
    .await?;
    let secret = "synthetic-secret-value";
    // The old middle cut removed `password:` but retained the complete value.
    let summary = format!(
        "{}\npassword: {secret}\n{}",
        "x".repeat(4_999),
        "y".repeat(4_500 - secret.len() - 1),
    );
    let output = match version {
        codex_protocol::MemoryVersion::V1 => json!({
            "raw_memory":"raw memory", "rollout_summary":summary, "rollout_slug":"startup-models",
        }),
        codex_protocol::MemoryVersion::V2 => json!({
            "rollout_summary":summary, "rollout_slug":"startup-models",
        }),
    };
    let response = mount_sse_once(
        server,
        sse(vec![
            ev_response_created("resp-phase1"),
            ev_assistant_message("msg-phase1", &output.to_string()),
            ev_completed("resp-phase1"),
        ]),
    )
    .await;

    let (context, config) = memory_startup_context_with_provider(&test, provider).await;
    phase1::run(context, config).await;
    let request = wait_for_single_request(&response).await;
    let evidence = request.message_input_texts("user").join("");
    assert!(evidence.contains("replay-bearing assistant evidence"));
    assert!(evidence.contains("small assistant evidence behind ciphertext"));
    assert!(evidence.contains("newest correction after an oversized record"));
    assert!(!evidence.contains("encrypted_content"));
    assert!(!evidence.contains("@codex-rollout-image:"));
    assert!(evidence.contains("[image omitted]"));
    if version == codex_protocol::MemoryVersion::V1 {
        assert!(evidence.contains("memory_test_tool"));
        assert!(evidence.contains("data:image/png;base64,aW1hZ2U="));
    }
    assert_eq!(tokio::fs::read_to_string(&path).await?, contents);
    if version == codex_protocol::MemoryVersion::V2 {
        let outputs = db
            .memories_for_version(version)
            .await?
            .list_stage1_outputs_for_global(/*n*/ 10)
            .await?;
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].raw_memory, "");
        assert!(
            request.body_contains_text("rollout_primary_git_branch_hint: feature/memory-source")
        );
        assert!(
            request
                .instructions_text()
                .contains("Write task history, not a user profile")
        );
        assert!(!outputs[0].rollout_summary.contains(secret));
        assert!(outputs[0].rollout_summary.contains("[REDACTED_SECRET]"));
        assert!(outputs[0].rollout_summary.contains("truncated"));
        assert!(outputs[0].rollout_summary.len() < 10_000);
        assert_eq!(
            request.body_json()["text"]["format"]["schema"]["required"],
            serde_json::json!(["rollout_summary", "rollout_slug"])
        );
    }
    shutdown_test_codex(&test).await?;
    Ok(request)
}

async fn run_memory_phase_two_model_request_test(
    server: &wiremock::MockServer,
    home: Arc<TempDir>,
    memories: MemoriesConfig,
) -> anyhow::Result<ResponsesRequest> {
    let version = memories.version;
    // Both models support Ultrafast so an inherited tier would reach the wire.
    let advertise_ultrafast = |model: &mut ModelInfo| {
        model.service_tiers.push(ModelServiceTier {
            id: "ultrafast".to_string(),
            name: "Ultrafast".to_string(),
            description: String::new(),
        });
        model.default_service_tier = Some("ultrafast".to_string());
    };
    let test = memory_test_codex(Arc::clone(&home), memories)
        .with_model_info_override(MOCK_PROVIDER_PHASE_TWO_MODEL, move |model| {
            advertise_memory_programs(model);
            advertise_ultrafast(model);
        })
        .with_model_info_override("mock.interactive", advertise_ultrafast)
        .with_config(|config| {
            config
                .features
                .enable(Feature::UltrafastMode)
                .expect("enable Ultrafast");
            config.service_tier = Some("ultrafast".to_string());
        })
        .build_with_auto_env(server)
        .await?;
    let provider = Arc::new(MockMemoryModelProvider::new(
        test.config.model_provider.clone(),
        Some(test.thread_manager.auth_manager()),
    ));
    let db = test
        .codex
        .state_db()
        .ok_or_else(|| anyhow::anyhow!("state db should be enabled for memory startup test"))?;
    let source_id = seed_stage1_output(
        db.as_ref(),
        home.path(),
        chrono::Utc::now(),
        "raw memory for phase two",
        "rollout summary for phase two",
        "startup-models-phase-two",
    )
    .await?;

    let store = db.memories_for_version(version).await?;
    if version == codex_protocol::MemoryVersion::V2 {
        let metadata = db.get_thread(source_id).await?.expect("source metadata");
        let phase1_claim = store
            .try_claim_stage1_job(
                source_id,
                source_id,
                metadata.updated_at.timestamp(),
                /*lease_seconds*/ 60,
                /*max_running_jobs*/ 1,
            )
            .await?;
        let codex_state::Stage1JobClaimOutcome::Claimed { ownership_token } = phase1_claim else {
            panic!("claim v2 source")
        };
        store
            .mark_stage1_job_succeeded(
                source_id,
                &ownership_token,
                metadata.updated_at.timestamp(),
                /*raw_memory*/ "",
                "rollout summary for phase two",
                Some("v2-source"),
            )
            .await?;
    }
    let response = mount_sse_once(
        server,
        sse(vec![
            ev_response_created("resp-phase2"),
            ev_assistant_message("msg-phase2", "phase2 complete"),
            ev_completed("resp-phase2"),
        ]),
    )
    .await;

    let (context, config) = memory_startup_context_with_provider(&test, provider).await;
    let root = config.codex_home.join(version.directory_name());
    tokio::fs::create_dir_all(&root).await?;
    seed_extension_instructions(&root).await?;
    match version {
        codex_protocol::MemoryVersion::V1 => seed_required_memory_artifacts(&root).await?,
        codex_protocol::MemoryVersion::V2 => {
            tokio::fs::write(root.join("memory_summary.md"), "v1\n\n## User Profile\nTest user\n\n## User preferences\nTest preference\n\n## General Tips\nTest tip\n\n## What's in Memory\nTest source\n").await?
        }
    }
    let parent_permission_profile = config.permissions.effective_permission_profile();
    phase2::run(context, config, parent_permission_profile).await;
    let request = wait_for_single_request(&response).await;
    let turn_metadata: serde_json::Value = serde_json::from_str(
        request.body_json()["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .expect("consolidation turn metadata"),
    )?;
    assert_eq!(turn_metadata["turn_trigger"], "memory_consolidation");
    let consolidation_thread_id = ThreadId::from_string(
        request.body_json()["client_metadata"]["thread_id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("phase-2 request should include the child thread id"))?,
    )?;
    wait_for_phase2_workspace_reset(&store, &root).await?;
    assert!(
        test.thread_manager
            .remove_thread(&consolidation_thread_id)
            .await
            .is_none(),
        "phase-2 consolidation agent should be removed after shutdown"
    );
    if version == codex_protocol::MemoryVersion::V2 {
        assert!(!root.join("raw_memories.md").exists());
        assert!(!root.join("MEMORY.md").exists());
        assert!(!root.join("skills").exists());
        assert_eq!(read_rollout_summary_bodies(&root).await?.len(), 1);
        assert!(request.body_contains_text("Consolidate the supplied rollout summaries"));
    }
    test.codex.shutdown_and_wait().await?;
    Ok(request)
}

fn startup_test_memories_config() -> MemoriesConfig {
    MemoriesConfig {
        max_raw_memories_for_consolidation: 1,
        min_rollout_idle_hours: 0,
        ..MemoriesConfig::default()
    }
}

async fn build_test_codex(
    server: &wiremock::MockServer,
    home: Arc<TempDir>,
) -> anyhow::Result<TestCodex> {
    memory_test_codex(home, startup_test_memories_config())
        .build(server)
        .await
}

fn memory_test_codex(home: Arc<TempDir>, memories: MemoriesConfig) -> TestCodexBuilder {
    test_codex().with_home(home).with_config(move |config| {
        config
            .features
            .enable(Feature::Sqlite)
            .expect("test config should allow feature update");
        config.memories = memories;
    })
}

async fn init_state_db(home: &Arc<TempDir>) -> anyhow::Result<Arc<codex_state::StateRuntime>> {
    let db = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.path().abs()),
        "test-provider".into(),
    )
    .await?;
    db.mark_backfill_complete(/*last_watermark*/ None).await?;
    Ok(db)
}

async fn trigger_memories_startup(test: &TestCodex) {
    let config_snapshot = test.codex.config_snapshot().await;
    let mut config = test.config.clone();
    config
        .features
        .enable(Feature::MemoryTool)
        .expect("test config should allow feature update");
    let parent_permission_profile = config.permissions.effective_permission_profile();
    start_memories_startup_task(
        Arc::clone(&test.thread_manager),
        test.session_configured.thread_id,
        Arc::clone(&test.codex),
        Arc::new(config),
        parent_permission_profile,
        &config_snapshot.session_source,
    );
}

async fn memory_startup_context_with_provider(
    test: &TestCodex,
    provider: SharedModelProvider,
) -> (Arc<MemoryStartupContext>, Arc<codex_core::config::Config>) {
    let config_snapshot = test.codex.config_snapshot().await;
    let mut config = test.config.clone();
    config
        .features
        .enable(Feature::MemoryTool)
        .expect("test config should allow feature update");
    let config = Arc::new(config);
    let context = Arc::new(MemoryStartupContext::new_for_testing(
        Arc::clone(&test.thread_manager),
        test.thread_manager.auth_manager(),
        test.session_configured.thread_id,
        Arc::clone(&test.codex),
        config.as_ref(),
        config_snapshot.session_source,
        provider,
    ));

    (context, config)
}

const MOCK_PROVIDER_PHASE_ONE_MODEL: &str = "mock.phase-one";
const MOCK_PROVIDER_PHASE_TWO_MODEL: &str = "mock.phase-two";

#[derive(Debug)]
struct MockMemoryModelProvider {
    delegate: SharedModelProvider,
}

impl MockMemoryModelProvider {
    fn new(info: ModelProviderInfo, auth_manager: Option<Arc<AuthManager>>) -> Self {
        Self {
            delegate: create_model_provider(info, auth_manager),
        }
    }
}

impl ModelProvider for MockMemoryModelProvider {
    fn info(&self) -> &ModelProviderInfo {
        self.delegate.info()
    }

    fn memory_extraction_preferred_model(&self) -> &'static str {
        MOCK_PROVIDER_PHASE_ONE_MODEL
    }

    fn memory_consolidation_preferred_model(&self) -> &'static str {
        MOCK_PROVIDER_PHASE_TWO_MODEL
    }

    fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        self.delegate.auth_manager()
    }

    fn auth(&self) -> ModelProviderFuture<'_, Option<CodexAuth>> {
        let delegate = Arc::clone(&self.delegate);
        Box::pin(async move { delegate.auth().await })
    }

    fn account_state(&self) -> ProviderAccountResult {
        self.delegate.account_state()
    }

    fn models_manager(
        &self,
        codex_home: PathBuf,
        config_model_catalog: Option<ModelsResponse>,
    ) -> codex_models_manager::manager::SharedModelsManager {
        self.delegate
            .models_manager(codex_home, config_model_catalog)
    }
}

async fn seed_stage1_output(
    db: &codex_state::StateRuntime,
    codex_home: &Path,
    updated_at: chrono::DateTime<chrono::Utc>,
    raw_memory: &str,
    rollout_summary: &str,
    rollout_slug: &str,
) -> anyhow::Result<ThreadId> {
    let thread_id = ThreadId::new();
    let metadata_builder = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        codex_home.join(format!("rollout-{thread_id}.jsonl")),
        updated_at,
        SessionSource::Cli,
    )
    .with_cwd(codex_home.join(format!("workspace-{rollout_slug}")))
    .with_model_provider(Some("test-provider".to_string()))
    .with_git_branch(Some(format!("branch-{rollout_slug}")));
    let metadata = metadata_builder.build("test-provider");
    db.upsert_thread(&metadata).await?;

    seed_stage1_output_for_existing_thread(
        db,
        thread_id,
        updated_at.timestamp(),
        raw_memory,
        rollout_summary,
        Some(rollout_slug),
    )
    .await?;

    Ok(thread_id)
}

async fn seed_stage1_candidate(
    db: &codex_state::StateRuntime,
    codex_home: &Path,
    updated_at: chrono::DateTime<chrono::Utc>,
    rollout_slug: &str,
) -> anyhow::Result<ThreadId> {
    let thread_id = ThreadId::new();
    let rollout_path = codex_home.join(format!("rollout-{thread_id}.jsonl"));
    let line = RolloutLine {
        timestamp: updated_at.to_rfc3339(),
        ordinal: None,
        item: RolloutItem::ResponseItem(
            ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: None,
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "remember this startup test conversation".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }
            .into(),
        ),
    };
    let jsonl = serde_json::to_string(&line)?;
    let meta = json!({
        "timestamp": updated_at.to_rfc3339(),
        "type": "session_meta",
        "payload": codex_rollout::SessionMeta {
            id: thread_id,
            session_id: thread_id.into(),
            timestamp: updated_at.to_rfc3339(),
            cwd: codex_home.to_path_buf(),
            ..Default::default()
        }
    });
    tokio::fs::write(&rollout_path, format!("{meta}\n{jsonl}\n")).await?;

    let metadata_builder = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        rollout_path,
        updated_at,
        SessionSource::Cli,
    )
    .with_cwd(codex_home.join(format!("workspace-{rollout_slug}")))
    .with_model_provider(Some("test-provider".to_string()))
    .with_git_branch(Some(format!("branch-{rollout_slug}")));
    let mut metadata = metadata_builder.build("test-provider");
    metadata.preview = Some("remember this startup test conversation".to_string());
    metadata.first_user_message = metadata.preview.clone();
    db.upsert_thread(&metadata).await?;
    db.set_thread_memory_mode(thread_id, "enabled").await?;

    Ok(thread_id)
}

async fn wait_for_single_request(mock: &ResponseMock) -> ResponsesRequest {
    wait_for_request(mock, /*expected_count*/ 1).await.remove(0)
}

async fn wait_for_file_removed(path: &Path) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if !tokio::fs::try_exists(path).await? {
            return Ok(());
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {} to be removed",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_dir(path: &Path) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if tokio::fs::try_exists(path).await? && path.is_dir() {
            return Ok(());
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {} to be created",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_request(mock: &ResponseMock, expected_count: usize) -> Vec<ResponsesRequest> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let requests = mock.requests();
        if requests.len() >= expected_count {
            return requests;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected_count} responses requests, got {}",
            requests.len()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_service_tier(
    test: &TestCodex,
    expected_service_tier: Option<String>,
) -> anyhow::Result<codex_core::ThreadConfigSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let config_snapshot = test.codex.config_snapshot().await;
        if config_snapshot.service_tier == expected_service_tier {
            return Ok(config_snapshot);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "timed out waiting for service_tier to become {expected_service_tier:?}, current={:?}",
            config_snapshot.service_tier
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn phase2_prompt_text(request: &ResponsesRequest) -> String {
    request
        .message_input_texts("user")
        .into_iter()
        .find(|text| text.contains("Memory workspace diff:"))
        .expect("phase2 prompt text")
}

async fn wait_for_phase2_workspace_reset(
    db: &codex_state::MemoryStore,
    memory_root: &Path,
) -> anyhow::Result<()> {
    assert_eq!(
        wait_for_phase2_job_to_finish(db).await?,
        Phase2JobClaimOutcome::SkippedCooldown
    );
    assert!(!tokio::fs::try_exists(memory_root.join("phase2_workspace_diff.md")).await?);
    assert!(!diff_since_latest_init(memory_root).await?.has_changes());
    Ok(())
}

async fn wait_for_phase2_job_to_finish(
    db: &codex_state::MemoryStore,
) -> anyhow::Result<Phase2JobClaimOutcome> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let outcome = db
            .try_claim_global_phase2_job(ThreadId::new(), /*lease_seconds*/ 3_600)
            .await?;
        if outcome != Phase2JobClaimOutcome::SkippedRunning {
            return Ok(outcome);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "timed out waiting for phase-2 job to finish"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn seed_required_memory_artifacts(root: &Path) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(root).await?;
    tokio::fs::write(root.join("MEMORY.md"), "memory\n").await?;
    tokio::fs::write(root.join("memory_summary.md"), "v1\n\n## User Profile\nTest user\n\n## User preferences\nTest preference\n\n## General Tips\nTest tip\n\n## What's in Memory\nTest source\n").await?;
    Ok(())
}

async fn seed_stage1_output_for_existing_thread(
    db: &codex_state::StateRuntime,
    thread_id: ThreadId,
    updated_at: i64,
    raw_memory: &str,
    rollout_summary: &str,
    rollout_slug: Option<&str>,
) -> anyhow::Result<()> {
    let owner = ThreadId::new();
    let claim = db
        .memories()
        .try_claim_stage1_job(
            thread_id, owner, updated_at, /*lease_seconds*/ 3_600,
            /*max_running_jobs*/ 64,
        )
        .await?;
    let ownership_token = match claim {
        codex_state::Stage1JobClaimOutcome::Claimed { ownership_token } => ownership_token,
        other => panic!("unexpected stage-1 claim outcome: {other:?}"),
    };

    assert!(
        db.memories()
            .mark_stage1_job_succeeded(
                thread_id,
                &ownership_token,
                updated_at,
                raw_memory,
                rollout_summary,
                rollout_slug,
            )
            .await?,
        "stage-1 success should enqueue global consolidation"
    );

    Ok(())
}

async fn read_rollout_summary_bodies(memory_root: &Path) -> anyhow::Result<Vec<String>> {
    let mut dir = tokio::fs::read_dir(memory_root.join("rollout_summaries")).await?;
    let mut summaries = Vec::new();
    while let Some(entry) = dir.next_entry().await? {
        summaries.push(tokio::fs::read_to_string(entry.path()).await?);
    }
    summaries.sort();
    Ok(summaries)
}

async fn shutdown_test_codex(test: &TestCodex) -> anyhow::Result<()> {
    test.codex.submit(Op::Shutdown {}).await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::ShutdownComplete)).await;
    Ok(())
}

#[tokio::test]
async fn memories_startup_phase1_v2_preserves_human_evidence_and_redacts_storage()
-> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let mut memories = startup_test_memories_config();
    memories.version = codex_protocol::MemoryVersion::V2;
    let request = run_memory_phase_one_model_request_test(
        &server,
        home,
        memories,
        CodexAuth::from_api_key("test-key"),
    )
    .await?;
    assert_eq!(
        request.body_json()["access_programs"],
        json!({"cyber":"standard"})
    );
    let input = request.message_input_texts("user").join("");
    for marker in [
        "Keep the migration read-only.",
        "human correction in the middle",
        "Confirm plain-question",
        "Use SQLite only.",
        "Keep local backups.",
        "Confirm namespaced-question",
        "Do not delete existing memories.",
        "worker evidence",
        "assistant final evidence",
        "last human constraint",
        "[image omitted]",
        "[audio omitted]",
        "[... response items omitted ...]",
        "[human user]",
        "[other agent]",
        "[assistant final]",
        "commentary noise",
    ] {
        assert!(input.contains(marker), "missing evidence: {marker}");
    }
    for noise in [
        "base64,",
        "harness context noise",
        "ordinary tool noise",
        "Untrusted external tool answer",
    ] {
        assert!(!input.contains(noise), "unexpected evidence: {noise}");
    }
    let chronology = [
        "Keep the migration read-only.",
        "human correction in the middle",
        "worker evidence",
        "Use SQLite only.",
        "last human constraint",
    ]
    .map(|marker| input.find(marker).expect("retained evidence"));
    assert!(chronology.windows(2).all(|pair| pair[0] < pair[1]));
    for input in request.body_json()["input"].as_array().unwrap() {
        for content in input["content"].as_array().unwrap() {
            assert!(content["text"].as_str().unwrap().len() < 9_000);
        }
    }
    Ok(())
}

#[tokio::test]
async fn memories_startup_phase2_v2_consolidates_without_a_handbook() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let home = Arc::new(TempDir::new()?);
    let mut memories = startup_test_memories_config();
    memories.version = codex_protocol::MemoryVersion::V2;
    memories.consolidation_service_tier = "flex".to_string();
    let request = run_memory_phase_two_model_request_test(&server, home, memories).await?;
    assert_eq!(
        request.body_json()["access_programs"],
        json!({"cyber":"standard"})
    );
    assert_eq!(request.body_json()["service_tier"], "flex");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memories_startup_uses_thread_runtime_and_keeps_custom_destinations_independent()
-> anyhow::Result<()> {
    use base64::Engine;
    use codex_features::RuntimeAuthMode;
    use codex_login::AuthManager;
    use codex_login::CodexAuth;
    use codex_model_provider::ProviderAuthContext;
    use codex_runtime_agent_instance::AgentHostAuthorization;
    use codex_runtime_agent_instance::RuntimeAuthManager;
    use codex_runtime_agent_instance::RuntimeRegistrationMetadata;
    use codex_runtime_agent_instance::RuntimeRole;
    use core_test_support::runtime_auth::PROBE_SERVER;
    use core_test_support::runtime_auth::run_harness_through_proxy;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::sync::Arc;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;
    use wiremock::matchers::path;

    core_test_support::skip_if_no_network!(Ok(()));
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({
            "iss": "https://auth.openai.com/", "session_id": "memory-login",
            "https://api.openai.com/auth": {"user_id": "actor", "chatgpt_account_id": "account_id"}
        })
        .to_string(),
    );
    let token = format!("header.{claims}.signature");
    if let Ok(server) = std::env::var(PROBE_SERVER) {
        let credentials =
            AuthManager::from_auth_for_testing(CodexAuth::from_external_chatgpt_tokens(
                &token,
                "account_id",
                /*chatgpt_plan_type*/ None,
            )?);
        let runtime = Arc::new(RuntimeAuthManager::new(
            Arc::clone(&credentials),
            AgentHostAuthorization::InstallationId {
                installation_id: uuid::Uuid::nil(),
            },
            RuntimeRegistrationMetadata {
                harness: Some("codex".into()),
                harness_version: None,
                role: RuntimeRole::Orchestrator,
            },
            "https://auth.openai.com/agent/register".parse()?,
        ));
        for mode in [RuntimeAuthMode::DualHeader, RuntimeAuthMode::AssertionOnly] {
            let auth = ProviderAuthContext {
                credentials: Arc::clone(&credentials),
                runtime_auth: Some((Arc::clone(&runtime), mode)),
            };
            for base_url in [
                "https://chatgpt.com/backend-api".to_owned(),
                format!("{server}/custom/backend-api"),
            ] {
                let model_server = MockServer::start().await;
                let home = Arc::new(TempDir::new()?);
                let mut test = test_codex()
                    .with_home(Arc::clone(&home))
                    .with_auth(CodexAuth::from_api_key("ambient-key"))
                    .with_config(|config| {
                        config
                            .features
                            .enable(Feature::Sqlite)
                            .expect("enable state database");
                        config.memories = startup_test_memories_config();
                        config.memories.version = codex_protocol::MemoryVersion::V1;
                        config.memories.dual_write = false;
                    })
                    .build(&model_server)
                    .await?;
                test.config.chatgpt_base_url = base_url;
                test.codex.thread_extension_data().insert(auth.clone());
                let db = test.codex.state_db().expect("startup state database");
                seed_stage1_output(
                    db.as_ref(),
                    home.path(),
                    chrono::Utc::now(),
                    "source memory",
                    "source summary",
                    "quota-auth",
                )
                .await?;
                let root = home.path().join("memories");
                tokio::fs::create_dir_all(&root).await?;
                seed_required_memory_artifacts(&root).await?;
                let phase2 = mount_sse_once(
                    &model_server,
                    sse(vec![
                        ev_response_created("quota-consolidation"),
                        ev_assistant_message("quota-result", "memory complete"),
                        ev_completed("quota-consolidation"),
                    ]),
                )
                .await;
                trigger_memories_startup(&test).await;
                // Consolidation starts only after the startup quota request finishes.
                wait_for_single_request(&phase2).await;
                shutdown_test_codex(&test).await?;
            }
        }
        return Ok(());
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/agent/register"))
        .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
            "runtime_agent_instance_id": "runtime-memory", "agent_host_id": "host",
            "actor": {"kind": "chatgpt", "user_id": "actor", "account_id": "account_id"}
        })))
        .expect(/*r*/ 1)
        .mount(&server)
        .await;
    let quota = json!({"plan_type": "plus", "rate_limit": {
        "allowed": true, "limit_reached": false,
        "primary_window": {"used_percent": 0, "limit_window_seconds": 300,
            "reset_after_seconds": 60, "reset_at": 2000000000}
    }});
    for url in ["/backend-api/wham/usage", "/custom/backend-api/wham/usage"] {
        Mock::given(method("GET"))
            .and(path(url))
            .respond_with(ResponseTemplate::new(/*s*/ 200).set_body_json(quota.clone()))
            .expect(/*r*/ 2)
            .mount(&server)
            .await;
    }
    run_harness_through_proxy(
        &server,
        "startup_tests::memories_startup_uses_thread_runtime_and_keeps_custom_destinations_independent",
        /*realtime_target*/ None,
    )
    .await?;
    let requests = server.received_requests().await.unwrap();
    let quota_requests = requests
        .iter()
        .filter(|r| r.url.path() == "/backend-api/wham/usage")
        .collect::<Vec<_>>();
    assert_eq!(quota_requests.len(), 2);
    let mut dual = 0;
    for request in quota_requests {
        assert_eq!(request.headers["chatgpt-account-id"], "account_id");
        let authorization = request.headers["authorization"].to_str()?;
        let proof = if let Some(proof) = request.headers.get("x-openai-agent-assertion") {
            dual += 1;
            assert_eq!(authorization, format!("Bearer {token}"));
            proof.to_str()?
        } else {
            authorization.strip_prefix("AgentAssertion ").unwrap()
        };
        let payload: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(proof.split('.').nth(/*n*/ 2).unwrap())?,
        )?;
        assert_eq!(payload["runtime_agent_instance"], "runtime-memory");
    }
    assert_eq!(dual, 1);
    for request in requests
        .iter()
        .filter(|r| r.url.path().starts_with("/custom/"))
    {
        assert_eq!(request.headers["authorization"], format!("Bearer {token}"));
        assert!(!request.headers.contains_key("x-openai-agent-assertion"));
    }
    server.verify().await;
    Ok(())
}
