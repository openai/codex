#![cfg(test)]

use super::*;
use codex_thread_store::TurnItem;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;
use serde_json::json;

#[tokio::test]
async fn resumed_worker_replaces_search_facts_and_rejects_a_stale_batch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let sqlite = SqliteConfig::new_for_testing(dir.path().abs());
    let cache = TurnCache::new(sqlite.clone());
    let rollout = ThreadId::default();
    let search = |position, queries: &[&str]| TurnItemBatch {
        items: vec![TurnItem {
            ordinal: 1,
            json: json!({
                "type": "webSearch", "id": "item", "query": queries[0],
                "action": {"type": "search", "queries": queries}
            })
            .to_string(),
            in_summary: false,
        }],
        final_agent_ordinal: None,
        position,
    };
    let first = cache.writer().await?;
    let original = search(/*position*/ 1, &["one", "two"]);
    first
        .extract_batch(rollout, "turn", /*expected*/ None, original)
        .await?;
    let restarted = TurnCache::new(sqlite);
    let second = restarted.writer().await?;
    let after = second.position(rollout, "turn").await?;
    assert_eq!(after, Some(1));

    second
        .extract_batch(rollout, "turn", after, search(/*position*/ 2, &["updated"]))
        .await?;
    assert_eq!(
        first
            .extract_batch(rollout, "turn", after, search(/*position*/ 2, &["stale"]))
            .await?,
        None
    );
    let queries: Vec<String> =
        sqlx::query_scalar("SELECT json_extract(CAST(payload AS TEXT),'$.queries[0]') FROM facts")
            .fetch_all(&first.0)
            .await?;
    assert_eq!(queries, ["updated"]);
    second.delete(rollout).await?;
    assert_eq!(first.position(rollout, "turn").await?, None);
    Ok(())
}
