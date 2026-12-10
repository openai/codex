//! Whole entries that share one developer message. Only the selected suffix
//! reaches the wire. Each entry keeps its delivery proof across text part splits.

use crate::budget::ByteCount;
use crate::composition::bounded_text_parts;
use crate::composition::content_message;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::input_text;
use codex_protocol::protocol::TruncationPolicy;

#[derive(Clone, PartialEq)]
pub(crate) struct DeveloperMessage {
    intro: ContentItem,
    entries: Vec<DeveloperEntry>,
}

#[derive(Clone, PartialEq)]
struct DeveloperEntry {
    parts: Vec<ContentItem>,
    review_id: Option<ResponseItemId>,
    suffix_bytes: usize,
    tokens: usize,
}

impl DeveloperMessage {
    pub fn new<'a>(
        intro: &'static str,
        entries: impl DoubleEndedIterator<Item = (&'a str, Option<ResponseItemId>)>,
    ) -> Self {
        let intro = input_text(intro);
        let mut suffix_bytes = ByteCount::item(&content_message("developer", vec![intro.clone()]));
        let mut suffix_tokens = 0;
        let mut prepared = Vec::new();
        // Required entries are selected newest first. Charge the shared intro once
        // and round each complete suffix, including the separators between parts.
        for (text, review_id) in entries.rev() {
            let parts = bounded_text_parts(text).map(input_text).collect::<Vec<_>>();
            for part in &parts {
                suffix_bytes +=
                    1 + ByteCount::measure(|writer| serde_json::to_writer(writer, part));
            }
            let total = TruncationPolicy::Bytes(suffix_bytes).token_budget();
            prepared.push(DeveloperEntry {
                parts,
                review_id,
                suffix_bytes,
                tokens: total - suffix_tokens,
            });
            suffix_tokens = total;
        }
        prepared.reverse();
        Self {
            intro,
            entries: prepared,
        }
    }

    pub fn entry_tokens(&self) -> impl Iterator<Item = usize> + '_ {
        self.entries.iter().map(|entry| entry.tokens)
    }

    pub fn retain_suffix(&mut self, selected: impl Fn(usize) -> bool) {
        let count = self.entries.len();
        let first = (0..count).position(selected).unwrap_or(count);
        self.entries.drain(..first);
    }

    pub fn wire_bytes(&self) -> usize {
        self.entries.first().map_or(0, |entry| entry.suffix_bytes)
    }

    pub fn content(&self) -> impl Iterator<Item = &ContentItem> {
        std::iter::once(&self.intro).chain(self.entries.iter().flat_map(|entry| &entry.parts))
    }

    pub fn into_message(self) -> ResponseItemEnvelope {
        let mut metadata = CodexHarnessMetadata::default();
        let mut content = vec![self.intro];
        for entry in self.entries {
            content.extend(entry.parts);
            metadata.guardian_review_ids.extend(entry.review_id);
        }
        ResponseItemEnvelope {
            item: content_message("developer", content),
            metadata: (!metadata.guardian_review_ids.is_empty()).then_some(metadata),
        }
    }
}
