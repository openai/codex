#![allow(warnings, clippy::all)]

use super::*;
use crate::ResponseItemEnvelope;
use crate::RolloutItem;
use crate::RolloutLine;
use crate::config::RolloutConfig;
use chrono::TimeZone;
use codex_protocol::SanitizedGitUrl;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentMessageEvent;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HistoryPosition;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TokenCountEvent;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::UserMessageEvent;
use codex_protocol::security_risk::SecurityRiskScore;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;
use uuid::Uuid;

fn test_config(codex_home: &Path) -> RolloutConfig {
    RolloutConfig {
        codex_home: codex_home.to_path_buf(),
        sqlite: codex_state::SqliteConfig::new_for_testing(codex_home.abs()),
        cwd: codex_home.to_path_buf(),
        model_provider_id: "test-provider".to_string(),
        generate_memories: true,
    }
}

fn paginated_session_meta_item(thread_id: ThreadId, cwd: &Path) -> RolloutItem {
    RolloutItem::SessionMeta(Box::new(SessionMetaLine {
        meta: SessionMeta {
            session_id: thread_id.into(),
            id: thread_id,
            timestamp: "2026-07-09T00:00:00Z".to_string(),
            cwd: cwd.to_path_buf(),
            originator: "test".to_string(),
            cli_version: "test".to_string(),
            source: SessionSource::Exec,
            history_mode: ThreadHistoryMode::Paginated,
            ..SessionMeta::default()
        },
        git: None,
    }))
}

fn agent_message_item(message: &str) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
        file_environment: None,
        moderation: None,
        message: message.to_string(),
        phase: None,
        memory_citation: None,
        delivery: None,
        questions: None,
    }))
}

fn write_paginated_rollout(
    path: &Path,
    thread_id: ThreadId,
    subsequent_ordinals: &[u64],
) -> std::io::Result<()> {
    let mut records = vec![RolloutLine {
        timestamp: "2026-07-09T00:00:00Z".to_string(),
        ordinal: Some(0),
        item: paginated_session_meta_item(thread_id, path.parent().unwrap_or(path)),
    }];
    records.extend(
        subsequent_ordinals
            .iter()
            .enumerate()
            .map(|(index, ordinal)| RolloutLine {
                timestamp: format!("2026-07-09T00:00:{:02}Z", index + 1),
                ordinal: Some(*ordinal),
                item: agent_message_item(format!("message-{index}").as_str()),
            }),
    );
    let jsonl = records
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    fs::write(path, format!("{jsonl}\n"))
}

fn read_rollout_lines(path: &Path) -> std::io::Result<Vec<RolloutLine>> {
    fs::read_to_string(path)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| crate::parse_rollout_line(line).map_err(std::io::Error::other))
        .collect()
}

fn write_session_file(root: &Path, ts: &str, uuid: Uuid) -> std::io::Result<PathBuf> {
    let day_dir = root.join("sessions/2025/01/03");
    fs::create_dir_all(&day_dir)?;
    let path = day_dir.join(format!("rollout-{ts}-{uuid}.jsonl"));
    let mut file = File::create(&path)?;
    let meta = serde_json::json!({
        "timestamp": ts,
        "type": "session_meta",
        "payload": {
            "session_id": uuid,
            "id": uuid,
            "timestamp": ts,
            "cwd": ".",
            "originator": "test_originator",
            "cli_version": "test_version",
            "source": "cli",
            "model_provider": "test-provider",
        },
    });
    writeln!(file, "{meta}")?;
    let user_event = serde_json::json!({
        "timestamp": ts,
        "type": "event_msg",
        "payload": {
            "type": "user_message",
            "message": "Hello from user",
            "kind": "plain",
        },
    });
    writeln!(file, "{user_event}")?;
    Ok(path)
}

#[test]
fn append_repair_terminates_nonempty_rollout_tail() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let rollout_path = home.path().join("rollout.jsonl");
    fs::write(&rollout_path, b"{\"type\":\"event_msg\"}")?;
    drop(open_log_file(&rollout_path)?);
    drop(open_log_file(&rollout_path)?);

    assert_eq!(fs::read(&rollout_path)?, b"{\"type\":\"event_msg\"}\n");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn session_files_are_private_on_creation_and_preserve_existing_modes() -> std::io::Result<()>
{
    use std::os::unix::fs::PermissionsExt;

    // Use a subprocess so a fixed umask cannot affect other tests.
    const CHILD: &str = "CODEX_TEST_SESSION_FILE_PERMISSIONS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", "umask 022; exec \"$@\"", "sh"])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "recorder::tests::session_files_are_private_on_creation_and_preserve_existing_modes",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "{output:?}"
        );
        return Ok(());
    }

    let mode = |path: &Path| -> std::io::Result<u32> {
        Ok(fs::metadata(path)?.permissions().mode() & 0o777)
    };
    let home = TempDir::new()?;
    let sessions = home.path().join(SESSIONS_SUBDIR);
    let day = sessions.join("2026/01/03");
    let rollout = day.join("rollout.jsonl");
    drop(open_log_file(&rollout)?);
    assert_eq!(mode(&rollout)?, 0o600);
    for dir in day.ancestors().take_while(|dir| *dir != home.path()) {
        assert_eq!(mode(dir)?, 0o700, "{}", dir.display());
    }

    fs::set_permissions(&sessions, fs::Permissions::from_mode(0o750))?;
    fs::set_permissions(&rollout, fs::Permissions::from_mode(0o640))?;
    drop(open_log_file(&rollout)?);
    drop(open_rollout_for_append(&rollout, /*writer_lock*/ None).await?);
    assert_eq!((mode(&sessions)?, mode(&rollout)?), (0o750, 0o640));

    let index = home.path().join("session_index.jsonl");
    crate::append_thread_name(home.path(), ThreadId::new(), "kept").await?;
    assert_eq!(mode(&index)?, 0o600);

    for existing_mode in [0o600, 0o640] {
        fs::set_permissions(&index, fs::Permissions::from_mode(existing_mode))?;
        let removed_id = ThreadId::new();
        crate::append_thread_name(home.path(), removed_id, "removed").await?;
        assert_eq!(mode(&index)?, existing_mode);
        crate::remove_thread_name_entries(home.path(), removed_id).await?;
        assert_eq!(mode(&index)?, existing_mode);
    }
    Ok(())
}

#[tokio::test]
async fn opening_existing_rollout_preserves_modified_time() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let rollout_path = home.path().join("rollout.jsonl");
    write_paginated_rollout(&rollout_path, ThreadId::default(), &[])?;
    let modified = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::options()
        .write(true)
        .open(&rollout_path)?
        .set_times(std::fs::FileTimes::new().set_modified(modified))?;

    drop(open_log_file(&rollout_path)?);
    assert_eq!(fs::metadata(&rollout_path)?.modified()?, modified);

    drop(open_rollout_for_append(&rollout_path, /*writer_lock*/ None).await?);
    assert_eq!(fs::metadata(&rollout_path)?.modified()?, modified);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn open_log_file_materializes_rollout_when_acl_denies_timestamp_changes() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let rollout_path = home.path().join("rollout.jsonl");
    let compressed_path = rollout_path.with_extension("jsonl.zst");
    fs::write(
        &compressed_path,
        zstd::stream::encode_all(&b"original\n"[..], 0)?,
    )?;
    let acl = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone deny writeattr"])
        .arg(&compressed_path)
        .output()?;
    assert!(acl.status.success(), "{acl:?}");

    let mut file = open_log_file(&rollout_path)?;
    file.write_all(b"appended\n")?;
    drop(file);

    assert!(!compressed_path.exists());
    assert_eq!(fs::read(&rollout_path)?, b"original\nappended\n");
    Ok(())
}

#[tokio::test]
async fn state_db_init_backfills_before_returning() -> anyhow::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let uuid = Uuid::new_v4();
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = home.path().join(format!(
        "sessions/2026/01/27/rollout-2026-01-27T12-34-56-{uuid}.jsonl"
    ));
    let parent = rollout_path
        .parent()
        .expect("rollout path should have parent");
    fs::create_dir_all(parent)?;

    let session_meta_line = SessionMetaLine {
        meta: SessionMeta {
            account_scoped: false,
            attached_thread: false,
            creator_user_id: None,
            creator_account_id: None,
            session_id: thread_id.into(),
            id: thread_id,
            forked_from_id: None,
            forked_from_ordinal_exclusive: None,
            parent_thread_id: None,
            timestamp: "2026-01-27T12:34:56Z".to_string(),
            cwd: home.path().to_path_buf(),
            runtime_workspace_roots: None,
            originator: "test".to_string(),
            cli_version: "test".to_string(),
            source: SessionSource::Cli,
            thread_source: None,
            agent_path: None,
            agent_nickname: None,
            agent_role: None,
            model_provider: None,
            base_instructions: None,
            dynamic_tools: None,
            selected_capability_roots: Vec::new(),
            memory_mode: None,
            history_mode: Default::default(),
            history_base: None,
            subagent_history_start_ordinal: None,
            multi_agent_version: None,
            short_environment_ids: false,
            context_window: None,
        },
        git: None,
    };
    let lines = [
        RolloutLine {
            timestamp: "2026-01-27T12:34:56Z".to_string(),
            ordinal: None,
            item: RolloutItem::SessionMeta(Box::new(session_meta_line)),
        },
        RolloutLine {
            timestamp: "2026-01-27T12:34:57Z".to_string(),
            ordinal: None,
            item: RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "hello from startup backfill".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
                ..Default::default()
            })),
        },
    ];
    let jsonl = lines
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    fs::write(&rollout_path, format!("{jsonl}\n"))?;

    let runtime = crate::state_db::init(&test_config(home.path()))
        .await
        .expect("state db should initialize");

    let metadata = runtime
        .get_thread(thread_id)
        .await?
        .expect("thread should be backfilled before init returns");
    assert_eq!(metadata.rollout_path, rollout_path);
    assert_eq!(
        runtime.get_backfill_state().await?.status,
        codex_state::BackfillStatus::Complete
    );

    Ok(())
}

#[tokio::test]
async fn load_rollout_items_defaults_legacy_session_id() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let rollout_path = home.path().join("rollout.jsonl");
    let mut file = File::create(&rollout_path)?;
    let thread_id = ThreadId::new();
    let ts = "2025-01-03T12:00:00Z";

    writeln!(
        file,
        "{}",
        serde_json::json!({
            "timestamp": ts,
            "type": "session_meta",
            "payload": {
                "id": thread_id,
                "timestamp": ts,
                "cwd": ".",
                "originator": "test_originator",
                "cli_version": "test_version",
                "source": "cli",
                "model_provider": "test-provider",
            },
        })
    )?;
    writeln!(
        file,
        "{}",
        serde_json::json!({
            "timestamp": ts,
            "type": "response_item",
            "payload": {
                "type": "ghost_snapshot",
                "ghost_commit": {
                    "id": "deadbeef",
                    "preexisting_untracked_dirs": [],
                    "preexisting_untracked_files": [],
                },
            },
        })
    )?;
    writeln!(
        file,
        "{}",
        serde_json::json!({
            "timestamp": ts,
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [
                    {
                        "type": "output_text",
                        "text": "hello",
                    }
                ],
            },
        })
    )?;

    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;

    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 0);
    assert_eq!(items.len(), 2);
    let RolloutItem::SessionMeta(session_meta) = &items[0] else {
        panic!("expected session metadata");
    };
    assert_eq!(session_meta.meta.session_id, SessionId::from(thread_id));
    assert!(matches!(
        items[1],
        RolloutItem::ResponseItem(ResponseItemEnvelope {
            item: ResponseItem::Message { .. },
            ..
        })
    ));

    Ok(())
}

#[tokio::test]
async fn load_rollout_items_ignores_unknown_fork_source_history_mode() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let uuid = Uuid::new_v4();
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("thread id");
    let rollout_path = write_session_file(home.path(), "2025-01-03T12-00-00", uuid)?;
    let mut file = fs::OpenOptions::new().append(true).open(&rollout_path)?;
    let source_uuid = Uuid::new_v4();
    writeln!(
        file,
        "{}",
        serde_json::json!({
            "timestamp": "2025-01-03T12:00:01Z",
            "type": "session_meta",
            "payload": {
                "session_id": source_uuid,
                "id": source_uuid,
                "timestamp": "2025-01-03T12:00:01Z",
                "cwd": ".",
                "originator": "test_originator",
                "cli_version": "test_version",
                "source": "cli",
                "model_provider": "test-provider",
                "history_mode": "future",
            },
        })
    )?;

    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;

    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 1);
    assert_eq!(items.len(), 2);
    Ok(())
}

#[tokio::test]
async fn load_rollout_items_preserves_legacy_guardian_assessment_lines() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let rollout_path = home.path().join("rollout.jsonl");
    let mut file = File::create(&rollout_path)?;
    let thread_id = ThreadId::new();
    let ts = "2025-01-03T12:00:00Z";

    writeln!(
        file,
        "{}",
        serde_json::json!({
            "timestamp": ts,
            "type": "session_meta",
            "payload": {
                "session_id": thread_id,
                "id": thread_id,
                "timestamp": ts,
                "cwd": ".",
                "originator": "test_originator",
                "cli_version": "test_version",
                "source": "cli",
                "model_provider": "test-provider",
            },
        })
    )?;
    writeln!(
        file,
        "{}",
        serde_json::json!({
            "timestamp": ts,
            "type": "event_msg",
            "payload": {
                "type": "guardian_assessment",
                "id": "guardian-1",
                "turn_id": "turn-1",
                "status": "in_progress",
                "action": {
                    "type": "command",
                    "source": "shell",
                    "command": "rm -rf /tmp/guardian",
                    "cwd": if cfg!(windows) { r"C:\tmp" } else { "/tmp" },
                },
            },
        })
    )?;

    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;

    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 0);
    assert_eq!(items.len(), 2);
    let RolloutItem::EventMsg {
        event: EventMsg::GuardianAssessment(assessment),
        ..
    } = &items[1]
    else {
        panic!("expected guardian assessment rollout item");
    };
    assert_eq!(assessment.id, "guardian-1");
    assert_eq!(assessment.turn_id, "turn-1");
    assert_eq!(assessment.started_at_ms, 0);

    Ok(())
}

#[tokio::test]
async fn load_rollout_items_preserves_security_risk_scores() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let rollout_path = home.path().join("rollout.jsonl");
    let thread_id = ThreadId::new();
    let security_risk = SecurityRiskScore {
        scores: BTreeMap::from([
            ("action_risk".to_string(), 0.76),
            ("data_exfiltration".to_string(), 0.31),
        ]),
        call_id: Some("call-1".to_owned()),
        action: Some(serde_json::json!({"path": "README.md", "tool": "read_file"})),
        sampled_at: None,
    };
    let security_risk_item = RolloutItem::SecurityRiskScore(security_risk.clone());

    let mut file = File::create(&rollout_path)?;
    for (ordinal, item) in [
        paginated_session_meta_item(thread_id, home.path()),
        security_risk_item,
    ]
    .into_iter()
    .enumerate()
    {
        let line = RolloutLine {
            timestamp: "2026-07-09T00:00:00Z".to_string(),
            ordinal: Some(ordinal as u64),
            item,
        };
        writeln!(
            file,
            "{}",
            serde_json::to_string(&line).map_err(std::io::Error::other)?
        )?;
    }

    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;

    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 0);
    assert_eq!(items.len(), 2);
    let RolloutItem::SecurityRiskScore(persisted_security_risk) = &items[1] else {
        panic!("expected security risk score rollout item");
    };
    assert_eq!(persisted_security_risk, &security_risk);

    Ok(())
}

#[tokio::test]
async fn load_rollout_items_filters_legacy_ghost_snapshots_from_compaction_history()
-> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let rollout_path = home.path().join("rollout.jsonl");
    let mut file = File::create(&rollout_path)?;
    let thread_id = ThreadId::new();
    let ts = "2025-01-03T12:00:00Z";

    writeln!(
        file,
        "{}",
        serde_json::json!({
            "timestamp": ts,
            "type": "session_meta",
            "payload": {
                "session_id": thread_id,
                "id": thread_id,
                "timestamp": ts,
                "cwd": ".",
                "originator": "test_originator",
                "cli_version": "test_version",
                "source": "cli",
                "model_provider": "test-provider",
            },
        })
    )?;
    writeln!(
        file,
        "{}",
        serde_json::json!({
            "timestamp": ts,
            "type": "compacted",
            "payload": {
                "message": "summary",
                "replacement_history": [
                    {
                        "type": "message",
                        "role": "assistant",
                        "content": [
                            {
                                "type": "output_text",
                                "text": "kept",
                            }
                        ],
                    },
                    {
                        "type": "ghost_snapshot",
                        "ghost_commit": {
                            "id": "deadbeef",
                            "preexisting_untracked_dirs": [],
                            "preexisting_untracked_files": [],
                        },
                    }
                ],
            },
        })
    )?;

    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;

    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 0);
    assert_eq!(items.len(), 2);
    let RolloutItem::Compacted(compacted) = &items[1] else {
        panic!("expected compacted rollout item");
    };
    let replacement_history = compacted
        .replacement_history
        .as_ref()
        .expect("replacement history");
    assert_eq!(replacement_history.len(), 1);
    assert!(matches!(
        &replacement_history[0],
        ResponseItemEnvelope {
            item: ResponseItem::Message { .. },
            ..
        }
    ));

    Ok(())
}

#[test]
fn strip_legacy_ghost_snapshot_keeps_checkpoint_metadata_aligned() {
    let mut value = serde_json::json!({
        "type": "compacted",
        "payload": {
            "message": "summary",
            "replacement_history": [
                {"type": "message", "role": "assistant", "content": []},
                {"type": "ghost_snapshot", "ghost_commit": {"id": "deadbeef"}},
                {"type": "message", "role": "user", "content": []}
            ],
            "replacement_history_metadata": [
                {"slot": "assistant"},
                {"slot": "ghost"},
                {"slot": "user"}
            ]
        }
    });

    assert!(!strip_legacy_ghost_snapshot_rollout_line(&mut value));
    assert_eq!(
        value["payload"]["replacement_history"],
        serde_json::json!([
            {"type": "message", "role": "assistant", "content": []},
            {"type": "message", "role": "user", "content": []}
        ])
    );
    assert_eq!(
        value["payload"]["replacement_history_metadata"],
        serde_json::json!([
            {"slot": "assistant"},
            {"slot": "user"}
        ])
    );
}

#[tokio::test]
async fn recorder_preserves_additional_tools_in_both_history_modes() -> std::io::Result<()> {
    for history_mode in [ThreadHistoryMode::Legacy, ThreadHistoryMode::Paginated] {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let thread_id = ThreadId::new();
        let recorder = RolloutRecorder::new(
            &config,
            RolloutRecorderParams::new(
                thread_id,
                /*forked_from_id*/ None,
                /*parent_thread_id*/ None,
                SessionSource::Exec,
                /*thread_source*/ None,
                "test_originator".to_string(),
                BaseInstructions::default(),
                Vec::new(),
            )
            .with_history_mode(history_mode),
        )
        .await?;
        let item = RolloutItem::ResponseItem(
            ResponseItem::AdditionalTools {
                id: None,
                role: "developer".to_string(),
                tools: Arc::from([serde_json::json!({
                    "type": "namespace",
                    "name": "functions",
                    "description": "Available tools.",
                    "tools": [{"type": "function", "name": "lookup",
                        "description": "Look up a value.",
                        "parameters": {"type": "object", "properties": {}}}]
                })]),
            }
            .into(),
        );
        let persisted = crate::persisted_rollout_items(std::slice::from_ref(&item), history_mode);
        recorder.record_canonical_items(&persisted).await?;
        recorder.flush().await?;
        let (items, loaded_thread_id, parse_errors) =
            RolloutRecorder::load_rollout_items(recorder.rollout_path()).await?;
        assert_eq!(loaded_thread_id, Some(thread_id));
        assert_eq!(parse_errors, 0);
        assert_eq!(
            serde_json::to_value(&items[1..])?,
            serde_json::to_value([item])?
        );
        recorder.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recorder_materializes_on_flush_with_pending_items() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let session_id = SessionId::default();
    let thread_id = ThreadId::new();
    let initial_window_id = codex_protocol::ContextWindowId::new_uuid_v7();
    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::new(
            thread_id,
            /*forked_from_id*/ None,
            /*parent_thread_id*/ None,
            SessionSource::Exec,
            /*thread_source*/ None,
            "test_originator".to_string(),
            BaseInstructions::default(),
            Vec::new(),
        )
        .with_session_id(session_id)
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_initial_window_id(initial_window_id.clone()),
    )
    .await?;

    let rollout_path = recorder.rollout_path().to_path_buf();
    assert!(
        !rollout_path.exists(),
        "rollout file should not exist before the first recordable item"
    );

    recorder
        .record_canonical_items(&[RolloutItem::EventMsg(EventMsg::AgentMessage(
            AgentMessageEvent {
                file_environment: None,
                moderation: None,
                message: "buffered-event".to_string(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            },
        ))])
        .await?;
    recorder.flush().await?;
    assert!(
        rollout_path.exists(),
        "flush with pending items should materialize the rollout"
    );

    recorder
        .record_canonical_items(&[RolloutItem::EventMsg(EventMsg::UserMessage(
            UserMessageEvent {
                client_id: None,
                message: "first-user-message".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
                ..Default::default()
            },
        ))])
        .await?;
    recorder.flush().await?;

    recorder.persist().await?;
    // Second call verifies `persist()` is idempotent after materialization.
    recorder.persist().await?;
    assert!(rollout_path.exists(), "rollout file should be materialized");

    let text = std::fs::read_to_string(&rollout_path)?;
    let lines = read_rollout_lines(&rollout_path)?;
    assert_eq!(
        lines.iter().map(|line| line.ordinal).collect::<Vec<_>>(),
        vec![Some(0), Some(1), Some(2)]
    );
    let first_line = text.lines().next().expect("session metadata line");
    let session_meta = crate::parse_rollout_line(first_line)?;
    let RolloutItem::SessionMeta(session_meta) = session_meta.item else {
        panic!("expected session metadata in rollout");
    };
    assert_eq!(session_meta.meta.session_id, session_id);
    assert_eq!(session_meta.meta.history_mode, ThreadHistoryMode::Paginated);
    assert_eq!(
        session_meta
            .meta
            .context_window
            .map(|window| window.window_id),
        Some(initial_window_id)
    );
    let buffered_idx = text
        .find("buffered-event")
        .expect("buffered event in rollout");
    let user_idx = text
        .find("first-user-message")
        .expect("first user message in rollout");
    assert!(
        buffered_idx < user_idx,
        "buffered items should preserve ordering"
    );
    let text_after_second_persist = std::fs::read_to_string(&rollout_path)?;
    assert_eq!(text_after_second_persist, text);

    recorder.shutdown().await?;
    Ok(())
}

async fn append_rollout_image(home: &Path, path: &Path) -> std::io::Result<()> {
    let recorder = RolloutRecorder::new(
        &test_config(home),
        RolloutRecorderParams::resume(path.to_path_buf())
            .with_image_mode(RolloutImageMode::BlobReferences),
    )
    .await?;
    recorder
        .record_canonical_items(&[RolloutItem::EventMsg(EventMsg::UserMessage(
            UserMessageEvent {
                images: Some(vec![Arc::from("data:image/png;base64,aW1hZ2U=")]),
                ..Default::default()
            },
        ))])
        .await?;
    recorder.flush().await?;
    recorder.shutdown().await
}

#[tokio::test]
async fn only_the_local_writer_with_a_writable_database_externalizes_images() -> std::io::Result<()>
{
    let home = TempDir::new()?;
    let other = TempDir::new()?;
    let path = home
        .path()
        .join(SESSIONS_SUBDIR)
        .join("2026/07/09/rollout.jsonl");
    fs::create_dir_all(path.parent().expect("session directory"))?;
    write_paginated_rollout(&path, ThreadId::new(), &[])?;

    fs::write(home.path().join("rollout-images"), "not a directory")?;
    append_rollout_image(home.path(), &path).await?;
    fs::remove_file(home.path().join("rollout-images"))?;
    append_rollout_image(home.path(), &path).await?;
    append_rollout_image(other.path(), &path).await?;

    let undated = home.path().join(SESSIONS_SUBDIR).join("rollout.jsonl");
    write_paginated_rollout(&undated, ThreadId::new(), &[])?;
    append_rollout_image(home.path(), &undated).await?;
    assert!(fs::read_to_string(undated)?.contains("data:image/png;base64,aW1hZ2U="));

    let persisted = fs::read_to_string(&path)?;
    assert_eq!(persisted.matches(r#""pointer":"#).count(), 1);
    assert_eq!(
        persisted.matches("data:image/png;base64,aW1hZ2U=").count(),
        2
    );
    assert!(!crate::image_db_path(other.path()).exists());
    // Keep a reader open: Windows cannot rename the database while SQLite holds it.
    // A non-file journal makes the store unavailable without moving the database.
    let _reader = crate::RolloutImageDb::open_read_only(home.path()).await?;
    let journal = crate::image_db_path(home.path())
        .with_file_name(format!("{}-journal", crate::IMAGE_DB_FILENAME));
    fs::create_dir(&journal)?;
    let (items, _, _) = RolloutRecorder::load_rollout_items(&path).await?;
    assert!(!serde_json::to_string(&items)?.contains(crate::images::IMAGE_REFERENCE_PREFIX));
    assert!(!serde_json::to_string(&items[2])?.contains("aW1hZ2U="));
    assert_eq!(fs::read_to_string(&path)?, persisted);
    fs::remove_dir(&journal)?;
    let (items, _, _) = RolloutRecorder::load_rollout_items(&path).await?;
    assert!(serde_json::to_string(&items[2])?.contains("aW1hZ2U="));
    assert_eq!(fs::read_to_string(&path)?, persisted);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn linked_session_roots_keep_images_inline() -> std::io::Result<()> {
    for (root, target, relative_path) in [
        (SESSIONS_SUBDIR, SESSIONS_SUBDIR, "2026/07/09/rollout.jsonl"),
        (
            ARCHIVED_SESSIONS_SUBDIR,
            ARCHIVED_SESSIONS_SUBDIR,
            "rollout.jsonl",
        ),
        (
            SESSIONS_SUBDIR,
            "shared-rollouts",
            "2026/07/09/rollout.jsonl",
        ),
    ] {
        let home = TempDir::new()?;
        let source = TempDir::new()?;
        let source_root = source.path().join(target);
        let source_path = source_root.join(relative_path);
        fs::create_dir_all(source_path.parent().expect("session directory"))?;
        write_paginated_rollout(&source_path, ThreadId::new(), &[])?;
        let linked_root = home.path().join(root);
        std::os::unix::fs::symlink(&source_root, &linked_root)?;
        let linked_path = linked_root.join(relative_path);
        if root == target {
            assert_eq!(
                rollout_image_home(home.path(), &linked_path).await?,
                rollout_image_home(source.path(), &source_path).await?
            );
        }
        append_rollout_image(home.path(), &linked_path).await?;
        assert!(fs::read_to_string(source_path)?.contains("data:image/png;base64,aW1hZ2U="));
        assert!(!crate::image_db_path(home.path()).exists());
        assert!(!crate::image_db_path(source.path()).exists());
    }
    Ok(())
}

#[tokio::test]
async fn rollout_image_owner_uses_only_canonical_first_header() -> std::io::Result<()> {
    let home = TempDir::new()?;
    let thread_id = ThreadId::new();
    let path = home.path().join("rollout.jsonl");
    write_paginated_rollout(&path, thread_id, &[])?;
    let mut copied = read_rollout_lines(&path)?.remove(0);
    copied.item = paginated_session_meta_item(ThreadId::new(), home.path());
    let mut file = fs::OpenOptions::new().append(true).open(&path)?;
    writeln!(file, "{}", serde_json::to_string(&copied)?)?;
    let owner = crate::RolloutImageOwner::new(thread_id.into(), thread_id);
    assert_eq!(rollout_image_owner(&path).await?, owner);

    #[cfg(unix)]
    for root in [SESSIONS_SUBDIR, ARCHIVED_SESSIONS_SUBDIR] {
        let target = TempDir::new()?;
        let linked_root = home.path().join(root);
        std::os::unix::fs::symlink(target.path(), &linked_root)?;
        let linked_path = linked_root.join("rollout.jsonl");
        fs::copy(&path, &linked_path)?;
        let (_, owner_home) = rollout_image_home(home.path(), &linked_path).await?;
        assert_eq!(owner_home, fs::canonicalize(home.path())?);
    }
    Ok(())
}

#[tokio::test]
async fn rollout_image_owner_ignores_untrusted_image_urls_before_header() -> std::io::Result<()> {
    for image_url in [
        "data:image/png;base64,aGVsbG8=",
        "@codex-rollout-image:untrusted",
    ] {
        let home = TempDir::new().expect("temp dir");
        let thread_id = ThreadId::new();
        let path = home.path().join("rollout.jsonl");
        write_paginated_rollout(&path, thread_id, &[])?;
        let header = fs::read_to_string(&path)?;
        let item = RolloutLine {
            timestamp: "2026-08-12T00:00:00Z".to_string(),
            ordinal: None,
            item: RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                message: "pre-header image".to_string(),
                images: Some(vec![Arc::from(image_url)]),
                ..Default::default()
            })),
        };
        fs::write(
            &path,
            format!("{}\n{header}", serde_json::to_string(&item)?),
        )?;

        let result = rollout_image_owner(&path).await;
        let owner = crate::RolloutImageOwner::new(thread_id.into(), thread_id);
        assert_eq!(result?, owner);
    }
    Ok(())
}

#[tokio::test]
async fn referenced_paginated_rollout_starts_at_history_cutoff_and_resumes() -> std::io::Result<()>
{
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let history_base = HistoryPosition {
        thread_id: ThreadId::new(),
        end_ordinal_exclusive: 41,
        end_byte_offset: 1,
    };
    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::new(
            ThreadId::new(),
            Some(history_base.thread_id),
            /*parent_thread_id*/ None,
            SessionSource::Exec,
            /*thread_source*/ None,
            "test_originator".to_string(),
            BaseInstructions::default(),
            Vec::new(),
        )
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_history_base(Some(history_base))
        .with_forked_from_ordinal_exclusive(Some(history_base.end_ordinal_exclusive)),
    )
    .await?;
    let rollout_path = recorder.rollout_path().to_path_buf();
    let initial_meta = recorder
        .unpersisted_session_meta()
        .await?
        .expect("new rollout retains its creation metadata");
    assert!(!rollout_path.exists());
    recorder.persist().await?;
    assert!(recorder.unpersisted_session_meta().await?.is_none());
    recorder.shutdown().await?;

    let meta = crate::read_session_meta_line(&rollout_path).await?.meta;
    assert_eq!(
        serde_json::to_value(&initial_meta)?,
        serde_json::to_value(&meta)?
    );
    assert_eq!(
        meta.forked_from_ordinal_exclusive,
        Some(history_base.end_ordinal_exclusive)
    );

    let resumed =
        RolloutRecorder::new(&config, RolloutRecorderParams::resume(rollout_path.clone())).await?;
    assert!(resumed.unpersisted_session_meta().await?.is_none());
    resumed
        .record_canonical_items(&[agent_message_item("first child record")])
        .await?;
    resumed.flush().await?;
    resumed.shutdown().await?;

    let resumed =
        RolloutRecorder::new(&config, RolloutRecorderParams::resume(rollout_path.clone())).await?;
    resumed
        .record_canonical_items(&[agent_message_item("second child record")])
        .await?;
    resumed.flush().await?;
    assert_eq!(
        read_rollout_lines(&rollout_path)?
            .into_iter()
            .map(|line| line.ordinal)
            .collect::<Vec<_>>(),
        vec![Some(41), Some(42), Some(43)]
    );
    resumed.shutdown().await
}

#[tokio::test]
async fn rollout_id_preserves_session_meta_thread_id() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let thread_id = ThreadId::new();
    let rollout_id = ThreadId::new();
    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::new(
            thread_id,
            /*forked_from_id*/ None,
            /*parent_thread_id*/ None,
            SessionSource::Exec,
            /*thread_source*/ None,
            "test_originator".to_string(),
            BaseInstructions::default(),
            Vec::new(),
        )
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_rollout_id(rollout_id),
    )
    .await?;
    let rollout_path = recorder.rollout_path().to_path_buf();
    recorder.persist().await?;
    recorder.shutdown().await?;

    let replacement_suffix = format!("-{thread_id}_{rollout_id}.jsonl");
    assert!(
        rollout_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(replacement_suffix.as_str()))
    );
    assert_eq!(
        crate::rollout_id_from_path(rollout_path.as_path()),
        Some(rollout_id)
    );
    let RolloutItem::SessionMeta(meta_line) = &read_rollout_lines(&rollout_path)?[0].item else {
        panic!("first rollout item should be session metadata");
    };
    assert_eq!(meta_line.meta.id, thread_id);
    Ok(())
}

#[tokio::test]
async fn recorder_omits_ordinals_from_legacy_rollouts() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::new(
            ThreadId::new(),
            /*forked_from_id*/ None,
            /*parent_thread_id*/ None,
            SessionSource::Exec,
            /*thread_source*/ None,
            "test_originator".to_string(),
            BaseInstructions::default(),
            Vec::new(),
        )
        .with_image_mode(RolloutImageMode::BlobReferences),
    )
    .await?;
    recorder
        .record_canonical_items(&[
            agent_message_item("legacy"),
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                images: Some(vec![Arc::from("data:image/png;base64,aW1hZ2U=")]),
                ..Default::default()
            })),
        ])
        .await?;
    recorder.flush().await?;

    let path = recorder.rollout_path().to_path_buf();
    recorder.shutdown().await?;
    append_rollout_image(home.path(), &path).await?;
    let text = fs::read_to_string(path)?;
    assert_eq!(text.matches("data:image/png;base64,aW1hZ2U=").count(), 2);
    assert!(!crate::image_db_path(home.path()).exists());
    let values = text
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(values.iter().all(|value| value.get("ordinal").is_none()));
    Ok(())
}

#[tokio::test]
async fn resumed_empty_rollout_omits_ordinals() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let rollout_path = home.path().join("rollout.jsonl");
    File::create(&rollout_path)?;

    let recorder =
        RolloutRecorder::new(&config, RolloutRecorderParams::resume(rollout_path.clone())).await?;
    recorder
        .record_canonical_items(&[agent_message_item("legacy")])
        .await?;
    recorder.flush().await?;

    let text = fs::read_to_string(rollout_path)?;
    let values = text
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(values.iter().all(|value| value.get("ordinal").is_none()));

    recorder.shutdown().await
}

#[tokio::test]
async fn persist_reports_filesystem_error_and_retries_buffered_items() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let thread_id = ThreadId::new();
    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::new(
            thread_id,
            /*forked_from_id*/ None,
            /*parent_thread_id*/ None,
            SessionSource::Exec,
            /*thread_source*/ None,
            "test_originator".to_string(),
            BaseInstructions::default(),
            Vec::new(),
        ),
    )
    .await?;
    let rollout_path = recorder.rollout_path().to_path_buf();

    recorder
        .record_canonical_items(&[RolloutItem::EventMsg(EventMsg::AgentMessage(
            AgentMessageEvent {
                file_environment: None,
                moderation: None,
                message: "buffered-before-persist".to_string(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            },
        ))])
        .await?;
    let sessions_blocker_path = home.path().join("sessions");
    File::create(&sessions_blocker_path)?;

    let err = recorder
        .persist()
        .await
        .expect_err("blocked sessions directory should fail persist");
    assert_ne!(err.kind(), std::io::ErrorKind::Interrupted);
    assert!(
        !rollout_path.exists(),
        "failed persist should keep the rollout deferred"
    );

    fs::remove_file(sessions_blocker_path)?;
    recorder.flush().await?;
    let text = std::fs::read_to_string(&rollout_path)?;
    assert!(
        text.contains("buffered-before-persist"),
        "retry should preserve items buffered before the failed persist"
    );

    recorder.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn first_realtime_seal_requires_directory_sync_after_ordinary_writes() -> std::io::Result<()>
{
    use std::os::unix::fs::PermissionsExt;

    let home = TempDir::new()?;
    let config = test_config(home.path());
    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::new(
            ThreadId::new(),
            /*forked_from_id*/ None,
            /*parent_thread_id*/ None,
            SessionSource::Exec,
            /*thread_source*/ None,
            "test_originator".to_string(),
            BaseInstructions::default(),
            Vec::new(),
        ),
    )
    .await?;
    let parent = recorder.rollout_path().parent().expect("rollout directory");
    fs::create_dir_all(parent)?;
    // Creating and appending a file only needs write/search access to the directory.
    let permissions = fs::metadata(parent)?.permissions();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o300))?;
    recorder
        .record_canonical_items(&[agent_message_item("typed")])
        .await?;
    let ordinary_flush = recorder.flush().await;
    fs::set_permissions(parent, permissions)?;
    ordinary_flush?;

    let record = RolloutItem::RealtimeItem(codex_protocol::realtime::RealtimeItem {
        id: "opening".to_string(),
        realtime_session_id: "voice".to_string(),
        observed_at_ms: Some(1),
        content: codex_protocol::realtime::RealtimeItemContent::RealtimeSessionStarted,
    });
    recorder.record_canonical_items(&[record]).await?;
    // The open file still accepts writes. Only the directory barrier can see this failure.
    let moved = home.path().join("moved");
    fs::rename(parent, &moved)?;
    assert_eq!(
        recorder.flush().await.unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    fs::rename(moved, parent)?;
    recorder.flush().await?;
    recorder.shutdown().await
}

#[tokio::test]
async fn creation_meta_is_ready_only_after_the_first_line_is_flushed() -> std::io::Result<()> {
    let home = TempDir::new()?;
    let mut state = RolloutWriterState::deferred(
        home.path().join("rollout.jsonl"),
        SessionMeta {
            cwd: home.path().to_path_buf(),
            ..Default::default()
        },
        crate::RolloutGitInfo::CollectOnWrite,
        /*writer_lock*/ None,
        &test_config(home.path()),
        /*image_owner*/ None,
    );
    let task = Arc::clone(&state.writer_task);
    let flushed = task.creation_meta_flushed.as_ref().expect("new rollout");

    state.ensure_writer_open().await?;
    assert!(!flushed.load(Ordering::Acquire));

    state.write_session_meta_if_needed().await?;
    assert!(flushed.load(Ordering::Acquire));
    crate::read_session_meta_line(&state.rollout_path).await?;
    Ok(())
}

#[tokio::test]
async fn writer_state_retries_write_error_before_reporting_flush_success() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let thread_id = ThreadId::from_u128(/*value*/ 701);
    let owner = crate::RolloutImageOwner::new(thread_id.into(), thread_id);
    let uuid = Uuid::from_u128(/*v*/ 701);
    let rollout_path = write_session_file(home.path(), "2025-01-03T12-00-00", uuid)?;
    let read_only_file = std::fs::OpenOptions::new().read(true).open(&rollout_path)?;
    let mut state = RolloutWriterState {
        writer_task: Arc::default(),
        writer: Some(JsonlWriter {
            file: tokio::fs::File::from_std(read_only_file),
        }),
        deferred_creation: false,
        realtime_sync_pending: false,
        #[cfg(unix)]
        directories_to_sync: Vec::new(),
        pending_items: VecDeque::new(),
        meta: None,
        codex_home: home.path().to_path_buf(),
        rollout_path: rollout_path.clone(),
        ordinal_state: RolloutOrdinalState::Legacy,
        image_owner: Some(owner),
        sqlite: test_config(home.path()).sqlite,
        image_db: tokio::sync::OnceCell::new(),
        last_logged_error: None,
    };
    state.add_items(vec![RolloutItem::EventMsg(EventMsg::UserMessage(
        UserMessageEvent {
            message: "queued-after-writer-error".to_string(),
            images: Some(vec![Arc::from(format!(
                "data:image/png;base64,{}",
                "aW1h".repeat(/*n*/ 16_385)
            ))]),
            ..Default::default()
        },
    ))]);

    state.flush().await?;
    let text_after_retry = std::fs::read_to_string(&rollout_path)?;
    assert!(
        text_after_retry.contains("queued-after-writer-error"),
        "flush should retry after reopening and write buffered items"
    );
    assert!(text_after_retry.contains(r#""pointer":"#));
    let history = RolloutRecorder::load_rollout_items(&rollout_path).await?.0;
    assert!(history.iter().any(|item| matches!(item,
        RolloutItem::EventMsg { event: EventMsg::UserMessage(event), .. }
            if event.message == "queued-after-writer-error"
            && event.images.as_ref().is_some_and(|images| images[0].starts_with("data:image/"))
    )));
    Ok(())
}

#[tokio::test]
async fn resumed_paginated_rollout_continues_after_ordinal_gap() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let rollout_path = home.path().join("rollout.jsonl");
    write_paginated_rollout(&rollout_path, ThreadId::new(), &[4])?;

    let recorder =
        RolloutRecorder::new(&config, RolloutRecorderParams::resume(rollout_path.clone())).await?;
    recorder
        .record_canonical_items(&[agent_message_item("after-resume")])
        .await?;
    recorder.flush().await?;

    let lines = read_rollout_lines(&rollout_path)?;
    assert_eq!(
        lines.iter().map(|line| line.ordinal).collect::<Vec<_>>(),
        vec![Some(0), Some(4), Some(5)]
    );
    recorder.shutdown().await
}

#[tokio::test]
async fn resumed_paginated_rollout_continues_after_decimal_token_count() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let thread_id = ThreadId::new();
    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::new(
            thread_id,
            /*forked_from_id*/ None,
            /*parent_thread_id*/ None,
            SessionSource::Exec,
            /*thread_source*/ None,
            "test_originator".to_string(),
            BaseInstructions::default(),
            Vec::new(),
        )
        .with_history_mode(ThreadHistoryMode::Paginated),
    )
    .await?;
    let rollout_path = recorder.rollout_path().to_path_buf();
    recorder
        .record_canonical_items(&[RolloutItem::EventMsg(EventMsg::TokenCount(
            TokenCountEvent {
                info: None,
                rate_limits: Some(RateLimitSnapshot {
                    limit_id: None,
                    limit_name: None,
                    primary: Some(RateLimitWindow {
                        used_percent: 0.0,
                        window_minutes: Some(60),
                        resets_at: Some(1_800_000_000),
                    }),
                    secondary: None,
                    credits: None,
                    individual_limit: None,
                    spend_control_reached: None,
                    plan_type: None,
                    rate_limit_reached_type: None,
                    normal_model_slug: None,
                }),
            },
        ))])
        .await?;
    recorder.persist().await?;
    recorder.shutdown().await?;

    let resumed =
        RolloutRecorder::new(&config, RolloutRecorderParams::resume(rollout_path.clone())).await?;
    resumed
        .record_canonical_items(&[agent_message_item("after-resume")])
        .await?;
    resumed.shutdown().await?;

    let ordinals = read_rollout_lines(&rollout_path)?
        .into_iter()
        .map(|line| line.ordinal)
        .collect::<Vec<_>>();
    assert_eq!(ordinals, vec![Some(0), Some(1), Some(2)]);
    Ok(())
}

#[tokio::test]
async fn resumed_paginated_rollout_repairs_unsafe_tail() -> std::io::Result<()> {
    let valid_unterminated = serde_json::to_string(&RolloutLine {
        timestamp: "2026-07-09T00:00:05Z".to_string(),
        ordinal: Some(5),
        item: agent_message_item("valid unterminated"),
    })?;
    for (name, tail, expected_ordinals) in [
        (
            "valid unterminated",
            valid_unterminated,
            vec![Some(0), Some(4), Some(5), Some(6)],
        ),
        (
            "invalid unterminated",
            "{\"timestamp\":\"unterminated\"".to_string(),
            vec![Some(0), Some(4), Some(5)],
        ),
    ] {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let rollout_path = home.path().join("rollout.jsonl");
        write_paginated_rollout(&rollout_path, ThreadId::new(), &[4])?;
        let mut file = fs::OpenOptions::new().append(true).open(&rollout_path)?;
        write!(file, "{tail}")?;
        drop(file);

        let recorder =
            RolloutRecorder::new(&config, RolloutRecorderParams::resume(rollout_path.clone()))
                .await?;
        recorder
            .record_canonical_items(&[agent_message_item("after-tail-repair")])
            .await?;
        recorder.flush().await?;

        let contents = fs::read_to_string(&rollout_path)?;
        assert!(contents.ends_with('\n'), "{name} tail should be terminated");
        let ordinals = contents
            .lines()
            .filter_map(|line| crate::parse_rollout_line(line).ok())
            .map(|line| line.ordinal)
            .collect::<Vec<_>>();
        assert_eq!(
            ordinals, expected_ordinals,
            "unexpected ordinals after repairing {name} tail"
        );
        recorder.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn paginated_ordinal_overflow_fails_without_appending() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let rollout_path = home.path().join("rollout.jsonl");
    write_paginated_rollout(&rollout_path, ThreadId::new(), &[u64::MAX])?;
    let before = fs::read(&rollout_path)?;

    let recorder =
        RolloutRecorder::new(&config, RolloutRecorderParams::resume(rollout_path.clone())).await?;
    recorder
        .record_canonical_items(&[agent_message_item("overflow")])
        .await?;
    let err = recorder
        .flush()
        .await
        .expect_err("ordinal overflow should fail the append");
    assert!(err.to_string().contains("overflow"));
    assert_eq!(fs::read(&rollout_path)?, before);
    Ok(())
}

#[tokio::test]
async fn resumed_paginated_subagent_rollout_rejects_incomplete_prefix() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let rollout_path = home.path().join("rollout.jsonl");
    let thread_id = ThreadId::new();
    let mut session_meta = paginated_session_meta_item(thread_id, home.path());
    let RolloutItem::SessionMeta(meta_line) = &mut session_meta else {
        panic!("fixture should be session metadata");
    };
    meta_line.meta.subagent_history_start_ordinal = Some(3);
    let lines = [
        RolloutLine {
            timestamp: "2026-07-09T00:00:00Z".to_string(),
            ordinal: Some(0),
            item: session_meta,
        },
        RolloutLine {
            timestamp: "2026-07-09T00:00:01Z".to_string(),
            ordinal: Some(1),
            item: agent_message_item("partial inherited prefix"),
        },
    ];
    let jsonl = lines
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    fs::write(&rollout_path, format!("{jsonl}\n"))?;

    let err = match RolloutRecorder::new(&config, RolloutRecorderParams::resume(rollout_path)).await
    {
        Ok(_) => panic!("incomplete prefix should fail resume"),
        Err(err) => err,
    };

    assert!(err.to_string().contains("incomplete"));
    Ok(())
}

#[tokio::test]
async fn append_rollout_item_to_path_assigns_next_paginated_ordinal() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let rollout_path = home.path().join("rollout.jsonl");
    write_paginated_rollout(&rollout_path, ThreadId::new(), &[4])?;

    append_rollout_item_to_path(&rollout_path, &agent_message_item("offline")).await?;

    let lines = read_rollout_lines(&rollout_path)?;
    assert_eq!(lines.last().and_then(|line| line.ordinal), Some(5));
    Ok(())
}

#[tokio::test]
async fn discovery_without_database_skips_attached_threads_before_pagination() -> std::io::Result<()>
{
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());

    let newest = write_session_file(home.path(), "2025-01-03T12-00-00", Uuid::from_u128(9001))?;
    let middle = write_session_file(home.path(), "2025-01-02T12-00-00", Uuid::from_u128(9002))?;
    let _oldest = write_session_file(home.path(), "2025-01-01T12-00-00", Uuid::from_u128(9003))?;
    let parent = ThreadId::from_string(&Uuid::from_u128(9001).to_string()).unwrap();
    crate::append_thread_name(home.path(), parent, "shared title").await?;
    for (timestamp, uuid, mode) in [
        (
            "2025-01-04T12-00-00",
            Uuid::from_u128(9004),
            ThreadHistoryMode::Legacy,
        ),
        (
            "2025-01-03T06-00-00",
            Uuid::from_u128(9005),
            ThreadHistoryMode::Paginated,
        ),
    ] {
        let path = write_session_file(home.path(), timestamp, uuid)?;
        let mut lines = read_rollout_lines(&path)?;
        let RolloutItem::SessionMeta(meta) = &mut lines[0].item else {
            panic!("fixture must start with session metadata");
        };
        meta.meta.attached_thread = true;
        meta.meta.forked_from_id = Some(parent);
        meta.meta.history_mode = mode;
        let mut file = File::create(&path)?;
        for line in lines {
            writeln!(file, "{}", serde_json::to_string(&line)?)?;
        }
        let child = ThreadId::from_string(&uuid.to_string()).unwrap();
        crate::append_thread_name(home.path(), child, "shared title").await?;
        // Hiding discovery must not prevent opening an explicitly selected attached thread.
        assert_eq!(
            crate::read_thread_item_from_rollout(path)
                .await
                .unwrap()
                .thread_id,
            Some(child)
        );
    }
    let named = crate::session_index::find_thread_meta_by_name_str(
        home.path(),
        "shared title",
        /*state_db_ctx*/ None,
    )
    .await?;
    assert_eq!(named.map(|(_, meta)| meta.meta.id), Some(parent));

    let default_provider = config.model_provider_id.clone();
    let page1 = RolloutRecorder::list_threads(
        /*state_db_ctx*/ None,
        &config,
        /*page_size*/ 1,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        default_provider.as_str(),
        /*search_term*/ None,
        /*include_attached_threads*/ false,
    )
    .await?;
    assert_eq!(page1.items.len(), 1);
    assert_eq!(page1.items[0].path, newest);
    let cursor = page1.next_cursor.clone().expect("cursor should be present");

    let page2 = RolloutRecorder::list_threads(
        /*state_db_ctx*/ None,
        &config,
        /*page_size*/ 1,
        Some(&cursor),
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        default_provider.as_str(),
        /*search_term*/ None,
        /*include_attached_threads*/ false,
    )
    .await?;
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items[0].path, middle);
    Ok(())
}

#[tokio::test]
async fn list_archived_threads_without_db_keeps_threads_without_previews() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let archive_dir = home.path().join(crate::ARCHIVED_SESSIONS_SUBDIR);
    fs::create_dir_all(&archive_dir)?;
    let older = ThreadId::new();
    let newer = ThreadId::new();
    for (timestamp, thread_id) in [
        ("2026-07-09T00-00-00", older),
        ("2026-07-09T00-01-00", newer),
    ] {
        let path = archive_dir.join(format!("rollout-{timestamp}-{thread_id}.jsonl"));
        write_paginated_rollout(&path, thread_id, &[])?;
    }

    let mut cursor = None;
    let mut found = Vec::new();
    for expected_more in [true, false] {
        let page = RolloutRecorder::list_archived_threads(
            /*state_db_ctx*/ None,
            &config,
            /*page_size*/ 1,
            cursor.as_ref(),
            ThreadSortKey::CreatedAt,
            SortDirection::Desc,
            &[],
            /*model_providers*/ None,
            /*cwd_filters*/ None,
            config.model_provider_id.as_str(),
            /*search_term*/ None,
            /*include_attached_threads*/ false,
        )
        .await?;
        assert_eq!(page.items.len(), 1);
        found.extend(
            page.items
                .into_iter()
                .map(|item| (item.thread_id, item.preview)),
        );
        cursor = page.next_cursor;
        assert_eq!(cursor.is_some(), expected_more);
    }
    assert_eq!(found, vec![(Some(newer), None), (Some(older), None)]);
    Ok(())
}

#[tokio::test]
async fn list_threads_db_enabled_preserves_metadata_for_missing_rollout_paths()
-> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());

    let uuid = Uuid::from_u128(9010);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
    let stale_path = home.path().join(format!(
        "sessions/2099/01/01/rollout-2099-01-01T00-00-00-{uuid}.jsonl"
    ));

    let runtime = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.path().abs()),
        config.model_provider_id.clone(),
    )
    .await
    .expect("state db should initialize");
    runtime
        .mark_backfill_complete(/*last_watermark*/ None)
        .await
        .expect("backfill should be complete");
    let created_at = chrono::Utc
        .with_ymd_and_hms(2025, 1, 3, 13, 0, 0)
        .single()
        .expect("valid datetime");
    let builder = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        stale_path,
        created_at,
        SessionSource::Cli,
    )
    .with_model_provider(Some(config.model_provider_id.clone()))
    .with_cwd(home.path().to_path_buf());
    let mut metadata = builder.build(config.model_provider_id.as_str());
    metadata.first_user_message = Some("Hello from user".to_string());
    metadata.preview = metadata.first_user_message.clone();
    runtime
        .upsert_thread(&metadata)
        .await
        .expect("state db upsert should succeed");

    let valid_uuid = Uuid::from_u128(9011);
    let valid_thread_id = ThreadId::from_string(&valid_uuid.to_string()).expect("valid thread id");
    let valid_path = write_session_file(home.path(), "2025-01-02T13-00-00", valid_uuid)?;
    let valid_created_at = chrono::Utc
        .with_ymd_and_hms(2025, 1, 2, 13, 0, 0)
        .single()
        .expect("valid datetime");
    let valid_builder = codex_state::ThreadMetadataBuilder::new(
        valid_thread_id,
        valid_path.clone(),
        valid_created_at,
        SessionSource::Cli,
    )
    .with_model_provider(Some(config.model_provider_id.clone()))
    .with_cwd(home.path().to_path_buf());
    let mut valid_metadata = valid_builder.build(config.model_provider_id.as_str());
    valid_metadata.first_user_message = Some("Older valid thread".to_string());
    valid_metadata.preview = valid_metadata.first_user_message.clone();
    runtime
        .upsert_thread(&valid_metadata)
        .await
        .expect("state db upsert should succeed");

    let older_path = write_session_file(home.path(), "2025-01-01T13-00-00", Uuid::from_u128(9014))?;

    let default_provider = config.model_provider_id.clone();
    let page = RolloutRecorder::list_threads(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 1,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        default_provider.as_str(),
        /*search_term*/ None,
        /*include_attached_threads*/ false,
    )
    .await?;
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].path, valid_path);
    let stored_path = runtime
        .find_rollout_path_by_id(thread_id, Some(false))
        .await
        .expect("state db lookup should succeed");
    assert_eq!(stored_path, Some(metadata.rollout_path.clone()));
    let stored_metadata = runtime
        .get_thread(thread_id)
        .await
        .expect("state db lookup should succeed");
    assert_eq!(stored_metadata, Some(metadata));
    let cursor = page.next_cursor.expect("another thread remains");
    assert_eq!(cursor.thread_id(), Some(valid_thread_id));
    runtime.close().await;
    let fallback = RolloutRecorder::list_threads(
        Some(runtime),
        &config,
        /*page_size*/ 1,
        Some(&cursor),
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        default_provider.as_str(),
        /*search_term*/ None,
        /*include_attached_threads*/ false,
    )
    .await?;
    assert_eq!(fallback.items.len(), 1);
    assert_eq!(fallback.items[0].path, older_path);
    Ok(())
}

#[tokio::test]
async fn list_threads_state_db_only_skips_jsonl_repair_scan() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());

    let runtime = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.path().abs()),
        config.model_provider_id.clone(),
    )
    .await
    .expect("state db should initialize");
    runtime
        .mark_backfill_complete(/*last_watermark*/ None)
        .await
        .expect("backfill should be complete");

    let uuid = Uuid::from_u128(9012);
    let ts = "2025-01-03T14-00-00";
    let day_dir = home.path().join("sessions/2025/01/03");
    fs::create_dir_all(&day_dir)?;
    let path = day_dir.join(format!("rollout-{ts}-{uuid}.jsonl"));
    let mut file = File::create(&path)?;
    let meta = serde_json::json!({
        "timestamp": ts,
        "type": "session_meta",
        "payload": {
            "session_id": uuid,
            "id": uuid,
            "timestamp": ts,
            "cwd": home.path().display().to_string(),
            "originator": "test_originator",
            "cli_version": "test_version",
            "source": "cli",
            "model_provider": "test-provider",
        },
    });
    writeln!(file, "{meta}")?;
    let user_event = serde_json::json!({
        "timestamp": ts,
        "type": "event_msg",
        "payload": {
            "type": "user_message",
            "message": "Hello from user",
            "kind": "plain",
        },
    });
    writeln!(file, "{user_event}")?;

    let cwd_filters = [home.path().to_path_buf()];
    let state_db_only_page = RolloutRecorder::list_threads_from_state_db(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ Some(cwd_filters.as_slice()),
        config.model_provider_id.as_str(),
        /*search_term*/ None,
    )
    .await?;
    assert_eq!(state_db_only_page.items.len(), 0);

    let repaired_page = RolloutRecorder::list_threads(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ Some(cwd_filters.as_slice()),
        config.model_provider_id.as_str(),
        /*search_term*/ None,
        /*include_attached_threads*/ false,
    )
    .await?;
    assert_eq!(repaired_page.items.len(), 1);

    let repaired_state_db_only_page = RolloutRecorder::list_threads_from_state_db(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ Some(cwd_filters.as_slice()),
        config.model_provider_id.as_str(),
        /*search_term*/ None,
    )
    .await?;
    assert_eq!(repaired_state_db_only_page.items.len(), 1);
    runtime.close().await;
    let error = RolloutRecorder::list_threads_from_state_db(
        Some(runtime),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ Some(cwd_filters.as_slice()),
        config.model_provider_id.as_str(),
        /*search_term*/ None,
    )
    .await
    .expect_err("a failed database query must not look like an exhausted listing");
    assert_eq!(error.kind(), std::io::ErrorKind::Other);
    Ok(())
}

#[tokio::test]
async fn list_threads_default_filter_returns_filesystem_scan_results() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());

    let uuid = Uuid::from_u128(9013);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
    let real_path = write_session_file(home.path(), "2025-01-03T13-00-00", uuid)?;
    let stale_cwd = home.path().join("stale-cwd");

    let runtime = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.path().abs()),
        config.model_provider_id.clone(),
    )
    .await
    .expect("state db should initialize");
    runtime
        .mark_backfill_complete(/*last_watermark*/ None)
        .await
        .expect("backfill should be complete");
    let created_at = chrono::Utc
        .with_ymd_and_hms(2025, 1, 3, 13, 0, 0)
        .single()
        .expect("valid datetime");
    let builder = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        real_path,
        created_at,
        SessionSource::Cli,
    )
    .with_model_provider(Some(config.model_provider_id.clone()))
    .with_cwd(stale_cwd.clone());
    let mut metadata = builder.build(config.model_provider_id.as_str());
    metadata.first_user_message = Some("Hello from user".to_string());
    metadata.preview = metadata.first_user_message.clone();
    runtime
        .upsert_thread(&metadata)
        .await
        .expect("state db upsert should succeed");

    let cwd_filters = [stale_cwd];
    let state_db_only_page = RolloutRecorder::list_threads_from_state_db(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ Some(cwd_filters.as_slice()),
        config.model_provider_id.as_str(),
        /*search_term*/ None,
    )
    .await?;
    assert_eq!(state_db_only_page.items.len(), 1);

    let scanned_page = RolloutRecorder::list_threads(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ Some(cwd_filters.as_slice()),
        config.model_provider_id.as_str(),
        /*search_term*/ None,
        /*include_attached_threads*/ false,
    )
    .await?;
    assert_eq!(scanned_page.items.len(), 0);

    let repaired_state_db_only_page = RolloutRecorder::list_threads_from_state_db(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ Some(cwd_filters.as_slice()),
        config.model_provider_id.as_str(),
        /*search_term*/ None,
    )
    .await?;
    assert_eq!(repaired_state_db_only_page.items.len(), 0);
    Ok(())
}

#[tokio::test]
async fn list_threads_metadata_filter_overlays_state_db_list_metadata() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());

    let uuid = Uuid::from_u128(9015);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
    let rollout_path = write_session_file(home.path(), "2025-01-03T16-00-00", uuid)?;

    let runtime = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.path().abs()),
        config.model_provider_id.clone(),
    )
    .await
    .expect("state db should initialize");
    runtime
        .mark_backfill_complete(/*last_watermark*/ None)
        .await
        .expect("backfill should be complete");
    let created_at = chrono::Utc
        .with_ymd_and_hms(2025, 1, 3, 16, 0, 0)
        .single()
        .expect("valid datetime");
    let builder = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        rollout_path,
        created_at,
        SessionSource::Cli,
    )
    .with_model_provider(Some(config.model_provider_id.clone()))
    .with_cwd(home.path().to_path_buf())
    .with_git_branch(Some("sqlite-branch".to_string()))
    .with_git_sha(Some("sqlite-sha".to_string()))
    .with_git_origin_url(Some(
        SanitizedGitUrl::try_from("https://example.com/repo.git").expect("valid git remote URL"),
    ));
    let mut metadata = builder.build(config.model_provider_id.as_str());
    metadata.first_user_message = Some("Hello from user".to_string());
    metadata.preview = metadata.first_user_message.clone();
    runtime
        .upsert_thread(&metadata)
        .await
        .expect("state db upsert should succeed");

    let page = RolloutRecorder::list_threads(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[SessionSource::Cli],
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        config.model_provider_id.as_str(),
        /*search_term*/ None,
        /*include_attached_threads*/ false,
    )
    .await?;

    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].git_branch.as_deref(), Some("sqlite-branch"));
    assert_eq!(page.items[0].git_sha.as_deref(), Some("sqlite-sha"));
    assert_eq!(
        page.items[0].git_origin_url.as_deref(),
        Some("https://example.com/repo.git")
    );
    Ok(())
}

#[test]
fn fill_missing_thread_item_metadata_preserves_identity_and_prefers_state_git_fields() {
    let filesystem_thread_id = ThreadId::new();
    let state_thread_id = ThreadId::new();
    let filesystem_path = PathBuf::from("/tmp/filesystem-rollout.jsonl");
    let state_path = PathBuf::from("/tmp/state-rollout.jsonl");
    let mut item = ThreadItem {
        originator: None,
        path: filesystem_path.clone(),
        thread_id: Some(filesystem_thread_id),
        first_user_message: Some("filesystem message".to_string()),
        preview: Some("filesystem preview".to_string()),
        project_id: None,
        daybreak_enabled: None,
        section: None,
        cwd: None,
        git_branch: Some("filesystem-branch".to_string()),
        git_sha: Some("filesystem-sha".to_string()),
        git_origin_url: Some(
            SanitizedGitUrl::try_from("https://example.com/filesystem.git")
                .expect("valid git remote URL"),
        ),
        source: None,
        history_mode: Default::default(),
        attached_to_thread_id: None,
        parent_thread_id: None,
        agent_nickname: None,
        agent_role: None,
        model_provider: None,
        model: None,
        reasoning_effort: None,
        cli_version: None,
        created_at: None,
        recency_at: Some("2025-01-03T15:59:00.000Z".to_string()),
        updated_at: None,
    };
    let state_item = ThreadItem {
        originator: None,
        path: state_path,
        thread_id: Some(state_thread_id),
        first_user_message: Some("state message".to_string()),
        preview: Some("state preview".to_string()),
        project_id: None,
        daybreak_enabled: Some(true),
        section: Some(codex_state::ThreadSection {
            id: codex_state::PINNED_THREAD_SECTION_ID.to_string(),
            name: codex_state::PINNED_THREAD_SECTION_NAME.to_string(),
            appearance: None,
        }),
        cwd: Some(PathBuf::from("/tmp/state-cwd")),
        git_branch: Some("state-branch".to_string()),
        git_sha: Some("state-sha".to_string()),
        git_origin_url: Some(
            SanitizedGitUrl::try_from("https://example.com/state.git")
                .expect("valid git remote URL"),
        ),
        source: Some(SessionSource::Exec),
        history_mode: Default::default(),
        attached_to_thread_id: None,
        parent_thread_id: None,
        agent_nickname: Some("state-agent".to_string()),
        agent_role: Some("state-role".to_string()),
        model_provider: Some("state-provider".to_string()),
        model: None,
        reasoning_effort: None,
        cli_version: Some("state-version".to_string()),
        created_at: Some("2025-01-03T16:00:00Z".to_string()),
        recency_at: Some("2025-01-03T16:00:30.001Z".to_string()),
        updated_at: Some("2025-01-03T16:01:02.003Z".to_string()),
    };

    fill_missing_thread_item_metadata(&mut item, state_item);

    assert_eq!(item.path, filesystem_path);
    assert_eq!(item.thread_id, Some(filesystem_thread_id));
    assert_eq!(item.daybreak_enabled, Some(true));
    assert_eq!(
        item.section,
        Some(codex_state::ThreadSection {
            id: codex_state::PINNED_THREAD_SECTION_ID.to_string(),
            name: codex_state::PINNED_THREAD_SECTION_NAME.to_string(),
            appearance: None,
        })
    );
    assert_eq!(
        item.first_user_message.as_deref(),
        Some("filesystem message")
    );
    assert_eq!(item.preview.as_deref(), Some("filesystem preview"));
    assert_eq!(item.cwd.as_deref(), Some(Path::new("/tmp/state-cwd")));
    assert_eq!(item.git_branch.as_deref(), Some("state-branch"));
    assert_eq!(item.git_sha.as_deref(), Some("state-sha"));
    assert_eq!(
        item.git_origin_url.as_deref(),
        Some("https://example.com/state.git")
    );
    assert_eq!(item.source, Some(SessionSource::Exec));
    assert_eq!(item.agent_nickname.as_deref(), Some("state-agent"));
    assert_eq!(item.agent_role.as_deref(), Some("state-role"));
    assert_eq!(item.model_provider.as_deref(), Some("state-provider"));
    assert_eq!(item.cli_version.as_deref(), Some("state-version"));
    assert_eq!(item.created_at.as_deref(), Some("2025-01-03T16:00:00Z"));
    assert_eq!(item.recency_at.as_deref(), Some("2025-01-03T16:00:30.001Z"));
    assert_eq!(item.updated_at.as_deref(), Some("2025-01-03T16:01:02.003Z"));
}

#[tokio::test]
async fn list_threads_search_repairs_stale_state_db_hits_before_returning() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());

    let uuid = Uuid::from_u128(9014);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
    let real_path = write_session_file(home.path(), "2025-01-03T15-00-00", uuid)?;

    let runtime = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.path().abs()),
        config.model_provider_id.clone(),
    )
    .await
    .expect("state db should initialize");
    runtime
        .mark_backfill_complete(/*last_watermark*/ None)
        .await
        .expect("backfill should be complete");
    let created_at = chrono::Utc
        .with_ymd_and_hms(2025, 1, 3, 15, 0, 0)
        .single()
        .expect("valid datetime");
    let builder = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        real_path,
        created_at,
        SessionSource::Cli,
    )
    .with_model_provider(Some(config.model_provider_id.clone()))
    .with_cwd(home.path().to_path_buf());
    let mut metadata = builder.build(config.model_provider_id.as_str());
    metadata.title = "needle stale first user".to_string();
    metadata.first_user_message = Some(metadata.title.clone());
    metadata.preview = metadata.first_user_message.clone();
    runtime
        .upsert_thread(&metadata)
        .await
        .expect("state db upsert should succeed");

    let stale_state_db_only_page = RolloutRecorder::list_threads_from_state_db(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        config.model_provider_id.as_str(),
        Some("needle"),
    )
    .await?;
    assert_eq!(stale_state_db_only_page.items.len(), 1);

    let scanned_page = RolloutRecorder::list_threads(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        config.model_provider_id.as_str(),
        Some("needle"),
        /*include_attached_threads*/ false,
    )
    .await?;
    assert_eq!(scanned_page.items.len(), 0);

    let repaired_state_db_only_page = RolloutRecorder::list_threads_from_state_db(
        Some(runtime.clone()),
        &config,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        SortDirection::Desc,
        &[],
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        config.model_provider_id.as_str(),
        Some("needle"),
    )
    .await?;
    assert_eq!(repaired_state_db_only_page.items.len(), 0);
    Ok(())
}

#[tokio::test]
async fn resume_candidate_matches_cwd_reads_latest_turn_context() -> std::io::Result<()> {
    let home = TempDir::new().expect("temp dir");
    let stale_cwd = home.path().join("stale");
    let latest_cwd = home.path().join("latest");
    fs::create_dir_all(&stale_cwd)?;
    fs::create_dir_all(&latest_cwd)?;

    let path = write_session_file(home.path(), "2025-01-03T13-00-00", Uuid::from_u128(9012))?;
    let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
    let turn_context = RolloutLine {
        timestamp: "2025-01-03T13:00:01Z".to_string(),
        ordinal: None,
        item: RolloutItem::TurnContext(TurnContextItem {
            turn_id: Some("turn-1".to_string()),
            root_turn_id: None,
            direct_only_tool_namespaces: None,
            disabled_plugin_ids: None,
            cwd: serde_json::from_value(serde_json::json!(&latest_cwd))
                .expect("absolute latest cwd"),
            approval_policy: AskForApproval::Never,
            approvals_reviewer: None,
            permission_profile: codex_protocol::models::PermissionProfile::read_only(),
            active_permission_profile: None,
            model: "test-model".to_string(),
            comp_hash: None,
            collaboration_mode: None,
            multi_agent_version: None,
            realtime_active: None,
            cyber_access_program: None,
            effort: None,
            summary: Some(codex_protocol::config_types::ReasoningSummary::Auto),
        }),
    };
    writeln!(file, "{}", serde_json::to_string(&turn_context)?)?;

    assert!(
        resume_candidate_matches_cwd(
            path.as_path(),
            Some(stale_cwd.as_path()),
            latest_cwd.as_path(),
            "test-provider",
        )
        .await
    );
    Ok(())
}

#[test]
fn compacted_images_round_trip_with_one_blocking_thread() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(/*val*/ 1)
        .build()?
        .block_on(async {
    let home = TempDir::new()?;
    let config = test_config(home.path());
    let thread = ThreadId::new();
    let dir = home.path().join("sessions/2026/07/09");
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("rollout-2026-07-09T00-00-00-{thread}.jsonl"));
    write_paginated_rollout(&path, thread, &[])?;
    let data = "QUFB".repeat(32_768);
    let url = format!("data:image/jpeg;name=original;base64,{data}");
    let item: RolloutItem = serde_json::from_value(serde_json::json!({
        "type": "compacted", "payload": {
            "message": "summary",
            "replacement_history": [
                {"type":"message", "role":"user", "content":[
                    {"type":"input_image","image_url":url, "detail":"high"},
                    {"type":"input_text","text":url}
                ]},
                {"type":"image_generation_call","result":data,"status":"completed"}
            ],
            "replacement_history_metadata": [
                {"image_replay_sources": [{
                    "prepared_url_digest": [1, 2, 3],
                    "original_data_url": format!("data:application/octet-stream;base64,{data}")
                }]}, {}
            ]
        }
    }))?;
    // A failed write must preserve the original record. The next write retries.
    let db = home.path().join("rollout-images");
    fs::write(&db, "unavailable")?;
    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::resume(path.clone()).with_image_mode(RolloutImageMode::BlobReferences),
    )
    .await?;
    recorder
        .record_canonical_items(std::slice::from_ref(&item))
        .await?;
    recorder.flush().await?;
    fs::remove_file(&db)?;
    recorder
        .record_canonical_items(std::slice::from_ref(&item))
        .await?;
    recorder.shutdown().await?;

    let records = fs::read_to_string(&path)?;
    let lines: Vec<_> = records.lines().collect();
    assert_eq!(lines[1].matches(&data).count(), 4);
    assert_eq!(lines[2].matches(&data).count(), 1); // Only the text remains.
    let (items, _, errors) = RolloutRecorder::load_rollout_items(&path).await?;
    assert_eq!(errors, 0);
    assert_eq!(
        serde_json::to_value(&items[1])?,
        serde_json::to_value(&items[2])?
    );

    assert!(!lines[2].contains("@codex-rollout-image:"));
    assert_eq!(lines[2].matches(r#""pointer":"#).count(), 3);
    Ok(())
    })
}
