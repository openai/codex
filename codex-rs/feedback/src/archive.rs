//! Atomic local feedback export with bounded contents and no file replacement.

use std::io;
use std::io::Write;
use std::path::Path;

use crate::FeedbackAttachment;
use crate::FeedbackAttachmentPath;
use crate::FeedbackRollouts;
use anyhow::Context;
use anyhow::Result;

pub(crate) enum Input<'a> {
    Owned(FeedbackAttachment),
    Path(&'a FeedbackAttachmentPath),
}
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

enum Role {
    Required,
    Images,
    Omissions,
}

pub(crate) struct Limits {
    pub max_bytes: usize,
    pub max_attachments: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: crate::MAX_DECODED_UPLOAD_BYTES,
            max_attachments: 128,
        }
    }
}

// Limit ZIP entry contents or the completed gzip stream before writing each chunk.
pub(super) struct BudgetWriter<W> {
    pub(super) inner: W,
    pub(super) remaining: usize,
    pub(super) limit_error: &'static str,
}

impl<W: Write> Write for BudgetWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let remaining = self
            .remaining
            .checked_sub(buffer.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::FileTooLarge, self.limit_error))?;
        self.inner.write_all(buffer)?;
        self.remaining = remaining;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(crate) fn save<'a>(
    path: &Path,
    report: &[u8],
    attachments: impl Iterator<Item = Input<'a>>,
    rollouts: FeedbackRollouts,
    limits: Limits,
) -> Result<()> {
    anyhow::ensure!(path.is_absolute(), "feedback save path must be absolute");
    anyhow::ensure!(!path.exists(), "feedback save path already exists");
    let parent = path.parent().context("feedback save path has no parent")?;
    let mut writer = BudgetWriter {
        inner: ZipWriter::new(tempfile::NamedTempFile::new_in(parent)?),
        remaining: limits.max_bytes,
        limit_error: "feedback archive exceeds the uncompressed size limit",
    };
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    writer.inner.start_file("report.json", options)?;
    writer.write_all(report)?;
    let FeedbackRollouts {
        selected,
        images,
        mut omissions,
    } = rollouts;
    let mut manifest = Vec::new();
    let has_omissions = omissions.is_some();
    let mut append = |attachment: Input<'_>, role: Role| -> Result<bool> {
        let optional = !matches!(role, Role::Required);
        let index = manifest.len();
        if optional && index == limits.max_attachments {
            return Ok(false);
        }
        // Inspect metadata before reading the next file or compressing its contents.
        anyhow::ensure!(
            index < limits.max_attachments,
            "feedback archive exceeds the attachment count limit"
        );
        let attachment = match attachment {
            Input::Owned(attachment) => attachment,
            Input::Path(path) => path.read_attachment(writer.remaining)
                .with_context(|| format!("failed to read selected attachment {}", path.path.display()))?
                .with_context(|| format!("selected attachment {} is missing, nonregular, or exceeds the remaining decoded size limit", path.path.display()))?,
        };
        let basename = attachment
            .filename
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .unwrap_or("attachment");
        // Numbered directories retain duplicate names without unsafe ZIP paths.
        let entry = format!("attachments/{index:04}/{basename}");
        manifest.push(serde_json::json!({
            "entry": entry,
            "filename": attachment.filename,
            "contentType": attachment.content_type,
        }));
        // Reserve a short explanation even when the full note cannot fit by count or bytes.
        if matches!(role, Role::Images) && has_omissions {
            manifest[index]["imageOmissions"] =
                serde_json::json!("Some rollout images were omitted.");
        }
        if optional
            && attachment.buffer.len() + serde_json::to_vec(&manifest)?.len() > writer.remaining
        {
            manifest.pop();
            return Ok(false);
        }
        writer.inner.start_file(&entry, options)?;
        writer.write_all(&attachment.buffer)?;
        Ok(true)
    };
    for input in attachments.chain(selected.into_iter().map(Input::Owned)) {
        append(input, Role::Required)?;
    }
    if let Some(images) = images
        && !append(Input::Owned(images), Role::Images)?
    {
        tracing::warn!("feedback archive limit reached; omitting rollout images");
        omissions = Some(FeedbackAttachment {
            filename: crate::ROLLOUT_IMAGE_OMISSIONS_FILENAME.to_string(),
            content_type: Some("text/plain".to_string()),
            buffer: b"All images omitted: feedback archive limit reached.".to_vec(),
        });
    }
    if let Some(omissions) = omissions {
        append(Input::Owned(omissions), Role::Omissions)?;
    }
    writer.inner.start_file("manifest.json", options)?;
    serde_json::to_writer(&mut writer, &manifest)?;
    let temporary = writer.inner.finish()?;
    temporary.as_file().sync_all()?;
    // Same-directory publication is atomic and must not replace an existing file.
    temporary
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
#[path = "archive_tests.rs"]
mod tests;
