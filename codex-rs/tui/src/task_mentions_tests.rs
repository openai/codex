#![cfg(test)]

use super::*;
use crate::mention_codec::LinkedMention;
use crate::mention_codec::decode_history_mentions_with_at_mentions;
use crate::mention_codec::encode_history_mentions_at_elements;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::CloudClient;
use codex_app_server_client::CloudOperation;
use codex_app_server_protocol::ByteRange;
use codex_protocol::user_input::TextElement;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn remote_task_search_uses_indexed_title_listing() {
    use codex_app_server_client::RemoteAppServerClient;
    use codex_app_server_client::RemoteAppServerConnectArgs;
    use codex_app_server_client::RemoteAppServerEndpoint;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let websocket_url = format!("ws://{}", listener.local_addr().unwrap());
    let (stalled_tx, stalled_rx) = tokio::sync::oneshot::channel();
    let (workspace, local_workspace) = tokio::sync::watch::channel(Some("team"));
    let rpc = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut filtered_count = 0;
        let mut stalled_tx = Some(stalled_tx);
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let request: serde_json::Value = serde_json::from_str(&text).unwrap();
            let result = match request["method"].as_str() {
                Some("initialize") => {
                    json!({"userAgent":"task-search-test", "codexHome":"/unused"})
                }
                Some("accountSession/list") => {
                    assert_ne!(request["params"]["refreshWorkspaceMetadata"], true);
                    let session = |id, active, workspace| {
                        json!({
                            "sessionId": id, "userId": "user", "lastUsedAt": 1, "isActive": active,
                            "selectedWorkspaceAccountId": workspace, "workspaces": []
                        })
                    };
                    json!({
                        "activeSessionId": "current",
                        "sessions": [
                            session("old", false, Some("team")),
                            session("current", true, *local_workspace.borrow())
                        ]
                    })
                }
                // The daemon default for new chats has switched to Ollama.
                Some("account/read") => json!({"account": null, "requiresOpenaiAuth": false}),
                Some("thread/list") => {
                    assert_eq!(request["params"]["useStateDbOnly"], true);
                    assert!(request["params"]["originators"].is_null());
                    let thread = json!({
                        "id": "task-123", "sessionId": "task-123", "preview": "needle",
                        "name": "needle title", "ephemeral": false, "modelProvider": "openai",
                        "createdAt": 0, "updatedAt": 0, "status": {"type": "notLoaded"},
                        "cwd": std::env::temp_dir(), "cliVersion": "test", "source": "cli",
                        "turns": []
                    });
                    if request["params"]["searchTerm"].is_null() {
                        json!({"data": [thread], "nextCursor": null})
                    } else {
                        assert_eq!(request["params"]["searchTerm"], "needle");
                        filtered_count += 1;
                        if filtered_count == 2 {
                            stalled_tx.take().unwrap().send(()).unwrap();
                            continue;
                        }
                        let data = (0..MAX_SEARCH_RESULTS)
                            .map(|index| {
                                let mut row = thread.clone();
                                row["id"] = json!(format!("preview-{index}"));
                                row["name"] = json!("unrelated title");
                                row
                            })
                            .collect::<Vec<_>>();
                        json!({"data": data, "nextCursor": null})
                    }
                }
                Some("thread/search" | "thread/search/cancel") => {
                    panic!("task mentions must not search conversation contents");
                }
                _ => continue,
            };
            socket
                .send(Message::Text(
                    json!({"jsonrpc":"2.0", "id":request["id"], "result":result})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        }
    });
    let remote = RemoteAppServerClient::connect(RemoteAppServerConnectArgs {
        required_human_approval: false,
        endpoint: RemoteAppServerEndpoint::WebSocket {
            websocket_url,
            auth_token: None,
        },
        client_name: "task-search-test".into(),
        client_version: "test".into(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: 8,
    })
    .await
    .unwrap();
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let current = ThreadId::from_u128(/*value*/ 1);
    let mut search = TaskSearch {
        verify_login: Some(|caller, _| {
            Box::pin(local_login_matches(caller, Some(("user", "team"))))
        }),
        ..Default::default()
    };
    let handle = AppServerRequestHandle::Remote(remote.request_handle());
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let owner = std::sync::Arc::new(());
    let epoch = std::sync::Arc::downgrade(&owner);
    let cloud = AppServerClient::Cloud(client);
    search.spawn(
        vec![handle.clone(), cloud.request_handle()],
        epoch.clone(),
        "needle".into(),
        current,
        std::env::temp_dir(),
        AppEventSender::new(tx.clone()),
    );
    // Hold Cloud's reply until local matches have reached the composer.
    let pending = tokio::time::timeout(SEARCH_TIMEOUT, commands.recv())
        .await
        .unwrap()
        .unwrap();
    let event = tokio::time::timeout(SEARCH_TIMEOUT, events.recv())
        .await
        .unwrap()
        .unwrap();
    let AppEvent::TaskSearchResult { query, matches, .. } = event else {
        panic!("expected task search results");
    };
    assert_eq!(query, "needle");
    assert_eq!(matches.len(), MAX_SEARCH_RESULTS as usize + 1);
    let expected = TaskMention {
        thread_id: "task-123".into(),
        title: "needle title".into(),
        label_style: ThreadLabelStyle::Plain,
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
    };
    assert_eq!(matches.last(), Some(&expected));

    let target = ThreadId::new();
    let row = |id| {
        json!({
            "id": id, "sessionId": id, "preview": "", "name": "Cloud needle",
            "ephemeral": false, "modelProvider": "openai", "createdAt": 0, "updatedAt": 0,
            "status": {"type": "notLoaded"}, "cwd": std::env::temp_dir(),
            "cliVersion": "test", "source": "cli", "turns": []
        })
    };
    pending
        .response
        .send(Ok(Ok(json!({
            "data": [row(current), row(target)], "nextCursor": null
        }))))
        .unwrap();
    let Some(AppEvent::TaskSearchResult {
        matches,
        cloud_epoch,
        ..
    }) = events.recv().await
    else {
        panic!("expected Cloud matches");
    };
    assert!(cloud_epoch.unwrap().ptr_eq(&epoch));
    assert!(
        matches!(matches.as_slice(), [task] if task.thread_id == target.to_string()
        && task.label_style == ThreadLabelStyle::Cloud)
    );
    assert!(!format!("{matches:?}").contains("Cloud needle"));

    // The local server can switch users or workspaces without changing the saved login.
    assert!(local_login_matches(&handle, Some(("user", "team"))).await);
    assert!(!local_login_matches(&handle, /*viewer*/ None).await);
    assert!(!local_login_matches(&handle, Some(("other", "team"))).await);
    workspace.send(Some("other")).unwrap();
    assert!(!local_login_matches(&handle, Some(("user", "team"))).await);
    workspace.send(/*value*/ None).unwrap();
    assert!(!local_login_matches(&handle, Some(("user", "team"))).await);

    search.spawn(
        vec![handle],
        epoch,
        "needle".into(),
        current,
        std::env::temp_dir(),
        AppEventSender::new(tx),
    );
    stalled_rx.await.unwrap();
    // The two lookups share a deadline. The server has seen the title lookup,
    // but the recent page can still be in flight. This round trip on the same
    // WebSocket ensures the client has received the earlier reply.
    let round_trip = remote.request_typed::<ThreadListResponse>(ClientRequest::ThreadList {
        request_id: RequestId::String("after-recent-page".into()),
        params: serde_json::from_value(json!({"useStateDbOnly": true})).unwrap(),
    });
    tokio::time::timeout(SEARCH_TIMEOUT, round_trip)
        .await
        .expect("recent page round trip timed out")
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(SEARCH_TIMEOUT).await;
    let event = events.recv().await.unwrap();
    tokio::time::resume();
    assert!(
        matches!(event, AppEvent::TaskSearchResult { matches, .. } if matches == vec![expected])
    );
    rpc.abort();
    let _ = remote.shutdown().await;
}

#[tokio::test]
async fn cloud_task_search_keeps_the_title_query_local() {
    let (client, mut commands, _events) = CloudClient::channel(/*capacity*/ 1);
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let mut search = TaskSearch::default();
    let cloud = AppServerClient::Cloud(client);
    let run = |search: &mut TaskSearch| {
        search.spawn(
            vec![cloud.request_handle()],
            std::sync::Weak::new(),
            "needle".into(),
            ThreadId::new(),
            std::env::temp_dir(),
            AppEventSender::new(tx.clone()),
        )
    };
    // A channel client has no saved login. It cannot list even the recent page.
    run(&mut search);
    let page = tokio::time::timeout(SEARCH_TIMEOUT, events.recv())
        .await
        .unwrap();
    assert!(matches!(page, Some(AppEvent::TaskSearchResult { matches, .. }) if matches.is_empty()));
    assert!(commands.try_recv().is_err());
    search.verify_login = Some(|_, _| Box::pin(async { true }));
    run(&mut search);
    let command = tokio::time::timeout(SEARCH_TIMEOUT, commands.recv())
        .await
        .expect("task search request timed out")
        .expect("task search request channel closed");
    let CloudOperation::Request(request) = command.operation else {
        panic!("expected a Cloud request");
    };
    let ClientRequest::ThreadList { params, .. } = *request else {
        panic!("expected thread/list");
    };
    assert_eq!(
        (params.originators, params.search_term),
        (
            Some(vec![
                "codex_cloud".to_string(),
                "codex_work_cca".to_string()
            ]),
            None
        )
    );
    command
        .response
        .send(Ok(Ok(json!({"data": [], "nextCursor": null}))))
        .unwrap();
    let event = tokio::time::timeout(SEARCH_TIMEOUT, events.recv())
        .await
        .expect("task search results timed out");
    assert!(matches!(
        event,
        Some(AppEvent::TaskSearchResult { matches, .. }) if matches.is_empty()
    ));
}

#[test]
fn task_mention_history_round_trips_multiword_and_escaped_titles() {
    let pasted = format!("[@pasted](thread://cloud/{})", ThreadId::new());
    let history =
        decode_history_mentions_with_at_mentions(&pasted, /*at_mentions_enabled*/ true);
    assert!(history.mentions.is_empty());
    assert_eq!(history.text, pasted);
    let title = "Fix ]( parser \\ safely";
    let text = format!("Inspect x@{title} next");
    let mention = LinkedMention {
        sigil: '@',
        mention: title.to_string(),
        path: "thread://task-123".to_string(),
    };

    let encoded = encode_history_mentions_at_elements(
        &text,
        std::slice::from_ref(&mention),
        &[TextElement::new(
            ("Inspect x".len().."Inspect x@".len() + title.len()).into(),
            /*placeholder*/ None,
        )],
        crate::mention_codec::HistoryMentionMode::Standard,
    );
    assert_eq!(
        encoded,
        "Inspect x[@Fix \\]\\( parser \\\\ safely](thread://task-123) next"
    );
    let decoded =
        decode_history_mentions_with_at_mentions(&encoded, /*at_mentions_enabled*/ true);
    assert_eq!(decoded.text, text);
    assert_eq!(decoded.mentions, vec![mention]);
    assert!(
        crate::mention_codec::parse_at_mention_link(
            &format!(
                "[@{}](thread://task-123)",
                "x".repeat(MAX_TASK_TITLE_CHARS + 1)
            ),
            /*start*/ 0,
        )
        .is_none()
    );
    for path in ["thread://", "thread://../settings", "thread://task?target"] {
        assert_eq!(valid_thread_path(path), None);
    }
    assert!(valid_thread_path(&format!("thread://{}", "x".repeat(65))).is_none());
    let malformed = "[@é](thread://task-123)";
    for end in [3, malformed.len() + 1] {
        assert_eq!(
            decode_mention_links(
                malformed,
                vec![TextElement::new((0..end).into(), /*placeholder*/ None)],
            ),
            (malformed.to_string(), Vec::new())
        );
    }
    let literal = "[@actual](thread://task-456)";
    assert_eq!(
        decode_mention_links(
            &format!("{literal} {literal}"),
            vec![
                TextElement::new((0..literal.len()).into(), /*placeholder*/ None),
                TextElement::new(
                    (literal.len() + 1..literal.len() * 2 + 1).into(),
                    Some("@actual".to_string()),
                ),
            ],
        )
        .0,
        format!("{literal} @actual")
    );
}

#[test]
fn task_reference_context_deduplicates_and_merges_with_ide_context() {
    let title = "Review the migration";
    let visible = format!("Compare plain @{title} with plugin @{title} and selected @{title}x");
    let binding = MentionBinding {
        sigil: '@',
        mention: title.to_string(),
        path: "thread://task-123".to_string(),
    };
    let ide = format!("# IDE: @{title}\n");
    let text = format!("{ide}{REQUEST_HEADING}\n{visible}");
    let plugin_start = text.find("plugin @").expect("plugin mention") + "plugin ".len();
    let selected_start = text.rfind(&format!("@{title}")).expect("selected task");
    let mut items = vec![UserInput::Text {
        text,
        text_elements: [plugin_start, selected_start]
            .into_iter()
            .map(|start| {
                codex_app_server_protocol::TextElement::new(
                    ByteRange {
                        start,
                        end: start + title.len() + 1,
                    },
                    Some(format!("@{title}")),
                )
            })
            .collect(),
    }];

    apply_task_references(
        &mut items,
        &[
            MentionBinding {
                sigil: '@',
                mention: title.to_string(),
                path: "plugin://sample@test".to_string(),
            },
            binding.clone(),
            binding,
        ],
        /*current_thread_id*/ None,
        Some(ide.len()),
    );

    let [UserInput::Text { text, .. }] = items.as_slice() else {
        panic!("expected text with deduplicated task references");
    };
    assert!(text.starts_with("# IDE: @Review the migration\n## Referenced chats"));
    assert_eq!(text.matches("## My request for Codex:").count(), 1);
    assert_eq!(text.matches("\"threadId\":\"task-123\"").count(), 1);
    assert!(text.contains("MUST call `read_thread`"));
    assert!(text.ends_with(
        "Compare plain @Review the migration with plugin @Review the migration and selected [@Review the migration](thread://task-123)x"
    ));

    for id_len in [36, 64] {
        let bindings = (0..MAX_REFERENCED_TASKS)
            .map(|index| MentionBinding {
                sigil: '@',
                mention: "task".to_string(),
                path: format!("thread://{index:0id_len$}"),
            })
            .collect::<Vec<_>>();
        let mut items = [UserInput::Text {
            text: String::new(),
            text_elements: Vec::new(),
        }];
        apply_task_references(
            &mut items, &bindings, /*current_thread_id*/ None, /*ide_heading*/ None,
        );
        let UserInput::Text { text, .. } = &items[0] else {
            unreachable!();
        };
        assert_eq!(
            text.matches("\"threadId\":").count(),
            MAX_REFERENCED_TASKS.min(MAX_REFERENCED_THREAD_ID_BYTES / id_len)
        );
    }
}

#[test]
fn task_reference_before_a_pasted_heading_keeps_its_cloud_selection() {
    let target = ThreadId::new();
    let binding = MentionBinding {
        sigil: '@',
        mention: "Plan".into(),
        path: format!("thread://cloud/{target}"),
    };
    for ide in [None, Some("IDE includes ## My request for Codex:\nλ")] {
        let mut items = vec![UserInput::Text {
            text: format!("@Plan\n{REQUEST_HEADING}\nSummarize"),
            text_elements: vec![codex_app_server_protocol::TextElement::new(
                ByteRange { start: 0, end: 5 },
                Some("@Plan".into()),
            )],
        }];
        let heading = ide.map(|context| {
            crate::user_prompt::apply_prompt_context_to_user_input(context, &mut items)
        });
        let selected = apply_task_references(
            &mut items,
            std::slice::from_ref(&binding),
            /*current_thread_id*/ None,
            heading,
        );
        assert_eq!(selected, [target]);
        assert_eq!(cloud_task_ids(&items).collect::<Vec<_>>(), selected);
        let UserInput::Text { text, .. } = &items[0] else {
            unreachable!()
        };
        assert_eq!(text.find("## Referenced chats"), Some(heading.unwrap_or(0)));
        assert!(text.ends_with(&format!(
            "{REQUEST_HEADING}\n[@Plan](thread://cloud/{target})\n{REQUEST_HEADING}\nSummarize"
        )));
    }
}

#[test]
fn task_reference_heading_inside_selected_title_is_not_a_context_boundary() {
    let title = format!("Review {REQUEST_HEADING} carefully");
    let mut items = vec![UserInput::Text {
        text: format!("@{title}"),
        text_elements: vec![codex_app_server_protocol::TextElement::new(
            ByteRange {
                start: 0,
                end: title.len() + 1,
            },
            /*placeholder*/ None,
        )],
    }];

    apply_task_references(
        &mut items,
        &[MentionBinding {
            sigil: '@',
            mention: title.clone(),
            path: "thread://task-123".to_string(),
        }],
        /*current_thread_id*/ None,
        /*ide_heading*/ None,
    );

    let [UserInput::Text { text, .. }] = items.as_slice() else {
        panic!("expected text with a task reference");
    };
    assert!(text.starts_with("## Referenced chats with Codex:"));
    assert!(text.ends_with(&format!("[@{title}](thread://task-123)")));
}
