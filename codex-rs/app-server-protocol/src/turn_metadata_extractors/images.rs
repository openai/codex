//! Retains display and lookup facts while leaving inline pixels on the original item.

use super::Records;
use crate::GeneratedImageRef;
use crate::ImageGenerationItem;
use crate::ThreadTurnMetadataGeneratedImage;
use crate::ThreadTurnMetadataRecord;

pub(super) fn collect(image: ImageGenerationItem, records: &mut Records) {
    let file_id = match image.image {
        GeneratedImageRef::File { file_id } => Some(file_id),
        GeneratedImageRef::Inline { .. } => None,
    };
    records.push(ThreadTurnMetadataRecord::GeneratedImage(
        ThreadTurnMetadataGeneratedImage {
            file_id,
            image_ref: None,
            generation_id: image.generation_id,
            status: image.status,
            saved_path: image.saved_path,
            saved_path_uri: image.saved_path_uri,
            has_panorama_prompt: image.revised_prompt.map(|mut prompt| {
                prompt.make_ascii_lowercase();
                prompt.contains("360")
                    || prompt.contains("equirectangular")
                    || prompt.contains("panorama")
            }),
            failure: image.failure,
            transparent_background: image.transparent_background,
        },
    ));
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
