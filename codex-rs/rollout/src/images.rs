//! Converts inline rollout images to content hashes and restores owner-authorized bytes.

use crate::RolloutImageDb;
use crate::RolloutImageOwner;
use crate::RolloutItem;
use crate::is_rollout_image_reference;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_utils_image::image_dimensions;
use envelope::Image;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::OnceCell;

#[path = "image_envelope.rs"]
pub(crate) mod envelope;
pub(crate) const IMAGE_REFERENCE_PREFIX: &str = "@codex-rollout-image:";
const IMAGE_WRITE_BATCH_BYTES: usize = 16 * 1024 * 1024;
const MAX_RECORD_IMAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
enum ImageRepresentation {
    DataUrl,
    ReplaySource,
    Base64,
}

impl ImageRepresentation {
    fn accepts(self, prefix: &str) -> bool {
        match self {
            Self::Base64 => prefix.is_empty(),
            Self::ReplaySource => prefix == "data:application/octet-stream;base64,",
            Self::DataUrl => prefix
                .strip_prefix("data:")
                .and_then(|p| p.strip_suffix(";base64,"))
                .is_some_and(valid_image_mime),
        }
    }

    fn inline_parts(self, value: &str) -> Option<(&str, &str)> {
        if matches!(self, Self::Base64) {
            return (!value.is_empty() && !value.contains(':')).then_some(("", value));
        }
        let (prefix, encoded) = value.split_at(value.find(',')? + 1);
        self.accepts(prefix).then_some((prefix, encoded))
    }
}

/// An image field that stores either a data URL or bare base64.
pub struct RolloutImage<'a> {
    value: &'a mut Arc<str>,
    representation: ImageRepresentation,
}

impl<'a> RolloutImage<'a> {
    /// Borrows an inline data URL or its on-disk reference.
    fn data_url(value: &'a mut Arc<str>) -> Self {
        Self {
            value,
            representation: ImageRepresentation::DataUrl,
        }
    }

    /// Borrows a generated image whose wire format is bare base64.
    fn base64(value: &'a mut Arc<str>) -> Self {
        Self {
            value,
            representation: ImageRepresentation::Base64,
        }
    }

    /// Returns the digest when this field contains a valid image reference.
    pub fn digest(&self) -> io::Result<Option<&str>> {
        Ok(Image::parse(self.value, self.representation)?.map(|image| image.digest))
    }

    /// Reports whether this field contains a private projection token.
    pub fn is_reference(&self) -> bool {
        is_rollout_image_reference(self.value.as_bytes())
    }
}

/// Reports whether a rollout batch contains user images or generated image payloads.
pub(crate) fn rollout_items_contain_externalizable_images<'a>(
    items: impl IntoIterator<Item = &'a mut RolloutItem>,
) -> bool {
    rollout_images(items)
        .into_iter()
        .any(|image| image.representation.inline_parts(image.value).is_some())
}

/// Collects the image references in a batch of rollout items.
pub fn rollout_image_references(items: &mut [RolloutItem]) -> Vec<RolloutImage<'_>> {
    let mut images = rollout_images(items);
    images.retain(RolloutImage::is_reference);
    images
}

/// Stores each distinct image once and records which rollout owns it.
pub async fn externalize_rollout_images(
    codex_home: &Path,
    owner: RolloutImageOwner,
    items: &mut [RolloutItem],
) -> io::Result<()> {
    let db = OnceCell::new();
    let result = externalize_with_db(
        codex_home,
        &codex_state::rollout_images::standalone_config(codex_home)?,
        &db,
        owner,
        items,
    )
    .await;
    // The caller may immediately reopen this database in another process. Dropping
    // the pool alone does not wait for its SQLite worker to release the sidecars.
    if let Some(db) = db.into_inner() {
        db.close().await;
    }
    result
}

pub(crate) async fn externalize_with_db(
    codex_home: &Path,
    sqlite: &codex_state::SqliteConfig,
    db: &OnceCell<RolloutImageDb>,
    owner: RolloutImageOwner,
    items: &mut [RolloutItem],
) -> io::Result<()> {
    // Only hold the writer lock while storing prepared bytes. As with a failed
    // rollout append, thread cleanup releases earlier batches if a later one fails.
    let store_batch = async |payloads: Vec<(String, Vec<u8>)>| -> io::Result<()> {
        let db = db
            .get_or_try_init(|| RolloutImageDb::create(codex_home, sqlite))
            .await?;
        let mut write = db.start_write(owner).await?;
        for (digest, bytes) in payloads {
            write.store(&digest, bytes).await?;
        }
        write.commit().await
    };
    let mut dimensions_by_digest = HashMap::new();
    let mut staged_bytes = 0;
    let mut remaining = MAX_RECORD_IMAGE_BYTES;
    let mut replacements = Vec::new();
    let mut payloads = Vec::new();
    for RolloutImage {
        value: image,
        representation,
    } in rollout_images(items)
    {
        let Some((prefix, encoded)) = representation.inline_parts(image) else {
            continue;
        };
        let capacity = base64::decoded_len_estimate(encoded.len());
        if encoded.is_empty() || capacity > remaining {
            continue;
        }
        // Larger single images get a batch of their own.
        if !payloads.is_empty() && staged_bytes + capacity > IMAGE_WRITE_BATCH_BYTES {
            store_batch(std::mem::take(&mut payloads)).await?;
            staged_bytes = 0;
        }
        // Decode and hash off the async runtime. The encoded payload is the suffix
        // of either a data URL or a bare base64 string, so share the original allocation.
        let input = Arc::clone(image);
        let start = input.len() - encoded.len();
        let Some((digest, bytes)) = tokio::task::spawn_blocking(move || {
            let bytes = STANDARD.decode(&input.as_bytes()[start..]).ok()?;
            let digest = blake3::hash(&bytes).to_hex().to_string();
            Some((digest, bytes))
        })
        .await
        .map_err(io::Error::other)?
        else {
            continue;
        };
        remaining -= bytes.len();
        let dimensions = dimensions_by_digest
            .entry(digest.clone())
            .or_insert_with(|| {
                staged_bytes += bytes.capacity();
                let dimensions = image_dimensions(&bytes);
                payloads.push((digest.clone(), bytes));
                dimensions
            });
        let reference = Image {
            pointer: "",
            digest: &digest,
            prefix,
            dimensions: *dimensions,
        }
        .token()?;
        replacements.push((image, reference));
    }

    if !payloads.is_empty() {
        store_batch(payloads).await?;
    }
    // Publish references only after all batches have committed.
    for (image, reference) in replacements {
        *image = reference;
    }
    Ok(())
}

/// Restores each selected field as its owner-authorized bytes become available. The caller
/// projects missing payloads into their enclosing content type and discards the batch on error.
pub async fn hydrate_rollout_image_fields(
    codex_home: &Path,
    owner: RolloutImageOwner,
    fields: Vec<RolloutImage<'_>>,
) -> io::Result<UnavailableRolloutImages> {
    restore_fields(Some(codex_home), owner, fields).await
}

pub(crate) async fn restore_fields(
    home: Option<&Path>,
    owner: RolloutImageOwner,
    mut fields: Vec<RolloutImage<'_>>,
) -> io::Result<UnavailableRolloutImages> {
    fields.retain(RolloutImage::is_reference);
    let mut unavailable = UnavailableRolloutImages::default();
    if fields.is_empty() {
        return Ok(unavailable);
    }

    let db = match home {
        Some(home) => RolloutImageDb::open_read_only(home)
            .await
            .inspect_err(
                |error| tracing::warn!(kind = ?error.kind(), "rollout image store unavailable"),
            )
            .ok(),
        None => None,
    };
    let mut images = HashMap::<String, HashMap<String, Arc<str>>>::new();
    for field in fields {
        let replay = matches!(field.representation, ImageRepresentation::ReplaySource);
        let (digest, prefix) = match Image::parse(field.value, field.representation) {
            Ok(Some(image)) => (image.digest, image.prefix),
            Ok(None) => continue,
            Err(_) if replay => {
                unavailable.invalid_replay_sources += 1;
                continue;
            }
            Err(error) => return Err(error),
        };
        if unavailable.digests.contains(digest) {
            continue;
        }

        if let Some(variants) = images.get_mut(digest)
            && let Some((first_prefix, first)) = variants.iter().next()
        {
            // Reuse the encoded bytes even when the same payload has several MIME types.
            if !variants.contains_key(prefix) {
                let encoded = &first[first_prefix.len()..];
                variants.insert(prefix.to_owned(), Arc::from(format!("{prefix}{encoded}")));
            }
            *field.value = Arc::clone(&variants[prefix]);
            continue;
        }
        let Some(db) = &db else {
            unavailable.digests.insert(digest.to_owned());
            continue;
        };
        let bytes = match db.load(owner, digest, MAX_RECORD_IMAGE_BYTES as u64).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() != io::ErrorKind::InvalidData => {
                unavailable.digests.insert(digest.to_owned());
                continue;
            }
            Err(_) if replay => {
                unavailable.invalid_replay_sources += 1;
                continue;
            }
            Err(error) => return Err(error),
        };
        let prefix = prefix.to_owned();
        let (prefix, value) = tokio::task::spawn_blocking(move || {
            let mut value = String::with_capacity(prefix.len() + bytes.len().div_ceil(3) * 4);
            value.push_str(&prefix);
            STANDARD.encode_string(bytes, &mut value);
            (prefix, Arc::<str>::from(value))
        })
        .await
        .map_err(io::Error::other)?;
        images.insert(
            digest.to_owned(),
            HashMap::from([(prefix, Arc::clone(&value))]),
        );
        *field.value = value;
    }
    if !unavailable.is_empty() {
        tracing::warn!(thread_id = %owner.thread_id, missing_images = unavailable.digests.len(),
            invalid_replay_sources = unavailable.invalid_replay_sources,
            "historical rollout images unavailable");
    }
    Ok(unavailable)
}

#[path = "image_fields.rs"]
mod image_fields;
pub use image_fields::RolloutImageFields;
pub use image_fields::UnavailableRolloutImages;
use image_fields::rollout_images;

/// Returns display hints for a stored image without reading its bytes.
pub fn rollout_image_dimensions(value: &str) -> Option<[u32; 2]> {
    let image: Image<'_> =
        serde_json::from_str(value.strip_prefix(IMAGE_REFERENCE_PREFIX)?).ok()?;
    image.dimensions.filter(|size| !size.contains(&0))
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Restricts image media subtypes to safe, unambiguous ASCII token characters.
fn valid_image_mime(value: &str) -> bool {
    fn token(subtype: &str) -> bool {
        !subtype.is_empty()
            && subtype
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
    }
    let Some(media) = value.strip_prefix("image/") else {
        return false;
    };
    let mut parts = media.split(';');
    parts.next().is_some_and(token)
        && parts.all(|parameter| {
            parameter
                .split_once('=')
                .is_some_and(|(name, value)| token(name) && token(value))
        })
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
