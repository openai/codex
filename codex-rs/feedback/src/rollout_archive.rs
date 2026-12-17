//! Builds the bounded rollout attachment for feedback uploads. Retry without
//! optional images before falling back to individual attachments.

use crate::archive::BudgetWriter;
use std::collections::HashSet;
use std::io;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::Write;

use anyhow::Context;
use anyhow::Result;
use flate2::Compression;
use flate2::write::GzEncoder;

use crate::FeedbackAttachment;
use crate::FeedbackAttachmentPath;
use crate::FeedbackRollouts;

fn upload_archive<'a>(
    headers: &sentry::protocol::EnvelopeHeaders,
    paths: &[&FeedbackAttachmentPath],
    rollouts: impl IntoIterator<Item = &'a FeedbackAttachment>,
    max_bytes: usize,
) -> Result<Option<FeedbackAttachment>> {
    // Spool while reading potentially large input files. Only materialize the
    // completed archive after releasing those buffers.
    let writer = BudgetWriter {
        inner: BufWriter::new(tempfile::tempfile()?),
        remaining: max_bytes,
        limit_error: "compressed rollout archive exceeds the size limit",
    };
    let mut archive = tar::Builder::new(GzEncoder::new(writer, Compression::default()));
    let mut filenames = HashSet::new();
    for path in paths {
        match path.read_attachment(max_bytes) {
            Ok(Some(rollout)) => append_rollout(&mut archive, &mut filenames, &rollout, max_bytes)?,
            Ok(None) => {} // The attachment reader already logs oversized or nonregular files.
            Err(error) => tracing::error!(%error, "failed to read rollout; skipping attachment"),
        }
    }
    for rollout in rollouts {
        append_rollout(&mut archive, &mut filenames, rollout, max_bytes)?;
    }
    if filenames.is_empty() {
        return Ok(None);
    }
    let output = archive.into_inner()?.finish()?;
    let mut file = output.inner.into_inner()?;
    file.rewind()?;
    let mut buffer = Vec::with_capacity(max_bytes - output.remaining);
    file.read_to_end(&mut buffer)?;
    let attachment = FeedbackAttachment {
        filename: "rollouts.tar.gz".into(),
        content_type: Some("application/gzip".into()),
        buffer,
    };
    // Measure framing without copying the archive. Account for the extra decimal
    // digits when the empty attachment's length becomes nonzero.
    let mut envelope = sentry::protocol::Envelope::new().with_headers(headers.clone());
    envelope.add_item(sentry::protocol::Attachment {
        filename: attachment.filename.clone(),
        content_type: attachment.content_type.clone(),
        ..Default::default()
    });
    let mut framing = Vec::new();
    envelope.to_writer(&mut framing)?;
    let archive_bytes = attachment.buffer.len();
    let envelope_bytes =
        framing.len() + archive_bytes + archive_bytes.checked_ilog10().unwrap_or(0) as usize;
    anyhow::ensure!(
        envelope_bytes <= max_bytes,
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            "rollout archive envelope exceeds the size limit"
        )
    );
    Ok(Some(attachment))
}

pub(super) fn upload_rollouts<'a>(
    headers: &sentry::protocol::EnvelopeHeaders,
    rollout_paths: Vec<&'a FeedbackAttachmentPath>,
    rollouts: FeedbackRollouts,
    max_bytes: usize,
) -> Box<dyn Iterator<Item = Result<FeedbackAttachment>> + 'a> {
    let FeedbackRollouts {
        selected,
        images,
        omissions,
    } = rollouts;
    let files = selected.iter().chain(&images).chain(&omissions);
    let mut archive = upload_archive(headers, &rollout_paths, files, max_bytes);
    // A compressible rollout can fit in the tar but exceed the individual envelope
    // limit. Keep the archive when only the optional image data puts it over budget.
    if let Err(error) = &archive
        && error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::FileTooLarge)
        && (images.is_some() || omissions.is_some())
    {
        tracing::warn!(%error, "retrying rollout archive without optional images");
        archive = upload_archive(headers, &rollout_paths, &selected, max_bytes);
    }
    match archive {
        Ok(archive) => Box::new(archive.into_iter().map(Ok)),
        Err(error) => {
            tracing::error!(%error, "rollout archiving failed; uploading individual attachments");
            let buffered = selected.into_iter().chain(images).chain(omissions).map(Ok);
            let paths = rollout_paths.into_iter().map(move |path| {
                path.read_attachment(max_bytes)?
                    .context("feedback attachment is not a regular file or exceeds the size limit")
            });
            Box::new(buffered.chain(paths))
        }
    }
}

fn append_rollout<W: Write>(
    archive: &mut tar::Builder<W>,
    filenames: &mut HashSet<String>,
    rollout: &FeedbackAttachment,
    max_bytes: usize,
) -> Result<()> {
    if rollout.buffer.len() > max_bytes {
        tracing::error!(
            bytes = rollout.buffer.len(),
            max_bytes,
            "rollout skipped: size limit exceeded"
        );
        return Ok(());
    }
    let mut filename = rollout.filename.clone();
    if rollout.filename.is_empty()
        || matches!(rollout.filename.as_str(), "." | "..")
        || rollout.filename.contains(['/', '\\', ':'])
        || filenames.contains(&rollout.filename)
    {
        if rollout.content_type.as_deref() != Some(crate::ROLLOUT_CONTENT_TYPE) {
            tracing::error!("rollout skipped: invalid or duplicate archive filename");
            return Ok(());
        }
        // Trusted custom rollouts can share a basename or use names unsafe in a tar.
        let mut index = filenames.len();
        loop {
            filename = format!("custom-rollout-{index}.jsonl");
            if !filenames.contains(&filename) {
                break;
            }
            index += 1;
        }
    }
    let mut header = tar::Header::new_gnu();
    header.set_size(rollout.buffer.len() as u64);
    header.set_mode(0o600);
    header.set_mtime(0);
    header.set_entry_type(tar::EntryType::Regular);
    archive
        .append_data(&mut header, &filename, rollout.buffer.as_slice())
        .context("failed to write rollout archive")?;
    filenames.insert(filename);
    Ok(())
}
