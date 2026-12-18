//! Create a Cloud fork without changing the foreground attachment.

use prost::Message;

use crate::Client;
use crate::Error;
use crate::MutationError;
use crate::activation_wire::Thread;

pub(super) const FORK_SOURCE: i32 = 2;

#[derive(Message)]
struct ForkRequest {
    #[prost(string, tag = "1")]
    thread_id: String,
    #[prost(string, optional, tag = "2")]
    last_turn_id: Option<String>,
    #[prost(message, required, tag = "6")]
    config: ForkConfig,
}

#[derive(Message)]
struct ForkConfig {
    #[prost(message, required, tag = "21")]
    features: ThreadFeatures,
}

#[derive(Message)]
struct ThreadFeatures {
    #[prost(btree_map = "string, bool", tag = "1")]
    flags: std::collections::BTreeMap<String, bool>,
}

#[derive(Message)]
struct ForkResponse {
    #[prost(message, optional, tag = "2")]
    thread: Option<Thread>,
}

impl Client {
    /// Cloud inherits the source configuration and chooses the new environment.
    pub async fn fork_thread(
        &self,
        thread_id: &str,
        last_turn_id: Option<String>,
    ) -> Result<String, MutationError> {
        if thread_id.trim().is_empty()
            || last_turn_id.as_ref().is_some_and(|id| id.trim().is_empty())
        {
            return Err(MutationError::InvalidRequest);
        }
        let payload = self
            .mutate(
                ForkRequest {
                    thread_id: thread_id.to_owned(),
                    last_turn_id,
                    // Like prewarm, let Cloud provision the child's computer after admission.
                    config: ForkConfig {
                        features: ThreadFeatures {
                            flags: [("deferred_executor".into(), true)].into(),
                        },
                    },
                },
                "/oaiproto.codex_app_server_backend.ThreadService/Fork",
            )
            .await
            .map_err(|error| crate::activation::classify_archive_error(error, thread_id))?;
        // A malformed acknowledgement cannot establish that it is safe to fork again.
        ForkResponse::decode(payload)
            .ok()
            .and_then(|response| response.thread)
            .filter(|thread| {
                thread.forked_from_id.as_deref() == Some(thread_id)
                    && thread.ephemeral != Some(true)
                    && matches!(thread.listing_scope, None | Some(1))
            })
            .and_then(|thread| thread.id)
            .filter(|id| !id.trim().is_empty() && id != thread_id)
            .ok_or(MutationError::OutcomeUnknown(Error::InvalidResponse))
    }
}
