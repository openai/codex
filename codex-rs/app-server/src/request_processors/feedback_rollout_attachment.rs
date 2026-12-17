//! Safely prepares image-backed rollout files for consented feedback uploads.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use super::feedback_rollout_history::FeedbackHistory;
use super::feedback_rollout_history::read_history_base_attachments;

use codex_feedback::FeedbackAttachment;
use codex_feedback::FeedbackAttachmentPath;
use tracing::warn;

const MAX_FEEDBACK_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// Snapshots selected rollouts and bundles the images referenced by those exact bytes.
pub(super) async fn prepare_feedback_rollout_attachments(
    codex_home: &Path,
    rollout_paths: Vec<FeedbackAttachmentPath>,
    mut history: FeedbackHistory,
    rollouts: &mut codex_feedback::FeedbackRollouts,
    mut upload_paths: Option<&mut Vec<FeedbackAttachmentPath>>,
    mut remaining_snapshot_bytes: usize,
) -> io::Result<()> {
    let mut failure = None;
    let mut report = |error: io::Error| {
        warn!(%error, "could not prepare a feedback rollout attachment");
        failure = Some(error);
    };
    let mut snapshots = Vec::new();
    let mut deferred = false;
    for attachment in rollout_paths {
        let result = tokio::task::spawn_blocking(move || {
            let file = attachment.read_rollout_attachment(remaining_snapshot_bytes)?;
            Ok::<_, io::Error>((attachment, file))
        })
        .await
        .map_err(io::Error::other)
        .flatten();
        match result {
            Ok((attachment, Some(snapshot))) => {
                remaining_snapshot_bytes -= snapshot.buffer.len();
                snapshots.push((attachment.path, snapshot));
            }
            Ok((attachment, None)) => {
                // Uploads can fit more after gzip. Let the archiver read this selected
                // file under its per-file limit, without collecting images from a
                // separate read. Never defer a partial ancestor as a whole file.
                if let Some(paths) = upload_paths.as_mut()
                    && remaining_snapshot_bytes < codex_feedback::MAX_DECODED_UPLOAD_BYTES
                {
                    paths.push(attachment);
                    deferred = true;
                } else {
                    report(io::Error::other(format!(
                        "selected attachment {} is missing or too large",
                        attachment.path.display()
                    )));
                }
            }
            Err(error) => report(error),
        }
    }

    // Only a discoverable, complete snapshot can stand in for the inherited prefix.
    // A custom copy may have the same header but a different name or byte range.
    history.prefixes.retain(|(path, end)| {
        let id = codex_rollout::rollout_id_from_path(path);
        !snapshots.iter().any(|(_, file)| {
            id.is_some()
                && file.buffer.len() >= *end
                && file.content_type.as_deref() == Some(codex_feedback::ROLLOUT_CONTENT_TYPE)
                && codex_rollout::rollout_id_from_path(Path::new(&file.filename)) == id
        })
    });
    for (path, prefix) in
        read_history_base_attachments(history.prefixes, remaining_snapshot_bytes).await
    {
        remaining_snapshot_bytes -= prefix.buffer.len();
        snapshots.push((path, prefix));
    }
    let mut remaining_blob_bytes = MAX_FEEDBACK_IMAGE_BYTES.min(remaining_snapshot_bytes);
    let mut images = codex_rollout::FeedbackImages::default();
    let mut omissions = Vec::new();
    if history.omitted_external_parent {
        omissions
            .push("Parent history outside the configured Codex home was not included.".to_string());
    }
    if deferred {
        omissions.push(
            "Images were not collected for selected rollouts that could not be snapshotted."
                .to_string(),
        );
    }
    for (path, snapshot) in &mut snapshots {
        if snapshot.content_type.as_deref() != Some(codex_feedback::ROLLOUT_CONTENT_TYPE) {
            continue;
        }
        let mut omit = |detail: String| {
            // Bound the diagnostic even if the input contains many distinct bad references.
            if omissions.len() < 64 {
                omissions.push(format!("{}: {detail}", snapshot.filename));
            } else if omissions.len() == 64 {
                omissions.push("Additional image omissions are not listed.".to_string());
            }
        };
        // A snapshot can be as large as the report budget. Move the bytes to the
        // blocking pool for the JSON scan and return the same buffer for upload.
        let buffer = std::mem::take(&mut snapshot.buffer);
        let digests;
        (snapshot.buffer, digests) = tokio::task::spawn_blocking(move || {
            let mut digests = BTreeSet::new();
            for raw in buffer.split(|byte| *byte == b'\n') {
                let Ok(mut line) = codex_rollout::parse_rollout_line_bytes(raw) else {
                    continue;
                };
                // The envelope decoder already validates the digest and typed image slot.
                for image in
                    codex_rollout::rollout_image_references(std::slice::from_mut(&mut line.item))
                {
                    if let Ok(Some(digest)) = image.digest() {
                        digests.insert(digest.to_owned());
                    }
                }
            }
            (buffer, digests)
        })
        .await
        .map_err(io::Error::other)?;
        if digests.is_empty() {
            continue;
        }
        let (db, owner) = match open_image_source(codex_home, path, &snapshot.buffer).await {
            Ok(source) => source,
            Err(error) => {
                for digest in digests {
                    omit(format!("{digest}: {error}"));
                }
                continue;
            }
        };
        for digest in digests {
            if let Err(error) = images
                .include(&db, owner, &digest, &mut remaining_blob_bytes)
                .await
            {
                omit(format!("{digest}: {error}"));
            }
        }
    }
    rollouts
        .selected
        .extend(snapshots.into_iter().map(|(_, file)| file));
    match images.into_database(remaining_snapshot_bytes).await {
        Ok(Some(buffer)) => {
            rollouts.images = Some(FeedbackAttachment {
                filename: codex_feedback::ROLLOUT_IMAGES_FILENAME.to_string(),
                content_type: Some("application/vnd.sqlite3".to_string()),
                buffer,
            })
        }
        Ok(None) => {}
        Err(error) => omissions.push(format!(
            "All images omitted: could not create the image database: {error}"
        )),
    }
    if !omissions.is_empty() {
        rollouts.omissions = Some(FeedbackAttachment {
            filename: codex_feedback::ROLLOUT_IMAGE_OMISSIONS_FILENAME.to_string(),
            content_type: Some("text/plain".to_string()),
            buffer: omissions.join("\n").into_bytes(),
        });
    }
    failure.map_or(Ok(()), Err)
}

/// Uses the owner from the exact bytes being attached and the database from its source home.
async fn open_image_source(
    codex_home: &Path,
    path: &Path,
    snapshot: &[u8],
) -> io::Result<(
    codex_rollout::RolloutImageDb,
    codex_rollout::RolloutImageOwner,
)> {
    let meta = codex_rollout::read_session_meta_from_bytes(path, snapshot)?.meta;
    let (_, home) = codex_rollout::rollout_image_home(codex_home, path).await?;
    let db = codex_rollout::RolloutImageDb::open_read_only(&home).await?;
    Ok((
        db,
        codex_rollout::RolloutImageOwner::new(meta.session_id, meta.id),
    ))
}

#[cfg(test)]
#[path = "feedback_rollout_attachment_tests.rs"]
mod tests;
