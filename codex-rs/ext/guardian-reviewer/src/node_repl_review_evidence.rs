//! Bounded thread-scoped storage and immutable snapshots of host-captured REPL evidence.
//! Image eviction uses copy-on-write so captured snapshots remain unchanged.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_guardian_context::NodeReplContext;
use codex_guardian_context::NodeReplResponse;
use codex_guardian_context::NodeReplReviewEvidenceMode;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ImageReference;
use codex_protocol::user_input::UserInput;
use codex_protocol::user_input::UserInput::Image;
use codex_protocol::user_input::UserInput::Text;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_string::take_bytes_at_char_boundary;

use crate::prompt::guardian_truncate_text;

const MAX_PROVENANCE_BYTES: usize = 128;
pub const GUARDIAN_MAX_NODE_REPL_TOOL_RESULT_TOKENS: usize = 6_000;

fn retained_bytes(response: &NodeReplResponse) -> usize {
    std::mem::size_of::<NodeReplResponse>()
        .saturating_add(std::mem::size_of::<Arc<NodeReplResponse>>())
        .saturating_add(response.provenance.len())
        .saturating_add(
            response
                .items
                .capacity()
                .saturating_mul(std::mem::size_of::<UserInput>()),
        )
        .saturating_add(response.items.iter().fold(0_usize, |bytes, item| {
            bytes.saturating_add(match item {
                Text { text, .. } => text.len(),
                Image {
                    image: ImageReference::Inline { image_url },
                    ..
                } => image_url.len(),
                Image {
                    image: ImageReference::File { file_id },
                    ..
                } => file_id.len(),
                _ => 0,
            })
        }))
}

fn discard_images(response: &mut NodeReplResponse) -> usize {
    let before = retained_bytes(response);
    response.items.retain(|item| !matches!(item, Image { .. }));
    response.items.shrink_to_fit();
    before.saturating_sub(retained_bytes(response))
}

enum ReplResponseSource {
    CodeMode,
    Direct,
}

#[derive(Debug, Default)]
struct RetainedResponses {
    responses: VecDeque<Arc<NodeReplResponse>>,
    retained_bytes: usize,
}

#[derive(Debug, Default)]
struct NodeReplReviewEvidenceState {
    code_mode: RetainedResponses,
    direct: RetainedResponses,
    next_sequence: u64,
    image_capture_enabled: bool,
}

/// Bounded, thread-scoped evidence collected from `node_repl` or `cua_repl` calls.
#[derive(Debug, Default)]
pub struct NodeReplReviewEvidence(Mutex<NodeReplReviewEvidenceState>);

impl NodeReplReviewEvidence {
    pub const MAX_RETAINED_BYTES: usize = 8 * 1024 * 1024;

    /// Enables screenshot capture even when synchronous Guardian transcripts are disabled.
    pub fn enable_image_capture(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .image_capture_enabled = true;
    }

    pub fn image_capture_enabled(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .image_capture_enabled
    }

    /// Supplements direct tool history for the async scorer with Code Mode images, oldest first.
    pub fn images(&self) -> Vec<ContentItem> {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut seen_images = HashSet::new();
        state
            .code_mode
            .responses
            .iter()
            .flat_map(|response| &response.items)
            .filter_map(|item| match item {
                Image {
                    image: ImageReference::Inline { image_url },
                    detail,
                } if seen_images.insert(image_url) => Some(ContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: image_url.clone(),
                    },
                    detail: *detail,
                }),
                _ => None,
            })
            .collect()
    }

    pub fn record(&self, tool_name: &str, cell_id: &str, call_id: &str, mut items: Vec<UserInput>) {
        if !items.iter().any(|item| matches!(item, Image { .. })) {
            let text = items
                .into_iter()
                .filter_map(|item| match item {
                    Text { text, .. } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            items = Vec::from_iter((!text.is_empty()).then(|| text_input(text)));
        }
        let mut bounded_items = Vec::with_capacity(items.len());
        let mut rendered_text_tokens = 0_usize;
        let mut remaining_source_text_tokens = items
            .iter()
            .map(|item| match item {
                Text { text, .. } => approx_token_count(text),
                _ => 0,
            })
            .fold(0_usize, usize::saturating_add);
        for item in items {
            let Text { text, .. } = item else {
                if matches!(item, Image { .. }) {
                    bounded_items.push(item);
                }
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            remaining_source_text_tokens =
                remaining_source_text_tokens.saturating_sub(approx_token_count(&text));
            let remaining_tokens =
                GUARDIAN_MAX_NODE_REPL_TOOL_RESULT_TOKENS.saturating_sub(rendered_text_tokens);
            let reserved_tail_tokens = remaining_source_text_tokens.min(remaining_tokens / 2);
            let (text, _) = guardian_truncate_text(
                &text.replace("</", "<\\/"),
                remaining_tokens.saturating_sub(reserved_tail_tokens),
            );
            let text_tokens = approx_token_count(&text);
            if text_tokens <= remaining_tokens {
                rendered_text_tokens = rendered_text_tokens.saturating_add(text_tokens);
                bounded_items.push(text_input(text));
            }
        }

        self.record_response(
            ReplResponseSource::CodeMode,
            format!(
                "tool={} cell={} call={}",
                bounded_provenance(tool_name),
                bounded_provenance(cell_id),
                bounded_provenance(call_id)
            ),
            bounded_items,
        );
    }

    /// Retains screenshots from an accepted direct result for synchronous reviews.
    pub fn record_direct_images(&self, tool_name: &str, call_id: &str, images: Vec<UserInput>) {
        let tool_name = bounded_provenance(tool_name);
        let call_id = bounded_provenance(call_id);
        let provenance = format!("tool={tool_name} call={call_id}");
        self.record_response(ReplResponseSource::Direct, provenance, images);
    }

    fn record_response(
        &self,
        source: ReplResponseSource,
        provenance: String,
        items: Vec<UserInput>,
    ) {
        let mut evidence = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        evidence.next_sequence = evidence.next_sequence.saturating_add(1);
        let mut response = NodeReplResponse {
            sequence: evidence.next_sequence,
            provenance,
            items,
        };
        let state = match source {
            ReplResponseSource::CodeMode => &mut evidence.code_mode,
            ReplResponseSource::Direct => &mut evidence.direct,
        };
        if retained_bytes(&response) > Self::MAX_RETAINED_BYTES {
            discard_images(&mut response);
            if response.items.is_empty() {
                return;
            }
        }
        while state
            .retained_bytes
            .saturating_add(retained_bytes(&response))
            > Self::MAX_RETAINED_BYTES
        {
            if state.responses.front().is_some_and(|retained| {
                retained
                    .items
                    .iter()
                    .any(|item| matches!(item, Text { .. }))
            }) {
                let reclaimed = state
                    .responses
                    .iter_mut()
                    .find(|retained| {
                        retained
                            .items
                            .iter()
                            .any(|item| matches!(item, Image { .. }))
                    })
                    .map_or(0, |retained| discard_images(Arc::make_mut(retained)));
                state.retained_bytes = state.retained_bytes.saturating_sub(reclaimed);
                if reclaimed > 0 || discard_images(&mut response) > 0 {
                    if response.items.is_empty() {
                        return;
                    }
                    continue;
                }
            }
            let Some(evicted) = state.responses.pop_front() else {
                return;
            };
            state.retained_bytes = state
                .retained_bytes
                .saturating_sub(retained_bytes(&evicted));
        }
        state.retained_bytes = state
            .retained_bytes
            .saturating_add(retained_bytes(&response));
        state.responses.push_back(Arc::new(response));
    }

    pub fn snapshot_since(&self, reviewed_sequence: u64) -> Option<NodeReplReviewEvidenceSnapshot> {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.next_sequence <= reviewed_sequence {
            return None;
        }

        let mut responses = state
            .code_mode
            .responses
            .iter()
            .chain(&state.direct.responses)
            .filter(|response| response.sequence > reviewed_sequence)
            .cloned()
            .collect::<Vec<_>>();
        responses.sort_unstable_by_key(|response| response.sequence);
        let retained_since_review = u64::try_from(responses.len()).unwrap_or(u64::MAX);

        Some(NodeReplReviewEvidenceSnapshot {
            omitted_responses: state
                .next_sequence
                .saturating_sub(reviewed_sequence)
                .saturating_sub(retained_since_review),
            sequence: state.next_sequence,
            responses,
        })
    }
}

fn bounded_provenance(value: &str) -> String {
    let sanitized = take_bytes_at_char_boundary(value, MAX_PROVENANCE_BYTES)
        .replace(['\n', '\r', '[', ']', '='], "_")
        .replace("</", "<\\/");
    take_bytes_at_char_boundary(&sanitized, MAX_PROVENANCE_BYTES).to_string()
}

fn text_input(text: String) -> UserInput {
    UserInput::Text {
        text,
        text_elements: Vec::new(),
    }
}

pub struct NodeReplReviewEvidenceSnapshot {
    responses: Vec<Arc<NodeReplResponse>>,
    omitted_responses: u64,
    pub sequence: u64,
}

impl NodeReplReviewEvidenceSnapshot {
    pub fn context(&self, mode: NodeReplReviewEvidenceMode) -> NodeReplContext<'_> {
        NodeReplContext {
            budgeting: codex_guardian_context::ContextBudgeting::Fixed,
            responses: &self.responses,
            omitted_responses: self.omitted_responses,
            mode,
        }
    }
}

#[cfg(test)]
#[path = "node_repl_review_evidence_tests.rs"]
mod tests;
