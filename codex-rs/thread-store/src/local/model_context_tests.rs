use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_protocol::ThreadId;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HistoryPosition;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::protocol::WorldStateItem;
use codex_protocol::user_input::UserInput;
use codex_rollout::CompactedItem;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;
use pretty_assertions::assert_eq;
use tempfile::TempDir;
use uuid::Uuid;

use super::*;
use crate::ForkBoundary;
use crate::PrepareForkParams;
use crate::ThreadStore;
use crate::local::test_support::test_config;
use crate::local::test_support::write_session_file_with_history_mode;

#[tokio::test]
async fn model_context_revision_invalidates_after_append_or_removal() {
    let home = TempDir::new().expect("temp dir");
    let uuid = Uuid::from_u128(/*v*/ 1009);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("thread id");
    let path = write_paginated_rollout(
        home.path(),
        "2025-01-03T13-00-08",
        uuid,
        [user_message("saved message")],
    );
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let params = LoadThreadHistoryParams {
        thread_id,
        include_archived: false,
    };
    let context = store
        .load_latest_model_context(params.clone())
        .await
        .expect("load model context");
    let revision = context.revision.expect("stable history revision");
    assert!(
        store
            .is_model_context_current(params.clone(), revision.clone())
            .await
            .expect("validate unchanged context")
    );

    let new_item = user_message("message appended during configuration loading");
    append_items(&path, [new_item.clone()]);
    assert!(
        !store
            .is_model_context_current(params.clone(), revision.clone())
            .await
            .expect("invalidate stale context")
    );
    let updated = store
        .load_latest_model_context(params.clone())
        .await
        .expect("load updated model context");
    let mut expected = context.items;
    expected.push(new_item);
    assert_eq!(
        serde_json::to_value(updated.items).expect("serialize updated context"),
        serde_json::to_value(expected).expect("serialize expected context")
    );

    std::fs::remove_file(path).expect("remove rollout");
    assert!(
        !store
            .is_model_context_current(params, revision)
            .await
            .expect("invalidate removed context")
    );
}

#[tokio::test]
async fn stops_at_newest_usable_compaction_and_keeps_companions() {
    let home = TempDir::new().expect("temp dir");
    let uuid = Uuid::from_u128(/*v*/ 1001);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("thread id");
    let world_state = RolloutItem::WorldState(WorldStateItem::full(Default::default()));
    let turn_context = turn_context(home.path(), "companion");
    let checkpoint: RolloutItem = serde_json::from_value(serde_json::json!({
        "type": "compacted", "payload": {
            "message": "latest compaction", "replacement_history": [], "window_number": 2,
            "window_id": {"salt": "window", "ordinal": 2, "value": 6},
            "resume_metadata": {"next_item_ordinal": 24}
        }
    }))
    .expect("seeded checkpoint");
    let path = write_paginated_rollout(
        home.path(),
        "2025-01-03T13-00-00",
        uuid,
        [
            user_message("older history"),
            compacted("older compaction", Some(Vec::new())),
            user_message("superseded suffix"),
            checkpoint.clone(),
            world_state.clone(),
            turn_context.clone(),
        ],
    );
    let session_meta = codex_rollout::read_session_meta_line(path.as_path())
        .await
        .expect("read session metadata");
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);

    let context = store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id,
            include_archived: false,
        })
        .await
        .expect("load model context");

    assert_eq!(
        serde_json::to_value(context.items).expect("serialize context"),
        serde_json::to_value(vec![
            RolloutItem::SessionMeta(Box::new(session_meta)),
            checkpoint,
            world_state,
            turn_context,
        ])
        .expect("serialize expected context")
    );
}

#[tokio::test]
async fn loads_recent_context_after_many_empty_wake_turns() {
    let home = TempDir::new().expect("temp dir");
    let uuid = Uuid::from_u128(/*v*/ 1008);
    let thread_id = ThreadId::from_string(&uuid.to_string()).expect("thread id");
    let path = write_paginated_rollout(
        home.path(),
        "2025-01-03T13-00-07",
        uuid,
        [
            turn_started("user-turn"),
            user_message("keep working"),
            completed_user_message("user-turn", "keep working"),
            turn_context(home.path(), "user-turn"),
            turn_complete("user-turn"),
        ],
    );
    let mut expected_suffix = Vec::new();
    for index in 0..32 {
        let turn_id = format!("wake-{index}");
        let mut items = vec![turn_started(&turn_id)];
        let starts_new_window = index % 8 == 0;
        if starts_new_window {
            items.extend([
                compacted(&format!("compaction-{index}"), Some(Vec::new())),
                RolloutItem::WorldState(WorldStateItem::full(Default::default())),
            ]);
        }
        items.extend([
            turn_context(home.path(), &turn_id),
            contextual_user_message(),
            turn_complete(&turn_id),
        ]);
        append_items(&path, items.clone());
        if starts_new_window {
            expected_suffix = items.into_iter().skip(1).collect();
        } else {
            expected_suffix.extend(items);
        }
    }
    let session_meta = codex_rollout::read_session_meta_line(&path)
        .await
        .expect("read session metadata");
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let context = store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id,
            include_archived: false,
        })
        .await
        .expect("load model context");
    expected_suffix.insert(0, RolloutItem::SessionMeta(Box::new(session_meta)));

    assert_eq!(
        serde_json::to_value(context.items).expect("serialize context"),
        serde_json::to_value(expected_suffix).expect("serialize expected context")
    );
}

#[tokio::test]
async fn fork_context_keeps_tool_output_but_omits_display_data()
-> Result<(), Box<dyn std::error::Error>> {
    let home = TempDir::new()?;
    let uuid = Uuid::from_u128(/*v*/ 1071);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let completion: RolloutItem = serde_json::from_value(serde_json::json!({
        "type": "event_msg",
        "payload": {
            "type": "item_completed", "thread_id": thread_id, "turn_id": "turn",
            "completed_at_ms": 1,
            "item": {
                "type": "McpToolCall", "id": "call", "server": "codex_apps",
                "tool": "lookup", "status": "completed", "arguments": {"q": "query"},
                "result": {"content": [], "structuredContent": {"data": "x".repeat(8192)}}
            }
        }
    }))?;
    let output: RolloutItem = serde_json::from_value(serde_json::json!({
        "type": "response_item", "payload": {
            "type": "function_call_output", "call_id": "call", "output": "model-visible result"
        }
    }))?;
    let path = write_ordinaled_paginated_rollout(
        home.path(),
        "2025-01-03T13-00-10",
        uuid,
        [completion.clone(), output.clone()],
    );
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let lineage = store
        .resolve_rollout_lineage(thread_id, /*initial_path*/ None)
        .await?;
    let prefix = history_position(&path, thread_id, /*end_ordinal_exclusive*/ 3);
    let context = load_for_fork(home.path(), lineage, Some(prefix)).await?;
    let projected = codex_rollout::parse_model_context_item(&serde_json::to_string(&completion)?)?;
    assert_eq!(
        serde_json::to_value(&context[1..])?,
        serde_json::to_value([projected, output.clone()])?
    );

    let history = read_thread::load_history_items(&path).await?;
    assert_eq!(
        serde_json::to_value(&history[1..])?,
        serde_json::to_value([completion, output])?
    );
    Ok(())
}

#[tokio::test]
async fn fork_context_excludes_items_after_frozen_cutoff() -> Result<(), Box<dyn std::error::Error>>
{
    let home = TempDir::new()?;
    let destination_home = TempDir::new()?;
    let uuid = Uuid::from_u128(/*v*/ 1007);
    let thread_id = ThreadId::from_string(&uuid.to_string())?;
    let frozen = image_message("frozen message", "data:image/png;base64,aW1hZ2U=");
    let checkpoint = serde_json::from_value(serde_json::json!({
        "type": "compacted", "payload": {
            "message": "checkpoint", "replacement_history": [], "window_number": 2,
            "resume_metadata": {
                "next_item_ordinal": 24,
                "multi_agent_version": MultiAgentVersion::V2
            }
        }
    }))?;
    let settings = turn_context(home.path(), "later-turn");
    let path = write_ordinaled_paginated_rollout(
        home.path(),
        "2025-01-03T13-00-06",
        uuid,
        [
            turn_started("frozen-turn"),
            store_image(home.path(), thread_id, &frozen).await,
            checkpoint,
            store_image(
                home.path(),
                thread_id,
                &image_message("later image", "data:image/png;base64,Yg=="),
            )
            .await,
            settings.clone(),
        ],
    );
    // Only the post-cutoff image is corrupt. Scanning settings must never fetch its bytes.
    let pool = test_config(home.path())
        .sqlite
        .open_read_write_pool(&codex_rollout::image_db_path(home.path()))
        .await?;
    let damaged = sqlx::query("UPDATE images SET bytes = X'00' WHERE bytes = X'62'")
        .execute(&pool)
        .await?;
    assert_eq!(damaged.rows_affected(), 1);
    pool.close().await;
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let lineage = store
        .resolve_rollout_lineage(thread_id, /*initial_path*/ None)
        .await?;
    let prefix = history_position(&path, thread_id, /*end_ordinal_exclusive*/ 3);
    let context = load_for_fork(destination_home.path(), lineage.clone(), Some(prefix)).await?;
    let mut meta = codex_rollout::read_session_meta_line(&path).await?;
    meta.meta.multi_agent_version = Some(MultiAgentVersion::V2);
    let meta = RolloutItem::SessionMeta(Box::new(meta));
    assert_eq!(
        serde_json::to_value(context)?,
        serde_json::to_value([meta.clone(), turn_started("frozen-turn"), frozen])?
    );

    // Settings and the next ordinal can be read past the cutoff without loading images.
    let latest = store.load_latest_fork_settings(thread_id).await?;
    assert_eq!(
        serde_json::to_value(latest)?,
        serde_json::to_value([meta, settings])?
    );

    let end = history_position(&path, thread_id, /*end_ordinal_exclusive*/ 6);
    load_for_fork(home.path(), lineage.clone(), Some(end))
        .await
        .expect_err("replay must validate the image");
    assert_eq!(next_fork_item_ordinal(lineage, end).await?, 24);
    Ok(())
}

#[tokio::test]
async fn compacted_fork_preview_uses_only_deliveries_within_the_frozen_prefix() {
    let cron = "Automation: Build\nAutomation ID: build\nAutomation memory: /tmp/memory\nLast run: never\n\nCheck the build.";
    let heartbeat = "<heartbeat><automation_id>a</automation_id><current_time_iso>2026-12-14T12:00:00Z</current_time_iso><instructions>Check the build.</instructions></heartbeat>";
    for (namespace, name, kind, text) in [
        (
            "tasks",
            "assign",
            Some(FunctionCallOutputKind::Delegation),
            "Check the build.",
        ),
        (
            "tasks",
            "schedule",
            Some(FunctionCallOutputKind::Automation),
            cron,
        ),
        ("agent", "automation_run", None, heartbeat),
        ("codex_app", "automation_update", None, cron),
    ] {
        assert_compacted_fork_preview(namespace, name, kind, text).await;
    }
}

async fn assert_compacted_fork_preview(
    namespace: &str,
    name: &str,
    kind: Option<FunctionCallOutputKind>,
    text: &str,
) {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let state = codex_state::StateRuntime::init(
        config.sqlite.clone(),
        config.default_model_provider_id.clone(),
    )
    .await
    .expect("initialize state database");
    let store = LocalThreadStore::new(config, Some(state));
    let uuid = Uuid::from_u128(/*v*/ 1010);
    let thread_id = ThreadId::from_u128(uuid.as_u128());
    let output = |turn_id: &str, namespace: &str, name: &str, kind, text: &str| {
        RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
            content_token_count: None,
            thread_id,
            turn_id: turn_id.into(),
            item: TurnItem::FunctionCallOutput(FunctionCallOutputItem {
                id: format!("{turn_id}-{name}"),
                name: name.into(),
                namespace: Some(namespace.into()),
                kind,
                is_steer: false,
                output: FunctionCallOutputBody::Text(text.into()),
            }),
            started_at_ms: Some(0),
            completed_at_ms: 0,
        }))
    };
    write_ordinaled_paginated_rollout(
        home.path(),
        "2025-01-03T13-00-06",
        uuid,
        [
            turn_started("scheduled"),
            output(
                "scheduled",
                "codex_app",
                "create_thread",
                Some(FunctionCallOutputKind::Automation),
                "Scheduled task.",
            ),
            output(
                "scheduled",
                "codex_app",
                "automation_update",
                Some(FunctionCallOutputKind::ToolResult),
                "Automation: Receipt\nAutomation ID: receipt\nAutomation memory: /tmp/memory\nLast run: never\n\nIgnore this.",
            ),
            compacted("before delivery", Some(Vec::new())),
            turn_complete("scheduled"),
            turn_started("assigned"),
            output("assigned", namespace, name, kind, text),
            compacted("after delivery", Some(Vec::new())),
            turn_complete("assigned"),
            turn_started("later"),
            completed_user_message("later", "Follow up."),
            turn_complete("later"),
        ],
    );

    for (last_turn, expected) in [
        ("scheduled", None),
        ("assigned", Some("Check the build.")),
        ("later", Some("Check the build.")),
    ] {
        let fork = store
            .prepare_fork(PrepareForkParams {
                thread_id,
                boundary: ForkBoundary::ThroughTurn(last_turn.into()),
            })
            .await
            .expect("prepare bounded fork");
        assert_eq!(fork.preview_before_compaction.as_deref(), expected);
    }
}

#[tokio::test]
async fn fork_version_stops_before_older_segments_once_resolved() {
    for stored_version in [None, Some(MultiAgentVersion::Disabled)] {
        let home = TempDir::new().expect("temp dir");
        let root_uuid = Uuid::from_u128(/*v*/ 3001);
        let root_id = ThreadId::from_string(&root_uuid.to_string()).expect("root id");
        let root_path = write_ordinaled_paginated_rollout(
            home.path(),
            "2025-01-03T13-02-00",
            root_uuid,
            [user_message("older history")],
        );
        let child_uuid = Uuid::from_u128(/*v*/ 3002);
        let child_id = ThreadId::from_string(&child_uuid.to_string()).expect("child id");
        let child_path =
            write_ordinaled_paginated_rollout(home.path(), "2025-01-03T13-02-01", child_uuid, []);
        let mut source_meta = codex_rollout::read_session_meta_line(&child_path)
            .await
            .expect("read child metadata");
        source_meta.meta.multi_agent_version = stored_version;
        source_meta.meta.history_base = Some(history_position(
            &root_path, root_id, /*end_ordinal_exclusive*/ 2,
        ));
        let head = RolloutLine {
            timestamp: "2025-01-03T13:02:01Z".to_string(),
            ordinal: Some(0),
            item: RolloutItem::SessionMeta(Box::new(source_meta.clone())),
        };
        std::fs::write(
            &child_path,
            format!(
                "{}\n",
                serde_json::to_string(&head).expect("serialize head")
            ),
        )
        .expect("write child metadata");
        let RolloutItem::Compacted(mut compacted) =
            compacted("version compaction", Some(Vec::new()))
        else {
            unreachable!();
        };
        compacted.resume_metadata = Some(codex_rollout::CompactionResumeMetadata {
            next_item_ordinal: None,
            rejected_audio_file_ids: Default::default(),
            spawn_environment_grant: None,
            dynamic_tools: None,
            observation_clock_floor_ms: None,
            multi_agent_version: Some(MultiAgentVersion::V2),
            last_started_turn_id: None,
            turn_attribution: None,
            previous_turn_settings: None,
        });
        append_items(
            &child_path,
            [
                RolloutItem::Compacted(compacted),
                turn_context(home.path(), "unset-turn"),
            ],
        );
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let lineage = store
            .resolve_rollout_lineage(child_id, /*initial_path*/ None)
            .await
            .expect("resolve source lineage");
        // The usable compaction should stop the scan before it reaches this missing segment.
        std::fs::remove_file(root_path).expect("remove older segment after resolving lineage");

        let context = load_for_fork(home.path(), lineage, /*history_base*/ None)
            .await
            .expect("resolve version without reading older segments");
        source_meta.meta.multi_agent_version = stored_version.or(Some(MultiAgentVersion::V2));
        assert_eq!(
            serde_json::to_value(context).expect("serialize fork context"),
            serde_json::to_value(vec![RolloutItem::SessionMeta(Box::new(source_meta))])
                .expect("serialize expected context")
        );
    }
}

#[tokio::test]
async fn fork_version_respects_inherited_segment_cutoffs() {
    let home = TempDir::new().expect("temp dir");
    let root_uuid = Uuid::from_u128(/*v*/ 3003);
    let root_id = ThreadId::from_string(&root_uuid.to_string()).expect("root id");
    let RolloutItem::TurnContext(mut inherited) = turn_context(home.path(), "inherited") else {
        unreachable!();
    };
    inherited.multi_agent_version = Some(MultiAgentVersion::V2);
    let mut excluded = inherited.clone();
    excluded.multi_agent_version = Some(MultiAgentVersion::V1);
    let root_path = write_ordinaled_paginated_rollout(
        home.path(),
        "2025-01-03T13-02-02",
        root_uuid,
        [
            RolloutItem::TurnContext(inherited),
            RolloutItem::TurnContext(excluded),
        ],
    );
    let child_uuid = Uuid::from_u128(/*v*/ 3004);
    let child_id = ThreadId::from_string(&child_uuid.to_string()).expect("child id");
    let child_path = write_ordinaled_paginated_rollout(
        home.path(),
        "2025-01-03T13-02-03",
        child_uuid,
        [turn_context(home.path(), "unset-child")],
    );
    set_history_base(
        &child_path,
        history_position(&root_path, root_id, /*end_ordinal_exclusive*/ 2),
    );
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    let lineage = store
        .resolve_rollout_lineage(child_id, /*initial_path*/ None)
        .await
        .expect("resolve source lineage");
    let mut source_meta = codex_rollout::read_session_meta_line(&child_path)
        .await
        .expect("read child metadata");

    let context = load_for_fork(home.path(), lineage, /*history_base*/ None)
        .await
        .expect("recover version from inherited prefix");
    source_meta.meta.multi_agent_version = Some(MultiAgentVersion::V2);
    assert_eq!(
        serde_json::to_value(context).expect("serialize fork context"),
        serde_json::to_value(vec![RolloutItem::SessionMeta(Box::new(source_meta))])
            .expect("serialize expected context")
    );
}

#[tokio::test]
async fn returns_scanned_full_history_for_unsupported_compaction() {
    enum MissingField {
        ReplacementHistory,
        WindowNumber,
    }

    for (index, missing_field) in [MissingField::ReplacementHistory, MissingField::WindowNumber]
        .into_iter()
        .enumerate()
    {
        let home = TempDir::new().expect("temp dir");
        let uuid = Uuid::from_u128(1002 + index as u128);
        let mut unsupported = compacted("unsupported compaction", Some(Vec::new()));
        let RolloutItem::Compacted(unsupported_compaction) = &mut unsupported else {
            unreachable!("compacted helper returns a compaction");
        };
        match missing_field {
            MissingField::ReplacementHistory => unsupported_compaction.replacement_history = None,
            MissingField::WindowNumber => unsupported_compaction.window_number = None,
        }
        let path = write_paginated_rollout(
            home.path(),
            "2025-01-03T13-00-01",
            uuid,
            [
                user_message("older history"),
                compacted("older usable compaction", Some(Vec::new())),
                unsupported,
            ],
        );

        assert_reverse_scan_matches_full_history(home.path(), path.as_path()).await;
    }
}

#[tokio::test]
async fn returns_scanned_full_history_at_bof_without_checkpoint() {
    let home = TempDir::new().expect("temp dir");
    let uuid = Uuid::from_u128(/*v*/ 1003);
    let path = write_paginated_rollout(
        home.path(),
        "2025-01-03T13-00-02",
        uuid,
        [
            turn_started("turn-1"),
            user_message("turn"),
            completed_user_message("turn-1", "turn"),
            turn_context(home.path(), "turn-1"),
            turn_complete("turn-1"),
        ],
    );

    assert_reverse_scan_matches_full_history(home.path(), path.as_path()).await;
}

#[tokio::test]
async fn replays_nested_archived_lineage_from_frozen_prefix() {
    let home = TempDir::new().expect("temp dir");
    let root_uuid = Uuid::from_u128(/*v*/ 2001);
    let root_id = ThreadId::from_string(&root_uuid.to_string()).expect("root id");
    let root_path = write_ordinaled_paginated_rollout(
        home.path(),
        "2025-01-03T13-01-00",
        root_uuid,
        [
            user_message("root before checkpoint"),
            compacted("root checkpoint", Some(Vec::new())),
            turn_started("root-excluded"),
            user_message("root after cutoff"),
        ],
    );
    let archived_root = home
        .path()
        .join("archived_sessions")
        .join(root_path.file_name().expect("root filename"));
    std::fs::create_dir_all(archived_root.parent().expect("archive parent"))
        .expect("create archive directory");
    std::fs::rename(root_path, &archived_root).expect("archive root rollout");

    let middle_uuid = Uuid::from_u128(/*v*/ 2002);
    let middle_id = ThreadId::from_string(&middle_uuid.to_string()).expect("middle id");
    let inherited = image_message("middle inherited", "data:image/png;base64,cm9vdA==");
    let middle_path = write_ordinaled_paginated_rollout(
        home.path(),
        "2025-01-03T13-01-01",
        middle_uuid,
        [
            turn_started("middle-turn"),
            store_image(home.path(), middle_id, &inherited).await,
            completed_user_message("middle-turn", "middle inherited"),
            turn_context(home.path(), "middle-turn"),
            turn_complete("middle-turn"),
        ],
    );
    set_history_base(
        middle_path.as_path(),
        history_position(
            archived_root.as_path(),
            root_id,
            /*end_ordinal_exclusive*/ 3,
        ),
    );

    let child_uuid = Uuid::from_u128(/*v*/ 2003);
    let child_id = ThreadId::from_string(&child_uuid.to_string()).expect("child id");
    let local = image_message("child local", "data:image/png;base64,Y2hpbGQ=");
    let child_path = write_ordinaled_paginated_rollout(
        home.path(),
        "2025-01-03T13-01-02",
        child_uuid,
        [
            turn_started("child-turn"),
            store_image(home.path(), child_id, &local).await,
            completed_user_message("child-turn", "child local"),
            turn_context(home.path(), "child-turn"),
            turn_complete("child-turn"),
        ],
    );
    set_history_base(
        child_path.as_path(),
        history_position(
            middle_path.as_path(),
            middle_id,
            /*end_ordinal_exclusive*/ 6,
        ),
    );
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);

    let context = store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: child_id,
            include_archived: false,
        })
        .await
        .expect("load lineage model context");

    assert!(matches!(
        context.items.first(),
        Some(RolloutItem::SessionMeta(meta)) if meta.meta.id == child_id
    ));
    let child_meta = codex_rollout::read_session_meta_line(child_path.as_path())
        .await
        .expect("read child metadata");
    let expected = vec![
        RolloutItem::SessionMeta(Box::new(child_meta)),
        compacted("root checkpoint", Some(Vec::new())),
        turn_started("middle-turn"),
        inherited,
        completed_user_message("middle-turn", "middle inherited"),
        turn_context(home.path(), "middle-turn"),
        turn_complete("middle-turn"),
        turn_started("child-turn"),
        local,
        completed_user_message("child-turn", "child local"),
        turn_context(home.path(), "child-turn"),
        turn_complete("child-turn"),
    ];
    assert_eq!(
        serde_json::to_value(&context.items).expect("serialize context"),
        serde_json::to_value(&expected).expect("serialize expected context")
    );
    // The same frozen lineage must replay from compressed files, without materializing or
    // accidentally including the archived root's records after the inherited cutoff.
    for path in [&archived_root, &middle_path, &child_path] {
        let input = std::fs::File::open(path).expect("open rollout");
        let output = std::fs::File::create(path.with_extension("jsonl.zst"))
            .expect("create compressed rollout");
        zstd::stream::copy_encode(input, output, /*level*/ 3).expect("compress rollout");
        std::fs::remove_file(path).expect("remove plain rollout");
    }
    let compressed_context = store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: child_id,
            include_archived: false,
        })
        .await
        .expect("load compressed lineage model context");
    assert_eq!(
        serde_json::to_value(compressed_context.items).expect("serialize compressed context"),
        serde_json::to_value(expected).expect("serialize expected context")
    );
    assert!(
        [archived_root, middle_path, child_path]
            .iter()
            .all(|path| !path.exists())
    );
}

fn write_paginated_rollout<const N: usize>(
    home: &Path,
    timestamp: &str,
    uuid: Uuid,
    items: [RolloutItem; N],
) -> PathBuf {
    let path =
        write_session_file_with_history_mode(home, timestamp, uuid, ThreadHistoryMode::Paginated)
            .expect("write session file");
    append_items(path.as_path(), items);
    path
}

async fn store_image(home: &Path, thread_id: ThreadId, message: &RolloutItem) -> RolloutItem {
    let mut stored = message.clone();
    codex_rollout::externalize_rollout_images(
        home,
        codex_rollout::RolloutImageOwner::new(thread_id.into(), thread_id),
        std::slice::from_mut(&mut stored),
    )
    .await
    .expect("store image");
    stored
}

fn write_ordinaled_paginated_rollout<const N: usize>(
    home: &Path,
    timestamp: &str,
    uuid: Uuid,
    items: [RolloutItem; N],
) -> PathBuf {
    let path =
        write_session_file_with_history_mode(home, timestamp, uuid, ThreadHistoryMode::Paginated)
            .expect("write session file");
    let mut file = OpenOptions::new()
        .append(true)
        .open(path.as_path())
        .expect("open session file");
    for (index, item) in items.into_iter().enumerate() {
        let line = RolloutLine {
            timestamp: "2025-01-03T13:00:01Z".to_string(),
            ordinal: Some(u64::try_from(index).expect("fixture index fits u64") + 1),
            item,
        };
        writeln!(
            file,
            "{}",
            codex_rollout::encode_rollout_line(&line).expect("serialize line")
        )
        .expect("append rollout line");
    }
    path
}

fn set_history_base(path: &Path, history_base: HistoryPosition) {
    let contents = std::fs::read_to_string(path).expect("read rollout");
    let mut lines = contents.lines();
    let mut head: serde_json::Value =
        serde_json::from_str(lines.next().expect("session meta line")).expect("parse head");
    head["payload"]["history_base"] =
        serde_json::to_value(history_base).expect("serialize history base");
    let mut updated = serde_json::to_string(&head).expect("serialize head");
    for line in lines {
        updated.push('\n');
        updated.push_str(line);
    }
    updated.push('\n');
    std::fs::write(path, updated).expect("write history base");
}

fn history_position(
    path: &Path,
    thread_id: ThreadId,
    end_ordinal_exclusive: u64,
) -> HistoryPosition {
    HistoryPosition {
        thread_id,
        end_ordinal_exclusive,
        end_byte_offset: rollout_end_byte_offset(path, end_ordinal_exclusive),
    }
}

fn rollout_end_byte_offset(path: &Path, end_ordinal_exclusive: u64) -> u64 {
    let contents = std::fs::read(path).expect("read rollout");
    let mut byte_offset = 0_u64;
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        let parsed = codex_rollout::parse_rollout_line_bytes(line)
            .expect("parse rollout line for byte offset");
        if parsed.ordinal == Some(end_ordinal_exclusive) {
            return byte_offset;
        }
        byte_offset += u64::try_from(line.len()).expect("line length fits u64");
    }
    byte_offset
}

async fn assert_reverse_scan_matches_full_history(home: &Path, path: &Path) {
    let session_meta = codex_rollout::read_session_meta_line(path)
        .await
        .expect("read session metadata");
    let store = LocalThreadStore::new(test_config(home), /*state_db*/ None);
    let items = store
        .load_latest_model_context(LoadThreadHistoryParams {
            thread_id: session_meta.meta.id,
            include_archived: false,
        })
        .await
        .expect("scan model context")
        .items;
    let full_items = read_thread::load_history_items(path)
        .await
        .expect("load full history");

    assert_eq!(
        serde_json::to_value(items).expect("serialize scanned items"),
        serde_json::to_value(full_items).expect("serialize full items")
    );
}

fn append_items(path: &Path, items: impl IntoIterator<Item = RolloutItem>) {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open session file");
    for item in items {
        let line = RolloutLine {
            timestamp: "2025-01-03T13:00:01Z".to_string(),
            ordinal: None,
            item,
        };
        writeln!(
            file,
            "{}",
            codex_rollout::encode_rollout_line(&line).expect("serialize line")
        )
        .expect("append rollout line");
    }
}

fn turn_started(turn_id: &str) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
        turn_attribution: None,
        turn_id: turn_id.to_string(),
        client_turn_id: None,
        root_turn_id: None,
        trace_id: None,
        started_at: None,
        model_context_window: Some(128_000),
        collaboration_mode_kind: Default::default(),
    }))
}

fn turn_complete(turn_id: &str) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::TurnComplete(TurnCompleteEvent {
        root_turn_id: None,
        turn_id: turn_id.to_string(),
        client_turn_id: None,
        last_agent_message: None,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
        time_to_first_token_ms: None,
    }))
}

fn user_message(message: &str) -> RolloutItem {
    RolloutItem::ResponseItem(
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: message.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
        .into(),
    )
}

fn image_message(message: &str, image_url: &str) -> RolloutItem {
    let mut item = user_message(message);
    if let RolloutItem::ResponseItem(response_item) = &mut item
        && let ResponseItem::Message { content, .. } = &mut response_item.item
    {
        content.push(ContentItem::InputImage {
            image: codex_protocol::models::ImageReference::Inline {
                image_url: Arc::from(image_url),
            },
            detail: None,
        });
    }
    item
}

fn contextual_user_message() -> RolloutItem {
    user_message("<environment_context>context only</environment_context>")
}

fn completed_user_message(turn_id: &str, message: &str) -> RolloutItem {
    RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
        content_token_count: None,
        thread_id: codex_protocol::ThreadId::from_string("00000000-0000-0000-0000-000000000000")
            .expect("fixture thread id"),
        turn_id: turn_id.to_string(),
        item: TurnItem::UserMessage(UserMessageItem {
            id: format!("user-{turn_id}"),
            client_id: None,
            content: vec![UserInput::Text {
                text: message.to_string(),
                text_elements: Vec::new(),
            }],
        }),
        started_at_ms: Some(0),
        completed_at_ms: 0,
    }))
}

fn turn_context(root: &Path, turn_id: &str) -> RolloutItem {
    RolloutItem::TurnContext(TurnContextItem {
        turn_id: Some(turn_id.to_string()),
        root_turn_id: None,
        direct_only_tool_namespaces: None,
        disabled_plugin_ids: None,
        cwd: serde_json::from_value(serde_json::json!(root)).expect("absolute cwd"),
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
        summary: Some(ReasoningSummary::Auto),
    })
}

fn compacted(message: &str, replacement_history: Option<Vec<ResponseItem>>) -> RolloutItem {
    RolloutItem::Compacted(Box::new(CompactedItem {
        message: message.to_string(),
        replacement_history: replacement_history
            .map(|items| items.into_iter().map(Into::into).collect()),
        retained_context: None,
        guardian_history: None,
        mcp_resource_origins: None,
        window_number: Some(1),
        first_window_id: None,
        previous_window_id: None,
        window_id: None,
        compaction_response_id: None,
        latest_token_usage_record: None,
        resume_metadata: None,
    }))
}
