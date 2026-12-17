use std::fs;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use codex_app_server_protocol::CodexErrorInfo;
use codex_app_server_protocol::ImageReference;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadTimelineEntry;
use codex_app_server_protocol::UserInput;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HistoryPosition;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::realtime::BemItemPresentation;
use codex_protocol::realtime::RealtimeItem;
use codex_protocol::realtime::RealtimeItemContent;
use codex_protocol::realtime::RealtimeSessionOutcome;
use codex_protocol::realtime::RealtimeTranscriptRole;
use codex_rollout::RolloutImageOwner;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutLine;
use codex_rollout::UNAVAILABLE_IMAGE_TEXT;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

use super::*;
use crate::ItemSortKey;
use crate::ListItemsPosition;
use crate::ListTimelineParams;
use crate::SearchThreadOccurrencesParams;
use crate::SortDirection;
use crate::StoredTurnError;
use crate::StoredTurnStatus;
use crate::ThreadHistoryHead;
use crate::ThreadStore;
use crate::local::test_support::test_config;
use crate::local::thread_history_materialization::materialize_to_sqlite;

async fn assert_history_head_matches_pages(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadHistoryHead {
    let history_head = crate::ThreadStore::read_history_head(store, thread_id)
        .await
        .expect("read history head");
    let expected = crate::store::default_read_history_head(store, thread_id)
        .await
        .expect("read descending history pages");
    assert_eq!(history_head, expected);
    history_head
}

#[tokio::test]
async fn read_history_head_tracks_turn_and_item_cursors_independently() {
    let (home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    materialize_to_sqlite(&store, thread_id, &rollout_path(home.path(), thread_id))
        .await
        .expect("project empty rollout");
    let empty = assert_history_head_matches_pages(&store, thread_id).await;
    assert_eq!(empty.turns_backwards_cursor, None);
    assert_eq!(empty.items_backwards_cursor, None);
    assert_eq!(empty.items_revision, None);

    let db = history_db(&store).await;
    for (turn_id, ordinal) in [("first", 1), ("latest", 4)] {
        insert_turn(
            db,
            thread_id,
            turn_id,
            ordinal,
            "completed",
            /*error_json*/ None,
            /*first_user_item_id*/ None,
            /*final_agent_item_id*/ None,
        )
        .await;
    }
    let turns_only = assert_history_head_matches_pages(&store, thread_id).await;
    assert!(turns_only.turns_backwards_cursor.is_some());
    assert_eq!(turns_only.items_backwards_cursor, None);

    insert_item(db, thread_id, "first", "a", /*rollout_ordinal*/ 2).await;
    insert_item(db, thread_id, "first", "b", /*rollout_ordinal*/ 3).await;
    let latest = assert_history_head_matches_pages(&store, thread_id).await;
    assert_eq!(
        latest.turns_backwards_cursor,
        turns_only.turns_backwards_cursor
    );
    assert!(latest.items_backwards_cursor.is_some());
    assert!(latest.items_revision.is_some());

    // An older writer can advance the checkpoint without updating its revision.
    sqlx::query(
        "UPDATE thread_history_projection_state SET items_revision_byte_offset = 0 WHERE thread_id = ?",
    )
    .bind(thread_id.to_string())
    .execute(db)
    .await
    .unwrap();
    let stale = assert_history_head_matches_pages(&store, thread_id).await;
    assert_eq!(
        stale,
        ThreadHistoryHead {
            items_revision: None,
            ..latest
        }
    );
}

#[tokio::test]
async fn read_history_head_includes_inherited_history() {
    let (home, store, child) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let parent = ThreadId::default();
    let path = rollout_path(home.path(), parent);
    write_rollout_with_end(
        &path, parent, /*history_base*/ None, /*next_ordinal*/ 4,
    );
    write_rollout(
        &rollout_path(home.path(), child),
        child,
        Some(history_position(
            &path, parent, /*end_ordinal_exclusive*/ 3,
        )),
    );
    let db = history_db(&store).await;
    insert_turn(
        db,
        parent,
        "inherited",
        /*rollout_ordinal*/ 1,
        "completed",
        /*error_json*/ None,
        /*first_user_item_id*/ None,
        /*final_agent_item_id*/ None,
    )
    .await;
    insert_item(
        db,
        parent,
        "inherited",
        "visible",
        /*rollout_ordinal*/ 2,
    )
    .await;
    insert_item(
        db,
        parent,
        "inherited",
        "excluded",
        /*rollout_ordinal*/ 3,
    )
    .await;

    let history_head = assert_history_head_matches_pages(&store, child).await;
    assert!(history_head.turns_backwards_cursor.is_some());
    assert!(history_head.items_backwards_cursor.is_some());
    assert_eq!(history_head.items_revision, None);

    insert_turn(
        db,
        child,
        "child",
        /*rollout_ordinal*/ 4,
        "inProgress",
        /*error_json*/ None,
        /*first_user_item_id*/ None,
        /*final_agent_item_id*/ None,
    )
    .await;
    let split = assert_history_head_matches_pages(&store, child).await;
    assert_ne!(
        split.turns_backwards_cursor,
        history_head.turns_backwards_cursor
    );
    assert_eq!(
        split.items_backwards_cursor,
        history_head.items_backwards_cursor
    );
    assert_eq!(split.items_revision, None);
}

#[tokio::test]
async fn newest_indexed_pages_do_not_read_unused_ancestors() {
    let (home, store, child_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let parent_id = ThreadId::default();
    let parent_path = rollout_path(home.path(), parent_id);
    write_rollout_with_end(
        &parent_path,
        parent_id,
        /*history_base*/ None,
        /*next_ordinal*/ 5,
    );
    write_rollout_with_end(
        &rollout_path(home.path(), child_id),
        child_id,
        Some(history_position(
            &parent_path,
            parent_id,
            /*end_ordinal_exclusive*/ 4,
        )),
        /*next_ordinal*/ 8,
    );
    let db = history_db(&store).await;
    for (turn_id, item_id, ordinal) in [("one", "a", 5), ("two", "b", 7), ("three", "c", 9)] {
        insert_turn(
            db,
            child_id,
            turn_id,
            ordinal,
            "completed",
            /*error_json*/ None,
            Some(item_id),
            /*final_agent_item_id*/ None,
        )
        .await;
        insert_item(db, child_id, turn_id, item_id, ordinal + 1).await;
    }
    let turns = turn_params(
        child_id,
        /*cursor*/ None,
        /*page_size*/ 2,
        SortDirection::Desc,
        StoredTurnItemsView::Summary,
    );
    let items = item_params(
        child_id,
        /*turn_id*/ None,
        /*cursor*/ None,
        /*page_size*/ 2,
        SortDirection::Desc,
    );
    let expected_turns = store.list_turns(turns.clone()).await.unwrap();
    let expected_items = store.list_items(items.clone()).await.unwrap();
    fs::remove_file(parent_path).unwrap();
    assert_eq!(
        serde_json::to_value(store.list_turns(turns).await.unwrap()).unwrap(),
        serde_json::to_value(expected_turns).unwrap()
    );
    assert_eq!(
        serde_json::to_value(store.list_items(items).await.unwrap()).unwrap(),
        serde_json::to_value(expected_items).unwrap()
    );
    // At exactly the local row count the reader must still discover whether an ancestor
    // contributes another row, rather than incorrectly returning a terminal cursor.
    assert!(
        store
            .list_turns(turn_params(
                child_id,
                /*cursor*/ None,
                /*page_size*/ 3,
                SortDirection::Desc,
                StoredTurnItemsView::NotLoaded
            ))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn descending_pages_stop_in_the_parent_even_when_resuming_there() {
    let (home, store, child) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let root = ThreadId::default();
    let parent = ThreadId::default();
    let root_path = rollout_path(home.path(), root);
    let parent_path = rollout_path(home.path(), parent);
    write_rollout_with_end(
        &root_path, root, /*history_base*/ None, /*next_ordinal*/ 4,
    );
    write_rollout_with_end(
        &parent_path,
        parent,
        Some(history_position(
            &root_path, root, /*end_ordinal_exclusive*/ 3,
        )),
        /*next_ordinal*/ 12,
    );
    write_rollout_with_end(
        &rollout_path(home.path(), child),
        child,
        Some(history_position(
            &parent_path,
            parent,
            /*end_ordinal_exclusive*/ 13,
        )),
        /*next_ordinal*/ 4,
    );
    let db = history_db(&store).await;
    for (id, turn_id, ordinal) in [
        (root, "child", 1),
        (parent, "oldest", 4),
        (parent, "older", 5),
        (parent, "child", 7),
        (parent, "middle", 9),
        (parent, "newest", 11),
        (child, "child", 14),
    ] {
        insert_turn(
            db,
            id,
            turn_id,
            ordinal,
            if id == child {
                "interrupted"
            } else {
                "completed"
            },
            /*error_json*/ None,
            (id == root).then_some("item-1"),
            /*final_agent_item_id*/ None,
        )
        .await;
        insert_item(db, id, turn_id, &format!("item-{ordinal}"), ordinal + 1).await;
    }

    let mut turns = turn_params(
        child,
        /*cursor*/ None,
        /*page_size*/ 2,
        SortDirection::Desc,
        StoredTurnItemsView::NotLoaded,
    );
    // The leaf and parent fill the page, but only the grandparent has the original summary.
    let summary = store
        .list_turns(ListTurnsParams {
            items_view: StoredTurnItemsView::Summary,
            page_size: 1,
            ..turns.clone()
        })
        .await
        .unwrap();
    assert_eq!(
        summary.turns[0].items,
        [expected_item("child", "item-1", /*rollout_ordinal*/ 2)]
    );

    fs::remove_file(root_path).unwrap();
    let first = store.list_turns(turns.clone()).await.unwrap();
    assert_eq!(turn_ids(&first), ["child", "newest"]);
    turns.cursor = Some(first.next_cursor.unwrap());
    let second = store.list_turns(turns).await.unwrap();
    // The cursor skipped the leaf, but its copy of "child" must still shadow the parent's.
    assert_eq!(turn_ids(&second), ["middle", "older"]);
    assert!(second.next_cursor.is_some());

    let mut items = item_params(
        child,
        /*turn_id*/ None,
        /*cursor*/ None,
        /*page_size*/ 2,
        SortDirection::Desc,
    );
    let first = store.list_items(items.clone()).await.unwrap();
    assert_eq!(item_ids(&first), ["item-14", "item-11"]);
    items.position = Some(ListItemsPosition::Cursor(first.next_cursor.unwrap()));
    let second = store.list_items(items).await.unwrap();
    assert_eq!(item_ids(&second), ["item-9", "item-7"]);
    assert!(second.next_cursor.is_some());
}

#[tokio::test]
async fn list_turns_pages_projected_rows_and_applies_item_views() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let db = history_db(&store).await;
    for (turn_id, ordinal, status, error, first_user, final_agent) in [
        (
            "turn-1",
            10,
            "completed",
            None,
            Some("user-1"),
            Some("agent-1"),
        ),
        (
            "turn-2",
            20,
            "failed",
            Some(
                r#"{"message":"turn failed","codexErrorInfo":"serverOverloaded","additionalDetails":"retry later"}"#,
            ),
            None,
            None,
        ),
        ("turn-3", 30, "inProgress", None, Some("future"), None),
    ] {
        insert_turn(
            db,
            thread_id,
            turn_id,
            ordinal,
            status,
            error,
            first_user,
            final_agent,
        )
        .await;
    }
    sqlx::query("UPDATE thread_turns SET root_turn_id = 'root-1' WHERE thread_id = ? AND turn_id IN ('turn-1', 'turn-3')")
        .bind(thread_id.to_string())
        .execute(db)
        .await
        .expect("record known causal roots");
    for (turn_id, item_id, ordinal) in [
        ("turn-1", "user-1", 11),
        ("turn-1", "middle-1", 12),
        ("turn-1", "agent-1", 13),
        ("turn-3", "future", 31),
    ] {
        insert_item(db, thread_id, turn_id, item_id, ordinal).await;
    }

    // Lookahead rows may contain a future item type. Decode only the requested page.
    sqlx::query(
        r#"UPDATE thread_items SET item_json = '{"type":"futureItem","id":"future"}' WHERE item_id = 'future'"#,
    )
    .execute(db)
    .await
    .unwrap();
    let mut turns = turn_params(
        thread_id,
        /*cursor*/ None,
        /*page_size*/ 2,
        SortDirection::Asc,
        StoredTurnItemsView::Summary,
    );
    let first_page = store
        .list_turns(turns.clone())
        .await
        .expect("first turns page");
    assert_eq!(turn_ids(&first_page), vec!["turn-1", "turn-2"]);
    assert_eq!(
        first_page
            .turns
            .iter()
            .map(|turn| turn.root_turn_id.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("root-1"), None],
    );
    assert_eq!(
        first_page.turns[0].items,
        vec![
            expected_item("turn-1", "user-1", /*rollout_ordinal*/ 11),
            expected_item("turn-1", "agent-1", /*rollout_ordinal*/ 13),
        ]
    );
    assert_eq!(
        first_page.turns[1].error,
        Some(StoredTurnError {
            message: "turn failed".to_string(),
            codex_error_info: Some(CodexErrorInfo::ServerOverloaded),
            additional_details: Some("retry later".to_string()),
        })
    );
    turns.cursor = first_page.next_cursor;
    assert!(store.list_turns(turns.clone()).await.is_err());
    turns.items_view = StoredTurnItemsView::NotLoaded;
    let second_page = store.list_turns(turns).await.expect("second turns page");
    assert_eq!(turn_ids(&second_page), vec!["turn-3"]);
    assert_eq!(second_page.turns[0].root_turn_id.as_deref(), Some("root-1"));
    assert_eq!(second_page.turns[0].items, Vec::new());
    assert_eq!(second_page.turns[0].status, StoredTurnStatus::InProgress);
    let backwards_page = store
        .list_turns(turn_params(
            thread_id,
            second_page.backwards_cursor,
            /*page_size*/ 2,
            SortDirection::Desc,
            StoredTurnItemsView::NotLoaded,
        ))
        .await
        .expect("backwards turns page");
    assert_eq!(turn_ids(&backwards_page), vec!["turn-3", "turn-2"]);

    for mut items in [
        item_params(
            thread_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*page_size*/ 3,
            SortDirection::Asc,
        ),
        ListItemsParams {
            page_size: 3,
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 0)
        },
    ] {
        let page = store.list_items(items.clone()).await.unwrap();
        assert_eq!(item_ids(&page), ["user-1", "middle-1", "agent-1"]);
        items.position = Some(ListItemsPosition::Cursor(page.next_cursor.unwrap()));
        assert!(store.list_items(items).await.is_err());
    }
}

#[tokio::test]
async fn list_items_pages_whole_thread_and_per_turn_rows() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let db = history_db(&store).await;
    for (turn_id, ordinal) in [("turn-1", 10), ("turn-2", 20)] {
        insert_turn(
            db,
            thread_id,
            turn_id,
            ordinal,
            "completed",
            /*error_json*/ None,
            /*first_user_item_id*/ None,
            /*final_agent_item_id*/ None,
        )
        .await;
    }
    for (turn_id, item_id, ordinal) in [
        ("turn-1", "item-1", 11),
        ("turn-1", "item-2", 12),
        ("turn-2", "item-3", 21),
        ("turn-2", "item-4", 22),
        ("turn-2", "item-5", 23),
    ] {
        insert_item(db, thread_id, turn_id, item_id, ordinal).await;
    }

    let first_page = store
        .list_items(item_params(
            thread_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Asc,
        ))
        .await
        .expect("first item page");
    assert_eq!(
        first_page.items,
        vec![
            expected_item("turn-1", "item-1", /*rollout_ordinal*/ 11),
            expected_item("turn-1", "item-2", /*rollout_ordinal*/ 12),
        ]
    );
    let second_page = store
        .list_items(item_params(
            thread_id,
            /*turn_id*/ None,
            first_page.next_cursor,
            /*page_size*/ 2,
            SortDirection::Asc,
        ))
        .await
        .expect("second item page");
    assert_eq!(item_ids(&second_page), vec!["item-3", "item-4"]);
    let backwards_page = store
        .list_items(item_params(
            thread_id,
            /*turn_id*/ None,
            second_page.backwards_cursor,
            /*page_size*/ 2,
            SortDirection::Desc,
        ))
        .await
        .expect("backwards item page");
    assert_eq!(item_ids(&backwards_page), vec!["item-3", "item-2"]);

    let turn_page = store
        .list_items(item_params(
            thread_id,
            Some("turn-2"),
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Desc,
        ))
        .await
        .expect("turn item page");
    assert_eq!(item_ids(&turn_page), vec!["item-5", "item-4"]);
    let whole_thread_from_turn_cursor = store
        .list_items(item_params(
            thread_id,
            /*turn_id*/ None,
            turn_page.backwards_cursor.clone(),
            /*page_size*/ 2,
            SortDirection::Desc,
        ))
        .await
        .expect("whole-thread page from turn cursor");
    assert_eq!(
        item_ids(&whole_thread_from_turn_cursor),
        vec!["item-5", "item-4"]
    );
    let next_turn_page = store
        .list_items(item_params(
            thread_id,
            Some("turn-2"),
            turn_page.next_cursor,
            /*page_size*/ 2,
            SortDirection::Desc,
        ))
        .await
        .expect("next turn item page");
    assert_eq!(item_ids(&next_turn_page), vec!["item-3"]);
}

#[tokio::test]
async fn item_anchors_page_exclusively_while_the_turn_grows() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let db = history_db(&store).await;
    insert_turn(
        db,
        thread_id,
        "turn",
        /*rollout_ordinal*/ 1,
        "inProgress",
        /*error_json*/ None,
        /*first_user_item_id*/ None,
        /*final_agent_item_id*/ None,
    )
    .await;
    for (id, ordinal) in [
        ("one", 2),
        ("two", 3),
        ("anchor", 4),
        ("four", 5),
        ("five", 6),
    ] {
        insert_item(db, thread_id, "turn", id, ordinal).await;
    }
    insert_item(
        db,
        thread_id,
        "other-turn",
        "anchor",
        /*rollout_ordinal*/ 8,
    )
    .await;
    for (direction, expected) in [
        (SortDirection::Asc, vec!["four", "five", "new"]),
        (SortDirection::Desc, vec!["two", "one"]),
    ] {
        let mut params = item_params(
            thread_id,
            Some("turn"),
            /*cursor*/ None,
            /*page_size*/ 1,
            direction,
        );
        params.position = Some(ListItemsPosition::ItemAnchor {
            item_id: "anchor".to_string(),
        });
        let first = store.list_items(params.clone()).await.expect("anchor page");
        assert_eq!(item_ids(&first), vec![expected[0]]);
        if direction == SortDirection::Asc {
            insert_item(db, thread_id, "turn", "new", /*rollout_ordinal*/ 7).await;
        }
        let mut ids = vec![first.items[0].item_id.clone()];
        params.position = first.next_cursor.map(ListItemsPosition::Cursor);
        while params.position.is_some() {
            let page = store
                .list_items(params.clone())
                .await
                .expect("continuation");
            ids.extend(page.items.into_iter().map(|item| item.item_id));
            params.position = page.next_cursor.map(ListItemsPosition::Cursor);
        }
        assert_eq!(ids, expected);
        params.position = first.backwards_cursor.map(ListItemsPosition::Cursor);
        params.sort_direction = match direction {
            SortDirection::Asc => SortDirection::Desc,
            SortDirection::Desc => SortDirection::Asc,
        };
        let backwards = store.list_items(params).await.expect("reverse page");
        assert_eq!(item_ids(&backwards), vec![expected[0]]);
    }
    for (id, direction) in [("one", SortDirection::Desc), ("new", SortDirection::Asc)] {
        let mut params = item_params(
            thread_id,
            Some("turn"),
            /*cursor*/ None,
            /*page_size*/ 2,
            direction,
        );
        params.position = Some(ListItemsPosition::ItemAnchor {
            item_id: id.to_string(),
        });
        let page = store.list_items(params).await.expect("edge anchor");
        assert!(page.items.is_empty());
        assert_eq!((page.next_cursor, page.backwards_cursor), (None, None));
    }
}

#[tokio::test]
async fn item_anchors_require_creation_order_without_an_update_boundary() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    insert_item(
        history_db(&store).await,
        thread_id,
        "turn",
        "anchor",
        /*rollout_ordinal*/ 1,
    )
    .await;
    for (sort_key, after_updated_at_ordinal, before_updated_at_ordinal) in [
        (ItemSortKey::UpdatedAtOrdinal, None, None),
        (ItemSortKey::CreatedAtOrdinal, Some(0), None),
        (ItemSortKey::CreatedAtOrdinal, None, Some(2)),
    ] {
        let params = ListItemsParams {
            position: Some(ListItemsPosition::ItemAnchor {
                item_id: "anchor".to_string(),
            }),
            sort_key,
            after_updated_at_ordinal,
            before_updated_at_ordinal,
            ..item_params(
                thread_id,
                Some("turn"),
                /*cursor*/ None,
                /*page_size*/ 1,
                SortDirection::Asc,
            )
        };
        let error = store
            .list_items(params)
            .await
            .expect_err("invalid anchor paging mode");
        assert!(matches!(error, ThreadStoreError::InvalidRequest { message }
            if message == "item anchors require creation-order paging without an update boundary"));
    }
}

#[tokio::test]
async fn item_anchors_reject_items_outside_the_requested_scope() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let db = history_db(&store).await;
    insert_item(
        db,
        thread_id,
        "other-turn",
        "other-turn-item",
        /*rollout_ordinal*/ 2,
    )
    .await;
    insert_item(
        db,
        ThreadId::default(),
        "turn",
        "other-thread-item",
        /*rollout_ordinal*/ 2,
    )
    .await;
    for anchor in ["", "unknown", "other-turn-item", "other-thread-item"] {
        let mut params = item_params(
            thread_id,
            Some("turn"),
            /*cursor*/ None,
            /*page_size*/ 1,
            SortDirection::Asc,
        );
        params.position = Some(ListItemsPosition::ItemAnchor {
            item_id: anchor.to_string(),
        });
        let error = store.list_items(params).await.expect_err("invalid anchor");
        assert!(
            matches!(error, ThreadStoreError::InvalidRequest { message } if message == "cursor.itemId does not identify an item in the requested history scope")
        );
    }
}

#[tokio::test]
async fn timeline_interleaves_items_and_restores_page_boundary_session_state() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let db = history_db(&store).await;
    for (item_id, ordinal) in [
        ("before", 10),
        ("middle", 20),
        ("after", 30),
        ("closed", 40),
    ] {
        insert_item(db, thread_id, "turn-1", item_id, ordinal).await;
    }
    for (ordinal, item) in [
        (
            11,
            RealtimeItem {
                id: "voice-1:started".to_string(),
                realtime_session_id: "voice-1".to_string(),
                observed_at_ms: None,
                content: RealtimeItemContent::RealtimeSessionStarted,
            },
        ),
        (
            12,
            RealtimeItem {
                id: "voice-1:source:0".to_string(),
                realtime_session_id: "voice-1".to_string(),
                observed_at_ms: None,
                content: RealtimeItemContent::TranscriptSegment {
                    role: RealtimeTranscriptRole::Assistant,
                    text: "Before the artifact".to_string(),
                },
            },
        ),
        (
            21,
            RealtimeItem {
                id: "artifact".to_string(),
                realtime_session_id: "voice-1".to_string(),
                observed_at_ms: None,
                content: RealtimeItemContent::BemItemPromoted {
                    turn_id: "turn-1".to_string(),
                    item_id: "middle".to_string(),
                    presentation: BemItemPresentation::InlineMarkdown,
                },
            },
        ),
        (
            31,
            RealtimeItem {
                id: "voice-1:closed".to_string(),
                realtime_session_id: "voice-1".to_string(),
                observed_at_ms: None,
                content: RealtimeItemContent::RealtimeSessionClosed {
                    final_frame_sequence: None,
                    outcome: RealtimeSessionOutcome::Ended,
                },
            },
        ),
    ] {
        let item_json = serde_json::to_string(&item).expect("serialize realtime item");
        sqlx::query(
            r#"
INSERT INTO thread_realtime_items (
    thread_id, item_id, rollout_ordinal, created_at_ms, item_type, item_json
) VALUES (?, ?, ?, ?, json_extract(?, '$.type'), ?)
            "#,
        )
        .bind(thread_id.to_string())
        .bind(&item.id)
        .bind(ordinal)
        .bind(ordinal * 1_000)
        .bind(&item_json)
        .bind(&item_json)
        .execute(db)
        .await
        .expect("insert realtime item");
    }

    let latest = store
        .list_timeline(ListTimelineParams {
            thread_id,
            cursor: None,
            page_size: 3,
        })
        .await
        .expect("list latest timeline page");
    assert_eq!(
        latest
            .items
            .iter()
            .map(|item| match item {
                ThreadTimelineEntry::Item { position, .. }
                | ThreadTimelineEntry::Realtime { position, .. }
                | ThreadTimelineEntry::TurnStarted { position, .. }
                | ThreadTimelineEntry::TurnCompleted { position, .. } => *position,
            })
            .collect::<Vec<_>>(),
        vec![30, 31, 40]
    );
    assert_eq!(
        latest.active_realtime_session_at_page_start,
        Some("voice-1".to_string())
    );
    let older = store
        .list_timeline(ListTimelineParams {
            thread_id,
            cursor: latest.next_cursor,
            page_size: 3,
        })
        .await
        .expect("list older timeline page");
    assert_eq!(
        older
            .items
            .iter()
            .map(|item| match item {
                ThreadTimelineEntry::Item { position, .. }
                | ThreadTimelineEntry::Realtime { position, .. }
                | ThreadTimelineEntry::TurnStarted { position, .. }
                | ThreadTimelineEntry::TurnCompleted { position, .. } => *position,
            })
            .collect::<Vec<_>>(),
        vec![12, 20, 21]
    );
    assert_eq!(
        older.active_realtime_session_at_page_start,
        Some("voice-1".to_string())
    );
    let oldest = store
        .list_timeline(ListTimelineParams {
            thread_id,
            cursor: older.next_cursor,
            page_size: 3,
        })
        .await
        .expect("list oldest timeline page");
    assert_eq!(oldest.active_realtime_session_at_page_start, None);
    assert!(matches!(
        oldest.items.as_slice(),
        [
            ThreadTimelineEntry::Item { position: 10, .. },
            ThreadTimelineEntry::Realtime { position: 11, .. }
        ]
    ));

    let ordinary_items = store
        .list_items(item_params(
            thread_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*page_size*/ 10,
            SortDirection::Asc,
        ))
        .await
        .expect("existing item API excludes realtime facts");
    assert_eq!(
        item_ids(&ordinary_items),
        vec!["before", "middle", "after", "closed"]
    );
}

#[tokio::test]
async fn timeline_turn_boundaries_page_through_shared_ordinals() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let db = history_db(&store).await;
    let error = r#"{"message":"failed","codexErrorInfo":null,"additionalDetails":null}"#;
    for (turn_id, start, end, status, error_json) in [
        ("complete", 10, Some(20), "completed", None),
        ("interrupt", 20, Some(30), "interrupted", None),
        ("failed", 30, Some(40), "failed", Some(error)),
        ("running", 40, None, "inProgress", None),
    ] {
        insert_turn(
            db, thread_id, turn_id, start, status, error_json, /*first_user_item_id*/ None,
            /*final_agent_item_id*/ None,
        )
        .await;
        sqlx::query("UPDATE thread_turns SET rollout_end_ordinal = ?, started_at = ?, completed_at = ?, duration_ms = ? WHERE thread_id = ? AND turn_id = ?")
            .bind(end)
            .bind(start)
            .bind(end)
            .bind(end.map(|end| (end - start) * 1000))
            .bind(thread_id.to_string())
            .bind(turn_id)
            .execute(db)
            .await
            .expect("set turn boundary");
    }
    insert_item(
        db, thread_id, "complete", "item", /*rollout_ordinal*/ 20,
    )
    .await;

    let all = store
        .list_timeline(ListTimelineParams {
            thread_id,
            cursor: None,
            page_size: 20,
        })
        .await
        .expect("full timeline");
    let mut cursor = None;
    let mut paged = Vec::new();
    loop {
        let page = store
            .list_timeline(ListTimelineParams {
                thread_id,
                cursor,
                page_size: 1,
            })
            .await
            .expect("single-entry timeline page");
        assert_eq!(page.items.len(), 1);
        paged.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    paged.reverse();
    assert_eq!(paged, all.items);
    assert_eq!(
        all.items
            .iter()
            .map(crate::local::thread_history::realtime::entry_key)
            .collect::<Vec<_>>(),
        vec![
            (10, 0, "complete"),
            (20, 0, "interrupt"),
            (20, 1, "item"),
            (20, 3, "complete"),
            (30, 0, "failed"),
            (30, 3, "interrupt"),
            (40, 0, "running"),
            (40, 3, "failed")
        ]
    );
    let completed = all
        .items
        .into_iter()
        .filter(|entry| matches!(entry, ThreadTimelineEntry::TurnCompleted { .. }))
        .collect::<Vec<_>>();
    let expected = [
        ("complete", 10, 20, "completed", serde_json::Value::Null),
        ("interrupt", 20, 30, "interrupted", serde_json::Value::Null),
        (
            "failed",
            30,
            40,
            "failed",
            serde_json::from_str(error).expect("error"),
        ),
    ]
    .into_iter()
    .map(|(id, start, end, status, error)| {
        serde_json::from_value(
            serde_json::json!({"type":"turnCompleted", "position":end, "turnId":id,
                "status":status, "error":error, "startedAt":start, "completedAt":end,
                "durationMs":10000}),
        )
        .expect("expected boundary")
    })
    .collect::<Vec<ThreadTimelineEntry>>();
    assert_eq!(completed, expected);
}

#[tokio::test]
async fn timeline_page_state_excludes_realtime_events_after_fork_cutoff() {
    let (home, store, child_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let source_id = ThreadId::default();
    let source_path = rollout_path(home.path(), source_id);
    write_rollout_with_end(
        source_path.as_path(),
        source_id,
        /*history_base*/ None,
        /*next_ordinal*/ 5,
    );
    write_rollout_with_end(
        rollout_path(home.path(), child_id).as_path(),
        child_id,
        Some(history_position(
            source_path.as_path(),
            source_id,
            /*end_ordinal_exclusive*/ 3,
        )),
        /*next_ordinal*/ 2,
    );

    let db = history_db(&store).await;
    insert_turn(
        db,
        source_id,
        "source-turn",
        /*rollout_ordinal*/ 1,
        "completed",
        /*error_json*/ None,
        /*first_user_item_id*/ None,
        /*final_agent_item_id*/ None,
    )
    .await;
    sqlx::query("UPDATE thread_turns SET rollout_end_ordinal = 4 WHERE thread_id = ?")
        .bind(source_id.to_string())
        .execute(db)
        .await
        .expect("source turn end");
    insert_item(
        db,
        child_id,
        "child-turn",
        "child-item",
        /*rollout_ordinal*/ 4,
    )
    .await;
    for (ordinal, item) in [
        (
            1,
            RealtimeItem {
                id: "voice:started".to_string(),
                realtime_session_id: "voice".to_string(),
                observed_at_ms: None,
                content: RealtimeItemContent::RealtimeSessionStarted,
            },
        ),
        (
            3,
            RealtimeItem {
                id: "voice:closed".to_string(),
                realtime_session_id: "voice".to_string(),
                observed_at_ms: None,
                content: RealtimeItemContent::RealtimeSessionClosed {
                    final_frame_sequence: None,
                    outcome: RealtimeSessionOutcome::Ended,
                },
            },
        ),
    ] {
        let item_json = serde_json::to_string(&item).expect("serialize realtime item");
        sqlx::query(
            r#"
INSERT INTO thread_realtime_items (
    thread_id, item_id, rollout_ordinal, created_at_ms, item_type, item_json
) VALUES (?, ?, ?, ?, json_extract(?, '$.type'), ?)
            "#,
        )
        .bind(source_id.to_string())
        .bind(&item.id)
        .bind(ordinal)
        .bind(ordinal * 1_000)
        .bind(&item_json)
        .bind(&item_json)
        .execute(db)
        .await
        .expect("insert realtime boundary");
    }

    let page = store
        .list_timeline(ListTimelineParams {
            thread_id: child_id,
            cursor: None,
            page_size: 1,
        })
        .await
        .expect("list forked timeline page");

    assert_eq!(
        page.active_realtime_session_at_page_start,
        Some("voice".to_string())
    );
    let inherited = store
        .list_timeline(ListTimelineParams {
            thread_id: child_id,
            cursor: page.next_cursor,
            page_size: 10,
        })
        .await
        .expect("inherited timeline");
    assert_eq!(
        inherited
            .items
            .iter()
            .map(crate::local::thread_history::realtime::entry_key)
            .collect::<Vec<_>>(),
        vec![(1, 0, "source-turn"), (1, 2, "voice:started")]
    );
}

#[tokio::test]
async fn list_items_filters_exclusive_update_ordinals_across_pages_and_turns() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let db = history_db(&store).await;
    for (turn_id, item_id, ordinal) in [
        ("turn-1", "item-1", 1),
        ("turn-2", "item-2", 2),
        ("turn-2", "item-3", 3),
    ] {
        insert_item(db, thread_id, turn_id, item_id, ordinal).await;
    }
    sqlx::query(
        "UPDATE thread_items SET updated_at_ordinal = 4 WHERE thread_id = ? AND item_id = 'item-1'",
    )
    .bind(thread_id.to_string())
    .execute(db)
    .await
    .expect("advance first item update ordinal");

    let item_1 = StoredThreadItem {
        updated_at_ordinal: 4,
        ..expected_item("turn-1", "item-1", /*rollout_ordinal*/ 1)
    };
    let item_2 = expected_item("turn-2", "item-2", /*rollout_ordinal*/ 2);
    let item_3 = expected_item("turn-2", "item-3", /*rollout_ordinal*/ 3);
    let creation_page = store
        .list_items(item_params(
            thread_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Asc,
        ))
        .await
        .expect("creation-ordered item page");
    assert_eq!(creation_page.items, vec![item_1.clone(), item_2.clone()]);
    for (sort_direction, expected) in [
        (SortDirection::Asc, vec![item_1.clone(), item_3.clone()]),
        (SortDirection::Desc, vec![item_3.clone(), item_1.clone()]),
    ] {
        let page = store
            .list_items(ListItemsParams {
                after_updated_at_ordinal: Some(2),
                ..item_params(
                    thread_id,
                    /*turn_id*/ None,
                    /*cursor*/ None,
                    /*page_size*/ 2,
                    sort_direction,
                )
            })
            .await
            .expect("creation-ordered filtered item page");
        assert_eq!(page.items, expected);
    }
    for (sort_direction, expected) in [
        (SortDirection::Asc, vec![item_2.clone(), item_3.clone()]),
        (SortDirection::Desc, vec![item_3.clone(), item_2.clone()]),
    ] {
        let page = store
            .list_items(ListItemsParams {
                before_updated_at_ordinal: Some(4),
                ..item_params(
                    thread_id,
                    /*turn_id*/ None,
                    /*cursor*/ None,
                    /*page_size*/ 2,
                    sort_direction,
                )
            })
            .await
            .expect("creation-ordered before-filtered item page");
        assert_eq!(page.items, expected);
    }

    let first_page = store
        .list_items(updated_item_params(
            thread_id, /*after_updated_at_ordinal*/ 0,
        ))
        .await
        .expect("first filtered item page");
    assert_eq!(first_page.items, vec![item_2.clone(), item_3.clone()]);
    for params in [
        ListItemsParams {
            position: creation_page.next_cursor.map(ListItemsPosition::Cursor),
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 0)
        },
        item_params(
            thread_id,
            /*turn_id*/ None,
            first_page.next_cursor.clone(),
            /*page_size*/ 2,
            SortDirection::Asc,
        ),
    ] {
        let error = store
            .list_items(params)
            .await
            .expect_err("creation and update cursors should not be interchangeable");
        assert!(matches!(error, ThreadStoreError::InvalidRequest { .. }));
    }

    let second_page = store
        .list_items(ListItemsParams {
            position: first_page.next_cursor.map(ListItemsPosition::Cursor),
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 0)
        })
        .await
        .expect("second filtered item page");
    assert_eq!(second_page.items, vec![item_1.clone()]);
    assert!(second_page.next_cursor.is_none());

    let exclusive_page = store
        .list_items(ListItemsParams {
            turn_id: Some("turn-2".to_string()),
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 2)
        })
        .await
        .expect("exclusive filtered turn page");
    assert_eq!(exclusive_page.items, vec![item_3.clone()]);

    let descending_page = store
        .list_items(ListItemsParams {
            sort_direction: SortDirection::Desc,
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 0)
        })
        .await
        .expect("descending update-ordered item page");
    assert_eq!(descending_page.items, vec![item_1, item_3.clone()]);
    let descending_next_page = store
        .list_items(ListItemsParams {
            position: descending_page.next_cursor.map(ListItemsPosition::Cursor),
            sort_direction: SortDirection::Desc,
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 0)
        })
        .await
        .expect("next descending update-ordered item page");
    assert_eq!(descending_next_page.items, vec![item_2.clone()]);

    let before_descending_page = store
        .list_items(ListItemsParams {
            after_updated_at_ordinal: None,
            before_updated_at_ordinal: Some(4),
            page_size: 1,
            sort_direction: SortDirection::Desc,
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 0)
        })
        .await
        .expect("descending before-filtered item page");
    assert_eq!(before_descending_page.items, vec![item_3.clone()]);
    let before_descending_next_page = store
        .list_items(ListItemsParams {
            after_updated_at_ordinal: None,
            before_updated_at_ordinal: Some(4),
            position: before_descending_page
                .next_cursor
                .map(ListItemsPosition::Cursor),
            page_size: 1,
            sort_direction: SortDirection::Desc,
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 0)
        })
        .await
        .expect("next descending before-filtered item page");
    assert_eq!(before_descending_next_page.items, vec![item_2]);
    assert!(before_descending_next_page.next_cursor.is_none());

    let error = store
        .list_items(ListItemsParams {
            before_updated_at_ordinal: Some(4),
            ..updated_item_params(thread_id, /*after_updated_at_ordinal*/ 0)
        })
        .await
        .expect_err("after and before update ordinals should be mutually exclusive");
    assert!(matches!(error, ThreadStoreError::InvalidRequest { .. }));

    let error = store
        .list_items(ListItemsParams {
            sort_key: ItemSortKey::UpdatedAtOrdinal,
            ..item_params(
                thread_id,
                /*turn_id*/ None,
                /*cursor*/ None,
                /*page_size*/ 2,
                SortDirection::Asc,
            )
        })
        .await
        .expect_err("update-ordinal sorting should require a watermark");
    assert!(matches!(error, ThreadStoreError::InvalidRequest { .. }));
}

#[tokio::test]
async fn list_items_rejects_update_ordinals_outside_sqlite_integer_range() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;

    for (after_updated_at_ordinal, before_updated_at_ordinal) in
        [(Some(u64::MAX), None), (None, Some(u64::MAX))]
    {
        for sort_key in [ItemSortKey::CreatedAtOrdinal, ItemSortKey::UpdatedAtOrdinal] {
            let error = store
                .list_items(ListItemsParams {
                    sort_key,
                    after_updated_at_ordinal,
                    before_updated_at_ordinal,
                    ..item_params(
                        thread_id,
                        /*turn_id*/ None,
                        /*cursor*/ None,
                        /*page_size*/ 2,
                        SortDirection::Asc,
                    )
                })
                .await
                .expect_err("out-of-range SQLite update ordinal should fail");

            assert!(matches!(error, ThreadStoreError::InvalidRequest { .. }));
        }
    }
}

#[tokio::test]
async fn list_items_update_ordinals_use_selected_rollout_id() {
    let (home, store, thread_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let rollout_id = ThreadId::new();
    let selected_rollout_path = home.path().join(format!(
        "sessions/2026/07/16/rollout-2026-07-16T00-00-00-{thread_id}_{rollout_id}.jsonl"
    ));
    write_rollout(
        selected_rollout_path.as_path(),
        thread_id,
        /*history_base*/ None,
    );
    let state_db = store.state_db().await.expect("state runtime");
    let mut metadata = state_db
        .get_thread(thread_id)
        .await
        .expect("read metadata")
        .expect("thread metadata");
    metadata.rollout_path = selected_rollout_path;
    state_db
        .upsert_thread(&metadata)
        .await
        .expect("select replacement rollout");
    insert_item(
        history_db(&store).await,
        rollout_id,
        "turn-1",
        "item-1",
        /*rollout_ordinal*/ 1,
    )
    .await;

    let page = store
        .list_items(updated_item_params(
            thread_id, /*after_updated_at_ordinal*/ 0,
        ))
        .await
        .expect("update-ordered item page");

    assert_eq!(
        page.items,
        vec![expected_item(
            "turn-1", "item-1", /*rollout_ordinal*/ 1
        )]
    );
    let descending_page = store
        .list_items(item_params(
            thread_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*page_size*/ 1,
            SortDirection::Desc,
        ))
        .await
        .expect("creation-ordered selected rollout page");
    assert_eq!(descending_page.items, page.items);
}

#[tokio::test]
async fn list_history_keeps_legacy_threads_unsupported() {
    let (_home, store, thread_id) = store_with_mode(ThreadHistoryMode::Legacy).await;

    let error = store
        .list_turns(turn_params(
            thread_id,
            /*cursor*/ None,
            /*page_size*/ 1,
            SortDirection::Asc,
            StoredTurnItemsView::Summary,
        ))
        .await
        .expect_err("legacy turns remain unsupported");
    assert!(matches!(
        error,
        ThreadStoreError::Unsupported {
            operation: "list_turns"
        }
    ));

    let error = store
        .list_turns(turn_params(
            ThreadId::default(),
            /*cursor*/ None,
            /*page_size*/ 1,
            SortDirection::Asc,
            StoredTurnItemsView::Summary,
        ))
        .await
        .expect_err("unindexed threads remain unsupported");
    assert!(matches!(
        error,
        ThreadStoreError::Unsupported {
            operation: "list_turns"
        }
    ));
}

#[tokio::test]
async fn lineage_reads_page_across_parent_and_child_segments() {
    let (home, store, child_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let root_id = ThreadId::default();
    let root_path = rollout_path(home.path(), root_id);
    write_rollout_with_end(
        root_path.as_path(),
        root_id,
        /*history_base*/ None,
        /*next_ordinal*/ 8,
    );
    write_rollout_with_end(
        rollout_path(home.path(), child_id).as_path(),
        child_id,
        Some(history_position(
            root_path.as_path(),
            root_id,
            /*end_ordinal_exclusive*/ 6,
        )),
        /*next_ordinal*/ 3,
    );
    let db = history_db(&store).await;
    for (thread_id, turn_id, ordinal, first_user, final_agent) in [
        (root_id, "root-1", 1, Some("root-user"), Some("root-agent")),
        (root_id, "root-2", 4, None, None),
        (root_id, "excluded-root", 6, None, None),
        (child_id, "child-1", 7, None, None),
    ] {
        insert_turn(
            db,
            thread_id,
            turn_id,
            ordinal,
            "completed",
            /*error_json*/ None,
            first_user,
            final_agent,
        )
        .await;
    }
    for (thread_id, turn_id, item_id, ordinal) in [
        (root_id, "root-1", "root-user", 2),
        (root_id, "root-1", "root-agent", 3),
        (root_id, "root-2", "root-2-item", 5),
        (root_id, "excluded-root", "excluded-item", 7),
        (child_id, "child-1", "child-item", 8),
    ] {
        insert_item(db, thread_id, turn_id, item_id, ordinal).await;
    }

    let first_turns = store
        .list_turns(turn_params(
            child_id,
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Asc,
            StoredTurnItemsView::Summary,
        ))
        .await
        .expect("first lineage turns page");
    assert_eq!(turn_ids(&first_turns), vec!["root-1", "root-2"]);
    assert_eq!(
        first_turns.turns[0].items,
        vec![
            expected_item("root-1", "root-user", /*rollout_ordinal*/ 2),
            expected_item("root-1", "root-agent", /*rollout_ordinal*/ 3),
        ]
    );
    let second_turns = store
        .list_turns(turn_params(
            child_id,
            first_turns.next_cursor,
            /*page_size*/ 2,
            SortDirection::Asc,
            StoredTurnItemsView::NotLoaded,
        ))
        .await
        .expect("second lineage turns page");
    assert_eq!(turn_ids(&second_turns), vec!["child-1"]);
    let backwards_turns = store
        .list_turns(turn_params(
            child_id,
            second_turns.backwards_cursor,
            /*page_size*/ 2,
            SortDirection::Desc,
            StoredTurnItemsView::NotLoaded,
        ))
        .await
        .expect("backwards lineage turns page");
    assert_eq!(turn_ids(&backwards_turns), vec!["child-1", "root-2"]);

    let first_items = store
        .list_items(item_params(
            child_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Asc,
        ))
        .await
        .expect("first lineage items page");
    assert_eq!(item_ids(&first_items), vec!["root-user", "root-agent"]);
    let second_items = store
        .list_items(item_params(
            child_id,
            /*turn_id*/ None,
            first_items.next_cursor,
            /*page_size*/ 2,
            SortDirection::Asc,
        ))
        .await
        .expect("second lineage items page");
    assert_eq!(item_ids(&second_items), vec!["root-2-item", "child-item"]);
    let descending_items = store
        .list_items(item_params(
            child_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Desc,
        ))
        .await
        .expect("descending lineage items page");
    assert_eq!(
        item_ids(&descending_items),
        vec!["child-item", "root-2-item"]
    );
    let inherited_turn_items = store
        .list_items(item_params(
            child_id,
            Some("root-1"),
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Asc,
        ))
        .await
        .expect("inherited turn item page");
    assert_eq!(
        item_ids(&inherited_turn_items),
        vec!["root-user", "root-agent"]
    );

    let mut anchored = item_params(
        child_id,
        Some("root-1"),
        /*cursor*/ None,
        /*page_size*/ 2,
        SortDirection::Desc,
    );
    anchored.position = Some(ListItemsPosition::ItemAnchor {
        item_id: "root-agent".to_string(),
    });
    let page = store
        .list_items(anchored.clone())
        .await
        .expect("inherited anchor");
    assert_eq!(item_ids(&page), vec!["root-user"]);
    anchored.turn_id = Some("excluded-root".to_string());
    anchored.position = Some(ListItemsPosition::ItemAnchor {
        item_id: "excluded-item".to_string(),
    });
    assert!(
        matches!(store.list_items(anchored).await, Err(ThreadStoreError::InvalidRequest { message }) if message == "cursor.itemId does not identify an item in the requested history scope")
    );

    let inherited_lookup =
        item_lookup_params(child_id, "root-1", &["root-agent", "root-user", "missing"]);
    let inherited_lookup = store
        .list_items(inherited_lookup)
        .await
        .expect("lookup inherited items");
    assert_eq!(item_ids(&inherited_lookup), vec!["root-user", "root-agent"]);

    let excluded_lookup = item_lookup_params(child_id, "excluded-root", &["excluded-item"]);
    assert!(
        store
            .list_items(excluded_lookup)
            .await
            .expect("exclude source item after fork cutoff")
            .items
            .is_empty()
    );

    let mut creation_order_params =
        updated_item_params(child_id, /*after_updated_at_ordinal*/ 0);
    creation_order_params.page_size = 10;
    creation_order_params.sort_key = ItemSortKey::CreatedAtOrdinal;
    let creation_order_update_filter = store
        .list_items(creation_order_params)
        .await
        .expect("creation-ordered lineage items with update filter");
    assert_eq!(
        item_ids(&creation_order_update_filter),
        vec!["root-user", "root-agent", "root-2-item", "child-item"]
    );

    let first_updated_page = store
        .list_items(updated_item_params(
            child_id, /*after_updated_at_ordinal*/ 0,
        ))
        .await
        .expect("first update-ordered lineage page");
    assert_eq!(
        item_ids(&first_updated_page),
        vec!["root-user", "root-agent"]
    );
    let mut second_updated_params =
        updated_item_params(child_id, /*after_updated_at_ordinal*/ 0);
    second_updated_params.position = Some(ListItemsPosition::Cursor(
        first_updated_page
            .next_cursor
            .expect("first update-ordered page has a cursor"),
    ));
    let second_updated_page = store
        .list_items(second_updated_params)
        .await
        .expect("second update-ordered lineage page");
    assert_eq!(
        item_ids(&second_updated_page),
        vec!["root-2-item", "child-item"]
    );
    assert!(second_updated_page.next_cursor.is_none());

    let mut backward_updated_params =
        updated_item_params(child_id, /*after_updated_at_ordinal*/ 0);
    backward_updated_params.after_updated_at_ordinal = None;
    backward_updated_params.before_updated_at_ordinal = Some(9);
    backward_updated_params.sort_direction = SortDirection::Desc;
    let first_backward_updated_page = store
        .list_items(backward_updated_params.clone())
        .await
        .expect("first backward update-ordered lineage page");
    assert_eq!(
        item_ids(&first_backward_updated_page),
        vec!["child-item", "root-2-item"]
    );
    backward_updated_params.position = Some(ListItemsPosition::Cursor(
        first_backward_updated_page
            .next_cursor
            .expect("first backward update-ordered page has a cursor"),
    ));
    let second_backward_updated_page = store
        .list_items(backward_updated_params)
        .await
        .expect("second backward update-ordered lineage page");
    assert_eq!(
        item_ids(&second_backward_updated_page),
        vec!["root-agent", "root-user"]
    );
    assert!(second_backward_updated_page.next_cursor.is_none());

    // An older writer omitted the item type when it saved this inherited answer.
    sqlx::query("UPDATE thread_items SET item_type = '' WHERE item_id = 'root-agent'")
        .execute(db)
        .await
        .expect("set legacy item type");
    let first_occurrences = store
        .search_thread_occurrences(SearchThreadOccurrencesParams {
            thread_id: child_id,
            search_term: "item".to_string(),
            cursor: None,
            page_size: 2,
        })
        .await
        .expect("first inherited occurrence page");
    assert_eq!(
        first_occurrences
            .items
            .iter()
            .map(|item| item.item_id.as_str())
            .collect::<Vec<_>>(),
        vec!["root-agent", "root-2-item"]
    );
    let inherited_turn = store
        .list_turns(turn_params(
            child_id,
            Some(first_occurrences.items[0].turn_cursor.clone()),
            /*page_size*/ 1,
            SortDirection::Asc,
            StoredTurnItemsView::NotLoaded,
        ))
        .await
        .expect("navigate to inherited occurrence turn");
    assert_eq!(turn_ids(&inherited_turn), vec!["root-1"]);
    let child_occurrences = store
        .search_thread_occurrences(SearchThreadOccurrencesParams {
            thread_id: child_id,
            search_term: "item".to_string(),
            cursor: first_occurrences.next_cursor,
            page_size: 2,
        })
        .await
        .expect("continue inherited occurrence search");
    assert_eq!(child_occurrences.items[0].item_id, "child-item");
    assert_eq!(child_occurrences.next_cursor, None);

    let gap_cursor = serde_json::to_string(&HistoryCursor {
        requested_thread_id: child_id,
        rollout_ordinal: 6,
        include_anchor: true,
        scope: CursorScope::Turns,
    })
    .expect("serialize cursor in metadata gap");
    let error = store
        .list_turns(turn_params(
            child_id,
            Some(gap_cursor),
            /*page_size*/ 1,
            SortDirection::Asc,
            StoredTurnItemsView::NotLoaded,
        ))
        .await
        .expect_err("cursor cannot point to segment metadata");
    assert!(matches!(error, ThreadStoreError::InvalidRequest { .. }));

    let (_other_home, other_store, other_thread_id) =
        store_with_mode(ThreadHistoryMode::Paginated).await;
    let error = other_store
        .list_items(item_params(
            other_thread_id,
            /*turn_id*/ None,
            second_items.backwards_cursor,
            /*page_size*/ 2,
            SortDirection::Asc,
        ))
        .await
        .expect_err("lineage cursor belongs to requested thread");
    assert!(matches!(error, ThreadStoreError::InvalidRequest { .. }));
}

#[tokio::test]
async fn inherited_search_excludes_turns_created_after_the_fork() {
    let (home, store, child_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let source_id = ThreadId::default();
    let source_path = rollout_path(home.path(), source_id);
    write_rollout_with_end(
        source_path.as_path(),
        source_id,
        /*history_base*/ None,
        /*next_ordinal*/ 5,
    );
    write_rollout_with_end(
        rollout_path(home.path(), child_id).as_path(),
        child_id,
        Some(history_position(
            source_path.as_path(),
            source_id,
            /*end_ordinal_exclusive*/ 3,
        )),
        /*next_ordinal*/ 2,
    );
    let db = history_db(&store).await;
    insert_turn(
        db,
        source_id,
        "hidden-turn",
        /*rollout_ordinal*/ 3,
        "completed",
        /*error_json*/ None,
        /*first_user_item_id*/ Some("hidden-item"),
        /*final_agent_item_id*/ None,
    )
    .await;
    insert_item(
        db,
        source_id,
        "hidden-turn",
        "hidden-item",
        /*rollout_ordinal*/ 2,
    )
    .await;

    let occurrences = store
        .search_thread_occurrences(SearchThreadOccurrencesParams {
            thread_id: child_id,
            search_term: "hidden".to_string(),
            cursor: None,
            page_size: 1,
        })
        .await
        .expect("search inherited history");

    assert!(occurrences.items.is_empty());
    assert_eq!(occurrences.next_cursor, None);
}

#[tokio::test]
async fn lineage_reads_nested_forks() -> Result<(), Box<dyn std::error::Error>> {
    let (home, store, child_id) = store_with_mode(ThreadHistoryMode::Paginated).await;
    let root_id = ThreadId::default();
    let middle_id = ThreadId::default();
    let root_path = rollout_path(home.path(), root_id);
    write_rollout_with_end(
        root_path.as_path(),
        root_id,
        /*history_base*/ None,
        /*next_ordinal*/ 5,
    );
    let middle_path = rollout_path(home.path(), middle_id);
    write_rollout_with_end(
        middle_path.as_path(),
        middle_id,
        Some(history_position(
            root_path.as_path(),
            root_id,
            /*end_ordinal_exclusive*/ 4,
        )),
        /*next_ordinal*/ 3,
    );
    write_rollout_with_end(
        rollout_path(home.path(), child_id).as_path(),
        child_id,
        Some(history_position(
            middle_path.as_path(),
            middle_id,
            /*end_ordinal_exclusive*/ 7,
        )),
        /*next_ordinal*/ 2,
    );
    let db = history_db(&store).await;
    for (thread_id, turn_id, ordinal, status, first_user_item_id) in [
        (root_id, "root", 1, "completed", None),
        (root_id, "shared", 2, "completed", Some("before-fork")),
        (root_id, "child", 4, "completed", None),
        (middle_id, "child", 3, "completed", None),
        (middle_id, "shared", 5, "interrupted", None),
        (middle_id, "middle", 6, "completed", None),
        (child_id, "child", 8, "completed", None),
    ] {
        insert_turn(
            db,
            thread_id,
            turn_id,
            ordinal,
            status,
            /*error_json*/ None,
            first_user_item_id,
            /*final_agent_item_id*/ None,
        )
        .await;
    }
    sqlx::query("UPDATE thread_turns SET root_turn_id = 'causal-root' WHERE thread_id = ? AND turn_id = 'shared'")
        .bind(middle_id.to_string())
        .execute(db)
        .await?;
    insert_item(
        db,
        root_id,
        "shared",
        "before-fork",
        /*rollout_ordinal*/ 3,
    )
    .await;
    insert_item(
        db,
        root_id,
        "shared",
        "after-fork",
        /*rollout_ordinal*/ 4,
    )
    .await;

    let image = "data:image/png;base64,c2NyZWVuc2hvdA==";
    let reference = crate::local::test_support::store_image(
        home.path(),
        RolloutImageOwner::new(root_id.into(), root_id),
        image,
    )
    .await;
    sqlx::query(
        "UPDATE thread_items SET item_json = json_insert(item_json, '$.content[#]', json_object('type', 'image', 'url', ?)) WHERE thread_id = ? AND item_id = 'before-fork'",
    )
    .bind(reference.as_ref())
    .bind(root_id.to_string())
    .execute(db)
    .await?;

    let before_fork = |attachment| {
        let mut item = expected_item("shared", "before-fork", /*rollout_ordinal*/ 3);
        let ThreadItemPayload::UserMessage { content, .. } = &mut item.payload else {
            unreachable!();
        };
        content.push(attachment);
        item
    };
    let with_image = before_fork(UserInput::Image {
        image: ImageReference::Inline {
            url: Arc::from(image),
        },
        detail: None,
    });

    let first_descending_page = store
        .list_turns(turn_params(
            child_id,
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Desc,
            StoredTurnItemsView::NotLoaded,
        ))
        .await?;
    assert_eq!(turn_ids(&first_descending_page), vec!["child", "middle"]);
    assert_eq!(first_descending_page.turns[0].root_turn_id, None);
    let second_descending_page = store
        .list_turns(turn_params(
            child_id,
            first_descending_page.next_cursor,
            /*page_size*/ 2,
            SortDirection::Desc,
            StoredTurnItemsView::Summary,
        ))
        .await?;
    assert_eq!(turn_ids(&second_descending_page), vec!["shared", "root"]);
    assert_eq!(
        second_descending_page.turns[0].root_turn_id.as_deref(),
        Some("causal-root")
    );
    assert_eq!(
        second_descending_page.turns[0].status,
        StoredTurnStatus::Interrupted
    );
    assert_eq!(
        second_descending_page.turns[0].items,
        std::slice::from_ref(&with_image)
    );
    let inherited = store
        .list_items(item_params(
            child_id,
            Some("shared"),
            /*cursor*/ None,
            /*page_size*/ 10,
            SortDirection::Asc,
        ))
        .await?;
    assert_eq!(inherited.items, [with_image]);

    let image_db = store
        .config
        .sqlite
        .open_read_write_pool(&codex_rollout::image_db_path(home.path()))
        .await?;
    sqlx::query("DELETE FROM image_owners")
        .execute(&image_db)
        .await?;
    let missing = before_fork(UserInput::Text {
        text: String::from(UNAVAILABLE_IMAGE_TEXT),
        text_elements: Vec::new(),
    });
    let timeline = store
        .list_timeline(ListTimelineParams {
            thread_id: child_id,
            cursor: None,
            page_size: 20,
        })
        .await?;
    assert!(timeline.items.contains(&ThreadTimelineEntry::Item {
        position: 3,
        turn_id: "shared".to_string(),
        item: Box::new(ThreadItem::untimed(missing.payload)),
    }));

    let ascending_page = store
        .list_turns(turn_params(
            child_id,
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Asc,
            StoredTurnItemsView::Summary,
        ))
        .await?;
    assert_eq!(turn_ids(&ascending_page), vec!["root", "shared"]);

    let mut held_connections = Vec::new();
    for _ in 0..4 {
        held_connections.push(db.acquire().await?);
    }
    let occurrences = tokio::time::timeout(
        Duration::from_secs(5),
        store.search_thread_occurrences(SearchThreadOccurrencesParams {
            thread_id: child_id,
            search_term: "o".to_string(),
            cursor: None,
            page_size: 1,
        }),
    )
    .await
    .expect("inherited search releases its row connection")?;
    assert_eq!(occurrences.items[0].item_id, "before-fork");
    assert!(occurrences.next_cursor.is_some());

    let occurrence_turn = store
        .list_turns(turn_params(
            child_id,
            Some(occurrences.items[0].turn_cursor.clone()),
            /*page_size*/ 1,
            SortDirection::Asc,
            StoredTurnItemsView::NotLoaded,
        ))
        .await?;
    assert_eq!(turn_ids(&occurrence_turn), vec!["shared"]);
    assert_eq!(
        occurrence_turn.turns[0].root_turn_id.as_deref(),
        Some("causal-root")
    );

    // Cursor-only reads need no access to the ancestor's images.
    sqlx::query("DROP TABLE image_owners")
        .execute(&image_db)
        .await?;
    let head = store.read_history_head(child_id).await?;
    assert_eq!(head.items_backwards_cursor, inherited.backwards_cursor);
    Ok(())
}

async fn store_with_mode(history_mode: ThreadHistoryMode) -> (TempDir, LocalThreadStore, ThreadId) {
    let home = TempDir::new().expect("temp dir");
    let config = test_config(home.path());
    let thread_id = ThreadId::default();
    let rollout_path = rollout_path(home.path(), thread_id);
    if history_mode == ThreadHistoryMode::Paginated {
        write_rollout(
            rollout_path.as_path(),
            thread_id,
            /*history_base*/ None,
        );
    }
    let runtime = codex_state::StateRuntime::init(
        config.sqlite.clone(),
        config.default_model_provider_id.clone(),
    )
    .await
    .expect("state runtime");
    let builder = codex_state::ThreadMetadataBuilder::new(
        thread_id,
        rollout_path,
        Utc::now(),
        SessionSource::Cli,
    )
    .with_history_mode(history_mode);
    runtime
        .upsert_thread(&builder.build(config.default_model_provider_id.as_str()))
        .await
        .expect("seed thread metadata");
    let store = LocalThreadStore::new(config, Some(runtime));
    (home, store, thread_id)
}

fn write_rollout(
    path: &std::path::Path,
    thread_id: ThreadId,
    history_base: Option<HistoryPosition>,
) {
    write_rollout_with_end(path, thread_id, history_base, /*next_ordinal*/ 1);
}

fn write_rollout_with_end(
    path: &std::path::Path,
    thread_id: ThreadId,
    history_base: Option<HistoryPosition>,
    next_ordinal: u64,
) {
    fs::create_dir_all(path.parent().expect("rollout parent")).expect("create rollout parent");
    let initial_ordinal = history_base.map_or(0, |base| base.end_ordinal_exclusive);
    let mut lines = vec![RolloutLine {
        timestamp: "2026-07-16T00:00:00.000Z".to_string(),
        ordinal: Some(initial_ordinal),
        item: RolloutItem::SessionMeta(Box::new(SessionMetaLine {
            meta: SessionMeta {
                session_id: thread_id.into(),
                id: thread_id,
                history_mode: ThreadHistoryMode::Paginated,
                history_base,
                ..SessionMeta::default()
            },
            git: None,
        })),
    }];
    for offset in 1..next_ordinal {
        let ordinal = initial_ordinal
            .checked_add(offset)
            .expect("fixture ordinal");
        lines.push(RolloutLine {
            timestamp: "2026-07-16T00:00:00.000Z".to_string(),
            ordinal: Some(ordinal),
            item: RolloutItem::EventMsg(EventMsg::ShutdownComplete),
        });
    }
    fs::write(
        path,
        format!(
            "{}\n",
            lines
                .iter()
                .map(|line| serde_json::to_string(line).expect("serialize rollout"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    )
    .expect("write rollout");
}

fn rollout_path(home: &std::path::Path, thread_id: ThreadId) -> std::path::PathBuf {
    home.join(format!(
        "sessions/2026/07/16/rollout-2026-07-16T00-00-00-{thread_id}.jsonl"
    ))
}

fn history_position(
    path: &std::path::Path,
    thread_id: ThreadId,
    end_ordinal_exclusive: u64,
) -> HistoryPosition {
    HistoryPosition {
        thread_id,
        end_ordinal_exclusive,
        end_byte_offset: rollout_end_byte_offset(path, end_ordinal_exclusive),
    }
}

fn rollout_end_byte_offset(path: &std::path::Path, end_ordinal_exclusive: u64) -> u64 {
    let bytes = fs::read(path).expect("read rollout");
    let end_byte_offset = bytes
        .split_inclusive(|byte| *byte == b'\n')
        .take_while(|line| {
            codex_rollout::parse_rollout_line_bytes(line)
                .expect("parse rollout fixture")
                .ordinal
                .expect("paginated rollout ordinal")
                < end_ordinal_exclusive
        })
        .map(<[u8]>::len)
        .sum::<usize>();
    u64::try_from(end_byte_offset).expect("rollout byte offset fits u64")
}

async fn history_db(store: &LocalThreadStore) -> &sqlx::SqlitePool {
    store
        .thread_history_db()
        .await
        .expect("open history fixture database")
}

#[allow(clippy::too_many_arguments)]
async fn insert_turn(
    db: &sqlx::SqlitePool,
    thread_id: ThreadId,
    turn_id: &str,
    rollout_ordinal: i64,
    status: &str,
    error_json: Option<&str>,
    first_user_item_id: Option<&str>,
    final_agent_item_id: Option<&str>,
) {
    sqlx::query(
        r#"
INSERT INTO thread_turns (
    thread_id,
    turn_id,
    rollout_ordinal,
    status,
    error_json,
    first_user_item_id,
    final_agent_item_id
) VALUES (?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(thread_id.to_string())
    .bind(turn_id)
    .bind(rollout_ordinal)
    .bind(status)
    .bind(error_json)
    .bind(first_user_item_id)
    .bind(final_agent_item_id)
    .execute(db)
    .await
    .expect("insert turn fixture");
}

async fn insert_item(
    db: &sqlx::SqlitePool,
    thread_id: ThreadId,
    turn_id: &str,
    item_id: &str,
    rollout_ordinal: i64,
) {
    let (item_type, item_json) = fixture_item(item_id);
    sqlx::query(
        "INSERT INTO thread_items (thread_id, turn_id, item_id, rollout_ordinal, updated_at_ordinal, created_at_ms, item_type, item_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(thread_id.to_string())
    .bind(turn_id)
    .bind(item_id)
    .bind(rollout_ordinal)
    .bind(rollout_ordinal)
    .bind(rollout_ordinal * 1_000)
    .bind(item_type)
    .bind(item_json)
    .execute(db)
    .await
    .expect("insert item fixture");
}

fn turn_params(
    thread_id: ThreadId,
    cursor: Option<String>,
    page_size: usize,
    sort_direction: SortDirection,
    items_view: StoredTurnItemsView,
) -> ListTurnsParams {
    ListTurnsParams {
        thread_id,
        include_archived: false,
        cursor,
        page_size,
        sort_direction,
        items_view,
    }
}

fn item_params(
    thread_id: ThreadId,
    turn_id: Option<&str>,
    cursor: Option<String>,
    page_size: usize,
    sort_direction: SortDirection,
) -> ListItemsParams {
    ListItemsParams {
        item_ids: None,
        thread_id,
        turn_id: turn_id.map(str::to_owned),
        include_archived: false,
        position: cursor.map(ListItemsPosition::Cursor),
        page_size,
        sort_direction,
        sort_key: ItemSortKey::CreatedAtOrdinal,
        after_updated_at_ordinal: None,
        before_updated_at_ordinal: None,
    }
}

fn updated_item_params(thread_id: ThreadId, after_updated_at_ordinal: u64) -> ListItemsParams {
    ListItemsParams {
        sort_key: ItemSortKey::UpdatedAtOrdinal,
        after_updated_at_ordinal: Some(after_updated_at_ordinal),
        ..item_params(
            thread_id,
            /*turn_id*/ None,
            /*cursor*/ None,
            /*page_size*/ 2,
            SortDirection::Asc,
        )
    }
}

fn item_lookup_params(thread_id: ThreadId, turn_id: &str, item_ids: &[&str]) -> ListItemsParams {
    ListItemsParams {
        item_ids: Some(item_ids.iter().map(ToString::to_string).collect()),
        ..item_params(
            thread_id,
            Some(turn_id),
            /*cursor*/ None,
            item_ids.len(),
            SortDirection::Asc,
        )
    }
}

fn expected_item(turn_id: &str, item_id: &str, rollout_ordinal: u64) -> StoredThreadItem {
    StoredThreadItem {
        turn_id: turn_id.to_string(),
        item_id: item_id.to_string(),
        updated_at_ordinal: rollout_ordinal,
        created_at_ms: i64::try_from(rollout_ordinal).expect("fixture ordinal fits i64") * 1_000,
        started_at_ms: None,
        completed_at_ms: None,
        payload: serde_json::from_str(&fixture_item(item_id).1).expect("parse fixture item"),
    }
}

fn fixture_item(item_id: &str) -> (&'static str, String) {
    if item_id.contains("agent") {
        (
            "agentMessage",
            format!(r#"{{"type":"agentMessage","id":"{item_id}","text":"{item_id} item"}}"#),
        )
    } else {
        (
            "userMessage",
            format!(
                r#"{{"type":"userMessage","id":"{item_id}","content":[{{"type":"text","text":"{item_id}"}}]}}"#
            ),
        )
    }
}

fn turn_ids(page: &TurnPage) -> Vec<&str> {
    page.turns
        .iter()
        .map(|turn| turn.turn_id.as_str())
        .collect()
}

fn item_ids(page: &ItemPage) -> Vec<&str> {
    page.items
        .iter()
        .map(|item| item.item_id.as_str())
        .collect()
}
