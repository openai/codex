//! Restores image payloads in a selected history page using each item's physical rollout.

use std::collections::BTreeMap;

use codex_app_server_protocol::DynamicToolCallOutputContentItem;
use codex_app_server_protocol::GeneratedImageRef;
use codex_app_server_protocol::ImageReference;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::UserInput;
use codex_rollout::RolloutImageFields;
use codex_rollout::UNAVAILABLE_IMAGE_TEXT;

use super::super::LocalThreadStore;
use super::super::rollout_image_hydration::hydrate_source;
use super::super::rollout_lineage::RolloutLineage;
use super::thread_history_error;
use crate::ThreadStoreResult;

/// Controls image loading for a local history read.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum ImageHydration {
    /// Resolve all private references before returning items.
    #[default]
    Eager,
    /// Leave user and generated images for projection into client-facing image references.
    DeferDisplay,
    /// Resolve only this content index, preserving the positions of missing siblings.
    Single(usize),
}

impl ImageHydration {
    /// Resolve display images now unless the caller will project public image references.
    pub fn for_display(defer_images: bool) -> Self {
        if defer_images {
            Self::DeferDisplay
        } else {
            Self::Eager
        }
    }
}

/// Batches typed references by segment so each distinct blob is read once per source.
pub(super) async fn hydrate_projected_payloads<'a>(
    store: &LocalThreadStore,
    lineage: &RolloutLineage,
    items: impl IntoIterator<Item = (Option<u64>, &'a mut ThreadItemPayload)>,
    images: ImageHydration,
) -> ThreadStoreResult<()> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (ordinal, item) in items {
        if images == ImageHydration::DeferDisplay
            && matches!(
                item,
                ThreadItemPayload::UserMessage { .. } | ThreadItemPayload::ImageGeneration(_)
            )
        {
            // Reject malformed private references even when the bytes will be read later.
            let mut fields = Vec::new();
            visit_projected_images(item, images, &mut RolloutImageFields::Collect(&mut fields));
            for field in fields {
                field.digest().map_err(thread_history_error)?;
            }
            continue;
        }
        let segment = ordinal.and_then(|ordinal| lineage.segment_index_for_ordinal(ordinal));
        groups.entry(segment).or_default().push(item);
    }

    for (segment, mut payloads) in groups {
        let mut fields = Vec::new();
        for item in &mut payloads {
            visit_projected_images(item, images, &mut RolloutImageFields::Collect(&mut fields));
        }
        let path = segment
            .and_then(|index| lineage.segments().get(index))
            .map(|segment| segment.rollout_path.as_path());
        let unavailable =
            hydrate_source(&store.config.codex_home, path, &lineage.reads, fields).await?;
        if !unavailable.is_empty() {
            for item in payloads {
                visit_projected_images(
                    item,
                    images,
                    &mut RolloutImageFields::Unavailable(&unavailable),
                );
            }
        }
    }
    Ok(())
}

/// Visits projected images in their enclosing parts so an unavailable image can become text.
fn visit_projected_images<'a>(
    item: &'a mut ThreadItemPayload,
    images: ImageHydration,
    fields: &mut RolloutImageFields<'a, '_>,
) {
    match item {
        ThreadItemPayload::UserMessage { content, .. } => {
            let parts = match images {
                ImageHydration::Single(index) => content.get_mut(index..=index).unwrap_or_default(),
                _ => content.as_mut_slice(),
            };
            fields.data_urls(
                parts,
                |part| match part {
                    UserInput::Image {
                        image: ImageReference::Inline { url },
                        ..
                    } => Some(url),
                    _ => None,
                },
                || UserInput::Text {
                    text: String::from(UNAVAILABLE_IMAGE_TEXT),
                    text_elements: Vec::new(),
                },
            );
        }
        ThreadItemPayload::ImageGeneration(item) => {
            if !matches!(images, ImageHydration::Single(index) if index != 0)
                && let GeneratedImageRef::Inline { result } = &mut item.image
            {
                fields.base64(result);
            }
        }
        _ if matches!(images, ImageHydration::Single(_)) => {}
        ThreadItemPayload::FunctionCallOutput { output, .. } => fields.function_output(output),
        ThreadItemPayload::DynamicToolCall {
            content_items: Some(content),
            ..
        } => {
            fields.data_urls(
                content,
                |part| match part {
                    DynamicToolCallOutputContentItem::InputImage { image_url } => Some(image_url),
                    _ => None,
                },
                || DynamicToolCallOutputContentItem::InputText {
                    text: String::from(UNAVAILABLE_IMAGE_TEXT),
                },
            );
        }
        _ => {}
    }
}
