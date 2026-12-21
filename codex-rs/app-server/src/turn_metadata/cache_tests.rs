#![cfg(test)]

use super::super::CACHE_FILE;
use super::*;
use codex_app_server_protocol::ThreadHistoryChangeSet;
use codex_app_server_protocol::ThreadHistoryItemChange;
use codex_app_server_protocol::ThreadItem;
use codex_state::SqlitePoolWriteExt;
use codex_thread_store::LocalThreadStoreConfig;
use codex_thread_store::StoredTurn;
use codex_thread_store::StoredTurnItemsView;
use codex_thread_store::StoredTurnStatus;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;
use serde_json::json;

#[tokio::test]
async fn only_continuous_successful_writes_can_publish() -> Result<()> {
    let home = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(home.path().abs());
    let local = LocalThreadStore::new(
        LocalThreadStoreConfig {
            codex_home: home.path().into(),
            sqlite: sqlite.clone(),
            default_model_provider_id: "test".into(),
        },
        /*state_db*/ None,
    );
    let cache = TurnCache::new(sqlite);
    let [gap, failed, good] = std::array::from_fn(|_| ThreadId::default());
    let turn = || ActiveTurn {
        id: "turn".into(),
        ..Default::default()
    };
    let mut active = HashMap::from([(gap, turn()), (failed, turn()), (good, turn())]);
    let search: ThreadItemPayload = serde_json::from_value(json!({
        "type":"webSearch","id":"search","query":"one",
        "action":{"type":"search","queries":["one"]}
    }))?;
    let change = |payload| ThreadHistoryChangeSet {
        changed_items: vec![ThreadHistoryItemChange {
            turn_id: "turn".into(),
            item: ThreadItem::untimed(payload),
        }],
        ..Default::default()
    };
    let update = |rollout, range| TurnChange::Updated {
        rollout,
        range,
        changes: vec![(1, change(search.clone()))],
    };
    cache.apply(&local, &mut active, update(gap, 1..2)).await;
    cache.apply(&local, &mut active, update(failed, 0..1)).await;
    // Reusing the same ordinal violates the facts primary key on the second write.
    cache.apply(&local, &mut active, update(failed, 1..2)).await;
    cache.apply(&local, &mut active, update(good, 0..1)).await;
    assert_eq!(active.keys().copied().collect::<Vec<_>>(), [good]);

    let staged = &active[&good];
    cache
        .save(good, staged, Vec::new(), Some((3, None)))
        .await?;
    let next = ActiveTurn {
        id: "next".into(),
        ..Default::default()
    };
    cache
        .save(failed, &next, Vec::new(), Some((5, None)))
        .await?;
    // Both rollouts staged the same turn ID. A delayed completion must fail
    // whether that turn was already published or its prefix was discarded.
    for rollout in [good, failed] {
        let late = cache
            .save(rollout, staged, Vec::new(), Some((6, None)))
            .await;
        assert!(late.is_err());
    }
    let db = cache.writer().await?;
    let saved: Vec<(String, i64, Option<i64>)> = sqlx::query_as(
        "SELECT t.rollout,t.position,f.ordinal FROM turns t
         LEFT JOIN facts f ON f.turn=t.id ORDER BY t.position",
    )
    .fetch_all(db)
    .await?;
    assert_eq!(
        saved,
        [
            (good.to_string(), 3, Some(1)),
            (failed.to_string(), 5, None)
        ]
    );
    cache.delete(good).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM facts")
            .fetch_one(db)
            .await?,
        0
    );

    // A patch after the final snapshot must invalidate it.
    let patch = serde_json::from_value(json!({
        "type":"fileChange","id":"patch","status":"completed",
        "changes":[{"path":"/repo/file","kind":{"type":"add"},"diff":""}]
    }))?;
    active.insert(good, turn());
    cache
        .apply(
            &local,
            &mut active,
            TurnChange::FileEdits {
                rollout: good,
                turn_id: "turn".into(),
                edits: Vec::new(),
            },
        )
        .await;
    cache
        .apply(
            &local,
            &mut active,
            TurnChange::Updated {
                rollout: good,
                range: 0..1,
                changes: vec![(1, change(patch))],
            },
        )
        .await;
    assert!(
        cache
            .save(good, &active[&good], Vec::new(), Some((2, None)))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn reader_recovers_after_cache_creation_and_stays_available_during_writes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cache = TurnCache::new(SqliteConfig::new_for_testing(dir.path().abs()));
    let turns = [StoredTurn {
        metadata_source: Some((ThreadId::default(), 1)),
        cursor: None,
        turn_id: "turn".into(),
        client_turn_id: None,
        root_turn_id: None,
        items: vec![],
        items_view: StoredTurnItemsView::Summary,
        status: StoredTurnStatus::Completed,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    }];
    assert!(cache.open_reader(&turns).await.is_none());
    assert!(!dir.path().join(CACHE_FILE).exists());

    let tx = cache.writer().await?.begin_immediate().await?;
    let reader = cache.open_reader(&turns).await.expect("read during write");
    assert!(cache.open_reader(&turns).await.is_none());
    drop(reader);
    assert!(cache.open_reader(&turns).await.is_some());
    tx.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn image_facts_keep_public_attachment_coordinates_without_pixels() -> Result<()> {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+j7n8AAAAASUVORK5CYII=";
    let inputs = [
        json!({"type":"userMessage","id":"steer","clientId":"upload","content":[
            {"type":"text","text":"Compare"},
            {"type":"image","fileId":"first"},
            {"type":"image","url":format!("data:image/png;base64,{png}"),"detail":"high"}
        ]}),
        json!({"type":"imageGeneration","id":"generated","status":"completed","result":png}),
        json!({"type":"userMessage","id":"long-client-id","clientId":"x".repeat(257),"content":[
            {"type":"image","url":format!("data:image/png;base64,{png}")},
            {"type":"image","url":format!("data:image/png;base64,{png}")}
        ]}),
    ];
    let items = inputs
        .into_iter()
        .map(|value| {
            Ok(TurnItem {
                ordinal: 1,
                in_summary: false,
                payload: serde_json::from_value(value)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let facts = extract_item_metadata(items, "turn").await?;
    let legacy: Vec<serde_json::Value> = serde_json::from_str(&facts[2].records)?;
    assert_eq!(legacy.len(), 2);
    assert!(
        legacy
            .iter()
            .all(|r| r["type"] == "steerInlineImage" && r["imageRef"].is_null())
    );
    for (fact, index, key) in [(&facts[0], 2, Some("upload:1")), (&facts[1], 0, None)] {
        assert!(!fact.records.contains(png));
        let records: serde_json::Value = serde_json::from_str(&fact.records)?;
        assert_eq!(
            records[index]["imageRef"],
            json!({
                "turnId":"turn","itemId":fact.item_id,"index":index,
                "width":1,"height":1,"sourceKey":key
            })
        );
    }
    Ok(())
}
