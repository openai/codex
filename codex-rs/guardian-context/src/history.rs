//! Bounded, chronological review evidence independent of the parent's compaction.
//!
//! User messages and other entries have separate limits and keep their original order.
//! Hosts append original envelopes, restore bounded checkpoints, and trim rolled-back turns.
//! Compaction output is excluded, and acceptance order survives parent compaction and resume.
//! Clones share immutable payloads; eviction changes the generation so readers cannot
//! reuse an offset into a different retained prefix. Prompt selection remains caller-owned.
//! Fixed storage bounds entry counts; elastic storage uses byte limits only.
//! Non-user overflow evicts whole entries in chunks to leave room for appends.
//! User messages retain as much history as their separate limits allow.
//! Reasoning retains only reviewable fields and provenance, never the parent's ciphertext.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io;
use std::io::Write;
use std::sync::Arc;

use codex_context_fragments::COMPACTION_SUMMARY_KIND;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::InternalChatMessageMetadataPassthrough;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::executed_tool_call_metadata_bytes;

use crate::ContextBudgeting;
use crate::SectionHistory;
use codex_history::GuardianHistoryCheckpoint;
use codex_history::ResponseItemEnvelope;
use codex_history::RetainedInputSource;

const MAX_ITEMS_PER_KIND: usize = 128;
const NON_USER_RETENTION_DIVISOR: usize = 2;
// Encoded projections (including plaintext omitted by serde) plus the fixed envelope size.
// Each kind gets half the storage budget; tool traffic cannot evict user messages.
const MAX_BYTES_PER_KIND: usize = 4 * 1024 * 1024;
const NON_USER_LOW_WATERMARK_BYTES: usize = MAX_BYTES_PER_KIND / NON_USER_RETENTION_DIVISOR;

/// Thread-owned review history with shared payloads and bounded storage.
#[derive(Clone, Default)]
pub struct TranscriptHistory {
    items: VecDeque<(Arc<ResponseItemEnvelope>, usize)>,
    generation: u64,
    budgeting: ContextBudgeting,
}

impl std::fmt::Debug for TranscriptHistory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscriptHistory")
            .field("items", &self.items.len())
            .field("generation", &self.generation)
            .finish()
    }
}

impl TranscriptHistory {
    /// Selects storage policy before capture; clones and reset keep the selected policy.
    pub fn new(generation: u64, budgeting: ContextBudgeting) -> Self {
        Self {
            generation,
            budgeting,
            ..Self::default()
        }
    }

    /// Appends one original item, evicting only older entries of the same kind.
    /// Fixed non-user overflow removes at least half the existing entries.
    /// Elastic overflow evicts whole non-user entries toward half the byte allowance.
    /// Oversized user images fall back to bounded text; other oversized items are skipped.
    pub fn record(&mut self, envelope: &ResponseItemEnvelope) {
        let item = &envelope.item;
        if envelope
            .metadata
            .as_ref()
            .is_some_and(|metadata| metadata.compaction_output)
            || matches!(
                item,
                ResponseItem::Compaction { .. }
                    | ResponseItem::ContextCompaction { .. }
                    | ResponseItem::CompactionTrigger { .. }
            )
            || matches!(
                item,
                ResponseItem::Message {
                    internal_chat_message_metadata_passthrough: Some(
                        InternalChatMessageMetadataPassthrough {
                            content_item_kinds: Some(kinds),
                            ..
                        }
                    ),
                    ..
                } if kinds.iter().any(|kind| kind.as_str() == COMPACTION_SUMMARY_KIND)
            )
        {
            return;
        }
        let metadata_bytes = executed_tool_call_metadata_bytes(item);
        let mut size = BoundedSize {
            bytes: std::mem::size_of::<ResponseItemEnvelope>(),
            max_bytes: MAX_BYTES_PER_KIND.saturating_add(metadata_bytes),
        };
        let envelope = if envelope
            .metadata
            .as_ref()
            .is_some_and(|meta| !meta.inline_audio_transcripts.is_empty())
        {
            // Measure borrowed content before copying. The parent retains the
            // recording and the review checkpoint retains its position.
            let Some(projection) = audio_projection(envelope, &mut size) else {
                return;
            };
            Cow::Owned(projection)
        } else if let ResponseItem::Reasoning {
            id,
            summary,
            content,
            encrypted_content: Some(_),
            internal_chat_message_metadata_passthrough,
        } = item
        {
            // Check the borrowed fields before cloning. Measure the projected
            // envelope below just like a checkpoint that already lacks ciphertext.
            let fields = (
                id.as_deref(),
                summary,
                content,
                internal_chat_message_metadata_passthrough,
                &envelope.metadata,
            );
            if serde_json::to_writer(BoundedSize { ..size }, &fields).is_err() {
                return;
            }
            let projection = ResponseItemEnvelope {
                item: ResponseItem::Reasoning {
                    id: id.clone(),
                    summary: summary.clone(),
                    content: content.clone(),
                    encrypted_content: None,
                    internal_chat_message_metadata_passthrough:
                        internal_chat_message_metadata_passthrough.clone(),
                },
                metadata: envelope.metadata.clone(),
            };
            if size.measure_envelope(&projection).is_err() {
                return;
            }
            Cow::Owned(projection)
        } else if size.measure_envelope(envelope).is_ok() {
            Cow::Borrowed(envelope)
        } else {
            if let ResponseItem::Message {
                id,
                role,
                content,
                phase,
                internal_chat_message_metadata_passthrough,
                ..
            } = item
                && role == "user"
                && content
                    .iter()
                    .any(|item| matches!(item, ContentItem::InputImage { .. }))
            {
                // Measure text and metadata before cloning, without copying image data.
                size.bytes = std::mem::size_of::<ResponseItemEnvelope>();
                if serde_json::to_writer(
                    &mut size,
                    &(id, role, phase, internal_chat_message_metadata_passthrough),
                )
                .is_err()
                {
                    return;
                }
                let mut text = Vec::new();
                for item in content.iter().filter(|item| {
                    matches!(
                        item,
                        ContentItem::InputText { .. } | ContentItem::OutputText { .. }
                    )
                }) {
                    if serde_json::to_writer(&mut size, item).is_err() {
                        return;
                    }
                    text.push(item.clone());
                }
                if !text.is_empty() {
                    self.record(&ResponseItemEnvelope {
                        item: ResponseItem::Message {
                            status: None,
                            encrypted_content: None,
                            id: id.clone(),
                            role: role.clone(),
                            content: text,
                            phase: phase.clone(),
                            internal_chat_message_metadata_passthrough:
                                internal_chat_message_metadata_passthrough.clone(),
                        },
                        metadata: envelope.metadata.clone(),
                    });
                }
            }
            return;
        };
        // Analytics must not change which evidence fits Guardian's retention budget.
        size.bytes = size.bytes.saturating_sub(metadata_bytes);
        let is_user = envelope.item.is_user_message();
        let (mut count, mut bytes) = self
            .items
            .iter()
            .filter(|(item, _)| item.is_user_message() == is_user)
            .fold((0, size.bytes), |(count, bytes), (_, size)| {
                (count + 1, bytes + size)
            });
        if (self.budgeting == ContextBudgeting::Fixed && count >= MAX_ITEMS_PER_KIND)
            || bytes > MAX_BYTES_PER_KIND
        {
            let retained_count = match (self.budgeting, is_user) {
                (ContextBudgeting::Elastic, _) => count,
                (ContextBudgeting::Fixed, true) => MAX_ITEMS_PER_KIND - 1,
                (ContextBudgeting::Fixed, false) => count / NON_USER_RETENTION_DIVISOR,
            };
            let retained_bytes = if self.budgeting == ContextBudgeting::Elastic && !is_user {
                NON_USER_LOW_WATERMARK_BYTES.max(size.bytes)
            } else {
                MAX_BYTES_PER_KIND
            };
            self.items.retain(|(item, size)| {
                if item.is_user_message() == is_user
                    && (count > retained_count || bytes > retained_bytes)
                {
                    count -= 1;
                    bytes -= size;
                    false
                } else {
                    true
                }
            });
            self.generation = self.generation.saturating_add(1);
        }
        self.items
            .push_back((Arc::new(envelope.into_owned()), size.bytes));
    }

    /// Replaces evidence after a host history reset; compaction must not call this.
    pub fn reset<'a>(&mut self, items: impl IntoIterator<Item = &'a ResponseItemEnvelope>) {
        self.items.clear();
        self.generation = self.generation.saturating_add(1);
        for item in items {
            self.record(item);
        }
    }

    /// Removes a rolled-back boundary and everything after it. If retention already
    /// evicted the boundary, discard the remaining evidence rather than keep later grants.
    pub fn truncate_before(&mut self, boundary: &ResponseItemEnvelope) {
        let index = self.items.iter().position(|(item, _)| {
            item.id()
                .zip(boundary.id())
                .is_some_and(|(item_id, boundary_id)| item_id == boundary_id)
                || item.item == boundary.item
        });
        self.items.truncate(index.unwrap_or(0));
        if let Some(boundary_order) =
            RetainedInputSource::from(boundary.metadata.as_ref()).acceptance_order()
        {
            self.items.retain(|(entry, _)| {
                match RetainedInputSource::from(entry.metadata.as_ref()) {
                    RetainedInputSource::Local(Some(order)) => order < boundary_order,
                    // Old backups may lack delivery ordering. Do not keep ambiguous assistant
                    // sources ahead of a queued input; retained facts preserve earlier evidence.
                    RetainedInputSource::Local(None) => {
                        !matches!(&entry.item, ResponseItem::Message { role, .. } if role == "assistant")
                            && !matches!(&entry.item, ResponseItem::FunctionCall { .. })
                    }
                    RetainedInputSource::Inherited => true,
                }
            });
        }
        self.generation = self.generation.saturating_add(1);
    }

    /// Saves the same bounded items and provenance used by live rollback.
    pub fn checkpoint(&self) -> GuardianHistoryCheckpoint {
        GuardianHistoryCheckpoint(
            self.items
                .iter()
                .map(|(item, _)| item.as_ref().clone())
                .collect(),
        )
    }

    /// Reviewable evidence with its host provenance still attached.
    pub fn reviewable_items(&self) -> impl Iterator<Item = &ResponseItemEnvelope> + Send + '_ {
        self.items
            .iter()
            .map(|(item, _)| item.as_ref())
            .filter(|item| !crate::is_inherited_manual_approval(item))
    }

    /// Invalidates incremental cursors after a host-side projection changes entry offsets.
    pub fn invalidate_projection(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    /// Generation of the retained prefix, independent of parent compaction.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl SectionHistory for TranscriptHistory {
    fn items(&self) -> Box<dyn Iterator<Item = &ResponseItem> + Send + '_> {
        Box::new(self.reviewable_items().map(|item| &item.item))
    }
}

/// Build the small outer item separately. Never clone inline audio or an image
/// that will be discarded. A second pass without frames lets speech and nearby
/// text survive large video tool results.
fn audio_projection(
    source: &ResponseItemEnvelope,
    size: &mut BoundedSize,
) -> Option<ResponseItemEnvelope> {
    serde_json::to_writer(&mut *size, &source.metadata).ok()?;
    // Outer fields (including passthrough metadata) may themselves be large.
    // Check them before cloning, then charge the exact wire shape below.
    let mut header = BoundedSize { ..*size };
    let mut item = match &source.item {
        ResponseItem::Message {
            encrypted_content,
            status,
            id,
            role,
            phase,
            internal_chat_message_metadata_passthrough,
            ..
        } => ResponseItem::Message {
            encrypted_content: header.copy_field(encrypted_content)?,
            status: header.copy_field(status)?,
            id: header.copy_field(id)?,
            role: header.copy_field(role)?,
            phase: header.copy_field(phase)?,
            internal_chat_message_metadata_passthrough: header
                .copy_field(internal_chat_message_metadata_passthrough)?,
            content: Vec::new(),
        },
        ResponseItem::FunctionCallOutput {
            id,
            call_id,
            name,
            namespace,
            internal_chat_message_metadata_passthrough,
            ..
        } => ResponseItem::FunctionCallOutput {
            id: header.copy_field(id)?,
            call_id: header.copy_field(call_id)?,
            name: header.copy_field(name)?,
            namespace: header.copy_field(namespace)?,
            internal_chat_message_metadata_passthrough: header
                .copy_field(internal_chat_message_metadata_passthrough)?,
            output: FunctionCallOutputPayload::from_content_items(Vec::new()),
        },
        ResponseItem::CustomToolCallOutput {
            id,
            call_id,
            name,
            internal_chat_message_metadata_passthrough,
            ..
        } => ResponseItem::CustomToolCallOutput {
            id: header.copy_field(id)?,
            call_id: header.copy_field(call_id)?,
            name: header.copy_field(name)?,
            internal_chat_message_metadata_passthrough: header
                .copy_field(internal_chat_message_metadata_passthrough)?,
            output: FunctionCallOutputPayload::from_content_items(Vec::new()),
        },
        _ => return None,
    };
    serde_json::to_writer(&mut *size, &item).ok()?;
    let slot = AudioReference::Inline {
        audio_url: String::new(),
    };
    match (&source.item, &mut item) {
        (ResponseItem::Message { content, .. }, ResponseItem::Message { content: dest, .. }) => {
            let empty = ContentItem::InputAudio { audio: slot };
            *dest = size.copy_fitting_parts(content, |part, images| match part {
                ContentItem::InputAudio {
                    audio: AudioReference::Inline { .. },
                } => Some(&empty),
                ContentItem::InputImage { .. } if !images => None,
                _ => Some(part),
            })?;
        }
        (
            ResponseItem::FunctionCallOutput { output, .. },
            ResponseItem::FunctionCallOutput { output: dest, .. },
        )
        | (
            ResponseItem::CustomToolCallOutput { output, .. },
            ResponseItem::CustomToolCallOutput { output: dest, .. },
        ) => {
            let empty = FunctionCallOutputContentItem::InputAudio { audio: slot };
            dest.success = output.success;
            *dest.content_items_mut()? =
                size.copy_fitting_parts(output.content_items()?, |part, images| match part {
                    FunctionCallOutputContentItem::InputAudio {
                        audio: AudioReference::Inline { .. },
                    } => Some(&empty),
                    FunctionCallOutputContentItem::InputImage { .. } if !images => None,
                    _ => Some(part),
                })?;
        }
        _ => return None,
    }
    Some(ResponseItemEnvelope {
        item,
        metadata: source.metadata.clone(),
    })
}

// Count without allocating a serialized copy, and stop before cloning an oversized item.
struct BoundedSize {
    bytes: usize,
    max_bytes: usize,
}

impl BoundedSize {
    fn copy_field<T: Clone + serde::Serialize>(&mut self, field: &T) -> Option<T> {
        serde_json::to_writer(&mut *self, field).ok()?;
        Some(field.clone())
    }

    fn measure_envelope(&mut self, envelope: &ResponseItemEnvelope) -> serde_json::Result<()> {
        serde_json::to_writer(&mut *self, &envelope.item)?;
        serde_json::to_writer(&mut *self, &envelope.metadata)?;
        // ResponseItem serialization can omit reasoning content that cloning retains.
        // Charge it separately, conservatively counting serialized reasoning twice.
        if let ResponseItem::Reasoning { content, .. } = &envelope.item {
            serde_json::to_writer(&mut *self, content)?;
        }
        Ok(())
    }

    /// The empty array's brackets were charged with the outer item. Charge
    /// only the projected elements and the commas between them.
    fn copy_fitting_parts<'a, T: Clone + serde::Serialize>(
        &mut self,
        parts: &'a [T],
        project: impl Fn(&'a T, bool) -> Option<&'a T>,
    ) -> Option<Vec<T>> {
        let header = self.bytes;
        for images in [true, false] {
            self.bytes = header;
            let projected = parts.iter().filter_map(|part| project(part, images));
            let measured = projected.clone().enumerate().try_for_each(|(index, part)| {
                if index > 0 {
                    self.write_all(b",").ok()?;
                }
                serde_json::to_writer(&mut *self, part).ok()
            });
            if measured.is_some() {
                return Some(projected.cloned().collect());
            }
        }
        None
    }
}

impl Write for BoundedSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.max_bytes.saturating_sub(self.bytes) {
            return Err(io::Error::other(
                "review history item exceeds storage budget",
            ));
        }
        self.bytes += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
