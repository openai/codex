//! Captures host-provided typed-user-audio transcripts in durable history metadata.
//! Every non-rejected user-audio file ID must resolve before the input is admitted.

use std::collections::BTreeSet;

use anyhow::Context;
use codex_history::ResponseItemEnvelope;

use crate::context::AudioTranscriptProvider;

pub(super) fn capture_user_audio(
    provider: &AudioTranscriptProvider,
    envelope: &mut ResponseItemEnvelope,
    rejected_file_ids: &BTreeSet<String>,
) -> anyhow::Result<()> {
    let transcripts = envelope
        .item
        .file_audio_ids()
        .filter(|file_id| {
            !rejected_file_ids.contains(*file_id)
                && !envelope
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.file_audio_transcripts.contains_key(*file_id))
        })
        .map(|file_id| {
            let text = provider
                .get_transcript_for_file_id(file_id)
                .context("audio transcript provider returned an incomplete batch")?;
            Ok((file_id.clone(), text))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if !transcripts.is_empty() {
        envelope
            .metadata
            .get_or_insert_default()
            .file_audio_transcripts
            .extend(transcripts);
    }
    Ok(())
}

#[cfg(test)]
#[path = "audio_transcript_capture_tests.rs"]
mod tests;
