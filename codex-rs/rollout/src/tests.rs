#![allow(warnings, clippy::all)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use codex_utils_absolute_path::test_support::PathExt;
use std::ffi::OsStr;
use std::fs;
use std::fs::File;
use std::fs::FileTimes;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use chrono::TimeZone;
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use time::Duration;
use time::OffsetDateTime;
use time::PrimitiveDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;
use uuid::Uuid;

use crate::INTERACTIVE_SESSION_SOURCES;
use crate::ResponseItemEnvelope;
use crate::RolloutItem;
use crate::RolloutLine;
use crate::find_rollout_path_by_rollout_id;
use crate::find_thread_path_by_id_str;
use crate::list::ThreadItem;
use crate::list::ThreadSortKey;
use crate::list::ThreadsPage;
use crate::list::get_threads;
use crate::list::parse_cursor;
use crate::list::read_head_for_summary;
use crate::rollout_date_parts;
use anyhow::Result;
use codex_history::CodexHarnessMetadata;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadGoal;
use codex_protocol::protocol::ThreadGoalStatus;
use codex_protocol::protocol::ThreadGoalUpdatedEvent;
use codex_protocol::protocol::UserMessageEvent;

const NO_SOURCE_FILTER: &[SessionSource] = &[];
const TEST_PROVIDER: &str = "test-provider";

#[test]
fn rollout_line_decoder_preserves_canonical_json_compatibility() -> Result<()> {
    let cases = [
        r#"{"timestamp":"2025-01-03T12:00:00.000Z","ordinal":7,"type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":null,"limit_name":null,"primary":{"used_percent":0.0,"window_minutes":60,"resets_at":1800000000},"secondary":{"used_percent":12.5,"window_minutes":10080,"resets_at":1800100000},"credits":null,"individual_limit":null,"spend_control_reached":null,"plan_type":null,"rate_limit_reached_type":null}}}"#,
        r#"{"metadata":{"client_authored":true},"payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"hello"}]},"type":"response_item","ordinal":9,"timestamp":"2025-01-03T12:00:00.000Z"}"#,
        r#"{"timestamp":"2025-01-03T12:00:00.000Z","ordinal":10,"type":"event_msg","payload":{"type":"warning","message":"hello"},"metadata":"ignored"}"#,
    ];

    for encoded in cases {
        let value = serde_json::from_str::<serde_json::Value>(encoded)?;
        let decoded = crate::parse_rollout_line(encoded)?;
        let mut expected = value;
        if expected["type"] != "response_item" {
            expected
                .as_object_mut()
                .expect("rollout object")
                .remove("metadata");
        }
        assert_eq!(serde_json::to_value(decoded)?, expected);
    }

    Ok(())
}

#[test]
fn rollout_line_decoder_preserves_terminal_records_with_unknown_errors() -> Result<()> {
    let expected = serde_json::json!({
        "timestamp": "2025-01-03T12:00:00.000Z",
        "type": "event_msg",
        "payload": {
            "type": "task_complete",
            "turn_id": "turn-1",
            "last_agent_message": null,
            "error": {
                "message": "The request was blocked.",
                "codex_error_info": "other"
            },
            "started_at": 10,
            "completed_at": 20,
            "duration_ms": 10000
        }
    });
    for error_info in [
        serde_json::json!("future_error"),
        serde_json::json!({"future_error": {"detail": "new payload"}}),
    ] {
        let mut encoded = expected.clone();
        encoded["payload"]["error"]["codex_error_info"] = error_info;
        let decoded = crate::decode_rollout_line(encoded)?;
        assert_eq!(serde_json::to_value(decoded)?, expected);
    }

    let mut malformed = expected;
    malformed["payload"]["error"]["codex_error_info"] =
        serde_json::json!({"active_turn_not_steerable": {"turn_kind": "unknown"}});
    assert!(crate::decode_rollout_line(malformed).is_err());
    Ok(())
}

fn provider_vec(providers: &[&str]) -> Vec<String> {
    providers
        .iter()
        .map(std::string::ToString::to_string)
        .collect()
}

fn thread_id_from_uuid(uuid: Uuid) -> ThreadId {
    ThreadId::from_string(&uuid.to_string()).expect("valid thread id")
}

async fn insert_state_db_thread(
    home: &Path,
    thread_id: ThreadId,
    rollout_path: &Path,
    archived: bool,
) -> crate::state_db::StateDbHandle {
    let runtime = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.abs()),
        TEST_PROVIDER.to_string(),
    )
    .await
    .expect("state db should initialize");
    runtime
        .mark_backfill_complete(/*last_watermark*/ None)
        .await
        .expect("backfill should be complete");
    let created_at = chrono::Utc
        .with_ymd_and_hms(2025, 1, 3, 12, 0, 0)
        .single()
        .expect("valid datetime");
    let builder = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        rollout_path.to_path_buf(),
        created_at,
        SessionSource::Cli,
    )
    .with_model_provider(Some(TEST_PROVIDER.to_string()))
    .with_cwd(home.to_path_buf())
    .with_archived_at(archived.then_some(created_at));
    let mut metadata = builder.build(TEST_PROVIDER);
    metadata.first_user_message = Some("Hello from user".to_string());
    metadata.preview = metadata.first_user_message.clone();
    runtime
        .upsert_thread(&metadata)
        .await
        .expect("state db upsert should succeed");
    runtime
}

#[tokio::test]
async fn find_thread_path_falls_back_when_db_path_is_stale() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let uuid = Uuid::from_u128(302);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
    let ts = "2025-01-03T13-00-00";
    write_session_file(
        home,
        ts,
        uuid,
        /*num_records*/ 1,
        Some(SessionSource::Cli),
    )
    .unwrap();
    let fs_rollout_path = home.join(format!("sessions/2025/01/03/rollout-{ts}-{uuid}.jsonl"));

    let stale_db_path = home.join(format!(
        "sessions/2099/01/01/rollout-2099-01-01T00-00-00-{uuid}.jsonl"
    ));
    let runtime = insert_state_db_thread(
        home,
        thread_id,
        stale_db_path.as_path(),
        /*archived*/ false,
    )
    .await;

    let found = find_thread_path_by_id_str(home, &uuid.to_string(), Some(runtime.as_ref()))
        .await
        .expect("lookup should succeed");
    assert_eq!(found, Some(fs_rollout_path.clone()));
    assert_state_db_rollout_path(home, thread_id, Some(stale_db_path.as_path())).await;
}

#[tokio::test]
async fn filesystem_lookup_distinguishes_thread_ids_from_rollout_ids() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let thread_uuid = Uuid::from_u128(401);
    let rollout_uuid = Uuid::from_u128(402);
    let original_ts = "2025-01-03T13-00-00";
    let reverted_ts = "2025-01-04T13-00-00";
    write_session_file(
        home,
        original_ts,
        thread_uuid,
        /*num_records*/ 1,
        Some(SessionSource::Cli),
    )
    .unwrap();
    write_session_file(
        home,
        reverted_ts,
        thread_uuid,
        /*num_records*/ 1,
        Some(SessionSource::Cli),
    )
    .unwrap();
    let reverted_source = home.join(format!(
        "sessions/2025/01/04/rollout-{reverted_ts}-{thread_uuid}.jsonl"
    ));
    let reverted_path = home.join(format!(
        "sessions/2025/01/04/rollout-{reverted_ts}-{thread_uuid}_{rollout_uuid}.jsonl"
    ));
    fs::rename(reverted_source, reverted_path.as_path()).unwrap();
    let subsequent_rollout_uuid = Uuid::from_u128(403);
    let subsequent_path = home.join(format!(
        "sessions/2025/01/04/rollout-{reverted_ts}-{thread_uuid}_{subsequent_rollout_uuid}.jsonl"
    ));
    fs::copy(&reverted_path, &subsequent_path).unwrap();

    assert_eq!(
        find_thread_path_by_id_str(home, &thread_uuid.to_string(), /*state_db_ctx*/ None)
            .await
            .unwrap(),
        Some(subsequent_path)
    );
    assert_eq!(
        find_rollout_path_by_rollout_id(home, thread_id_from_uuid(rollout_uuid))
            .await
            .unwrap(),
        Some(reverted_path)
    );
}

#[tokio::test]
async fn sibling_rollout_prefetch_preserves_first_match_for_duplicate_ids() -> Result<()> {
    let home = TempDir::new()?;
    let sessions = home.path().join("sessions");
    let directory = sessions.join("2025/01/03");
    fs::create_dir_all(&directory)?;
    let owner = ThreadId::new();
    let child = ThreadId::new();
    let first = ThreadId::new();
    let second = ThreadId::new();
    let child_path = directory.join(format!("rollout-2025-01-03T12-00-00-{owner}_{child}.jsonl"));
    let first_sibling =
        directory.join(format!("rollout-2025-01-03T12-00-00-{owner}_{first}.jsonl"));
    let second_sibling = directory.join(format!(
        "rollout-2025-01-03T12-00-00-{owner}_{second}.jsonl"
    ));
    let earlier_duplicate = sessions.join(format!("rollout-2025-01-02T12-00-00-{first}.jsonl"));
    for path in [
        &child_path,
        &first_sibling,
        &second_sibling,
        &earlier_duplicate,
    ] {
        fs::write(path, b"")?;
    }

    let paths = crate::prefetch_sibling_rollout_paths(home.path(), &child_path, first).await?;

    assert_eq!(paths.get(&first), Some(&earlier_duplicate));
    assert_eq!(paths.get(&second), Some(&second_sibling));
    Ok(())
}

#[tokio::test]
async fn read_thread_item_from_rollout_rejects_unknown_canonical_history_mode() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let uuid = Uuid::from_u128(303);
    let ts = "2025-01-03T12-00-00";
    write_session_file(
        home,
        ts,
        uuid,
        /*num_records*/ 1,
        Some(SessionSource::Cli),
    )
    .unwrap();
    let path = home.join(format!("sessions/2025/01/03/rollout-{ts}-{uuid}.jsonl"));
    let contents = fs::read_to_string(&path).unwrap();
    let mut lines = contents.lines();
    let mut canonical_meta: serde_json::Value =
        serde_json::from_str(lines.next().expect("canonical session meta")).unwrap();
    canonical_meta["payload"]["history_mode"] = serde_json::json!("future");
    let user_event = lines.next().expect("user event");
    let mut source_meta = canonical_meta.clone();
    let source_uuid = Uuid::from_u128(304);
    source_meta["payload"]["session_id"] = serde_json::json!(source_uuid);
    source_meta["payload"]["id"] = serde_json::json!(source_uuid);
    source_meta["payload"]["history_mode"] = serde_json::json!("legacy");
    fs::write(
        &path,
        format!("{canonical_meta}\n{user_event}\n{source_meta}\n"),
    )
    .unwrap();

    assert_eq!(crate::list::read_thread_item_from_rollout(path).await, None);
}

#[tokio::test]
async fn find_thread_path_falls_back_when_db_path_points_to_another_thread() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let uuid = Uuid::from_u128(304);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
    let ts = "2025-01-03T13-00-00";
    write_session_file(
        home,
        ts,
        uuid,
        /*num_records*/ 1,
        Some(SessionSource::Cli),
    )
    .unwrap();
    let fs_rollout_path = home.join(format!("sessions/2025/01/03/rollout-{ts}-{uuid}.jsonl"));

    let other_uuid = Uuid::from_u128(1304);
    let other_ts = "2025-01-04T13-00-00";
    write_session_file(
        home,
        other_ts,
        other_uuid,
        /*num_records*/ 1,
        Some(SessionSource::Cli),
    )
    .unwrap();
    let stale_db_path = home.join(format!(
        "sessions/2025/01/04/rollout-{other_ts}-{other_uuid}.jsonl"
    ));
    let runtime = insert_state_db_thread(
        home,
        thread_id,
        stale_db_path.as_path(),
        /*archived*/ false,
    )
    .await;

    let found = find_thread_path_by_id_str(home, &uuid.to_string(), Some(runtime.as_ref()))
        .await
        .expect("lookup should succeed");
    assert_eq!(found, Some(fs_rollout_path.clone()));
    assert_state_db_rollout_path(home, thread_id, Some(stale_db_path.as_path())).await;
}

#[tokio::test]
async fn find_thread_path_repairs_missing_db_row_after_filesystem_fallback() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let uuid = Uuid::from_u128(303);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
    let ts = "2025-01-03T13-00-00";
    write_session_file(
        home,
        ts,
        uuid,
        /*num_records*/ 1,
        Some(SessionSource::Cli),
    )
    .unwrap();
    let fs_rollout_path = home.join(format!("sessions/2025/01/03/rollout-{ts}-{uuid}.jsonl"));

    // Create an empty state DB so lookup takes the DB-first path and then falls back to files.
    let runtime = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.abs()),
        TEST_PROVIDER.to_string(),
    )
    .await
    .expect("state db should initialize");
    runtime
        .mark_backfill_complete(/*last_watermark*/ None)
        .await
        .expect("backfill should be complete");

    let found = find_thread_path_by_id_str(home, &uuid.to_string(), Some(runtime.as_ref()))
        .await
        .expect("lookup should succeed");
    assert_eq!(found, Some(fs_rollout_path.clone()));
    assert_state_db_rollout_path(home, thread_id, Some(fs_rollout_path.as_path())).await;
}

#[tokio::test]
async fn find_thread_path_accepts_existing_state_db_path_without_canonical_filename() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let uuid = Uuid::from_u128(305);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
    let db_rollout_path = home.join("sessions/2025/01/03/custom-rollout-name.jsonl");
    fs::create_dir_all(db_rollout_path.parent().expect("rollout parent")).unwrap();
    fs::write(&db_rollout_path, "").unwrap();
    let runtime = insert_state_db_thread(
        home,
        thread_id,
        db_rollout_path.as_path(),
        /*archived*/ false,
    )
    .await;

    let found = find_thread_path_by_id_str(home, &uuid.to_string(), Some(runtime.as_ref()))
        .await
        .expect("lookup should succeed");
    assert_eq!(found, Some(db_rollout_path));
}

#[test]
fn rollout_date_parts_extracts_directory_components() {
    let file_name = OsStr::new("rollout-2025-03-01T09-00-00-123.jsonl");
    let parts = rollout_date_parts(file_name);
    assert_eq!(
        parts,
        Some(("2025".to_string(), "03".to_string(), "01".to_string()))
    );
}

async fn assert_state_db_rollout_path(
    home: &Path,
    thread_id: ThreadId,
    expected_path: Option<&Path>,
) {
    let runtime = codex_state::StateRuntime::init(
        codex_state::SqliteConfig::new_for_testing(home.abs()),
        TEST_PROVIDER.to_string(),
    )
    .await
    .expect("state db should initialize");
    let path = runtime
        .find_rollout_path_by_id(thread_id, Some(false))
        .await
        .expect("state db lookup should succeed");
    assert_eq!(path.as_deref(), expected_path);
}

fn write_session_file(
    root: &Path,
    ts_str: &str,
    uuid: Uuid,
    num_records: usize,
    source: Option<SessionSource>,
) -> std::io::Result<(OffsetDateTime, Uuid)> {
    write_session_file_with_provider(
        root,
        ts_str,
        uuid,
        num_records,
        source,
        Some("test-provider"),
    )
}

fn write_session_file_with_provider(
    root: &Path,
    ts_str: &str,
    uuid: Uuid,
    num_records: usize,
    source: Option<SessionSource>,
    model_provider: Option<&str>,
) -> std::io::Result<(OffsetDateTime, Uuid)> {
    let format: &[FormatItem] =
        format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
    let dt = PrimitiveDateTime::parse(ts_str, format)
        .unwrap()
        .assume_utc();
    let dir = root
        .join("sessions")
        .join(format!("{:04}", dt.year()))
        .join(format!("{:02}", u8::from(dt.month())))
        .join(format!("{:02}", dt.day()));
    fs::create_dir_all(&dir)?;

    let filename = format!("rollout-{ts_str}-{uuid}.jsonl");
    let file_path = dir.join(filename);
    let mut file = File::create(file_path)?;

    let mut payload = serde_json::json!({
        "session_id": uuid,
        "id": uuid,
        "timestamp": ts_str,
        "cwd": ".",
        "originator": "test_originator",
        "cli_version": "test_version",
        "base_instructions": null,
    });

    if let Some(source) = source {
        payload["source"] = serde_json::to_value(source).unwrap();
    }
    if let Some(provider) = model_provider {
        payload["model_provider"] = serde_json::Value::String(provider.to_string());
    }

    let meta = serde_json::json!({
        "timestamp": ts_str,
        "type": "session_meta",
        "payload": payload,
    });
    writeln!(file, "{meta}")?;

    // Include at least one user message event to satisfy listing filters
    let user_event = serde_json::json!({
        "timestamp": ts_str,
        "type": "event_msg",
        "payload": {
            "type": "user_message",
            "message": "Hello from user",
            "kind": "plain"
        }
    });
    writeln!(file, "{user_event}")?;

    for i in 0..num_records {
        let rec = serde_json::json!({
            "record_type": "response",
            "index": i
        });
        writeln!(file, "{rec}")?;
    }
    let times = FileTimes::new().set_modified(dt.into());
    file.set_times(times)?;
    Ok((dt, uuid))
}

fn write_goal_started_session_file(
    root: &Path,
    ts_str: &str,
    uuid: Uuid,
    objective: &str,
    later_user_message: Option<&str>,
) -> std::io::Result<()> {
    let format: &[FormatItem] =
        format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
    let dt = PrimitiveDateTime::parse(ts_str, format)
        .unwrap()
        .assume_utc();
    let dir = root
        .join("sessions")
        .join(format!("{:04}", dt.year()))
        .join(format!("{:02}", u8::from(dt.month())))
        .join(format!("{:02}", dt.day()));
    fs::create_dir_all(&dir)?;

    let filename = format!("rollout-{ts_str}-{uuid}.jsonl");
    let file_path = dir.join(filename);
    let mut file = File::create(file_path)?;

    let meta = serde_json::json!({
        "timestamp": ts_str,
        "type": "session_meta",
        "payload": {
            "session_id": uuid,
            "id": uuid,
            "timestamp": ts_str,
            "cwd": ".",
            "originator": "test_originator",
            "cli_version": "test_version",
            "source": "vscode",
            "model_provider": "test-provider",
            "base_instructions": null,
        },
    });
    writeln!(file, "{meta}")?;

    let thread_id = thread_id_from_uuid(uuid);
    let goal_event = EventMsg::ThreadGoalUpdated(ThreadGoalUpdatedEvent {
        thread_id,
        turn_id: None,
        goal: ThreadGoal {
            thread_id,
            objective: objective.to_string(),
            status: ThreadGoalStatus::Active,
            token_budget: None,
            tokens_used: 0,
            time_used_seconds: 0,
            created_at: 1,
            updated_at: 1,
        },
    });
    let event = serde_json::json!({
        "timestamp": ts_str,
        "type": "event_msg",
        "payload": goal_event,
    });
    writeln!(file, "{event}")?;

    if let Some(message) = later_user_message {
        let user_event = serde_json::json!({
            "timestamp": ts_str,
            "type": "event_msg",
            "payload": {
                "type": "user_message",
                "message": message,
                "kind": "plain"
            }
        });
        writeln!(file, "{user_event}")?;
    }

    let times = FileTimes::new().set_modified(dt.into());
    file.set_times(times)?;
    Ok(())
}

fn write_session_file_with_delayed_user_event(
    root: &Path,
    ts_str: &str,
    uuid: Uuid,
    meta_lines_before_user: usize,
) -> std::io::Result<PathBuf> {
    let format: &[FormatItem] =
        format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
    let dt = PrimitiveDateTime::parse(ts_str, format)
        .unwrap()
        .assume_utc();
    let dir = root
        .join("sessions")
        .join(format!("{:04}", dt.year()))
        .join(format!("{:02}", u8::from(dt.month())))
        .join(format!("{:02}", dt.day()));
    fs::create_dir_all(&dir)?;

    let filename = format!("rollout-{ts_str}-{uuid}.jsonl");
    let file_path = dir.join(filename);
    let mut file = File::create(&file_path)?;

    for i in 0..meta_lines_before_user {
        let id = if i == 0 {
            uuid
        } else {
            Uuid::from_u128(100 + i as u128)
        };
        let payload = serde_json::json!({
            "session_id": uuid,
            "id": id,
            "timestamp": ts_str,
            "cwd": ".",
            "originator": "test_originator",
            "cli_version": "test_version",
            "source": "vscode",
            "model_provider": "test-provider",
        });
        let meta = serde_json::json!({
            "timestamp": ts_str,
            "type": "session_meta",
            "payload": payload,
        });
        writeln!(file, "{meta}")?;
    }

    let user_event = serde_json::json!({
        "timestamp": ts_str,
        "type": "event_msg",
        "payload": {"type": "user_message", "message": "Hello from user", "kind": "plain"}
    });
    writeln!(file, "{user_event}")?;

    let times = FileTimes::new().set_modified(dt.into());
    file.set_times(times)?;
    Ok(file_path)
}

fn write_session_file_with_meta_payload(
    root: &Path,
    ts_str: &str,
    uuid: Uuid,
    mut payload: serde_json::Value,
) -> std::io::Result<()> {
    payload["session_id"] = serde_json::json!(uuid);
    let format: &[FormatItem] =
        format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
    let dt = PrimitiveDateTime::parse(ts_str, format)
        .unwrap()
        .assume_utc();
    let dir = root
        .join("sessions")
        .join(format!("{:04}", dt.year()))
        .join(format!("{:02}", u8::from(dt.month())))
        .join(format!("{:02}", dt.day()));
    fs::create_dir_all(&dir)?;

    let filename = format!("rollout-{ts_str}-{uuid}.jsonl");
    let file_path = dir.join(filename);
    let mut file = File::create(file_path)?;

    let meta = serde_json::json!({
        "timestamp": ts_str,
        "type": "session_meta",
        "payload": payload,
    });
    writeln!(file, "{meta}")?;

    let user_event = serde_json::json!({
        "timestamp": ts_str,
        "type": "event_msg",
        "payload": {"type": "user_message", "message": "Hello from user", "kind": "plain"}
    });
    writeln!(file, "{user_event}")?;

    let times = FileTimes::new().set_modified(dt.into());
    file.set_times(times)?;

    Ok(())
}

#[tokio::test]
async fn test_list_conversations_latest_first() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    // Fixed UUIDs for deterministic expectations
    let u1 = Uuid::from_u128(1);
    let u2 = Uuid::from_u128(2);
    let u3 = Uuid::from_u128(3);

    // Create three sessions across three days
    write_session_file(
        home,
        "2025-01-01T12-00-00",
        u1,
        /*num_records*/ 3,
        Some(SessionSource::VSCode),
    )
    .unwrap();
    write_session_file(
        home,
        "2025-01-02T12-00-00",
        u2,
        /*num_records*/ 3,
        Some(SessionSource::VSCode),
    )
    .unwrap();
    write_session_file(
        home,
        "2025-01-03T12-00-00",
        u3,
        /*num_records*/ 3,
        Some(SessionSource::VSCode),
    )
    .unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();

    // Build expected objects
    let p1 = home
        .join("sessions")
        .join("2025")
        .join("01")
        .join("03")
        .join(format!("rollout-2025-01-03T12-00-00-{u3}.jsonl"));
    let p2 = home
        .join("sessions")
        .join("2025")
        .join("01")
        .join("02")
        .join(format!("rollout-2025-01-02T12-00-00-{u2}.jsonl"));
    let p3 = home
        .join("sessions")
        .join("2025")
        .join("01")
        .join("01")
        .join(format!("rollout-2025-01-01T12-00-00-{u1}.jsonl"));

    let updated_times: Vec<Option<String>> =
        page.items.iter().map(|i| i.updated_at.clone()).collect();

    let expected = ThreadsPage {
        items: vec![
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p1,
                thread_id: Some(thread_id_from_uuid(u3)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some("2025-01-03T12-00-00".into()),
                recency_at: updated_times.first().cloned().flatten(),
                updated_at: updated_times.first().cloned().flatten(),
            },
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p2,
                thread_id: Some(thread_id_from_uuid(u2)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some("2025-01-02T12-00-00".into()),
                recency_at: updated_times.get(1).cloned().flatten(),
                updated_at: updated_times.get(1).cloned().flatten(),
            },
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p3,
                thread_id: Some(thread_id_from_uuid(u1)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some("2025-01-01T12-00-00".into()),
                recency_at: updated_times.get(2).cloned().flatten(),
                updated_at: updated_times.get(2).cloned().flatten(),
            },
        ],
        next_cursor: None,
        num_scanned_files: 3,
        reached_scan_cap: false,
    };

    assert_eq!(page, expected);
}

#[tokio::test]
async fn test_pagination_cursor() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    // Fixed UUIDs for deterministic expectations
    let u1 = Uuid::from_u128(11);
    let u2 = Uuid::from_u128(22);
    let u3 = Uuid::from_u128(33);
    let u4 = Uuid::from_u128(44);
    let u5 = Uuid::from_u128(55);

    // Oldest to newest
    write_session_file(
        home,
        "2025-03-01T09-00-00",
        u1,
        /*num_records*/ 1,
        Some(SessionSource::VSCode),
    )
    .unwrap();
    write_session_file(
        home,
        "2025-03-02T09-00-00",
        u2,
        /*num_records*/ 1,
        Some(SessionSource::VSCode),
    )
    .unwrap();
    write_session_file(
        home,
        "2025-03-03T09-00-00",
        u3,
        /*num_records*/ 1,
        Some(SessionSource::VSCode),
    )
    .unwrap();
    write_session_file(
        home,
        "2025-03-04T09-00-00",
        u4,
        /*num_records*/ 1,
        Some(SessionSource::VSCode),
    )
    .unwrap();
    write_session_file(
        home,
        "2025-03-05T09-00-00",
        u5,
        /*num_records*/ 1,
        Some(SessionSource::VSCode),
    )
    .unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page1 = get_threads(
        home,
        /*page_size*/ 2,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();
    let p5 = home
        .join("sessions")
        .join("2025")
        .join("03")
        .join("05")
        .join(format!("rollout-2025-03-05T09-00-00-{u5}.jsonl"));
    let p4 = home
        .join("sessions")
        .join("2025")
        .join("03")
        .join("04")
        .join(format!("rollout-2025-03-04T09-00-00-{u4}.jsonl"));
    let updated_page1: Vec<Option<String>> =
        page1.items.iter().map(|i| i.updated_at.clone()).collect();
    let expected_cursor1 = parse_cursor(&format!("2025-03-04T09:00:00Z|{u4}")).unwrap();
    let expected_page1 = ThreadsPage {
        items: vec![
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p5,
                thread_id: Some(thread_id_from_uuid(u5)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some("2025-03-05T09-00-00".into()),
                recency_at: updated_page1.first().cloned().flatten(),
                updated_at: updated_page1.first().cloned().flatten(),
            },
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p4,
                thread_id: Some(thread_id_from_uuid(u4)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some("2025-03-04T09-00-00".into()),
                recency_at: updated_page1.get(1).cloned().flatten(),
                updated_at: updated_page1.get(1).cloned().flatten(),
            },
        ],
        next_cursor: Some(expected_cursor1.clone()),
        num_scanned_files: 3, // scanned 05, 04, and peeked at 03 before breaking
        reached_scan_cap: false,
    };
    assert_eq!(page1, expected_page1);

    let page2 = get_threads(
        home,
        /*page_size*/ 2,
        page1.next_cursor.as_ref(),
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();
    let p3 = home
        .join("sessions")
        .join("2025")
        .join("03")
        .join("03")
        .join(format!("rollout-2025-03-03T09-00-00-{u3}.jsonl"));
    let p2 = home
        .join("sessions")
        .join("2025")
        .join("03")
        .join("02")
        .join(format!("rollout-2025-03-02T09-00-00-{u2}.jsonl"));
    let updated_page2: Vec<Option<String>> =
        page2.items.iter().map(|i| i.updated_at.clone()).collect();
    let expected_cursor2 = parse_cursor(&format!("2025-03-02T09:00:00Z|{u2}")).unwrap();
    let expected_page2 = ThreadsPage {
        items: vec![
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p3,
                thread_id: Some(thread_id_from_uuid(u3)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some("2025-03-03T09-00-00".into()),
                recency_at: updated_page2.first().cloned().flatten(),
                updated_at: updated_page2.first().cloned().flatten(),
            },
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p2,
                thread_id: Some(thread_id_from_uuid(u2)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some("2025-03-02T09-00-00".into()),
                recency_at: updated_page2.get(1).cloned().flatten(),
                updated_at: updated_page2.get(1).cloned().flatten(),
            },
        ],
        next_cursor: Some(expected_cursor2.clone()),
        num_scanned_files: 5, // scanned 05, 04 (anchor), 03, 02, and peeked at 01
        reached_scan_cap: false,
    };
    assert_eq!(page2, expected_page2);

    let page3 = get_threads(
        home,
        /*page_size*/ 2,
        page2.next_cursor.as_ref(),
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();
    let p1 = home
        .join("sessions")
        .join("2025")
        .join("03")
        .join("01")
        .join(format!("rollout-2025-03-01T09-00-00-{u1}.jsonl"));
    let updated_page3: Vec<Option<String>> =
        page3.items.iter().map(|i| i.updated_at.clone()).collect();
    let expected_page3 = ThreadsPage {
        items: vec![ThreadItem {
            originator: Some("test_originator".to_string()),
            path: p1,
            thread_id: Some(thread_id_from_uuid(u1)),
            first_user_message: Some("Hello from user".to_string()),
            preview: Some("Hello from user".to_string()),
            project_id: None,
            daybreak_enabled: None,
            section: None,
            cwd: Some(Path::new(".").to_path_buf()),
            git_branch: None,
            git_sha: None,
            git_origin_url: None,
            source: Some(SessionSource::VSCode),
            history_mode: Default::default(),
            attached_to_thread_id: None,
            parent_thread_id: None,
            agent_nickname: None,
            agent_role: None,
            model_provider: Some(TEST_PROVIDER.to_string()),
            model: None,
            reasoning_effort: None,
            cli_version: Some("test_version".to_string()),
            created_at: Some("2025-03-01T09-00-00".into()),
            recency_at: updated_page3.first().cloned().flatten(),
            updated_at: updated_page3.first().cloned().flatten(),
        }],
        next_cursor: None,
        num_scanned_files: 5, // scanned 05, 04 (anchor), 03, 02 (anchor), 01
        reached_scan_cap: false,
    };
    assert_eq!(page3, expected_page3);
}

#[tokio::test]
async fn test_list_threads_scans_past_head_for_user_event() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let uuid = Uuid::from_u128(99);
    let ts = "2025-05-01T10-30-00";
    let path = write_session_file_with_delayed_user_event(
        home, ts, uuid, /*meta_lines_before_user*/ 12,
    )
    .unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let rollout = fs::read_to_string(&path).unwrap();
    let (headers, user_event) = rollout.trim_end().rsplit_once('\n').unwrap();
    let malformed_event = r#"{"type":"event_msg"}"#;
    // Persisted events can use an escaped outer tag or a numeric inner tag.
    for event in [
        user_event.to_owned(),
        user_event.replace(r#""event_msg""#, r#""event\u005fmsg""#),
        user_event.replace(r#""user_message""#, "20"),
    ] {
        fs::write(
            &path,
            format!("{headers}\ninvalid json\n{malformed_event}\n{event}\n"),
        )
        .unwrap();
        let page = get_threads(
            home,
            /*page_size*/ 10,
            /*cursor*/ None,
            ThreadSortKey::CreatedAt,
            INTERACTIVE_SESSION_SOURCES.as_slice(),
            Some(provider_filter.as_slice()),
            /*cwd_filters*/ None,
            TEST_PROVIDER,
        )
        .await
        .unwrap();

        let [item] = page.items.as_slice() else {
            panic!("expected one thread, got {}", page.items.len());
        };
        assert_eq!(item.thread_id, Some(thread_id_from_uuid(uuid)));
        assert_eq!(item.first_user_message.as_deref(), Some("Hello from user"));
    }
}

#[tokio::test]
async fn test_list_threads_uses_goal_objective_as_preview() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let uuid = Uuid::from_u128(100);
    let ts = "2025-05-02T10-30-00";
    write_goal_started_session_file(
        home,
        ts,
        uuid,
        "optimize the benchmark",
        /*later_user_message*/ None,
    )
    .unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();

    assert_eq!(page.items.len(), 1);
    let item = &page.items[0];
    assert_eq!(item.thread_id, Some(thread_id_from_uuid(uuid)));
    assert_eq!(item.preview.as_deref(), Some("optimize the benchmark"));
    assert_eq!(item.first_user_message, None);
}

#[tokio::test]
async fn test_guardian_rollout_uses_compact_preview() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let uuid = Uuid::from_u128(/*v*/ 102);
    let ts = "2025-05-03T10-30-00";
    write_session_file(
        home,
        ts,
        uuid,
        /*num_records*/ 1,
        Some(SessionSource::SubAgent(SubAgentSource::Other(
            "guardian".to_string(),
        ))),
    )
    .unwrap();

    let path = home.join(format!("sessions/2025/05/03/rollout-{ts}-{uuid}.jsonl"));
    let item = crate::read_thread_item_from_rollout(path)
        .await
        .expect("guardian rollout should produce a thread item");

    assert_eq!(
        item.preview.as_deref(),
        Some(codex_state::GUARDIAN_THREAD_PREVIEW)
    );
    assert_eq!(item.first_user_message, None);
}

#[tokio::test]
async fn test_goal_first_thread_reads_later_user_message() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let uuid = Uuid::from_u128(101);
    let ts = "2025-05-02T10-30-00";
    write_goal_started_session_file(
        home,
        ts,
        uuid,
        "optimize the benchmark",
        Some("run the benchmark"),
    )
    .unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();

    assert_eq!(page.items.len(), 1);
    let item = &page.items[0];
    assert_eq!(item.thread_id, Some(thread_id_from_uuid(uuid)));
    assert_eq!(item.preview.as_deref(), Some("optimize the benchmark"));
    assert_eq!(
        item.first_user_message.as_deref(),
        Some("run the benchmark")
    );
}

#[tokio::test]
async fn test_get_thread_contents() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let uuid = Uuid::new_v4();
    let ts = "2025-04-01T10-30-00";
    write_session_file(
        home,
        ts,
        uuid,
        /*num_records*/ 2,
        Some(SessionSource::VSCode),
    )
    .unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page = get_threads(
        home,
        /*page_size*/ 1,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();
    let path = &page.items[0].path;

    let content = tokio::fs::read_to_string(path).await.unwrap();

    // Page equality (single item)
    let expected_path = home
        .join("sessions")
        .join("2025")
        .join("04")
        .join("01")
        .join(format!("rollout-2025-04-01T10-30-00-{uuid}.jsonl"));
    let expected_page = ThreadsPage {
        items: vec![ThreadItem {
            originator: Some("test_originator".to_string()),
            path: expected_path,
            thread_id: Some(thread_id_from_uuid(uuid)),
            first_user_message: Some("Hello from user".to_string()),
            preview: Some("Hello from user".to_string()),
            project_id: None,
            daybreak_enabled: None,
            section: None,
            cwd: Some(Path::new(".").to_path_buf()),
            git_branch: None,
            git_sha: None,
            git_origin_url: None,
            source: Some(SessionSource::VSCode),
            history_mode: Default::default(),
            attached_to_thread_id: None,
            parent_thread_id: None,
            agent_nickname: None,
            agent_role: None,
            model_provider: Some(TEST_PROVIDER.to_string()),
            model: None,
            reasoning_effort: None,
            cli_version: Some("test_version".to_string()),
            created_at: Some(ts.into()),
            recency_at: page.items[0].updated_at.clone(),
            updated_at: page.items[0].updated_at.clone(),
        }],
        next_cursor: None,
        num_scanned_files: 1,
        reached_scan_cap: false,
    };
    assert_eq!(page, expected_page);

    // Entire file contents equality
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
            "base_instructions": null,
            "source": "vscode",
            "model_provider": "test-provider",
        }
    });
    let user_event = serde_json::json!({
        "timestamp": ts,
        "type": "event_msg",
        "payload": {"type": "user_message", "message": "Hello from user", "kind": "plain"}
    });
    let rec0 = serde_json::json!({"record_type": "response", "index": 0});
    let rec1 = serde_json::json!({"record_type": "response", "index": 1});
    let expected_content = format!("{meta}\n{user_event}\n{rec0}\n{rec1}\n");
    assert_eq!(content, expected_content);
}

#[tokio::test]
async fn test_base_instructions_missing_in_meta_defaults_to_null() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let ts = "2025-04-02T10-30-00";
    let uuid = Uuid::from_u128(101);
    let payload = serde_json::json!({
        "id": uuid,
        "timestamp": ts,
        "cwd": ".",
        "originator": "test_originator",
        "cli_version": "test_version",
        "source": "vscode",
        "model_provider": "test-provider",
    });
    write_session_file_with_meta_payload(home, ts, uuid, payload).unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page = get_threads(
        home,
        /*page_size*/ 1,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();

    let head = read_head_for_summary(&page.items[0].path)
        .await
        .expect("session meta head");
    let first = head.first().expect("first head entry");
    assert_eq!(
        first.get("base_instructions"),
        Some(&serde_json::Value::Null)
    );
}

#[tokio::test]
async fn test_base_instructions_present_in_meta_is_preserved() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let ts = "2025-04-03T10-30-00";
    let uuid = Uuid::from_u128(102);
    let base_text = "Custom base instructions";
    let payload = serde_json::json!({
        "id": uuid,
        "timestamp": ts,
        "cwd": ".",
        "originator": "test_originator",
        "cli_version": "test_version",
        "source": "vscode",
        "model_provider": "test-provider",
        "base_instructions": {"text": base_text},
    });
    write_session_file_with_meta_payload(home, ts, uuid, payload).unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page = get_threads(
        home,
        /*page_size*/ 1,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();

    let head = read_head_for_summary(&page.items[0].path)
        .await
        .expect("session meta head");
    let first = head.first().expect("first head entry");
    let base = first
        .get("base_instructions")
        .and_then(|value| value.get("text"))
        .and_then(serde_json::Value::as_str);
    assert_eq!(base, Some(base_text));
}

#[tokio::test]
async fn read_head_for_summary_omits_harness_metadata() {
    let temp = TempDir::new().unwrap();
    let rollout_path = temp.path().join("rollout.jsonl");
    let response_item = ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: "hello".to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    let line = RolloutLine {
        timestamp: "2025-04-03T10:30:00Z".to_string(),
        ordinal: None,
        item: RolloutItem::ResponseItem(ResponseItemEnvelope {
            item: response_item.clone(),
            metadata: Some(CodexHarnessMetadata::default()),
        }),
    };
    fs::write(
        &rollout_path,
        format!("{}\n", serde_json::to_string(&line).unwrap()),
    )
    .unwrap();

    let head = read_head_for_summary(&rollout_path).await.unwrap();

    assert_eq!(head, vec![serde_json::to_value(response_item).unwrap()]);
    assert!(head[0].get("metadata").is_none());
}

#[tokio::test]
async fn test_created_at_sort_uses_file_mtime_for_updated_at() -> Result<()> {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let ts = "2025-06-01T08-00-00";
    let uuid = Uuid::from_u128(43);
    write_session_file(
        home,
        ts,
        uuid,
        /*num_records*/ 0,
        Some(SessionSource::VSCode),
    )
    .unwrap();

    let created = PrimitiveDateTime::parse(
        ts,
        format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]"),
    )?
    .assume_utc();
    let updated = created + Duration::hours(2);
    let expected_updated = updated.format(&time::format_description::well_known::Rfc3339)?;

    let file_path = home
        .join("sessions")
        .join("2025")
        .join("06")
        .join("01")
        .join(format!("rollout-{ts}-{uuid}.jsonl"));
    let file = std::fs::OpenOptions::new().write(true).open(&file_path)?;
    let times = FileTimes::new().set_modified(updated.into());
    file.set_times(times)?;

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page = get_threads(
        home,
        /*page_size*/ 1,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await?;

    let item = page.items.first().expect("conversation item");
    assert_eq!(item.created_at.as_deref(), Some(ts));
    assert_eq!(item.updated_at.as_deref(), Some(expected_updated.as_str()));

    Ok(())
}

#[tokio::test]
async fn test_updated_at_uses_file_mtime() -> Result<()> {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let ts = "2025-06-01T08-00-00";
    let uuid = Uuid::from_u128(42);
    let day_dir = home.join("sessions").join("2025").join("06").join("01");
    fs::create_dir_all(&day_dir)?;
    let file_path = day_dir.join(format!("rollout-{ts}-{uuid}.jsonl"));
    let mut file = File::create(&file_path)?;

    let conversation_id = ThreadId::from_string(&uuid.to_string())?;
    let meta_line = RolloutLine {
        timestamp: ts.to_string(),
        ordinal: None,
        item: RolloutItem::SessionMeta(Box::new(SessionMetaLine {
            meta: SessionMeta {
                account_scoped: false,
                attached_thread: false,
                creator_user_id: None,
                creator_account_id: None,
                session_id: conversation_id.into(),
                id: conversation_id,
                forked_from_id: None,
                forked_from_ordinal_exclusive: None,
                parent_thread_id: None,
                timestamp: ts.to_string(),
                cwd: ".".into(),
                runtime_workspace_roots: None,
                originator: "test_originator".into(),
                cli_version: "test_version".into(),
                source: SessionSource::VSCode,
                thread_source: None,
                agent_path: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some("test-provider".into()),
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
        })),
    };
    writeln!(file, "{}", serde_json::to_string(&meta_line)?)?;

    let user_event_line = RolloutLine {
        timestamp: ts.to_string(),
        ordinal: None,
        item: RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
            client_id: None,
            message: "hello".into(),
            images: None,
            text_elements: Vec::new(),
            local_images: Vec::new(),
            ..Default::default()
        })),
    };
    writeln!(file, "{}", serde_json::to_string(&user_event_line)?)?;

    let total_messages = 12usize;
    for idx in 0..total_messages {
        let response_line = RolloutLine {
            timestamp: format!("{ts}-{idx:02}"),
            ordinal: None,
            item: RolloutItem::ResponseItem(ResponseItemEnvelope::new(ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: None,
                role: "assistant".into(),
                content: vec![ContentItem::OutputText {
                    annotations: None,
                    logprobs: None,
                    text: format!("reply-{idx}"),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            })),
        };
        writeln!(file, "{}", serde_json::to_string(&response_line)?)?;
    }
    drop(file);

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page = get_threads(
        home,
        /*page_size*/ 1,
        /*cursor*/ None,
        ThreadSortKey::UpdatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await?;
    let item = page.items.first().expect("conversation item");
    assert_eq!(item.created_at.as_deref(), Some(ts));
    let updated = item
        .updated_at
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .expect("updated_at set from file mtime");
    let now = chrono::Utc::now();
    let age = now - updated;
    assert!(age.num_seconds().abs() < 30);

    Ok(())
}

#[tokio::test]
async fn test_filesystem_cursor_pages_through_same_timestamp_ties() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let ts = "2025-07-01T00-00-00";
    let u1 = Uuid::from_u128(1);
    let u2 = Uuid::from_u128(2);
    let u3 = Uuid::from_u128(3);

    write_session_file(
        home,
        ts,
        u1,
        /*num_records*/ 0,
        Some(SessionSource::VSCode),
    )
    .unwrap();
    write_session_file(
        home,
        ts,
        u2,
        /*num_records*/ 0,
        Some(SessionSource::VSCode),
    )
    .unwrap();
    write_session_file(
        home,
        ts,
        u3,
        /*num_records*/ 0,
        Some(SessionSource::VSCode),
    )
    .unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let page1 = get_threads(
        home,
        /*page_size*/ 2,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();

    let p3 = home
        .join("sessions")
        .join("2025")
        .join("07")
        .join("01")
        .join(format!("rollout-2025-07-01T00-00-00-{u3}.jsonl"));
    let p2 = home
        .join("sessions")
        .join("2025")
        .join("07")
        .join("01")
        .join(format!("rollout-2025-07-01T00-00-00-{u2}.jsonl"));
    let updated_page1: Vec<Option<String>> =
        page1.items.iter().map(|i| i.updated_at.clone()).collect();
    let expected_cursor1 = parse_cursor(&format!("{ts}|{u2}")).unwrap();
    let expected_page1 = ThreadsPage {
        items: vec![
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p3,
                thread_id: Some(thread_id_from_uuid(u3)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some(ts.to_string()),
                recency_at: updated_page1.first().cloned().flatten(),
                updated_at: updated_page1.first().cloned().flatten(),
            },
            ThreadItem {
                originator: Some("test_originator".to_string()),
                path: p2,
                thread_id: Some(thread_id_from_uuid(u2)),
                first_user_message: Some("Hello from user".to_string()),
                preview: Some("Hello from user".to_string()),
                project_id: None,
                daybreak_enabled: None,
                section: None,
                cwd: Some(Path::new(".").to_path_buf()),
                git_branch: None,
                git_sha: None,
                git_origin_url: None,
                source: Some(SessionSource::VSCode),
                history_mode: Default::default(),
                attached_to_thread_id: None,
                parent_thread_id: None,
                agent_nickname: None,
                agent_role: None,
                model_provider: Some(TEST_PROVIDER.to_string()),
                model: None,
                reasoning_effort: None,
                cli_version: Some("test_version".to_string()),
                created_at: Some(ts.to_string()),
                recency_at: updated_page1.get(1).cloned().flatten(),
                updated_at: updated_page1.get(1).cloned().flatten(),
            },
        ],
        next_cursor: Some(expected_cursor1.clone()),
        num_scanned_files: 3, // scanned u3, u2, peeked u1
        reached_scan_cap: false,
    };
    assert_eq!(page1, expected_page1);

    let legacy_cursor = parse_cursor(ts).unwrap();
    for (cursor, expected_ids) in [
        (expected_cursor1, vec![thread_id_from_uuid(u1)]),
        (legacy_cursor, vec![]),
    ] {
        let page = get_threads(
            home,
            /*page_size*/ 2,
            Some(&cursor),
            ThreadSortKey::CreatedAt,
            INTERACTIVE_SESSION_SOURCES.as_slice(),
            Some(provider_filter.as_slice()),
            /*cwd_filters*/ None,
            TEST_PROVIDER,
        )
        .await
        .unwrap();
        let ids: Vec<_> = page
            .items
            .iter()
            .map(|item| item.thread_id.unwrap())
            .collect();
        assert_eq!(ids, expected_ids);
        assert_eq!(page.next_cursor, None);
    }
}

#[tokio::test]
async fn test_source_filter_excludes_non_matching_sessions() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let interactive_id = Uuid::from_u128(42);
    let non_interactive_id = Uuid::from_u128(77);

    write_session_file(
        home,
        "2025-08-02T10-00-00",
        interactive_id,
        /*num_records*/ 2,
        Some(SessionSource::Cli),
    )
    .unwrap();
    write_session_file(
        home,
        "2025-08-01T10-00-00",
        non_interactive_id,
        /*num_records*/ 2,
        Some(SessionSource::Exec),
    )
    .unwrap();

    let provider_filter = provider_vec(&[TEST_PROVIDER]);
    let interactive_only = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        Some(provider_filter.as_slice()),
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();
    let paths: Vec<_> = interactive_only
        .items
        .iter()
        .map(|item| item.path.as_path())
        .collect();

    assert_eq!(paths.len(), 1);
    assert!(paths.iter().all(|path| {
        path.ends_with("rollout-2025-08-02T10-00-00-00000000-0000-0000-0000-00000000002a.jsonl")
    }));

    let all_sessions = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        NO_SOURCE_FILTER,
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await
    .unwrap();
    let all_paths: Vec<_> = all_sessions
        .items
        .into_iter()
        .map(|item| item.path)
        .collect();
    assert_eq!(all_paths.len(), 2);
    assert!(all_paths.iter().any(|path| {
        path.ends_with("rollout-2025-08-02T10-00-00-00000000-0000-0000-0000-00000000002a.jsonl")
    }));
    assert!(all_paths.iter().any(|path| {
        path.ends_with("rollout-2025-08-01T10-00-00-00000000-0000-0000-0000-00000000004d.jsonl")
    }));
}

#[tokio::test]
async fn test_listing_filters_use_canonical_session_metadata() -> Result<()> {
    let home = TempDir::new()?;
    let id = Uuid::from_u128(78);
    let ts = "2025-08-03T10-00-00";
    write_session_file(
        home.path(),
        ts,
        id,
        /*num_records*/ 0,
        Some(SessionSource::Exec),
    )?;
    let path = home
        .path()
        .join(format!("sessions/2025/08/03/rollout-{ts}-{id}.jsonl"));
    let contents = fs::read_to_string(&path)?;
    let mut lines = contents.lines();
    let canonical = lines.next().expect("canonical metadata");
    let user = lines.next().expect("user event");
    let mut copied: serde_json::Value = serde_json::from_str(canonical)?;
    copied["payload"]["source"] = serde_json::json!("cli");
    fs::write(&path, format!("{canonical}\n{copied}\n{user}\n"))?;

    let page = get_threads(
        home.path(),
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        INTERACTIVE_SESSION_SOURCES.as_slice(),
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        TEST_PROVIDER,
    )
    .await?;
    assert_eq!(page.items, Vec::new());
    Ok(())
}

#[tokio::test]
async fn test_model_provider_filter_selects_only_matching_sessions() -> Result<()> {
    let temp = TempDir::new().unwrap();
    let home = temp.path();

    let openai_id = Uuid::from_u128(1);
    let beta_id = Uuid::from_u128(2);
    let none_id = Uuid::from_u128(3);

    write_session_file_with_provider(
        home,
        "2025-09-01T12-00-00",
        openai_id,
        /*num_records*/ 1,
        Some(SessionSource::VSCode),
        Some("openai"),
    )?;
    write_session_file_with_provider(
        home,
        "2025-09-01T11-00-00",
        beta_id,
        /*num_records*/ 1,
        Some(SessionSource::VSCode),
        Some("beta"),
    )?;
    write_session_file_with_provider(
        home,
        "2025-09-01T10-00-00",
        none_id,
        /*num_records*/ 1,
        Some(SessionSource::VSCode),
        /*model_provider*/ None,
    )?;

    let openai_id_str = openai_id.to_string();
    let none_id_str = none_id.to_string();
    let openai_filter = provider_vec(&["openai"]);
    let openai_sessions = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        NO_SOURCE_FILTER,
        Some(openai_filter.as_slice()),
        /*cwd_filters*/ None,
        "openai",
    )
    .await?;
    assert_eq!(openai_sessions.items.len(), 2);
    let openai_ids: Vec<_> = openai_sessions
        .items
        .iter()
        .filter_map(|item| item.thread_id.as_ref().map(ToString::to_string))
        .collect();
    assert!(openai_ids.contains(&openai_id_str));
    assert!(openai_ids.contains(&none_id_str));

    let beta_filter = provider_vec(&["beta"]);
    let beta_sessions = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        NO_SOURCE_FILTER,
        Some(beta_filter.as_slice()),
        /*cwd_filters*/ None,
        "openai",
    )
    .await?;
    assert_eq!(beta_sessions.items.len(), 1);
    let beta_id_str = beta_id.to_string();
    let beta_head = beta_sessions
        .items
        .first()
        .and_then(|item| item.thread_id.as_ref().map(ToString::to_string));
    assert_eq!(beta_head.as_deref(), Some(beta_id_str.as_str()));

    let unknown_filter = provider_vec(&["unknown"]);
    let unknown_sessions = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        NO_SOURCE_FILTER,
        Some(unknown_filter.as_slice()),
        /*cwd_filters*/ None,
        "openai",
    )
    .await?;
    assert!(unknown_sessions.items.is_empty());

    let all_sessions = get_threads(
        home,
        /*page_size*/ 10,
        /*cursor*/ None,
        ThreadSortKey::CreatedAt,
        NO_SOURCE_FILTER,
        /*model_providers*/ None,
        /*cwd_filters*/ None,
        "openai",
    )
    .await?;
    assert_eq!(all_sessions.items.len(), 3);

    Ok(())
}
