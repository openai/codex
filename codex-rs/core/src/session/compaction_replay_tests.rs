//! Checks reconstructed history against live compaction and persisted replacement items.
#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn audio_checkpoint_orders_realtime_carryover_for_cold_replay() -> anyhow::Result<()> {
    use crate::realtime_history::RealtimeHistoryState;
    use codex_protocol::protocol::RealtimeConversationRealtimeEvent;
    use codex_protocol::protocol::RealtimeConversationStartedEvent;
    use codex_protocol::protocol::RealtimeConversationVersion;
    use codex_protocol::protocol::RealtimeEvent;
    use codex_protocol::protocol::RealtimeTranscriptDone;

    let (mut session, turn) = make_session_and_context().await;
    // Only paginated threads persist the realtime receipt used on resume.
    session
        .state
        .lock()
        .await
        .session_configuration
        .history_mode = codex_protocol::protocol::ThreadHistoryMode::Paginated;
    let path = attach_thread_persistence(&mut session).await;
    let mut history = RealtimeHistoryState::default();
    history.frame_enrollment = Some(true);
    history.observe(&EventMsg::RealtimeConversationStarted(
        RealtimeConversationStartedEvent {
            realtime_session_id: Some("call".into()),
            version: RealtimeConversationVersion::V2,
        },
    ));
    history.observe(&EventMsg::RealtimeConversationRealtime(
        RealtimeConversationRealtimeEvent {
            payload: RealtimeEvent::InputTranscriptDone(RealtimeTranscriptDone {
                text: "remember the transcript".into(),
            }),
        },
    ));
    session.realtime_history = Some(tokio::sync::Mutex::new(history));
    let step = StepContext::for_test(Arc::new(turn));
    let snapshot = session.clone_history().await;
    // Queue both writers in a deterministic order. The carryover must not
    // append to the snapshot or write its receipt ahead of the replacement.
    let permit = crate::session::thread_settings::acquire_persistence_lock(&session).await;
    let mut checkpoint = Box::pin(crate::compact_audio::install_checkpoint(
        &session,
        &step,
        &snapshot,
        vec![user_message("kept").into()],
    ));
    let mut carryover = Box::pin(session.record_realtime_carryover("ended", /*source*/ None));
    assert!(futures::poll!(&mut checkpoint).is_pending());
    assert!(futures::poll!(&mut carryover).is_pending());
    drop(permit);
    let (installed, saved) = tokio::join!(checkpoint, carryover);
    assert!(installed);
    saved?;

    let live = session.clone_history().await;
    let rollout = read_review_history(&session, &path).await;
    let restored = session
        .reconstruct_history_from_rollout(&step.turn, rollout.get_rollout_items())
        .await;
    assert_eq!(live.annotated_items().len(), 2);
    assert!(
        serde_json::to_string(&live.annotated_items()[1].item)?.contains("remember the transcript")
    );
    assert_eq!(
        restored
            .history
            .iter()
            .map(|entry| &entry.item)
            .collect::<Vec<_>>(),
        live.raw_items().collect::<Vec<_>>()
    );
    Ok(())
}

#[tokio::test]
async fn audio_checkpoint_rejects_concurrent_append_and_preserves_checkpoint_producer() {
    let (session, turn) = make_session_and_context().await;
    let step = StepContext::for_test(Arc::new(turn));
    let checkpoint = ResponseItemEnvelope {
        item: ResponseItem::Compaction {
            id: Some(ResponseItemId::from_server("checkpoint".to_owned())),
            encrypted_content: "opaque checkpoint".to_owned(),
            internal_chat_message_metadata_passthrough: None,
        },
        metadata: Some(CodexHarnessMetadata {
            compaction_model_hash: Some("producer-hash".to_owned()),
            ..Default::default()
        }),
    };
    let items = vec![user_message("remove this message").into(), checkpoint];
    session.state.lock().await.history.replace_annotated(items);

    let window = session.current_window().await;
    let stale = session.clone_history().await;
    let appended = user_message("appended after the snapshot");
    session
        .record_conversation_items(&step.turn, &step.settings.model_info, &[appended])
        .await;
    let current = session.clone_history().await;
    assert_eq!(current.history_version(), stale.history_version());

    let rewrite = async |snapshot: &ContextManager| {
        crate::compact_audio::install_checkpoint(
            &session,
            &step,
            snapshot,
            snapshot.annotated_items()[1..].to_vec(),
        )
        .await
    };
    assert!(!rewrite(&stale).await);
    let mut stale_durations = current.clone();
    Arc::make_mut(&mut stale_durations.file_audio_durations);
    assert!(!rewrite(&stale_durations).await);
    assert_eq!(session.current_window().await, window);
    assert!(rewrite(&current).await);
    assert_eq!(
        session.clone_history().await.annotated_items(),
        &current.annotated_items()[1..]
    );
}

#[tokio::test]
async fn audio_checkpoint_only_edits_occurrences_in_the_projected_request() {
    let (session, turn, events) = make_session_and_context_with_rx().await;
    let step = StepContext::for_test(turn);
    let upload = |id: &str| {
        serde_json::from_value::<ResponseItem>(serde_json::json!({
            "type":"message", "role":"user", "content":[{"type":"input_audio","file_id":id}]
        }))
        .unwrap()
    };
    let output: ResponseItem = serde_json::from_value(serde_json::json!({
        "type":"function_call_output", "call_id":"tool", "output":[{"type":"input_audio","file_id":"shared"}]
    })).unwrap();
    {
        let mut state = session.state.lock().await;
        state.history.replace_annotated(vec![
            output.into(),
            upload("shared").into(),
            upload("newest").into(),
        ]);
        state
            .history
            .extend_rejected_audio_file_ids(["shared".to_string()]);
    }
    // The rejected upload is hidden. The tool occurrence and the newest
    // recording are still submitted, and only one unmeasured recording fits.
    let snapshot = session.clone_history().await;
    let mut projected = snapshot.clone();
    projected.project_file_audio_for_prompt();
    let plan = crate::compact_audio::AudioTrim::plan(
        &snapshot,
        projected.annotated_items(),
        snapshot.input_sequence(),
    )
    .expect("two visible unmeasured recordings exceed the budget");
    let mut ran_pre_compact = false;
    assert!(
        plan.install(&session, &step, &snapshot, &mut ran_pre_compact)
            .await
            .expect("install audio checkpoint")
    );
    let messages =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.msg)).collect::<Vec<_>>();
    assert!(
        matches!(messages.as_slice(), [EventMsg::TokenCount(_)]),
        "an audio-only checkpoint should only refresh token usage: {messages:?}"
    );

    let installed = session.clone_history().await;
    let ids: Vec<_> = installed
        .raw_items()
        .map(|item| {
            item.file_audio_ids()
                .map(String::as_str)
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(ids, [vec![], vec!["shared"], vec!["newest"]]);
}

#[tokio::test]
async fn reconstruct_history_matches_live_compactions() {
    let (session, turn_context) = make_session_and_context().await;
    let (rollout_items, expected) = sample_rollout(&session, &turn_context).await;

    let reconstruction_turn = session.new_default_turn().await;
    let reconstructed = session
        .reconstruct_history_from_rollout(reconstruction_turn.as_ref(), &rollout_items)
        .await;

    assert_eq!(expected, raw_envelopes(&reconstructed.history));
    assert_eq!(2, reconstructed.window_number);
    assert_eq!(
        reconstructed
            .window_id
            .map(|window_id| Uuid::parse_str(&window_id.to_string())
                .unwrap()
                .get_version_num()),
        Some(7)
    );
}

#[tokio::test]
async fn reconstruct_history_uses_replacement_history_verbatim() {
    let (session, turn_context) = make_session_and_context().await;
    let summary_item = ResponseItem::Message {
        status: None,
        encrypted_content: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: "summary".to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: Some(InternalChatMessageMetadataPassthrough {
            turn_id: Some("compact-turn".to_string()),
            ..Default::default()
        }),
    };
    let mut replacement_history = vec![
        ResponseItemEnvelope {
            item: summary_item.clone(),
            metadata: Some(CodexHarnessMetadata::default()),
        },
        ResponseItemEnvelope::new(ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "developer".to_string(),
            content: vec![ContentItem::InputText {
                text: "stale developer instructions".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }),
    ];
    let first_window_id = ContextWindowId::new_uuid_v7();
    let previous_window_id = ContextWindowId::new_uuid_v7();
    let window_id = ContextWindowId::new_uuid_v7();
    let rollout_items = vec![RolloutItem::Compacted(Box::new(CompactedItem {
        message: String::new(),
        replacement_history: Some(replacement_history.clone()),
        retained_context: None,
        guardian_history: None,
        mcp_resource_origins: None,
        window_number: Some(42),
        first_window_id: Some(first_window_id.clone()),
        previous_window_id: Some(previous_window_id.clone()),
        window_id: Some(window_id.clone()),
        compaction_response_id: None,
        latest_token_usage_record: None,
        resume_metadata: None,
    }))];

    let reconstructed = session
        .reconstruct_history_from_rollout(&turn_context, &rollout_items)
        .await;

    for (index, envelope) in replacement_history.iter_mut().enumerate() {
        let metadata = envelope.metadata.get_or_insert_default();
        metadata.history_sequence = Some(index as u64 + 1);
        metadata.sampled_through_sequence = Some(0);
    }
    assert_eq!(reconstructed.history, replacement_history);
    assert_eq!(42, reconstructed.window_number);
    assert_eq!(Some(first_window_id), reconstructed.first_window_id);
    assert_eq!(Some(previous_window_id), reconstructed.previous_window_id);
    assert_eq!(Some(window_id), reconstructed.window_id);
}
