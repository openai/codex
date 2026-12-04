//! Render the reported actor's shared board as Guardian evidence for feedback.

use crate::ActorReviewer;
use crate::host::RootWorker;
use codex_core::ThreadManager;
use codex_message_board::AgentMessageBoard;
use codex_message_board::ExportedChannel;
use codex_protocol::ThreadId;
use serde::Serialize;
use serde::Serializer;
use serde_json::Value;
use uuid::Uuid;

/// Collect the reported thread's shared Guardian board for user-requested feedback.
/// The caller must obtain consent to include session history before collecting it.
pub async fn feedback_board(manager: &ThreadManager, thread_id: ThreadId) -> Option<Vec<u8>> {
    let thread = manager.get_thread(thread_id).await.ok()?;
    let extensions = thread.thread_extension_data();
    let worker = match extensions.get::<RootWorker>() {
        Some(worker) => worker,
        None => {
            extensions
                .get::<ActorReviewer>()?
                .shared_worker_for_feedback()
                .await?
        }
    };
    render_board(&worker)
        .await
        .inspect_err(|_| {
            tracing::warn!(root_thread_id = %worker.reader.identity(), "failed to collect Guardian board for feedback");
        })
        .ok()
}

#[derive(Serialize)]
#[serde(tag = "type", rename = "board")]
struct Board {
    root_thread_id: ThreadId,
    shadow: bool,
    channels: Vec<Channel>,
}

#[derive(Serialize)]
struct Channel {
    name: String,
    description: Option<String>,
    posts: Vec<Post>,
}

#[derive(Serialize)]
struct Post {
    message_id: Uuid,
    created_at: String,
    #[serde(serialize_with = "serialize_evidence")]
    evidence: String,
}

// Pretty-print the stored JSON while keeping at most one parsed original in memory.
fn serialize_evidence<S: Serializer>(text: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serde_json::from_str::<Value>(text)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

impl From<ExportedChannel> for Channel {
    fn from(channel: ExportedChannel) -> Self {
        Self {
            name: channel.name,
            description: channel.description,
            posts: channel
                .posts
                .into_iter()
                .map(|post| Post {
                    message_id: post.metadata.message_id,
                    created_at: post.metadata.created_at.to_rfc3339(),
                    evidence: post.text,
                })
                .collect(),
        }
    }
}

async fn render_board(worker: &RootWorker) -> anyhow::Result<Vec<u8>> {
    let root_thread_id = worker.reader.identity().into();
    let shadow = worker.shadow;
    let channels = worker.reader.export(root_thread_id).await?;
    let json = tokio::task::spawn_blocking(move || {
        serde_json::to_vec_pretty(&Board {
            root_thread_id,
            shadow,
            channels: channels.into_iter().map(Channel::from).collect(),
        })
    })
    .await??;
    Ok(json)
}
