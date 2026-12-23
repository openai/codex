use codex_app_server_protocol::ThreadItem;
use std::sync::Arc;

use pretty_assertions::assert_eq;

use super::render_markdown_transcript;
use super::visible_export_items;
use super::write_transcript;
use crate::history_cell::AgentMarkdownCell;
use crate::history_cell::HistoryCell;
use crate::history_cell::PlainHistoryCell;
use crate::history_cell::UserHistoryCell;
use crate::history_cell::new_proposed_plan;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;

#[tokio::test]
async fn live_export_captures_streamed_markdown_once_without_ending_the_stream() {
    use crate::app_event::AppEvent;
    use crate::chatwidget::tests::helpers::handle_agent_message_delta;
    use crate::chatwidget::tests::helpers::make_chatwidget_manual_with_sender;
    use crate::history_cell::AgentMessageCell;
    use crate::history_cell::new_user_prompt;

    let (mut chat, _tx, mut rx, _ops) = make_chatwidget_manual_with_sender().await;
    handle_agent_message_delta(&mut chat, "First **line**\nsecond");
    chat.on_commit_tick();
    let mut cells: Vec<Arc<dyn HistoryCell>> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => Some(Arc::from(cell)),
            _ => None,
        })
        .collect();
    assert!(cells[0].as_any().is::<AgentMessageCell>());
    cells.push(Arc::new(PlainHistoryCell::new(vec!["notice".into()])));
    let steer = new_user_prompt("steer".into(), vec![], vec![], vec![]);
    cells.push(Arc::new(steer));
    let snapshot = chat.live_export_snapshot(&cells);
    handle_agent_message_delta(&mut chat, " line");
    let expected = "# Codex conversation\n\n## Assistant\n\nFirst **line**\nsecond";
    let tail = "\n\n## Activity\n\n    notice\n\n## User\n\nsteer\n";
    assert_eq!(
        render_markdown_transcript(&snapshot).unwrap(),
        format!("{expected}{tail}")
    );
    assert_eq!(
        render_markdown_transcript(&chat.live_export_snapshot(&cells)).unwrap(),
        format!("{expected} line{tail}")
    );
}

#[test]
fn markdown_transcript_preserves_messages_and_formats_activity() {
    assert!(render_markdown_transcript(&[]).is_err());
    let user = |message: &str, local_image_paths| {
        Arc::new(UserHistoryCell {
            presentation: Default::default(),
            message: message.to_string(),
            text_elements: Vec::new(),
            local_image_paths,
            remote_image_urls: Vec::new(),
        }) as Arc<dyn HistoryCell>
    };
    let cells = vec![
        user(
            concat!(
                "# Context from my IDE setup:\n\n## Active file: src/lib.rs\n\n",
                "## My request for Codex:\nExplain \u{1b}[31m**the change**\u{1b}[0m"
            ),
            Vec::new(),
        ),
        Arc::new(AgentMarkdownCell::new(
            "```rust\nlet answer = 42;\n```".to_string(),
            std::path::Path::new("."),
        )),
        Arc::new(new_proposed_plan(
            "completed plan".to_string(),
            std::path::Path::new("."),
        )),
        Arc::new(PlainHistoryCell::new(vec!["$ cargo test".into()])),
        Arc::new(PlainHistoryCell::new(vec![
            "■ Export failed: missing parent".into(),
        ])),
        Arc::new(PlainHistoryCell::new(vec![
            "• Try pasting. If the text isn’t there, use /export to save the chat.".into(),
        ])),
        user("", vec!["image.png".into()]),
        user("[Image #1] describe this", vec!["image.png".into()]),
    ];

    insta::assert_snapshot!(
        "markdown_transcript",
        render_markdown_transcript(&cells).expect("exported transcript")
    );
}

#[test]
fn transcript_export_excludes_hidden_review_prompts_and_nested_duplicates() {
    let user = |id: &str, text: &str| ThreadItemPayload::UserMessage {
        id: id.to_string(),
        client_id: None,
        content: vec![UserInput::Text {
            text: text.to_string(),
            text_elements: Vec::new(),
        }],
    };
    let entered_review = ThreadItemPayload::EnteredReviewMode {
        id: "review-enter".to_string(),
        review: "review".to_string(),
    };
    let exited_review = ThreadItemPayload::ExitedReviewMode {
        id: "review-exit".to_string(),
        review: "review".to_string(),
    };
    let duplicate_one = user("duplicate-one", "duplicate review prompt");
    let duplicate_two = user("duplicate-two", "duplicate review prompt");
    let turn = |id: &str, items: Vec<ThreadItemPayload>, status| Turn {
        id: id.to_string(),
        client_turn_id: None,
        root_turn_id: None,
        items: items.into_iter().map(ThreadItem::untimed).collect(),
        items_view: TurnItemsView::Full,
        status,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };
    let review = turn(
        "review-turn",
        vec![
            entered_review.clone(),
            user("review-prompt", "hidden review prompt"),
            exited_review.clone(),
        ],
        TurnStatus::Completed,
    );
    let nested = turn(
        "nested-turn",
        vec![duplicate_one.clone(), duplicate_two.clone()],
        TurnStatus::Interrupted,
    );
    assert_eq!(
        visible_export_items(vec![review.clone(), nested]),
        vec![entered_review.clone(), exited_review.clone()],
    );
    let completed = turn(
        "completed-turn",
        vec![duplicate_one.clone(), duplicate_two.clone()],
        TurnStatus::Completed,
    );
    assert_eq!(
        visible_export_items(vec![review, completed]),
        vec![entered_review, exited_review, duplicate_one, duplicate_two],
    );
}

#[test]
fn persisted_transcript_includes_file_and_mcp_details() {
    let cells = [
        serde_json::json!({
            "type": "fileChange", "id": "patch", "status": "completed",
            "changes": [{"path": "src/lib.rs", "kind": {"type": "add"},
                "diff": "+fn answer() -> u8 { 42 }"}]
        }),
        serde_json::json!({
            "type": "mcpToolCall", "id": "tool", "server": "docs", "tool": "search",
            "status": "completed", "arguments": {"query": "export"},
            "result": {"content": [
                {"type": "text", "text": "\u{1b}[31mmatching docs\u{1b}[0m\nnext line"},
                {"type": "image", "data": "c2VjcmV0", "mimeType": "image/png"},
                {"type": "audio", "data": "c2VjcmV0", "mimeType": "audio/wav"},
                {"type": "resource", "resource": {
                    "uri": "file:///report.md", "text": "hidden resource body"}},
                {"type": "resource_link", "uri": "file:///linked.md", "name": "linked"}
            ],
                "structuredContent": {"count": 1}, "_meta": null}
        }),
        serde_json::json!({
            "type": "mcpToolCall", "id": "failed", "server": "docs", "tool": "fetch",
            "status": "failed", "arguments": {"id": 7},
            "error": {"message": "document unavailable\n# injected heading"}
        }),
    ]
    .into_iter()
    .map(|item| serde_json::from_value::<ThreadItemPayload>(item).expect("valid thread item"))
    .filter_map(|item| {
        super::export_activity_cell(&item).map(|cell| Arc::new(cell) as Arc<dyn HistoryCell>)
    })
    .collect::<Vec<_>>();
    let markdown = render_markdown_transcript(&cells).expect("exported transcript");

    for detail in [
        "src/lib.rs",
        "+fn answer() -> u8 { 42 }",
        r#"{"query":"export"}"#,
        "matching docs",
        "next line",
        "Returned image",
        "<audio content>",
        "embedded resource: file:///report.md",
        "link: file:///linked.md",
        r#"structured result: {"count":1}"#,
        "document unavailable",
        "    # injected heading",
    ] {
        assert!(markdown.contains(detail), "missing {detail}: {markdown}");
    }
    assert!(!markdown.contains("c2VjcmV0"));
    assert!(!markdown.contains('\u{1b}'));
}

#[test]
fn transcript_file_requires_explicit_replacement_of_the_resolved_path() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let result = write_transcript(
        directory.path(),
        "conversation.md".as_ref(),
        "# First export\n",
    )
    .expect("write first export");

    let path = directory.path().join("conversation.md");
    assert_eq!(result, super::SaveOutcome::Saved(path.clone()));
    let conflict = super::ExportConflict::new(&path).unwrap();
    assert_eq!(
        write_transcript(
            directory.path(),
            "conversation.md".as_ref(),
            "# Second export\n",
        ),
        Ok(super::SaveOutcome::AlreadyExists(conflict.clone())),
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        "# First export\n"
    );

    conflict.replace("# Second export\n").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Second export\n");

    let directory_name = directory.path().file_name().expect("directory name");
    let requested = std::path::Path::new("~")
        .join(directory_name)
        .join("conversation.md");
    let error = write_transcript(directory.path(), &requested, "# Export\n")
        .expect_err("missing home-relative parent directory");
    assert!(error.contains(&dirs::home_dir().expect("home").display().to_string()));
}

#[cfg(unix)]
#[test]
fn replacement_rejects_a_redirected_directory_or_changed_file() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("exports");
    std::fs::create_dir(&parent).unwrap();
    let path = parent.join("notes.md");
    std::fs::write(&path, "original").unwrap();
    let conflict = super::ExportConflict::new(&path).unwrap();
    std::fs::rename(&path, parent.join("original.md")).unwrap();
    std::fs::write(&path, "different file").unwrap();
    assert!(conflict.replace("refresh").is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "different file");

    let conflict = super::ExportConflict::new(&path).unwrap();
    std::fs::rename(&parent, root.path().join("moved")).unwrap();
    std::fs::write(root.path().join("notes.md"), "outside").unwrap();
    std::os::unix::fs::symlink(root.path(), &parent).unwrap();
    assert!(conflict.replace("refresh").is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "outside");
}

#[test]
fn persisted_web_and_image_activity_preserves_full_details() {
    let items = [
        serde_json::json!({
            "type": "reasoning", "id": "reasoning",
            "summary": ["Inspect **the saved result**."], "content": ["Raw details stay hidden."]
        }),
        serde_json::json!({
            "type": "webSearch", "id": "open", "query": "",
            "action": {"type": "openPage", "url": "https://example.com/long/path?query=full#details"}
        }),
        serde_json::json!({
            "type": "webSearch", "id": "find", "query": "",
            "action": {"type": "findInPage", "url": "https://example.com/long/path", "pattern": "needle"}
        }),
        serde_json::json!({
            "type": "imageView", "id": "image", "path": "C:\\workspace\\assets\\screenshot.png"
        }),
    ].into_iter().map(|item| serde_json::from_value::<ThreadItemPayload>(item).expect("valid thread item"));
    let cells = crate::thread_transcript::thread_items_to_transcript_cells(
        /*thread_id*/ None,
        &codex_utils_absolute_path::AbsolutePathBuf::current_dir().expect("cwd"),
        items,
        crate::thread_transcript::RawReasoningVisibility::Hidden,
        /*config*/ None,
    );
    insta::assert_snapshot!(render_markdown_transcript(&cells).expect("exported transcript"));
}
