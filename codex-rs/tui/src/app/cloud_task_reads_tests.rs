//! Exercise device receipts against the embedded server's stored history.

use super::*;
use crate::app_server_session::ResumeModelSettings;
use crate::legacy_core::config::ConfigBuilder;
use app_test_support::create_fake_paginated_rollout;
use app_test_support::create_fake_rollout;
use app_test_support::rollout_path;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::ByteRange;
use codex_protocol::user_input::TextElement;
use codex_protocol::user_input::UserInput;
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn cloud_task_reads_require_both_a_device_selection_and_a_retained_message()
-> color_eyre::Result<()> {
    for mode in [ThreadHistoryMode::Paginated, ThreadHistoryMode::Legacy] {
        let create_rollout = match mode {
            ThreadHistoryMode::Paginated => create_fake_paginated_rollout,
            ThreadHistoryMode::Legacy => create_fake_rollout,
        };
        let home = tempfile::tempdir()?;
        let config = ConfigBuilder::default()
            .codex_home(home.path().to_path_buf())
            .build()
            .await?;
        let timestamp = "2026-01-02T00-00-00";
        let caller = ThreadId::from_string(
            &create_rollout(
                home.path(),
                timestamp,
                "2026-01-02T00:00:00Z",
                "first turn",
                Some(config.model_provider_id.as_str()),
                /*git_info*/ None,
            )
            .map_err(|error| color_eyre::eyre::eyre!(error))?,
        )?;
        let path = rollout_path(home.path(), timestamp, &caller.to_string());
        let mut rows = std::fs::read_to_string(&path)?;
        let mut ordinal = rows.lines().count();
        let mut append = |payload: serde_json::Value| {
            let event = json!({"type": "event_msg", "ordinal": ordinal, "timestamp": "2026-01-02T00:00:00Z", "payload": payload});
            rows.push_str(&event.to_string());
            rows.push('\n');
            ordinal += 1;
        };
        let target = ThreadId::new();
        let client = uuid::Uuid::new_v4().to_string();
        let turn = "selection";
        let text = format!("[@plan](thread://cloud/{target})");
        append(json!({"type": "task_started", "turn_id": turn, "model_context_window": null}));
        let span = TextElement::new(
            ByteRange {
                start: 0,
                end: text.len(),
            },
            Some("@plan".into()),
        );
        let prompt = UserMessageItem {
            id: "prompt".into(),
            client_id: Some(client.clone()),
            content: vec![UserInput::Text {
                text,
                text_elements: vec![span],
            }],
        };
        if mode == ThreadHistoryMode::Legacy {
            append(serde_json::to_value(EventMsg::UserMessage(
                prompt.as_legacy_user_message_event(),
            ))?);
        } else {
            // The selected prompt is a steer, after an unrelated first item.
            append(json!({
                "type": "item_completed", "thread_id": caller, "turn_id": turn, "completed_at_ms": 0,
                "item": {"type": "UserMessage", "id": "unbound", "client_id": uuid::Uuid::new_v4(),
                         "content": [{"type": "text", "text": "initial"}]}
            }));
            append(json!({
                "type": "item_completed", "thread_id": caller, "turn_id": turn, "completed_at_ms": 1,
                "item": TurnItem::UserMessage(prompt)
            }));
            for index in 0..=HISTORY_ITEM_PAGE_LIMIT {
                append(json!({
                    "type": "item_completed", "thread_id": caller, "turn_id": turn, "completed_at_ms": 2,
                    "item": {"type": "AgentMessage", "id": format!("later-{index}"), "phase": "commentary",
                             "content": [{"type": "Text", "text": "Working"}]}
                }));
            }
        }
        append(json!({"type": "task_complete", "turn_id": turn, "last_agent_message": "Done"}));
        std::fs::write(path, rows)?;

        let mut server = crate::start_embedded_app_server_for_picker(&config).await?;
        if mode == ThreadHistoryMode::Paginated {
            let resumed = server
                .resume_thread(
                    &crate::test_support::client_settings(&config),
                    config.clone(),
                    caller,
                    ResumeModelSettings::RestoreFromThread,
                )
                .await?;
            assert!(
                !resumed
                    .turns
                    .iter()
                    .flat_map(Turn::item_payloads)
                    .any(|item| item.id() == "prompt")
            );
        }

        let receipts = Receipts::new(home.path(), ("user", "account"), caller);
        assert!(!receipts.retained(&mut server, caller, target).await);
        let mut live = CloudTaskReads::default();
        live.record(&client, &[target], Some(turn), Some(receipts.clone()));
        drop(live);
        let path = receipts.0.join(target.to_string()).join(&client);
        tokio::time::timeout(Duration::from_secs(/*secs*/ 5), async {
            while !tokio::fs::try_exists(&path).await.unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let restored = Receipts::new(home.path(), ("user", "account"), caller);
        assert!(
            restored.retained(&mut server, caller, target).await,
            "missing selection in {mode:?} history"
        );
        let wrong_client = path.with_file_name(uuid::Uuid::new_v4().to_string());
        std::fs::rename(&path, &wrong_client)?;
        assert!(!restored.retained(&mut server, caller, target).await);
        std::fs::rename(wrong_client, &path)?;
        let other = Receipts::new(home.path(), ("user", "other"), caller);
        assert!(!other.retained(&mut server, caller, target).await);
        assert!(
            !restored
                .retained(&mut server, caller, ThreadId::new())
                .await
        );
        if mode == ThreadHistoryMode::Paginated {
            server.revert_thread(caller, turn.into()).await?;
            assert!(!restored.retained(&mut server, caller, target).await);
        } else {
            // A fork really does copy the structured mention and its client ID.
            // Neither replay nor reopening the child may grant the parent's access.
            let fork = server
                .fork_thread(
                    &crate::test_support::client_settings(&config),
                    config,
                    caller,
                )
                .await?;
            let child = fork.session.thread_id;
            assert_ne!(child, caller);
            assert!(fork.turns.iter().flat_map(Turn::item_payloads).any(|item| {
                matches!(item, ThreadItemPayload::UserMessage { client_id: Some(id), content, .. }
                    if id == &client && crate::task_mentions::cloud_task_ids(content).any(|id| id == target))
            }));
            let mut replay = CloudTaskReads::default();
            replay.refresh(&fork.turns);
            assert!(!replay.contains(target));
            let inherited = Receipts::new(home.path(), ("user", "account"), child);
            assert!(!inherited.retained(&mut server, child, target).await);
            assert!(restored.retained(&mut server, caller, target).await);
        }
        server.shutdown().await?;
    }
    Ok(())
}
