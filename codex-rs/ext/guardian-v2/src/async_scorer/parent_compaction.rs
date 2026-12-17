//! Selects the Luna checkpoint once under the session's context mode.
//! Sampling and fast approval share eligibility; legacy omission stays distinct from rejection.

use codex_core::context::GuardianContextMode;
use codex_extension_api::ConversationHistorySnapshot;
use codex_extension_api::ResponseItem;
use codex_protocol::protocol::TruncationPolicy;

use super::config::GuardianV2Config;
use super::config::MAX_MODEL_CONTEXT_ITEM_TOKENS;
use super::sampler::LunaSampler;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum ParentCompactionError {
    RequiresSync,
    Serialization,
    Oversized,
    Unusable,
}

pub(super) struct ParentCompaction {
    pub(super) item: Option<ResponseItem>,
}

pub(super) fn select_parent_compaction(
    mode: GuardianContextMode,
    config: &GuardianV2Config,
    history: &dyn ConversationHistorySnapshot,
    sampler: &LunaSampler,
) -> Result<ParentCompaction, ParentCompactionError> {
    if mode == GuardianContextMode::Independent {
        return Ok(ParentCompaction { item: None });
    }
    // A different model may have produced the checkpoint before the current tool call.
    let checkpoint = history.latest_compaction();
    let compatible =
        checkpoint.is_some_and(|checkpoint| sampler.supports_parent_compaction(checkpoint));
    if mode == GuardianContextMode::ThreadOwned
        && checkpoint.is_some()
        && (!config.reuse_parent_compaction || !compatible)
    {
        return Err(ParentCompactionError::RequiresSync);
    }
    let item = if config.reuse_parent_compaction {
        match encrypted_parent_compaction(checkpoint, config.max_parent_compaction_tokens) {
            // Legacy can use raw history, but oversized items must still fail validation.
            Ok(item) => item.filter(|_| compatible),
            Err(ParentCompactionError::Unusable) if mode == GuardianContextMode::Legacy => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    Ok(ParentCompaction { item })
}

// An unusable latest compaction must never fall back to an older one. Missing
// encrypted content is rejected here; only legacy callers may omit that checkpoint.
fn encrypted_parent_compaction(
    checkpoint: Option<codex_history::CompactionCheckpoint<'_>>,
    max_parent_compaction_tokens: usize,
) -> Result<Option<ResponseItem>, ParentCompactionError> {
    // Keep the previous maximum configured wire allowance as a separate hard
    // bound; the configured token budget measures model cost, not ciphertext.
    let max_compaction_bytes =
        TruncationPolicy::Tokens(MAX_MODEL_CONTEXT_ITEM_TOKENS).byte_budget();
    let Some(checkpoint) = checkpoint else {
        return Ok(None);
    };
    if !checkpoint.is_usable() {
        return Err(ParentCompactionError::Unusable);
    }
    let item = checkpoint.item;
    let serialized = serde_json::to_vec(item).map_err(|_| ParentCompactionError::Serialization)?;
    if serialized.len() > max_compaction_bytes
        || codex_guardian_context::estimate_input_tokens_from_serialized_len(item, serialized.len())
            > max_parent_compaction_tokens
    {
        return Err(ParentCompactionError::Oversized);
    }

    Ok(Some(item.clone()))
}

#[cfg(test)]
#[path = "parent_compaction_tests.rs"]
mod tests;
