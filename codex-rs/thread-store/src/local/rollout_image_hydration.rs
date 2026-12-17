//! Restores rollout images from the source database using the rollout's declared owner.

use std::io;
use std::path::Path;

use codex_rollout::RolloutImage;
use codex_rollout::RolloutImageFields;
use codex_rollout::RolloutItem;
use codex_rollout::UnavailableRolloutImages;
use codex_rollout::rollout_image_home;

use super::rollout_lineage::AncestorReads;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

/// Hydrate image references from their rollout's trusted source home and declared owner.
pub(super) async fn hydrate_history_images<'a>(
    codex_home: &Path,
    path: &Path,
    items: impl IntoIterator<Item = &'a mut RolloutItem>,
    reads: &AncestorReads,
) -> ThreadStoreResult<()> {
    let mut items: Vec<_> = items.into_iter().collect();
    let mut images = Vec::new();
    RolloutImageFields::Collect(&mut images).rollout(items.iter_mut().map(|item| &mut **item));
    let unavailable = hydrate_source(codex_home, Some(path), reads, images).await?;
    if !unavailable.is_empty() {
        RolloutImageFields::Unavailable(&unavailable).rollout(items);
    }
    Ok(())
}

/// Resolve ownership only for segments with private references. Inline items can
/// have no ordinal and need neither a source rollout nor a database.
pub(super) async fn hydrate_source(
    codex_home: &Path,
    path: Option<&Path>,
    reads: &AncestorReads,
    mut images: Vec<RolloutImage<'_>>,
) -> ThreadStoreResult<UnavailableRolloutImages> {
    images.retain(RolloutImage::is_reference);
    if images.is_empty() {
        return Ok(UnavailableRolloutImages::default());
    }
    let path = path.ok_or_else(|| ThreadStoreError::Internal {
        message: "image item is outside the rollout lineage".into(),
    })?;
    let source = async {
        let (canonical_path, home) = rollout_image_home(codex_home, path).await?;
        let owner = codex_rollout::rollout_image_owner(&canonical_path).await?;
        Ok((home, owner))
    };
    let (home, owner) = source.await.map_err(|err: io::Error| {
        if err.kind() == io::ErrorKind::NotFound {
            reads.record_failure(path);
        }
        ThreadStoreError::Internal {
            message: format!(
                "failed to resolve rollout image owner {}: {err}",
                path.display()
            ),
        }
    })?;
    codex_rollout::hydrate_rollout_image_fields(&home, owner, images)
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!(
                "failed to hydrate thread history images {}: {err}",
                path.display()
            ),
        })
}
