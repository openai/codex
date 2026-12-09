//! A provider can measure more decoded samples than the local container probe.
//! On an explicit aggregate rejection, advance the window by one historical clip.

use std::sync::Arc;

use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_protocol::error::AudioInputErrorKind;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;

use super::AudioTrim;
use super::Clip;
use super::Edits;
use super::apply_edits;
use super::install_checkpoint;
use super::locate_clips;
use super::required_for_turn;
use crate::client_common::ResponseEvent;
use crate::client_common::SamplingOutput;
use crate::client_common::sampling_output;
use crate::context_manager::ContextManager;
use crate::context_manager::rejected_audio::clear_checkpoint;
use crate::context_manager::sampled_through;
use crate::session::session::Session;
use crate::session::step_context::StepContext;

// Bound extra round trips independently of transient transport retries.
const MAX_AUDIO_RETRIES: usize = 3;

pub(crate) fn combined_limit(error: &CodexErrorDetails) -> bool {
    matches!(
        error,
        CodexErrorDetails::InvalidAudioInput {
            kind: AudioInputErrorKind::CombinedTooLarge,
            ..
        }
    )
}

/// Compactors already operate on private prompts and install only the accepted
/// result. They do not need a second checkpoint or a separate context window.
pub(crate) fn retry_compaction(
    error: &CodexErrorDetails,
    retries: &mut usize,
    turn_start: u64,
    input: &mut Vec<ResponseItem>,
    metadata: &mut Vec<Option<CodexHarnessMetadata>>,
) -> bool {
    if !combined_limit(error)
        || *retries >= MAX_AUDIO_RETRIES
        || input
            .iter()
            .flat_map(ResponseItem::audio_parts)
            .take(2)
            .count()
            < 2
    {
        return false;
    }
    crate::context_manager::rejected_audio::edit_compaction_input(input, metadata, |items| {
        let sampled = sampled_through(items);
        let oldest = items.iter().enumerate().find_map(|(index, item)| {
            if required_for_turn(item, turn_start, sampled) {
                return None;
            }
            item.item
                .audio_parts()
                .next()
                .map(|(part, _)| (index, part))
        });
        let Some((item, part)) = oldest else {
            return false;
        };
        apply_edits(items, Edits::from([(item, vec![part])]));
        *retries += 1;
        true
    })
}

/// Only the exact submitted projection can identify an eligible occurrence.
/// No displaced recordings are retained for rollback.
struct Submitted {
    history: ContextManager,
    clips: Vec<Clip>,
}

impl Submitted {
    fn oldest(&self, turn_start: u64) -> Option<AudioTrim> {
        if self.clips.len() < 2 {
            return None;
        }
        let items = self.history.annotated_items();
        let sampled = sampled_through(items);
        let (item, part) = self
            .clips
            .iter()
            .map(|clip| clip.source)
            .find(|(item, _)| !required_for_turn(&items[*item], turn_start, sampled))?;
        Some(AudioTrim {
            edits: Edits::from([(item, vec![part])]),
        })
    }

    // Only a duration error singles out a known overlong clip among other
    // recordings. Don't attribute errors across an opaque checkpoint.
    fn rejected_inline(&self, kind: AudioInputErrorKind) -> Option<(usize, usize)> {
        let only = self.clips.len() == 1;
        if !(kind == AudioInputErrorKind::RecordingTooLong
            || (kind == AudioInputErrorKind::Recording && only))
        {
            return None;
        }
        let items = self.history.annotated_items();
        if items.iter().any(|entry| {
            matches!(
                entry.item,
                ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
            ) && clear_checkpoint(&entry.item, entry.metadata.as_ref()).is_none()
        }) {
            return None;
        }
        let mut candidates = self.clips.iter().filter_map(|clip| {
            let (item, part) = clip.source;
            let (_, audio) = items[item]
                .item
                .audio_parts()
                .find(|(index, _)| *index == part)?;
            (only
                || self.history.file_audio_durations.responses_samples(audio)
                    > codex_utils_audio::MAX_AUDIO_SECONDS
                        * codex_utils_audio::RESPONSES_SAMPLE_RATE)
                .then_some((clip.source, audio))
        });
        let ((item, part), AudioReference::Inline { .. }) = candidates.next()? else {
            return None;
        };
        let sequence = items[item].metadata.as_ref()?.history_sequence?;
        (candidates.next().is_none() && sequence > sampled_through(items)).then_some((item, part))
    }
}

/// Lives for a sampling request, including any transport retries. Keep the
/// shared submitted history only until there is output or a rejection.
#[derive(Default)]
pub(crate) struct Recovery {
    submitted: Option<Submitted>,
    retries: usize,
    output_started: bool,
}

impl Recovery {
    pub(crate) fn prepare(&mut self, history: &ContextManager, prompt: &[ResponseItemEnvelope]) {
        if !self.output_started {
            self.submitted = locate_clips(history, prompt).map(|clips| Submitted {
                history: history.clone(),
                clips,
            });
        }
    }

    pub(crate) fn wait_for_output(&self) -> bool {
        self.submitted.as_ref().is_some_and(|s| s.clips.len() > 1)
    }

    pub(crate) fn observe(&mut self, event: &ResponseEvent) {
        if !self.output_started && matches!(sampling_output(event), SamplingOutput::Accepted) {
            self.output_started = true;
            self.submitted = None;
        }
    }

    pub(crate) fn output_started(&self) -> bool {
        self.output_started
    }

    /// Return true only when another sampling attempt has a smaller input.
    pub(crate) async fn handle_rejection(
        &mut self,
        error: &CodexErrorDetails,
        sess: &Arc<Session>,
        step: &StepContext,
        can_retry: bool,
        cancellation: &CancellationToken,
    ) -> CodexResult<bool> {
        let (Some(submitted), CodexErrorDetails::InvalidAudioInput { kind, .. }) =
            (self.submitted.take(), error)
        else {
            return Ok(false);
        };
        if *kind == AudioInputErrorKind::CombinedTooLarge {
            if !can_retry || self.retries >= MAX_AUDIO_RETRIES || !sess.allows_auto_compaction() {
                return Ok(false);
            }
            let Some(trim) = submitted.oldest(step.turn.history_sequence_at_start) else {
                return Ok(false);
            };
            if cancellation.is_cancelled() {
                return Err(CodexErr::TurnAborted);
            }
            let mut ran_pre_compact = false;
            if !trim
                .install(sess, step, &submitted.history, &mut ran_pre_compact)
                .await?
            {
                return Ok(false);
            }
            self.retries += 1;
            return Ok(true);
        }

        let Some((item, part)) = submitted.rejected_inline(*kind) else {
            return Ok(false);
        };
        // A steer may have appended another input during validation. Remove
        // only the identified occurrence and preserve the entire live suffix.
        loop {
            let current = sess.clone_history().await;
            if current.history_version() != submitted.history.history_version()
                || current.annotated_items().get(item)
                    != submitted.history.annotated_items().get(item)
                || sampled_through(current.annotated_items())
                    > sampled_through(submitted.history.annotated_items())
            {
                break;
            }
            let mut items = current.annotated_items().to_vec();
            apply_edits(&mut items, Edits::from([(item, vec![part])]));
            if install_checkpoint(sess, step, &current, items).await {
                break;
            }
        }
        Ok(false)
    }
}
