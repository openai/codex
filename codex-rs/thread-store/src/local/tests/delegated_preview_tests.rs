//! Delegations and automations are discoverable from SQLite and rollouts before any user message.

use super::*;
use crate::SortDirection;
use crate::ThreadSortKey;
use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::FunctionCallOutputKind;
use codex_protocol::models::FunctionCallOutputBody;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn delivered_prompt_is_listed_before_user_followup() {
    let preview = "Inspect <main> & report findings.";
    let legacy = FunctionCallOutputItem {
        kind: None,
        is_steer: false,
        id: "delegated-output".to_string(),
        name: "create_thread".to_string(),
        namespace: Some("codex_app".to_string()),
        output: FunctionCallOutputBody::Text(
            "<codex_delegation>\n  <source_thread_id>source</source_thread_id>\n  <input>Inspect &lt;main&gt; &amp; report findings.</input>\n</codex_delegation>".to_string(),
        ),
    };
    let marked = FunctionCallOutputItem {
        kind: Some(FunctionCallOutputKind::Delegation),
        is_steer: false,
        id: "assigned-output".into(),
        name: "assign".into(),
        namespace: Some("tasks".into()),
        output: FunctionCallOutputBody::Text(preview.to_string()),
    };
    let automation = FunctionCallOutputItem {
        kind: Some(FunctionCallOutputKind::Automation),
        is_steer: false,
        id: "scheduled-output".into(),
        name: "schedule".into(),
        namespace: None,
        output: FunctionCallOutputBody::Text(format!(
            "Automation: Review\nAutomation ID: review\nAutomation memory: /tmp/memory\nLast run: never\n\n{preview}"
        )),
    };
    for (history_mode, output) in [
        (ThreadHistoryMode::Legacy, legacy.clone()),
        (ThreadHistoryMode::Paginated, legacy),
        (ThreadHistoryMode::Legacy, marked.clone()),
        (ThreadHistoryMode::Paginated, marked),
        (ThreadHistoryMode::Legacy, automation.clone()),
        (ThreadHistoryMode::Paginated, automation),
    ] {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("initialize state database");
        let store = Arc::new(LocalThreadStore::new(config.clone(), Some(runtime)));
        let filesystem = LocalThreadStore::new(config, /*state_db*/ None);
        let thread_id = ThreadId::new();
        let mut params = create_thread_params(thread_id);
        params.history_mode = history_mode;
        let live_thread = LiveThread::create(store.clone(), params)
            .await
            .expect("create live thread");
        live_thread
            .append_items(&[RolloutItem::EventMsg(EventMsg::ItemCompleted(
                ItemCompletedEvent {
                    content_token_count: None,
                    thread_id,
                    turn_id: "prompt-turn".to_string(),
                    item: TurnItem::FunctionCallOutput(output),
                    started_at_ms: Some(0),
                    completed_at_ms: 0,
                },
            ))])
            .await
            .expect("append delivered prompt");
        live_thread.flush().await.expect("persist delivered prompt");

        // The default provider filter makes normal listing use the rollout scan even
        // when SQLite is available. Check it alongside the index and fallback paths.
        for (listing, reader, use_state_db_only) in [
            ("index", store.as_ref(), true),
            ("default", store.as_ref(), false),
            ("filesystem", &filesystem, false),
        ] {
            let listed = reader
                .list_threads(ListThreadsParams {
                    included_thread_ids: None,
                    page_size: 10,
                    cursor: None,
                    sort_key: ThreadSortKey::CreatedAt,
                    sort_direction: SortDirection::Desc,
                    allowed_sources: Vec::new(),
                    model_providers: Some(vec![reader.config.default_model_provider_id.clone()]),
                    cwd_filters: None,
                    section: None,
                    project_id: None,
                    archived: false,
                    search_term: None,
                    relation_filter: None,
                    use_state_db_only,
                })
                .await
                .expect("list threads");
            assert_eq!(
                listed
                    .items
                    .iter()
                    .map(|thread| (
                        thread.thread_id,
                        thread.preview.as_str(),
                        thread.first_user_message.as_deref(),
                    ))
                    .collect::<Vec<_>>(),
                vec![(thread_id, preview, None)],
                "history mode: {history_mode:?}, listing: {listing}",
            );
        }
        live_thread.shutdown().await.expect("shutdown live thread");
    }
}
