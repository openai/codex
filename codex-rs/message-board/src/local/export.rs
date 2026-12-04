//! Collect full contents of a live local board for a host-initiated export.
//! Reads release the SQLite connection between batches and can overlap writes.

use super::LocalAgentMessageBoard;
use super::StoredPost;
use super::storage_error;
use crate::PageRequest;
use codex_protocol::ThreadId;
use codex_protocol::error::Result;
use std::collections::BTreeMap;

/// A channel and its complete posts in newest-first order.
#[derive(Debug, PartialEq, Eq)]
pub struct ExportedChannel {
    pub name: String,
    pub description: Option<String>,
    pub posts: Vec<StoredPost>,
}

impl LocalAgentMessageBoard {
    /// Collect this board in memory, including empty channels, in channel name order.
    /// The first read selects channel names and descriptions. Subsequent reads may
    /// include newer posts in those channels.
    pub async fn export(&self, caller: ThreadId) -> Result<Vec<ExportedChannel>> {
        self.host.agent_path(caller).await?;
        let board = self.identity.to_string();
        let rows = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT name, description FROM channels WHERE board = ?",
        )
        .bind(&board)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(storage_error)?;
        let mut channels = BTreeMap::new();
        for (name, description) in rows {
            channels.insert(
                name.clone(),
                ExportedChannel {
                    name,
                    description,
                    posts: Vec::new(),
                },
            );
        }

        let page_size = PageRequest::default().limit.get();
        let mut before = (i64::MAX, i64::MAX);
        loop {
            // Separate the two ranges so SQLite seeks by seq when timestamps tie.
            let rows = sqlx::query_as::<_, (i64, i64, String)>(
                "SELECT timestamp, seq, payload FROM posts
                 WHERE board = ?1 AND timestamp = ?2 AND seq < ?3
                 UNION ALL
                 SELECT timestamp, seq, payload FROM posts
                 WHERE board = ?1 AND timestamp < ?2
                 ORDER BY timestamp DESC, seq DESC LIMIT ?4",
            )
            .bind(&board)
            .bind(before.0)
            .bind(before.1)
            .bind(i64::from(page_size))
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(storage_error)?;
            let last_page = rows.len() < page_size as usize;
            for (timestamp, seq, payload) in rows {
                before = (timestamp, seq);
                let post: StoredPost = serde_json::from_str(&payload).map_err(storage_error)?;
                if let Some(channel) = channels.get_mut(&post.metadata.channel_name) {
                    channel.posts.push(post);
                }
            }
            if last_page {
                break;
            }
        }

        Ok(channels.into_values().collect())
    }
}
