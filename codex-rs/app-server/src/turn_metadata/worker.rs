//! Decodes, extracts, and serializes a batch of item facts off the async runtime.

use anyhow::Result;
use codex_app_server_protocol::ThreadItemPayload;
use codex_thread_store::TurnItem;

use super::Contribution;
use crate::turn_metadata_extractors::extract;

pub(super) async fn extract_item_metadata(items: Vec<TurnItem>) -> Result<Vec<Contribution>> {
    tokio::task::spawn_blocking(move || {
        items
            .into_iter()
            .map(|item| {
                let payload = serde_json::from_str::<ThreadItemPayload>(&item.json).ok();
                let item_id = payload
                    .as_ref()
                    .map(|p| p.id().to_owned())
                    .unwrap_or_default();
                // The cache stores the item ID on every fact. Bound the
                // repeated ID size without capping the number of facts.
                let records = payload
                    .and_then(|p| extract(p, item.in_summary))
                    .filter(|facts| facts.len() <= 1 || item_id.len() <= 256);
                Ok(Contribution {
                    ordinal: item.ordinal,
                    item_id: Some(item_id),
                    records: serde_json::to_string(&records)?,
                })
            })
            .collect()
    })
    .await?
}
