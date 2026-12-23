//! Bound decoded audio at a context-window boundary. Sampling installs its
//! replacement through the normal compaction checkpoint and replay path.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use codex_analytics::CompactionTrigger;
use codex_context_fragments::set_annotated_content;
use codex_context_fragments::to_annotated_content;
use codex_features::Feature;
use codex_history::ResponseItemEnvelope;
use codex_protocol::error::AudioInputErrorKind;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::AudioReference;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;

use crate::compact_remote_v2::media_range;
use crate::context_manager::ContextManager;
use crate::context_manager::rejected_audio::retain_referenced_audio_transcripts;
use crate::context_manager::sampled_through;
use crate::hook_runtime::PostCompactHookOutcome;
use crate::hook_runtime::PreCompactHookOutcome;
use crate::hook_runtime::run_post_compact_hooks;
use crate::hook_runtime::run_pre_compact_hooks;
use crate::session::CompactedHistoryInstallation;
use crate::session::FileAudioDurations;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;

mod retry;
#[cfg(test)]
#[path = "compact_audio_tests.rs"]
mod tests;
pub(crate) use retry::Recovery;
pub(crate) use retry::combined_limit;
pub(crate) use retry::retry_compaction;

const MAX_HYDRATED_AUDIO_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) fn applies(turn: &TurnContext, modalities: &[InputModality]) -> bool {
    turn.provider.info().is_openai() && modalities.contains(&InputModality::Audio)
}

pub(crate) fn proactive_trimming_enabled(turn: &TurnContext) -> bool {
    turn.config
        .features
        .enabled(Feature::ProactiveAudioHistoryTrimming)
}

pub(crate) fn has_audio(prompt: &[ResponseItemEnvelope]) -> bool {
    prompt
        .iter()
        .any(|entry| entry.item.audio_parts().next().is_some())
}

type Edits = BTreeMap<usize, Vec<usize>>;

fn excess_audio<'a>(
    items: impl DoubleEndedIterator<Item = &'a ResponseItem> + ExactSizeIterator + Clone,
    durations: &FileAudioDurations,
    required: impl Fn(usize) -> bool,
) -> Edits {
    let mut remaining = MAX_HYDRATED_AUDIO_BYTES;
    let mut edits = Edits::new();
    // Current uploads and unsampled tool results must reach Responses together,
    // even when conservative estimates alone would exclude one of them.
    for reserve in [true, false] {
        for (item_index, item) in items.clone().enumerate().rev() {
            if required(item_index) != reserve {
                continue;
            }
            for (part_index, audio) in item.audio_parts().rev() {
                let cost = durations.responses_samples(audio).saturating_mul(2);
                // A lone recording is subject to the provider's own validation.
                if reserve || remaining == MAX_HYDRATED_AUDIO_BYTES || cost <= remaining {
                    remaining = remaining.saturating_sub(cost);
                } else {
                    edits.entry(item_index).or_default().push(part_index);
                }
            }
        }
    }
    edits
}

fn required_for_turn(entry: &ResponseItemEnvelope, turn_start: u64, sampled: u64) -> bool {
    let Some(sequence) = entry.metadata.as_ref().and_then(|m| m.history_sequence) else {
        return true;
    };
    sequence > turn_start
        && (matches!(entry.item, ResponseItem::Message { .. }) || sequence > sampled)
}

struct Clip {
    source: (usize, usize),
    projected: (usize, usize),
}

/// Match occurrences within their source item. Projection can omit an entire
/// item or individual expired attachments. Two occurrences of one ID still
/// occupy different slots. Never persist projection-only placeholders.
fn locate_clips(history: &ContextManager, prompt: &[ResponseItemEnvelope]) -> Option<Vec<Clip>> {
    let mut sources = history
        .annotated_items()
        .iter()
        .enumerate()
        .flat_map(|(i, entry)| {
            entry.item.audio_parts().map(move |(j, audio)| {
                (
                    i,
                    j,
                    entry.metadata.as_ref().and_then(|m| m.history_sequence),
                    audio,
                )
            })
        });
    let mut clips = Vec::new();
    for (i, entry) in prompt.iter().enumerate() {
        for (j, audio) in entry.item.audio_parts() {
            let sequence = entry.metadata.as_ref()?.history_sequence?;
            let (item, part, _, _) = sources
                .find(|(_, _, seq, candidate)| *seq == Some(sequence) && *candidate == audio)?;
            clips.push(Clip {
                source: (item, part),
                projected: (i, j),
            });
        }
    }
    Some(clips)
}

fn apply_edits(items: &mut Vec<ResponseItemEnvelope>, edits: Edits) {
    let Some((&first_edit, _)) = edits.first_key_value() else {
        return;
    };
    // Responses can discard reasoning with a mismatched prefix. Keep the
    // unaffected prefix and explicitly retire reasoning after the first edit.
    let mut index = 0;
    items.retain_mut(|envelope| {
        let position = index;
        index += 1;
        if position > first_edit && matches!(envelope.item, ResponseItem::Reasoning { .. }) {
            return false;
        }
        let Some(parts) = edits.get(&position) else {
            return true;
        };
        // Budget edits address content parts, including files and text. Match
        // them to inline-only transcript slots before the part indices change.
        if let Some(metadata) = &mut envelope.metadata
            && !metadata.inline_audio_transcripts.is_empty()
        {
            let mut inline = envelope
                .item
                .audio_parts()
                .filter(|(_, audio)| matches!(audio, AudioReference::Inline { .. }));
            metadata.inline_audio_transcripts.retain(|_| {
                inline
                    .next()
                    .is_some_and(|(index, _)| !parts.contains(&index))
            });
        }
        match &mut envelope.item {
            ResponseItem::Message { .. } => {
                let Some(mut content) = to_annotated_content(&mut envelope.item) else {
                    unreachable!("audio-bearing message has annotated content");
                };
                for &part in parts {
                    content.drain(media_range(&content, part));
                }
                if content.is_empty() {
                    return false;
                }
                set_annotated_content(&mut envelope.item, content);
                envelope.item.clear_encrypted_content();
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                let Some(content) = output.content_items_mut() else {
                    unreachable!("audio-bearing tool output has content parts");
                };
                for &part in parts {
                    content.remove(part);
                }
                if content.is_empty() {
                    content.push(FunctionCallOutputContentItem::InputText {
                        text: "[Audio omitted to fit the combined audio limit.]".to_owned(),
                    });
                }
            }
            _ => unreachable!("only audio-bearing items are edited"),
        }
        retain_referenced_audio_transcripts(envelope);
        if let Some(metadata) = &mut envelope.metadata {
            metadata.mark_retained_sources_incomplete();
        }
        true
    });
}

pub(crate) fn request_exceeds_budget(
    input: &[ResponseItem],
    durations: &FileAudioDurations,
) -> bool {
    !excess_audio(input.iter(), durations, |_| false).is_empty()
}

pub(crate) fn trim_request(input: &mut Vec<ResponseItemEnvelope>, durations: &FileAudioDurations) {
    let edits = excess_audio(input.iter().map(|item| &item.item), durations, |_| false);
    apply_edits(input, edits);
}

/// A proposal addresses only the exact snapshot used to construct the model request.
/// Keep the raw items for installation so temporary availability placeholders (for
/// example an expired tool attachment) never become permanent history edits.
pub(crate) struct AudioTrim {
    edits: Edits,
}

impl AudioTrim {
    pub(crate) fn plan(
        history: &ContextManager,
        prompt: &[ResponseItemEnvelope],
        turn_start: u64,
    ) -> Option<Self> {
        let sampled = sampled_through(history.annotated_items());
        let projected = excess_audio(
            prompt.iter().map(|entry| &entry.item),
            &history.file_audio_durations,
            |i| required_for_turn(&prompt[i], turn_start, sampled),
        );
        if projected.is_empty() {
            return None;
        }
        let mut edits = Edits::new();
        for clip in locate_clips(history, prompt)?.into_iter().rev() {
            let (item, part) = clip.projected;
            if projected
                .get(&item)
                .is_some_and(|parts| parts.contains(&part))
            {
                edits.entry(clip.source.0).or_default().push(clip.source.1);
            }
        }
        Some(Self { edits })
    }

    pub(crate) async fn install(
        self,
        sess: &Arc<Session>,
        step: &StepContext,
        history: &ContextManager,
        ran_pre_compact: &mut bool,
    ) -> CodexResult<bool> {
        let turn = &step.turn;
        if !sess.allows_auto_compaction() {
            return Err(CodexErr::new(CodexErrorDetails::InvalidAudioInput {
                message:
                    "The combined audio input is too large and automatic compaction is disabled."
                        .to_owned(),
                kind: AudioInputErrorKind::CombinedTooLarge,
            }));
        }
        if !*ran_pre_compact {
            if let PreCompactHookOutcome::Stopped =
                run_pre_compact_hooks(sess, turn, CompactionTrigger::Auto).await
            {
                return Err(CodexErr::TurnAborted);
            }
            *ran_pre_compact = true;
        }
        let mut items = history.annotated_items().to_vec();
        apply_edits(&mut items, self.edits);
        if !install_checkpoint(sess, step, history, items).await {
            return Ok(false);
        }
        if let PostCompactHookOutcome::Stopped =
            run_post_compact_hooks(sess, turn, CompactionTrigger::Auto).await
        {
            return Err(CodexErr::TurnAborted);
        }
        Ok(true)
    }
}

/// Each installed eviction is final. A later per-recording rejection only
/// removes the invalid recording from the already compacted history.
pub(crate) async fn install_checkpoint(
    sess: &Session,
    step: &StepContext,
    snapshot: &ContextManager,
    items: Vec<ResponseItemEnvelope>,
) -> bool {
    let turn = &step.turn;
    let item = crate::compact::new_compaction_item(sess);
    let installation = CompactedHistoryInstallation::AudioBudget {
        snapshot,
        step,
        started_item: &item,
    };
    if !sess
        .replace_compacted_history(
            items,
            step.to_turn_context_item(),
            snapshot.world_state_baseline().cloned().unwrap_or_default(),
            BTreeSet::new(),
            installation,
        )
        .await
    {
        return false;
    }
    sess.recompute_token_usage(turn).await;
    sess.emit_turn_item_completed(turn, item).await;
    true
}
