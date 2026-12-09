//! Captures host-provided user and tool audio transcripts in durable history metadata.
//! Resolve new user audio before publication and transcribe only retained tool
//! recordings. Cancellation stops network work without discarding accepted input.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::Context;
use codex_analytics::ImagePreparationMetadata;
use codex_features::Feature;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::AudioReference;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_utils_audio::PreparedAudio;
use codex_utils_string::truncate_middle_with_marker;
use tokio_util::sync::CancellationToken;

use super::HistorySource;
use super::file_audio;
use crate::context::AudioTranscriber;
use crate::context::AudioTranscriptContext;
use crate::context::AudioTranscriptProvider;
use crate::session::Session;
use crate::session::TurnContext;

/// Bound durable source text per result independently of Guardian's per-entry
/// review budget. Reserve space for later clips even when the first is long.
const MAX_TOOL_TRANSCRIPT_BYTES: usize = 64 * 1024;
const OMITTED_AUDIO: &str = "audio content omitted because its transcript is unavailable";

/// Borrow the task lifetime for client recordings, including steers. An attempt's
/// tool results instead use the narrower token supplied by the sampling loop.
struct AudioInputCancellation(CancellationToken);

impl TurnContext {
    pub(super) fn input_audio_cancellation(&self) -> CancellationToken {
        self.extension_data
            .get::<AudioInputCancellation>()
            .map(|token| token.0.clone())
            .unwrap_or_default()
    }
}

impl Session {
    /// Use the existing task signal for every abort reason, even if the initial
    /// input is still parked when the task is cancelled.
    pub(crate) fn bind_input_transcription(&self, turn: &TurnContext, task: &CancellationToken) {
        if self
            .services
            .thread_extension_data
            .get::<AudioTranscriptProvider>()
            .is_some_and(|provider| provider.prepare.is_some())
        {
            turn.extension_data
                .insert(AudioInputCancellation(task.child_token()));
        }
    }

    /// The same admission check applies to typed input and active or idle injections.
    pub(super) async fn prepare_input_items(
        &self,
        turn: &TurnContext,
        model: &ModelInfo,
        mut items: Vec<ResponseItemEnvelope>,
    ) -> std::io::Result<(Vec<ResponseItemEnvelope>, Vec<ImagePreparationMetadata>)> {
        let Some(provider) = self
            .services
            .thread_extension_data
            .get::<AudioTranscriptProvider>()
        else {
            return Ok(self
                .prepare_conversation_items_for_history(turn, model, items)
                .await);
        };
        for envelope in &mut items {
            if !envelope.item.is_user_message() || envelope.item.audio_parts().next().is_none() {
                continue;
            }
            if provider.has_file_lookup() && envelope.item.file_audio_ids().next().is_some() {
                let rejected = self.state.lock().await.history.rejected_audio_file_ids();
                capture_user_audio(&provider, envelope, &rejected)
                    .map_err(std::io::Error::other)?;
            }
            let cancellation = turn.input_audio_cancellation();
            let resolve = prepare(&provider, turn, &envelope.item, &cancellation).await;
            let ResponseItem::Message { content, .. } = &mut envelope.item else {
                continue;
            };
            let Some(resolve) = resolve else {
                codex_utils_audio::prepare_message_content(content, drop);
                if let Some(meta) = &mut envelope.metadata
                    && !meta.file_audio_transcripts.is_empty()
                {
                    let inline = envelope
                        .item
                        .audio_references()
                        .filter(|audio| matches!(audio, AudioReference::Inline { .. }))
                        .count();
                    meta.inline_audio_transcripts = vec![None; inline];
                }
                continue;
            };
            let mut parts = std::mem::take(content);
            let (prepared, recordings) = tokio::task::spawn_blocking(move || {
                let mut recordings = Vec::new();
                codex_utils_audio::prepare_message_content(&mut parts, |clip| {
                    recordings.push(clip)
                });
                (parts, recordings)
            })
            .await
            .map_err(std::io::Error::other)?;
            *content = prepared;
            if recordings.is_empty() {
                continue;
            }
            let transcripts = transcribe(resolve, recordings, &cancellation).await;
            if !cancellation.is_cancelled() && transcripts.iter().any(Option::is_none) {
                return Err(std::io::Error::other(
                    "audio transcript provider returned an incomplete batch",
                ));
            }
            // Stop may interrupt a batch after the input was accepted. Keep the
            // original message and mark each missing recording unavailable to Guardian.
            envelope
                .metadata
                .get_or_insert_default()
                .inline_audio_transcripts = transcripts;
        }
        Ok(self
            .prepare_history_media(turn, model, items, HistorySource::Client)
            .await)
    }

    pub(super) async fn prepare_tool_audio(
        &self,
        turn: &TurnContext,
        envelope: &mut ResponseItemEnvelope,
        cancellation: &CancellationToken,
        thread_id: &str,
        budget: usize,
    ) {
        let provider = self
            .services
            .thread_extension_data
            .get::<AudioTranscriptProvider>();
        let file_backed = turn.config.features.enabled(Feature::FileBackedToolAudio);
        let resolve = if let Some(provider) = &provider
            && matches!(
                envelope.item,
                ResponseItem::FunctionCallOutput {
                    call_id: Some(_),
                    ..
                } | ResponseItem::FunctionCallOutput { name: Some(_), .. }
                    | ResponseItem::CustomToolCallOutput { .. }
            ) {
            prepare(provider, turn, &envelope.item, cancellation).await
        } else {
            None
        };
        // An ineligible host must not opt raw outputs into history truncation.
        if !file_backed && resolve.is_none() {
            codex_utils_audio::prepare_response_items(std::slice::from_mut(&mut envelope.item));
            return;
        }
        let recordings = Box::pin(file_audio::prepare_new_item(
            envelope,
            file_backed.then_some(self.services.image_store.as_ref()),
            thread_id,
            turn.config.ephemeral,
            budget,
        ))
        .await;
        let Some(provider) =
            provider.filter(|provider| provider.has_file_lookup() || resolve.is_some())
        else {
            return;
        };
        let transcripts = if let Some(resolve) = resolve {
            let (indices, clips): (Vec<_>, Vec<_>) = recordings.into_iter().unzip();
            let results = transcribe(resolve, clips, cancellation).await;
            indices
                .into_iter()
                .zip(results)
                .filter_map(|(index, text)| text.map(|text| (index, text)))
                .collect()
        } else {
            BTreeMap::new()
        };
        capture_tool_audio(&provider, envelope, transcripts);
    }
}

async fn prepare(
    provider: &AudioTranscriptProvider,
    turn: &TurnContext,
    item: &ResponseItem,
    cancellation: &CancellationToken,
) -> Option<AudioTranscriber> {
    let prepare = provider.prepare.as_ref()?;
    if !item
        .audio_references()
        .any(|audio| matches!(audio, AudioReference::Inline { .. }))
    {
        return None;
    }
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Some(Box::new(|_, _| Box::pin(std::future::ready(())))),
        resolve = async { prepare(AudioTranscriptContext {
            config: &turn.config,
            provider: turn.provider.as_ref(),
        }).await } => resolve,
    }
}

async fn transcribe(
    resolve: AudioTranscriber,
    recordings: Vec<PreparedAudio>,
    cancellation: &CancellationToken,
) -> Vec<Option<Arc<str>>> {
    let mut slots = vec![None; recordings.len()];
    if !slots.is_empty() {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => {}
            () = async { resolve(recordings, &mut slots).await } => {}
        }
    }
    slots
}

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

pub(super) fn capture_tool_audio(
    provider: &AudioTranscriptProvider,
    envelope: &mut ResponseItemEnvelope,
    mut inline: BTreeMap<usize, Arc<str>>,
) {
    let ResponseItemEnvelope { item, metadata } = envelope;
    let Some(bytes_per_clip) =
        MAX_TOOL_TRANSCRIPT_BYTES.checked_div(item.audio_references().count())
    else {
        return;
    };
    let (output, require_transcript) = match item {
        ResponseItem::FunctionCallOutput {
            call_id: Some(_),
            output,
            ..
        }
        | ResponseItem::CustomToolCallOutput { output, .. } => (output, true),
        ResponseItem::FunctionCallOutput {
            call_id: None,
            name: Some(_),
            output,
            ..
        } => (output, false),
        _ => return,
    };
    let Some(parts) = output.content_items_mut() else {
        return;
    };
    let metadata = metadata.get_or_insert_default();
    let transcripts = &mut metadata.file_audio_transcripts;
    let omitted = &mut metadata.omitted_tool_audio_transcripts;
    let preloaded = std::mem::take(transcripts);
    let preloaded_omissions = std::mem::take(omitted);
    metadata.inline_audio_transcripts.clear();
    let mut dropped = false;
    for (index, part) in std::mem::take(parts).into_iter().enumerate() {
        let FunctionCallOutputContentItem::InputAudio { audio } = &part else {
            parts.push(part);
            continue;
        };
        match audio {
            AudioReference::Inline { .. } => {
                let text = inline.remove(&index);
                if text.is_none() && require_transcript {
                    dropped = true;
                    continue;
                }
                metadata
                    .inline_audio_transcripts
                    .push(text.and_then(|text| stored_transcript(text, bytes_per_clip)));
            }
            AudioReference::File { file_id }
                if transcripts.contains_key(file_id) || omitted.contains(file_id) => {}
            AudioReference::File { file_id } if preloaded_omissions.contains(file_id) => {
                omitted.insert(file_id.clone());
            }
            AudioReference::File { file_id } => {
                let text = match preloaded.get(file_id) {
                    Some(text) => Some(Arc::clone(text)),
                    None => provider.get_transcript_for_file_id(file_id),
                };
                if let Some(text) = text {
                    if let Some(text) = stored_transcript(text, bytes_per_clip) {
                        transcripts.insert(file_id.clone(), text);
                    } else {
                        omitted.insert(file_id.clone());
                    }
                } else if require_transcript {
                    dropped = true;
                    continue;
                }
            }
        }
        parts.push(part);
    }
    if !dropped {
        return;
    }
    // As with output truncation notices, append one bounded diagnostic after
    // admission, so it cannot displace an already admitted sibling.
    if parts.is_empty() {
        output.body = FunctionCallOutputBody::Text(OMITTED_AUDIO.into());
    } else {
        parts.push(FunctionCallOutputContentItem::InputText {
            text: OMITTED_AUDIO.into(),
        });
    }
}

fn stored_transcript(text: Arc<str>, max_bytes: usize) -> Option<Arc<str>> {
    if text.trim().is_empty() {
        return Some(Arc::from(""));
    }
    if text.len() <= max_bytes {
        return Some(text);
    }
    const MARKER: &str = "…";
    let excerpt = truncate_middle_with_marker(&text, max_bytes, MARKER);
    (!matches!(excerpt.trim(), "" | MARKER)).then(|| Arc::from(excerpt))
}

#[cfg(test)]
#[path = "audio_transcript_capture_tests.rs"]
mod tests;
