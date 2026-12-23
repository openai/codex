use codex_utils_absolute_path::test_support::PathExt;
use std::collections::HashMap;
use std::fs;
use std::fs::FileTimes;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HistoryPosition;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::UserMessageEvent;
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use uuid::Uuid;

use super::RolloutCompressionTrigger::Startup;
use super::*;
use crate::InitialHistory;
use crate::RolloutConfig;
use crate::RolloutItem;
use crate::RolloutLine;
use crate::RolloutRecorder;
use crate::RolloutRecorderParams;
use crate::RolloutSnippetMatcher;
use crate::append_rollout_item_to_path;
use crate::read_session_meta_line;
use crate::search_rollout_matches;

#[tokio::test]
async fn load_rollout_items_reads_compressed_rollout() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(1);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "hello compressed")?;
    compress_now(&rollout_path)?;

    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;

    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 0);
    assert_eq!(items.len(), 2);
    assert!(!rollout_path.exists());
    assert!(compressed_rollout_path(&rollout_path).exists());
    Ok(())
}

#[tokio::test]
async fn full_history_load_preserves_records_and_errors_across_representations()
-> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(19);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "message with unicode: π")?;
    let original = fs::read_to_string(&path)?;
    let expected = RolloutRecorder::load_rollout_items(&path).await?;
    let contents = format!(
        " \r\ninvalid JSON\n{{}}\n{}",
        original.trim_end().replace('\n', "\r\n")
    );
    fs::write(&path, &contents)?;
    let expected = (expected.0, expected.1, 2);
    assert_eq!(
        serde_json::to_value(RolloutRecorder::load_rollout_items(&path).await?)?,
        serde_json::to_value(&expected)?
    );
    compress_now(&path)?;
    assert_eq!(
        serde_json::to_value(RolloutRecorder::load_rollout_items(&path).await?)?,
        serde_json::to_value(&expected)?
    );

    // The final record has no newline. Charge decoded bytes, including the CRLFs.
    let read = |limit| {
        read_bounded_rollout_lines(&path, limit, |lines| lines.collect::<io::Result<Vec<_>>>())
    };
    assert_eq!(
        read(contents.len()).await?,
        contents.lines().collect::<Vec<_>>()
    );
    assert_eq!(
        read(contents.len() - 1).await.unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );

    for bytes in [b" \r\n\n".as_slice(), b"valid utf8\n\xff".as_slice()] {
        fs::write(&path, bytes)?;
        let plain = RolloutRecorder::load_rollout_items(&path)
            .await
            .unwrap_err();
        compress_now(&path)?;
        let compressed = RolloutRecorder::load_rollout_items(&path)
            .await
            .unwrap_err();
        assert_eq!(
            (compressed.kind(), compressed.to_string()),
            (plain.kind(), plain.to_string())
        );
    }
    Ok(())
}

#[tokio::test]
async fn metadata_and_preview_reads_stop_before_invalid_utf8_tail() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(16);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "first message")?;
    let mut contents = fs::read(&rollout_path)?;
    contents.resize(contents.len() + 64 * 1024, 0xff);
    fs::write(&rollout_path, contents)?;

    let session_meta = read_session_meta_line(&rollout_path).await?;

    assert_eq!(session_meta.meta.id, thread_id);
    let summary = crate::list::read_thread_item_from_rollout(rollout_path).await;
    assert_eq!(
        summary.and_then(|item| item.first_user_message),
        Some("first message".to_string())
    );
    Ok(())
}

#[tokio::test]
async fn metadata_and_preview_reads_stop_before_invalid_utf8_compressed_tail() -> anyhow::Result<()>
{
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(17);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "first message")?;
    let mut contents = fs::read(&rollout_path)?;
    contents.resize(contents.len() + 64 * 1024, 0xff);
    fs::write(&rollout_path, contents)?;
    compress_now(&rollout_path)?;

    let session_meta = read_session_meta_line(&rollout_path).await?;

    assert_eq!(session_meta.meta.id, thread_id);
    assert!(!rollout_path.exists());
    assert!(compressed_rollout_path(&rollout_path).exists());
    let summary = crate::list::read_thread_item_from_rollout(rollout_path).await;
    assert_eq!(
        summary.and_then(|item| item.first_user_message),
        Some("first message".to_string())
    );
    Ok(())
}

#[tokio::test]
async fn read_session_meta_line_preserves_pre_header_and_error_semantics() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(18);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "after metadata")?;
    let contents = fs::read_to_string(&rollout_path)?;
    let (session_meta, tail) = contents.split_once('\n').expect("session metadata line");
    let mut bounded =
        open_bounded_rollout_line_reader(&rollout_path, session_meta.len() + 1).await?;
    assert_eq!(bounded.next_line().await?.as_deref(), Some(session_meta));
    assert_eq!(
        bounded.next_line().await.unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    let mut session_meta = serde_json::from_str::<serde_json::Value>(session_meta)?;
    session_meta["payload"]
        .as_object_mut()
        .expect("session metadata payload")
        .remove("session_id");
    let contents = format!("{session_meta}\n{tail}");
    let ignored_event = serde_json::json!({
        "timestamp": "2025-01-03T12:00:00Z",
        "type": "event_msg",
        "payload": {"type": "user_message", "message": "before metadata", "kind": "plain"}
    });
    fs::write(
        &rollout_path,
        format!("\nnot json\n{ignored_event}\n{contents}"),
    )?;

    let session_meta = read_session_meta_line(&rollout_path).await?;

    assert_eq!(session_meta.meta.id, thread_id);

    let response_item = serde_json::json!({
        "timestamp": "2025-01-03T12:00:00Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "before metadata"}]
        }
    });
    fs::write(&rollout_path, format!("{response_item}\n{contents}"))?;

    let error = read_session_meta_line(&rollout_path)
        .await
        .expect_err("response item before metadata should fail");

    assert_eq!(
        error.to_string(),
        format!(
            "rollout at {} does not start with session metadata",
            rollout_path.display()
        )
    );

    let unknown_history_mode = serde_json::json!({
        "timestamp": "2025-01-03T12:00:00Z",
        "type": "session_meta",
        "payload": {
            "session_id": uuid.to_string(),
            "id": uuid.to_string(),
            "timestamp": "2025-01-03T12:00:00Z",
            "cwd": ".",
            "originator": "test",
            "cli_version": "test",
            "source": "cli",
            "model_provider": "test-provider",
            "history_mode": "future",
        },
    });
    fs::write(&rollout_path, format!("{unknown_history_mode}\n{contents}"))?;

    let error = read_session_meta_line(&rollout_path)
        .await
        .expect_err("unknown history mode before valid metadata should fail");

    assert!(
        error
            .to_string()
            .starts_with("invalid session metadata history_mode:"),
        "{error}"
    );

    fs::write(&rollout_path, "\nnot json\n")?;

    let error = read_session_meta_line(&rollout_path)
        .await
        .expect_err("rollout without selected records should fail");

    assert_eq!(
        error.to_string(),
        format!("rollout at {} is empty", rollout_path.display())
    );
    Ok(())
}

#[test]
fn rollout_file_from_path_normalizes_compressed_file_names() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(7);
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    let compressed_path = compressed_rollout_path(&rollout_path);

    assert_eq!(
        RolloutFile::from_path(compressed_path.clone()),
        Some(RolloutFile {
            path: compressed_path,
            plain_file_name: format!("rollout-2025-01-03T12-00-00-{uuid}.jsonl"),
        })
    );
    Ok(())
}

#[test]
fn rollout_file_from_path_hides_compressed_sibling_when_plain_exists() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(8);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "plain wins")?;

    assert_eq!(
        RolloutFile::from_path(compressed_rollout_path(&rollout_path)),
        None
    );
    Ok(())
}

#[tokio::test]
async fn append_rollout_item_materializes_compressed_rollout() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(2);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "hello before append")?;
    compress_now(&rollout_path)?;

    append_rollout_item_to_path(
        &rollout_path,
        &RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
            message: "hello after append".to_string(),
            ..Default::default()
        })),
    )
    .await?;

    assert!(rollout_path.exists());
    assert!(!compressed_rollout_path(&rollout_path).exists());
    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;
    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 0);
    assert_eq!(items.len(), 3);
    Ok(())
}

#[tokio::test]
async fn search_rollout_matches_uses_logical_path_for_compressed_rollout() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(15);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "targeted search term")?;
    compress_now(&rollout_path)?;

    let matches = search_rollout_matches(
        std::path::Path::new("missing-rg-for-test"),
        home.path(),
        /*archived*/ false,
        "search term",
    )
    .await?;

    assert_eq!(matches, std::collections::HashSet::from([rollout_path]));
    Ok(())
}

#[tokio::test]
async fn compressed_search_preserves_first_visible_snippet_and_no_match() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(22);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "an unrelated first message")?;
    let mut contents = fs::read(&path)?;
    contents.extend_from_slice(b"{malformed needle raw-only}\n");
    fs::write(&path, contents)?;
    for message in [
        "the first Needle [x] is visible",
        "the second needle is visible",
    ] {
        append_rollout_item_to_path(
            &path,
            &RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                message: message.to_string(),
                ..Default::default()
            })),
        )
        .await?;
    }

    for compressed in [false, true] {
        if compressed {
            compress_now(&path)?;
        }
        for (query, expected) in [
            ("NEEDLE", Some("the first Needle [x] is visible")),
            ("[x]", Some("the first Needle [x] is visible")),
            ("raw-only", None),
            ("absent", None),
        ] {
            assert_eq!(
                RolloutSnippetMatcher::new(query).first_match(&path).await?,
                expected.map(str::to_string),
                "compressed={compressed}, query={query}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn compressed_search_only_reports_stream_errors_before_a_match() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(23);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "needle before unreadable tail")?;
    let mut contents = fs::read(&path)?;
    contents.extend_from_slice(b"\xff\n");
    fs::write(&path, contents)?;
    compress_now(&path)?;
    assert_eq!(
        RolloutSnippetMatcher::new("needle")
            .first_match(&path)
            .await?,
        Some("needle before unreadable tail".to_owned())
    );
    assert_eq!(
        RolloutSnippetMatcher::new("absent")
            .first_match(&path)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    Ok(())
}

#[tokio::test]
async fn compressed_search_stops_between_lines_when_cancelled() -> anyhow::Result<()> {
    struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(24);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "multiple lines are available")?;
    compress_now(&path)?;
    let reader = open_rollout_line_reader(&path).await?;
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let (finished, done) = tokio::sync::oneshot::channel();
    let guard = NotifyOnDrop(Some(finished));
    let mut entered = Some(entered);
    let handle = tokio::spawn(reader.find_map(move |_| {
        let _guard = &guard;
        seen.fetch_add(1, Ordering::SeqCst);
        if let Some(entered) = entered.take() {
            let _ = entered.send(());
            let _ = blocked.recv();
        }
        None::<()>
    }));
    waiting.await?;
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    release.send(())?;
    tokio::time::timeout(Duration::from_secs(5), done).await??;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn worker_compresses_old_active_and_archived_rollouts() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let active_uuid = Uuid::from_u128(3);
    let active_id = ThreadId::from_string(&active_uuid.to_string())?;
    let active_path = rollout_path(home.path(), "2025-01-03T12-00-00", active_uuid);
    write_rollout(&active_path, active_id, "old active")?;
    set_old_mtime(&active_path)?;

    let archived_uuid = Uuid::from_u128(4);
    let archived_id = ThreadId::from_string(&archived_uuid.to_string())?;
    let archived_path = archived_rollout_path(home.path(), "2025-01-04T12-00-00", archived_uuid);
    write_rollout(&archived_path, archived_id, "old archived")?;
    set_old_mtime(&archived_path)?;

    let fresh_uuid = Uuid::from_u128(5);
    let fresh_id = ThreadId::from_string(&fresh_uuid.to_string())?;
    let fresh_path = rollout_path(home.path(), "2025-01-05T12-00-00", fresh_uuid);
    write_rollout(&fresh_path, fresh_id, "fresh active")?;
    // Reading this recently modified file would advance its old access time on relatime mounts.
    fs::OpenOptions::new()
        .write(true)
        .open(&fresh_path)?
        .set_times(FileTimes::new().set_accessed(SystemTime::UNIX_EPOCH))?;
    let fresh_accessed = fs::metadata(&fresh_path)?.accessed()?;

    let stale_temp = active_path.with_file_name("rollout-stale.jsonl.zst.tmp");
    fs::write(&stale_temp, "stale temp")?;
    set_old_mtime(&stale_temp)?;
    // A crash during metadata restoration can leave the data file unreadable.
    #[cfg(unix)]
    fs::set_permissions(&stale_temp, fs::Permissions::from_mode(0o000))?;

    let fresh_temp = active_path.with_file_name("rollout-fresh.jsonl.zst.tmp");
    fs::write(&fresh_temp, "fresh temp")?;

    // Pause materialization after restoring the old metadata, before publication.
    let mut live_temp = tempfile::Builder::new()
        .prefix(".rollout-materialize-")
        .tempfile_in(active_path.parent().unwrap())?;
    live_temp.write_all(b"live materialization")?;
    access_metadata::copy(&fs::File::open(&active_path)?, live_temp.as_file())?;
    let source_modified = fs::metadata(&active_path)?.modified()?;

    worker::run(home.path().to_path_buf(), Startup).await?;

    assert!(!active_path.exists());
    assert!(compressed_rollout_path(&active_path).exists());
    assert!(!archived_path.exists());
    assert!(compressed_rollout_path(&archived_path).exists());
    assert!(fresh_path.exists());
    assert!(!compressed_rollout_path(&fresh_path).exists());
    assert_eq!(fs::metadata(&fresh_path)?.accessed()?, fresh_accessed);
    assert!(!stale_temp.exists());
    assert!(fresh_temp.exists());
    let materialized_path = home.path().join("materialized.jsonl");
    persist_temp_file_noclobber(live_temp, &materialized_path)?;
    assert_eq!(
        fs::metadata(&materialized_path)?.modified()?,
        source_modified
    );
    assert_eq!(fs::read(&materialized_path)?, b"live materialization");
    assert!(
        home.path()
            .join(".tmp")
            .join("rollout-compression.lock")
            .exists()
    );
    Ok(())
}

#[tokio::test]
async fn worker_waits_for_rollout_maintenance_before_compressing() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(26);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "migration in progress")?;
    set_old_mtime(&path)?;
    let guard = crate::try_acquire_rollout_maintenance_lock(home.path())?
        .expect("claim rollout maintenance lock");

    worker::run(home.path().to_path_buf(), Startup).await?;
    assert!(path.exists());
    assert!(!compressed_rollout_path(&path).exists());

    drop(guard);
    worker::run(home.path().to_path_buf(), Startup).await?;
    assert!(!path.exists());
    assert!(compressed_rollout_path(&path).exists());
    Ok(())
}

#[tokio::test]
async fn worker_compresses_archived_fork_chain() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let thread_id = ThreadId::from_string(&Uuid::from_u128(15).to_string())?;
    let source_uuid = Uuid::from_u128(16);
    let source_rollout_id = ThreadId::from_string(&source_uuid.to_string())?;
    let source_path = rollout_path(home.path(), "2025-01-03T12-00-00", source_uuid);
    write_rollout(&source_path, thread_id, "referenced source")?;
    set_old_mtime(&source_path)?;

    let child_uuid = Uuid::from_u128(17);
    let child_path = archived_rollout_path(home.path(), "2025-01-03T12-00-01", child_uuid);
    write_rollout(&child_path, thread_id, "fork child")?;
    set_history_base(
        child_path.as_path(),
        HistoryPosition {
            thread_id: source_rollout_id,
            end_ordinal_exclusive: 2,
            end_byte_offset: std::fs::metadata(source_path.as_path())?.len(),
        },
    )?;
    set_old_mtime(&child_path)?;
    let original_source = fs::read(&source_path)?;
    let original_child = fs::read(&child_path)?;

    worker::run(home.path().to_path_buf(), Startup).await?;

    for (path, original) in [
        (&source_path, original_source),
        (&child_path, original_child),
    ] {
        assert!(!path.exists(), "compression should replace {path:?}");
        let mut restored = Vec::new();
        crate::open_rollout_seekable_reader(path, || false)?.read_to_end(&mut restored)?;
        assert_eq!(restored, original);
    }
    Ok(())
}

#[tokio::test]
async fn worker_skips_unreadable_metadata_without_blocking_other_compression() -> anyhow::Result<()>
{
    let home = TempDir::new()?;
    let source_uuid = Uuid::from_u128(20);
    let source_id = ThreadId::from_string(&source_uuid.to_string())?;
    let source_path = rollout_path(home.path(), "2025-01-03T12-00-00", source_uuid);
    write_rollout(&source_path, source_id, "candidate")?;
    set_old_mtime(&source_path)?;

    let unreadable_path = rollout_path(home.path(), "2025-01-03T12-00-01", Uuid::from_u128(21));
    fs::write(unreadable_path.as_path(), "{not json}\n")?;
    set_old_mtime(&unreadable_path)?;

    worker::run(home.path().to_path_buf(), Startup).await?;

    assert!(!source_path.exists());
    assert!(compressed_rollout_path(&source_path).exists());
    assert!(unreadable_path.exists());
    Ok(())
}

#[tokio::test]
async fn resume_materializes_compressed_rollout_path() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let config = RolloutConfig {
        codex_home: home.path().to_path_buf(),
        sqlite: codex_state::SqliteConfig::new_for_testing(home.path().abs()),
        cwd: home.path().to_path_buf(),
        model_provider_id: "test-provider".to_string(),
        generate_memories: true,
    };
    let uuid = Uuid::from_u128(3);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "hello before resume")?;
    compress_now(&rollout_path)?;
    let compressed_path = compressed_rollout_path(&rollout_path);
    set_old_mtime(compressed_path.as_path())?;
    let compressed_modified = fs::metadata(compressed_path.as_path())?.modified()?;

    let InitialHistory::Resumed(history) =
        RolloutRecorder::get_rollout_history(compressed_path.as_path()).await?
    else {
        panic!("expected compressed rollout to load as resumed history");
    };
    assert_eq!(history.rollout_path, Some(rollout_path.clone()));

    let recorder = RolloutRecorder::new(
        &config,
        RolloutRecorderParams::resume(compressed_path.clone()),
    )
    .await?;

    assert_eq!(recorder.rollout_path(), rollout_path.as_path());
    assert!(rollout_path.exists());
    assert!(!compressed_path.exists());
    assert!(fs::metadata(rollout_path.as_path())?.modified()? > compressed_modified);
    recorder
        .record_canonical_items(&[RolloutItem::EventMsg(EventMsg::UserMessage(
            UserMessageEvent {
                message: "hello after resume".to_string(),
                ..Default::default()
            },
        ))])
        .await?;
    recorder.flush().await?;
    recorder.shutdown().await?;

    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;
    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 0);
    assert_eq!(items.len(), 3);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn compression_preserves_rollout_permissions() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(6);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = archived_rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "restricted transcript")?;
    fs::set_permissions(&rollout_path, fs::Permissions::from_mode(0o600))?;
    set_old_mtime(&rollout_path)?;

    worker::run(home.path().to_path_buf(), Startup).await?;

    let compressed_path = compressed_rollout_path(&rollout_path);
    assert!(!rollout_path.exists());
    assert_eq!(
        fs::metadata(&compressed_path)?.permissions().mode() & 0o777,
        0o600
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn worker_preserves_inherited_acl_through_append() -> anyhow::Result<()> {
    use anyhow::Context;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(61);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = archived_rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "ACL-protected transcript")?;
    set_old_mtime(&path)?;
    // An archived rollout can retain inherited denies from its former directory.
    let acl = Command::new("/bin/chmod")
        .args(["+ai#", "0", "everyone deny writeattr"])
        .arg(&path)
        .output()?;
    assert!(acl.status.success(), "{acl:?}");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
    let acl = Command::new("/bin/chmod")
        .args(["+a#", "1", "everyone allow read,write,append,writeattr"])
        .arg(&path)
        .output()?;
    assert!(acl.status.success(), "{acl:?}");
    let before = fs::metadata(&path)?;
    let expected = RolloutRecorder::load_rollout_items(&path)
        .await
        .context("read the ACL-protected source")?;
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .context("the source ACL must permit appending before compression")?;
    assert_eq!(
        fs::File::open(&path)?
            .set_times(FileTimes::new().set_modified(SystemTime::now()))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );

    // Exercise discovery, compression, final metadata and publication through
    // the real worker, not the test-only compress_now helper.
    worker::run(home.path().to_path_buf(), Startup).await?;
    let compressed = compressed_rollout_path(&path);
    assert!(!path.exists());
    assert_eq!(
        fs::File::open(&compressed)?
            .set_times(FileTimes::new().set_modified(SystemTime::now()))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    let after = fs::metadata(&compressed)?;
    assert_eq!(after.modified()?, before.modified()?);
    assert_eq!(
        (after.uid(), after.gid(), after.permissions().mode()),
        (before.uid(), before.gid(), before.permissions().mode())
    );
    assert_eq!(
        serde_json::to_value(
            RolloutRecorder::load_rollout_items(&path)
                .await
                .context("read the worker's compressed replacement")?
        )?,
        serde_json::to_value(&expected)?
    );

    let appended = RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
        message: "append through the preserved ACL".to_string(),
        ..Default::default()
    }));
    append_rollout_item_to_path(&path, &appended)
        .await
        .context("materialize and append through the preserved ACL")?;
    assert!(!compressed.exists());
    assert_eq!(
        fs::File::open(&path)?
            .set_times(FileTimes::new().set_modified(SystemTime::now()))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    let after = fs::metadata(&path)?;
    assert_eq!(
        (after.uid(), after.gid(), after.permissions().mode()),
        (before.uid(), before.gid(), before.permissions().mode())
    );
    let mut expected_items = expected.0;
    expected_items.push(appended);
    assert_eq!(
        serde_json::to_value(RolloutRecorder::load_rollout_items(&path).await?)?,
        serde_json::to_value((expected_items, expected.1, expected.2))?
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn worker_preserves_alternate_group_through_materialization() -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(62);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = archived_rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "different group")?;
    set_old_mtime(&path)?;
    let original_group = fs::metadata(&path)?.gid();
    let groups = Command::new("id").arg("-G").output()?;
    assert!(groups.status.success());
    let groups = std::str::from_utf8(&groups.stdout)?
        .split_whitespace()
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(target_os = "linux")]
    let groups = {
        // Unmapped supplementary groups appear as the overflow GID in Bazel's
        // user namespace, but chown cannot use them.
        let gid_map = fs::read_to_string("/proc/self/gid_map")?;
        let mapped_groups = gid_map
            .lines()
            .map(|line| {
                let fields = line
                    .split_whitespace()
                    .map(str::parse::<u64>)
                    .collect::<Result<Vec<_>, _>>()?;
                anyhow::ensure!(fields.len() == 3, "invalid GID mapping: {line}");
                Ok(fields[0]..fields[0] + fields[2])
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        groups
            .into_iter()
            .filter(|group| {
                mapped_groups
                    .iter()
                    .any(|range| range.contains(&u64::from(*group)))
            })
            .collect::<Vec<_>>()
    };
    let Some(group) = groups.into_iter().find(|group| *group != original_group) else {
        eprintln!("skipping ownership regression: no alternate supplementary group");
        return Ok(());
    };
    std::os::unix::fs::chown(&path, /*uid*/ None, Some(group))?;
    assert_eq!(fs::metadata(&path)?.gid(), group);

    worker::run(home.path().to_path_buf(), Startup).await?;
    assert!(!path.exists());
    assert_eq!(fs::metadata(compressed_rollout_path(&path))?.gid(), group);
    materialize_rollout_for_append(&path, /*writer_lock*/ None).await?;
    assert_eq!(fs::metadata(&path)?.gid(), group);
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn worker_does_not_leak_temps_for_deletion_protected_rollouts() -> anyhow::Result<()> {
    use std::process::Command;

    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(63);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = archived_rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "deletion-protected transcript")?;
    set_old_mtime(&path)?;
    let acl = Command::new("/bin/chmod")
        .args(["+a", "everyone deny delete,writesecurity"])
        .arg(&path)
        .output()?;
    assert!(acl.status.success(), "{acl:?}");
    let contents = fs::read(&path)?;
    let modified = fs::metadata(&path)?.modified()?;
    let access = Command::new("/bin/ls").arg("-le").arg(&path).output()?;
    assert!(access.status.success(), "{access:?}");

    // Collect results before asserting so even a regression's protected temps
    // have their ACLs cleared before TempDir tries to remove them.
    let result: anyhow::Result<_> = async {
        let mut files_after_passes = Vec::new();
        for _ in 0..2 {
            worker::run(home.path().to_path_buf(), Startup).await?;
            files_after_passes.push(
                fs::read_dir(path.parent().unwrap())?
                    .map(|entry| entry.map(|entry| entry.path()))
                    .collect::<io::Result<Vec<_>>>()?,
            );
            // Allow the next pass without waiting for the run marker to expire.
            fs::remove_file(home.path().join(".tmp/rollout-compression.lock"))?;
        }
        let access_after = Command::new("/bin/ls").arg("-le").arg(&path).output()?;
        Ok((
            files_after_passes,
            fs::read(&path)?,
            fs::metadata(&path)?.modified()?,
            access_after,
            fs::remove_file(&path).map_err(|err| err.kind()),
        ))
    }
    .await;
    for entry in fs::read_dir(path.parent().unwrap())? {
        let cleanup = Command::new("/bin/chmod")
            .arg("-N")
            .arg(entry?.path())
            .output()?;
        assert!(cleanup.status.success(), "{cleanup:?}");
    }
    let (files_after_passes, contents_after, modified_after, access_after, deletion) = result?;
    assert!(access_after.status.success(), "{access_after:?}");
    assert_eq!(files_after_passes, vec![vec![path.clone()], vec![path]]);
    assert_eq!(
        (
            contents_after,
            modified_after,
            access_after.stdout,
            deletion
        ),
        (
            contents,
            modified,
            access.stdout,
            Err(io::ErrorKind::PermissionDenied)
        )
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn append_materialization_preserves_compressed_rollout_permissions() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(6);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "restricted transcript")?;
    compress_now(&rollout_path)?;
    let compressed_path = compressed_rollout_path(&rollout_path);
    fs::set_permissions(&compressed_path, fs::Permissions::from_mode(0o600))?;

    append_rollout_item_to_path(
        &rollout_path,
        &RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
            message: "materialize restricted transcript".to_string(),
            ..Default::default()
        })),
    )
    .await?;

    assert!(rollout_path.exists());
    assert!(!compressed_path.exists());
    assert_eq!(
        fs::metadata(&rollout_path)?.permissions().mode() & 0o777,
        0o600
    );
    Ok(())
}

#[test]
fn persist_temp_file_noclobber_installs_completed_temp() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let mut temp_file = tempfile::NamedTempFile::new_in(home.path())?;
    let temp_path = temp_file.path().to_path_buf();
    let destination = home.path().join("rollout.jsonl");
    temp_file.write_all(b"completed rollout")?;

    persist_temp_file_noclobber(temp_file, &destination)?;

    assert!(!temp_path.exists());
    assert_eq!(fs::read_to_string(destination)?, "completed rollout");
    Ok(())
}

#[test]
fn persist_temp_file_noclobber_does_not_replace_existing_destination() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let mut temp_file = tempfile::NamedTempFile::new_in(home.path())?;
    let temp_path = temp_file.path().to_path_buf();
    let destination = home.path().join("rollout.jsonl");
    temp_file.write_all(b"candidate rollout")?;
    fs::write(&destination, "existing rollout")?;

    persist_temp_file_noclobber(temp_file, &destination)?;

    assert!(!temp_path.exists());
    assert_eq!(fs::read_to_string(destination)?, "existing rollout");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn compression_preserves_read_only_rollout_permissions() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(7);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = archived_rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "read-only transcript")?;
    set_old_mtime(&rollout_path)?;
    fs::set_permissions(&rollout_path, fs::Permissions::from_mode(0o400))?;
    let source_modified = fs::metadata(&rollout_path)?.modified()?;
    #[cfg(target_os = "macos")]
    {
        // New files inherit an allow that is absent from the existing source.
        let acl = std::process::Command::new("/bin/chmod")
            .args([
                "+a",
                "everyone allow write,append,file_inherit,only_inherit",
            ])
            .arg(rollout_path.parent().unwrap())
            .output()?;
        assert!(acl.status.success(), "{acl:?}");
    }

    worker::run(home.path().to_path_buf(), Startup).await?;

    let compressed_path = compressed_rollout_path(&rollout_path);
    let compressed_metadata = fs::metadata(&compressed_path)?;
    assert!(!rollout_path.exists());
    assert_eq!(compressed_metadata.permissions().mode() & 0o777, 0o400);
    assert_eq!(compressed_metadata.modified()?, source_modified);
    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            fs::OpenOptions::new()
                .append(true)
                .open(&compressed_path)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        crate::materialize_rollout_for_reference(&rollout_path).await?;
        assert_eq!(fs::metadata(&rollout_path)?.modified()?, source_modified);
        assert_eq!(
            fs::OpenOptions::new()
                .append(true)
                .open(&rollout_path)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    Ok(())
}

#[tokio::test]
async fn worker_skips_existing_compressed_archived_rollouts() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(10);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = archived_rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "already compressed")?;
    compress_now(&rollout_path)?;
    let compressed_path = compressed_rollout_path(&rollout_path);
    set_old_mtime(&compressed_path)?;

    worker::run(home.path().to_path_buf(), Startup).await?;

    assert!(!rollout_path.exists());
    assert!(compressed_path.exists());
    let (items, loaded_thread_id, parse_errors) =
        RolloutRecorder::load_rollout_items(&rollout_path).await?;
    assert_eq!(loaded_thread_id, Some(thread_id));
    assert_eq!(parse_errors, 0);
    assert_eq!(items.len(), 2);
    Ok(())
}

#[tokio::test]
async fn worker_skips_when_fresh_run_marker_exists() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    worker::run(home.path().to_path_buf(), Startup).await?;

    let uuid = Uuid::from_u128(11);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = archived_rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "throttled worker")?;
    set_old_mtime(&rollout_path)?;

    let marker = home.path().join(".tmp/rollout-compression.lock");
    let cutoff = SystemTime::now() - Duration::from_secs(6 * 60 * 60);
    let margin = Duration::from_secs(60);
    let set_marker_time = |time| {
        fs::OpenOptions::new()
            .write(true)
            .open(&marker)?
            .set_modified(time)
    };
    set_marker_time(cutoff + margin)?;
    worker::run(home.path().to_path_buf(), RolloutCompressionTrigger::Rpc).await?;
    assert!(rollout_path.exists());
    assert!(!compressed_rollout_path(&rollout_path).exists());

    set_marker_time(cutoff - margin)?;
    let pending = marker.with_extension("pending");
    fs::write(&pending, "interrupted marker write")?;
    worker::run(home.path().to_path_buf(), Startup).await?;
    assert!(compressed_rollout_path(&rollout_path).exists());
    assert!(fs::metadata(marker)?.modified()? > cutoff);
    assert!(!pending.exists());
    Ok(())
}

#[tokio::test]
async fn worker_interrupted_before_completion_allows_immediate_retry() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(11);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&path, thread_id, "interrupted worker")?;
    set_old_mtime(&path)?;
    let marker = home.path().join(".tmp/rollout-compression.lock");

    // Pause publication so a real blocking job owns a temporary file when we cancel the pass.
    let publication = crate::WriterLockCoordinator::new(home.path())
        .try_acquire_for_publication(thread_id)?
        .expect("hold publication until the worker is cancelled");
    let pass = tokio::spawn(worker::run(home.path().to_path_buf(), Startup));
    let partial = 'wait: loop {
        assert!(
            !pass.is_finished(),
            "worker exited before creating its temporary file"
        );
        let mut files = tokio::fs::read_dir(path.parent().unwrap()).await?;
        while let Some(file) = files.next_entry().await? {
            if file.path().extension().is_some_and(|ext| ext == "tmp") {
                break 'wait file.path();
            }
        }
    };
    assert!(!marker.exists());
    pass.abort();
    assert!(pass.await.unwrap_err().is_cancelled());
    assert!(crate::try_acquire_rollout_maintenance_lock(home.path())?.is_none());

    drop(publication);
    while crate::try_acquire_rollout_maintenance_lock(home.path())?.is_none() {
        tokio::task::yield_now().await;
    }
    assert!(compressed_rollout_path(&path).exists());

    // Recreate the partial output that a process exit would have left behind.
    fs::write(&partial, "interrupted output")?;
    let legacy = path.with_file_name("rollout-compress-abc123.tmp");
    fs::write(&legacy, "possibly still in use")?;
    worker::run(home.path().to_path_buf(), RolloutCompressionTrigger::Rpc).await?;
    assert!(marker.exists());
    assert!(!partial.exists());
    assert!(legacy.exists());
    Ok(())
}

#[tokio::test]
async fn find_thread_path_by_id_handles_compressed_rollout_filenames() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(8);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let rollout_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid);
    write_rollout(&rollout_path, thread_id, "compressed filename lookup")?;
    compress_now(&rollout_path)?;
    let compressed_path = compressed_rollout_path(&rollout_path);

    for id in 1000..1064 {
        let unrelated_path = compressed_rollout_path(&rollout_path.with_file_name(format!(
            "rollout-2025-01-03T12-00-00-{}.jsonl",
            Uuid::from_u128(id)
        )));
        fs::write(unrelated_path, zstd::stream::encode_all(&b""[..], 0)?)?;
    }

    assert_eq!(
        crate::find_thread_path_by_id_str(
            home.path(),
            &uuid.to_string(),
            /*state_db_ctx*/ None
        )
        .await?,
        Some(compressed_path.clone())
    );
    assert_eq!(
        crate::find_rollout_path_by_rollout_id(home.path(), thread_id).await?,
        Some(compressed_path)
    );

    write_rollout(&rollout_path, thread_id, "plain filename lookup")?;
    assert_eq!(
        crate::find_thread_path_by_id_str(
            home.path(),
            &uuid.to_string(),
            /*state_db_ctx*/ None
        )
        .await?,
        Some(rollout_path.clone())
    );
    assert_eq!(
        crate::find_rollout_path_by_rollout_id(home.path(), thread_id).await?,
        Some(rollout_path.clone())
    );
    let missing_rollout_id = ThreadId::from_string(&Uuid::from_u128(2000).to_string())?;
    assert_eq!(
        crate::find_rollout_path_by_rollout_id(home.path(), missing_rollout_id).await?,
        None
    );
    let archived_id = ThreadId::new();
    let archived_path = home
        .path()
        .join(crate::ARCHIVED_SESSIONS_SUBDIR)
        .join(format!("rollout-2025-01-03T12-00-00-{archived_id}.jsonl"));
    write_rollout(&archived_path, archived_id, "archived original")?;
    compress_now(&archived_path)?;
    assert_eq!(
        crate::find_rollout_paths_by_rollout_ids(
            home.path(),
            &[thread_id, archived_id, missing_rollout_id],
        )
        .await,
        HashMap::from([
            (thread_id, rollout_path),
            (archived_id, compressed_rollout_path(&archived_path)),
        ])
    );
    assert_eq!(
        crate::find_thread_path_by_id_str(home.path(), "not-a-uuid", /*state_db_ctx*/ None).await?,
        None
    );
    Ok(())
}

#[tokio::test]
async fn find_thread_path_by_id_ignores_compression_temp_matches() -> anyhow::Result<()> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(9);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let temp_path = rollout_path(home.path(), "2025-01-03T12-00-00", uuid).with_file_name(format!(
        "rollout-2025-01-03T12-00-00-{uuid}.jsonl.zst.compress.1.0.tmp"
    ));
    write_rollout(&temp_path, thread_id, "temporary file should not resolve")?;

    assert_eq!(
        crate::find_thread_path_by_id_str(
            home.path(),
            &uuid.to_string(),
            /*state_db_ctx*/ None
        )
        .await?,
        None
    );
    Ok(())
}

fn rollout_path(home: &std::path::Path, ts: &str, uuid: Uuid) -> std::path::PathBuf {
    home.join("sessions/2025/01/03")
        .join(format!("rollout-{ts}-{uuid}.jsonl"))
}

fn archived_rollout_path(home: &std::path::Path, ts: &str, uuid: Uuid) -> std::path::PathBuf {
    home.join("archived_sessions")
        .join(format!("rollout-{ts}-{uuid}.jsonl"))
}

fn write_rollout(path: &std::path::Path, thread_id: ThreadId, message: &str) -> anyhow::Result<()> {
    let parent = path.parent().expect("rollout path should have parent");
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
            timestamp: "2025-01-03T12:00:00Z".to_string(),
            cwd: parent.to_path_buf(),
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
            timestamp: "2025-01-03T12:00:00Z".to_string(),
            ordinal: None,
            item: RolloutItem::SessionMeta(Box::new(session_meta_line)),
        },
        RolloutLine {
            timestamp: "2025-01-03T12:00:01Z".to_string(),
            ordinal: None,
            item: RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                message: message.to_string(),
                ..Default::default()
            })),
        },
    ];
    let jsonl = lines
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    fs::write(path, format!("{jsonl}\n"))?;
    Ok(())
}

fn set_history_base(path: &std::path::Path, history_base: HistoryPosition) -> anyhow::Result<()> {
    let contents = fs::read_to_string(path)?;
    let mut lines = contents.lines();
    let mut head: serde_json::Value = serde_json::from_str(lines.next().expect("session meta"))?;
    head["payload"]["history_base"] = serde_json::to_value(history_base)?;
    let mut updated = serde_json::to_string(&head)?;
    for line in lines {
        updated.push('\n');
        updated.push_str(line);
    }
    updated.push('\n');
    fs::write(path, updated)?;
    Ok(())
}

fn compress_now(path: &std::path::Path) -> anyhow::Result<()> {
    let compressed_path = compressed_rollout_path(path);
    let input = fs::File::open(path)?;
    let output = fs::File::create(compressed_path)?;
    let mut encoder = zstd::stream::write::Encoder::new(output, 3)?;
    let mut input = std::io::BufReader::new(input);
    std::io::copy(&mut input, &mut encoder)?;
    encoder.finish()?;
    fs::remove_file(path)?;
    Ok(())
}

fn set_old_mtime(path: &std::path::Path) -> anyhow::Result<()> {
    let old = SystemTime::now()
        .checked_sub(Duration::from_secs(8 * 24 * 60 * 60))
        .expect("old timestamp should be representable");
    let times = FileTimes::new().set_modified(old);
    fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_times(times)?;
    Ok(())
}

#[tokio::test]
async fn worker_compresses_parallel_cold_candidates_without_skipping_other_publications()
-> anyhow::Result<()> {
    let home = TempDir::new()?;
    let mut paths = Vec::new();
    for index in 0..32 {
        let id = Uuid::from_u128(2000 + index);
        let path = rollout_path(home.path(), "2025-01-03T12-00-00", id);
        write_rollout(
            &path,
            ThreadId::from_string(&id.to_string()).unwrap(),
            "cold candidate",
        )?;
        set_old_mtime(&path)?;
        paths.push(path);
    }
    worker::run(home.path().to_path_buf(), Startup).await?;
    let representations = paths
        .iter()
        .map(|path| (path.exists(), compressed_rollout_path(path).exists()))
        .collect::<Vec<_>>();
    assert_eq!(representations, vec![(false, true); paths.len()]);
    Ok(())
}
