//! Bounded image selection shared by Guardian consumers.
//! Keeps source order and evicts oldest images using the existing count/byte caps.
//! Byte caps cover inline URLs and file ID strings, not referenced file contents.
//! Consumers still choose source visibility and model-specific image detail.
//! Continuations compare prepared image references against their own admitted history.
//! Sync admission also applies prompt and model-window budgets.

use crate::ComposedContext;
use crate::ContextSection;
use crate::SectionContributor;
use crate::SectionError;
use crate::SectionInput;
use crate::SectionScope;
use crate::TruncationObservation;
use crate::composition::SectionContent;
use crate::composition::SectionDelivery;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::VecDeque;

const MAX_TRANSCRIPT_IMAGES: usize = 4;
const MAX_TRANSCRIPT_IMAGE_BYTES: usize = 8 * 1024 * 1024;

impl ComposedContext {
    /// Omits images already present in this conversation, ignoring image detail.
    /// The host supplies the reference its model will receive (for example, after resizing)
    /// and may normalize detail or reject an image. The original payload stays unchanged.
    /// Only admitted history proves delivery; images kept here are not committed yet.
    /// Returns the number of images retained in the prompt.
    pub fn retain_new_images<'a>(
        &mut self,
        history: impl IntoIterator<Item = &'a ResponseItem>,
        mut prepare: impl for<'image> FnMut(
            &'image ImageReference,
            &mut Option<ImageDetail>,
        ) -> Option<Cow<'image, ImageReference>>,
    ) -> usize {
        // Collect references only when an image needs checking; avoid hashing screenshot bytes.
        let retained_images = LazyCell::new(|| {
            let mut images = Vec::new();
            for item in history {
                let ResponseItem::Message { content, .. } = item else {
                    continue;
                };
                for item in content {
                    if let ContentItem::InputImage { image, .. } = item {
                        images.push(image);
                    }
                }
            }
            images
        });
        let mut image_count = 0;
        for section in &mut self.sections {
            let SectionDelivery::UserContent(items) = &mut section.delivery else {
                continue;
            };
            items.retain_mut(|item| {
                let SectionContent::Other(ContentItem::InputImage { image, detail }) =
                    &mut item.content
                else {
                    return true;
                };
                let Some(prepared) = prepare(image, detail) else {
                    self.truncations.push(TruncationObservation {
                        source: None,
                        component: section.id,
                        original_bytes: item.content.evidence_bytes(),
                        retained_bytes: 0,
                    });
                    return false;
                };
                let retain = !retained_images.contains(&prepared.as_ref());
                image_count += usize::from(retain);
                retain
            });
        }
        image_count
    }
}

/// Request-local image policy and a frozen view of captured REPL screenshots.
#[derive(Clone, Copy)]
pub struct TranscriptImageInput<'a> {
    pub enabled: bool,
    pub include_tool_outputs: bool,
    pub node_repl_images: &'a [ContentItem],
}

/// Selected images and byte omissions for the consumer's existing telemetry.
#[derive(Clone, Default, PartialEq)]
pub struct TranscriptImages {
    pub images: Vec<ContentItem>,
    /// Omitted inline payload or file ID bytes, not the size of referenced files.
    pub omitted_bytes: usize,
}

impl std::fmt::Debug for TranscriptImages {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscriptImages")
            .field("count", &self.images.len())
            .field("omitted_bytes", &self.omitted_bytes)
            .finish_non_exhaustive()
    }
}

impl TranscriptImages {
    /// Selects images without changing their detail or allocating a second history.
    pub fn collect<'a>(
        items: impl IntoIterator<Item = &'a ResponseItem>,
        input: TranscriptImageInput<'_>,
    ) -> Self {
        if !input.enabled {
            return TranscriptImages {
                images: Vec::new(),
                omitted_bytes: 0,
            };
        }

        let mut images = VecDeque::new();
        let mut image_reference_bytes = 0usize;
        let mut omitted_bytes = 0usize;
        let mut include_image = |image: &ImageReference, detail: Option<ImageDetail>| {
            let reference_bytes = match image {
                ImageReference::Inline { image_url } => image_url.len(),
                ImageReference::File { file_id } => file_id.len(),
            };
            if reference_bytes > MAX_TRANSCRIPT_IMAGE_BYTES {
                omitted_bytes = omitted_bytes.saturating_add(reference_bytes);
                return;
            }
            while images.len() >= MAX_TRANSCRIPT_IMAGES
                || image_reference_bytes + reference_bytes > MAX_TRANSCRIPT_IMAGE_BYTES
            {
                let Some(ContentItem::InputImage { image, .. }) = images.pop_front() else {
                    break;
                };
                let evicted_bytes = match image {
                    ImageReference::Inline { image_url } => image_url.len(),
                    ImageReference::File { file_id } => file_id.len(),
                };
                image_reference_bytes = image_reference_bytes.saturating_sub(evicted_bytes);
                omitted_bytes = omitted_bytes.saturating_add(evicted_bytes);
            }
            image_reference_bytes = image_reference_bytes.saturating_add(reference_bytes);
            images.push_back(ContentItem::InputImage {
                image: image.clone(),
                detail,
            });
        };

        for item in items {
            match item {
                ResponseItem::Message { role, content, .. }
                    if matches!(role.as_str(), "user" | "assistant") =>
                {
                    for item in content {
                        match item {
                            ContentItem::InputImage { image, detail } => {
                                include_image(image, *detail)
                            }
                            ContentItem::InputText { .. }
                            | ContentItem::InputAudio { .. }
                            | ContentItem::OutputText { .. } => {}
                        }
                    }
                }
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. }
                    if input.include_tool_outputs =>
                {
                    if let Some(content) = output.content_items() {
                        for item in content {
                            match item {
                                FunctionCallOutputContentItem::InputImage { image, detail } => {
                                    include_image(image, *detail)
                                }
                                FunctionCallOutputContentItem::InputText { .. }
                                | FunctionCallOutputContentItem::InputAudio { .. }
                                | FunctionCallOutputContentItem::EncryptedContent { .. } => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if input.include_tool_outputs {
            for image in input.node_repl_images {
                match image {
                    ContentItem::InputImage {
                        image: image @ ImageReference::Inline { .. },
                        detail,
                    } => include_image(image, *detail),
                    ContentItem::InputImage {
                        image: ImageReference::File { .. },
                        ..
                    }
                    | ContentItem::InputText { .. }
                    | ContentItem::InputAudio { .. }
                    | ContentItem::OutputText { .. } => {}
                }
            }
        }

        TranscriptImages {
            images: images.into_iter().collect(),
            omitted_bytes,
        }
    }
}

pub(crate) struct TranscriptImagesSection;
impl SectionContributor for TranscriptImagesSection {
    fn scope(&self) -> SectionScope {
        SectionScope::Shared
    }
    fn contribute(&self, input: &SectionInput<'_>) -> Result<Option<ContextSection>, SectionError> {
        Ok(input.images.map(|images| {
            ContextSection::TranscriptImages(TranscriptImages::collect(
                input.history.items(),
                images,
            ))
        }))
    }
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
