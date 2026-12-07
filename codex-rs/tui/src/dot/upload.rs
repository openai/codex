//! Send local images and resolve authorized room previews. File IDs are reusable only for the same room and bytes.

use super::Client;
use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use image::ImageFormat;
use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;
use std::path::Path;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub(crate) const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
pub(crate) const MAX_IMAGES: usize = 10;

/// Keep only a compact raster of the exact bytes sent. Identity comparisons
/// keep message reconciliation cheap and invalidate layout when pixels change.
#[derive(Clone)]
pub(crate) struct Preview {
    pub(crate) pixels: std::sync::Arc<crate::image_decode::Preview>,
    pub(crate) name: Option<std::sync::Arc<str>>,
}

impl Preview {
    pub(crate) fn new(image: image::DynamicImage, name: Option<String>) -> Self {
        let size = (image.width(), image.height());
        Self {
            pixels: std::sync::Arc::new(crate::image_decode::Preview { image, size }),
            name: name.map(Into::into),
        }
    }
}

impl PartialEq for Preview {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.pixels, &other.pixels) && self.name == other.name
    }
}
impl Eq for Preview {}

/// Metadata can still name a file whose pixels this terminal cannot decode.
#[derive(Clone)]
pub(crate) enum ReceivedFile {
    Image(Preview),
    Label(String),
}

/// Owned by the room, so cancelling an offscreen GET cannot shorten server backoff.
pub(crate) type RetryDeadline = tokio::sync::watch::Sender<Option<codex_http_client::RetryAfter>>;

/// One budget across sends, downloads and room switches in a Dot session.
#[derive(Clone)]
pub(crate) struct PreviewDecoder(std::sync::Arc<tokio::sync::Semaphore>);

impl Default for PreviewDecoder {
    fn default() -> Self {
        Self(std::sync::Arc::new(tokio::sync::Semaphore::new(
            /*permits*/ 2,
        )))
    }
}

impl PreviewDecoder {
    /// Reserve capacity before copying upload bytes. Neither waiting for a
    /// decoder nor decoding an image should block delivery or another send.
    fn decode_upload(
        &self,
        bytes: &[u8],
        name: &str,
    ) -> Option<tokio::task::JoinHandle<Option<Preview>>> {
        let permit = self.0.clone().try_acquire_owned().ok()?;
        Some(Self::decode(permit, bytes.to_vec(), Some(name.to_owned())))
    }

    fn decode(
        permit: tokio::sync::OwnedSemaphorePermit,
        bytes: Vec<u8>,
        name: Option<String>,
    ) -> tokio::task::JoinHandle<Option<Preview>> {
        tokio::task::spawn_blocking(move || {
            // Cancellation cannot interrupt a blocking decoder. The worker owns the slot.
            let _permit = permit;
            let format = image::guess_format(&bytes).ok()?;
            let image = crate::image_decode::decode_preview(&bytes, format).ok()?;
            let small = image.thumbnail(/*max_width*/ 384, /*max_height*/ 96);
            Some(Preview::new(small.into_rgba8().into(), name))
        })
    }
}

#[derive(Clone)]
pub(crate) struct UploadedImage {
    pub id: String,
    digest: [u8; 32],
}

#[derive(Deserialize)]
struct UploadResponse {
    id: String,
}

/// Credentials are only for the exact content endpoint on our configured backend.
/// Signed storage URLs use a separate pool without cookies, redirects or URL logging.
enum Download {
    Content(url::Url),
    Storage(url::Url),
}

/// Ignore malformed hints in messages. File metadata must positively identify an image.
pub(crate) fn is_image_type(mime: &str) -> Option<bool> {
    let (kind, subtype) = mime.split(';').next()?.trim().split_once('/')?;
    [kind, subtype]
        .into_iter()
        .all(|part| {
            part.len() <= 127
                && part
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
        })
        .then(|| kind.eq_ignore_ascii_case("image"))
}

fn download_location(base: &str, link: &str) -> Option<Download> {
    let mut base = url::Url::parse(base).ok()?;
    if link.starts_with("//") || link.contains('\\') {
        return None;
    }
    // Relative links start inside the configured API directory.
    base.set_path(&format!("{}/", base.path().trim_end_matches('/')));
    let url = base.join(link).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let first_party = url.scheme() == "https"
        && url.port().is_none()
        && url.host_str().is_some_and(|host| {
            matches!(host, "chatgpt.com" | "chatgpt-staging.com")
                || host.ends_with(".chatgpt-staging.com")
        });
    if url.origin() == base.origin() || first_party {
        let prefix = base.path().trim_end_matches('/');
        // A configured prefix can itself start with /backend-api.
        let path = [prefix, "/backend-api", "/__codex-api", ""]
            .into_iter()
            .filter_map(|prefix| url.path().strip_prefix(prefix))
            .find(|path| {
                matches!(
                    *path,
                    "/estuary/content" | "/estuary/content/" | "/estuary/decryption_proxy"
                ) || path
                    .strip_prefix("/estuary/public_content/enc/")
                    .is_some_and(valid_id)
            })?;
        base.set_path(&format!("{prefix}{path}"));
        base.set_query(url.query());
        return Some(Download::Content(base));
    } else if url.scheme() == "https"
        && url.port().is_none()
        && url.host_str().is_some_and(|host| {
            host.ends_with(".oaiusercontent.com") || host.ends_with(".blob.core.windows.net")
        })
    {
        return Some(Download::Storage(url));
    }
    None
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Client {
    /// Retry the same authorized GET once on transport or server failure.
    /// The view owns the task, so scrolling away also cancels the retry delay.
    async fn preview_bytes(
        &self,
        location: Download,
        limit: u64,
        retry: &RetryDeadline,
    ) -> Option<Vec<u8>> {
        use std::time::Duration;
        let timeout = Duration::from_secs(20);
        'request: for attempt in 0..2 {
            let advised = *retry.borrow();
            if let Some(after) = advised {
                if after.remaining_delay() > timeout {
                    return None;
                }
                tokio::time::sleep_until(after.deadline()).await;
                retry.send_replace(None);
            } else if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let response = match &location {
                Download::Content(url) => {
                    self.send_authenticated(self.http.get(url.as_str()).timeout(timeout))
                        .await
                }
                Download::Storage(url) => self
                    .downloads
                    .get(url.as_str())
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(Into::into),
            };
            let mut response = match response {
                Ok(response) => response,
                Err(err)
                    if err.is::<super::RoomUnavailable>() || err.is::<super::LoginChanged>() =>
                {
                    return None;
                }
                Err(_) => continue,
            };
            let status = response.status();
            if status.is_server_error() || matches!(status.as_u16(), 408 | 429) {
                retry.send_replace(codex_http_client::RetryAfter::from_headers(
                    response.headers(),
                ));
                continue;
            }
            if !status.is_success() || response.content_length().is_some_and(|len| len > limit) {
                return None;
            }
            let mut bytes = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if chunk.len() <= limit as usize - bytes.len() => {
                        bytes.extend_from_slice(&chunk)
                    }
                    Ok(Some(_)) => return None,
                    Ok(None) => return Some(bytes),
                    Err(_) => continue 'request,
                }
            }
        }
        None
    }

    pub(crate) async fn download_preview(
        &self,
        room: &str,
        file: &str,
        decoder: &PreviewDecoder,
        retry: &RetryDeadline,
    ) -> Option<ReceivedFile> {
        #[derive(Deserialize)]
        struct Location {
            id: String,
            mime_type: String,
            name: Option<String>,
            download_url: String,
        }

        if !valid_id(room) || !valid_id(file) {
            return None;
        }
        let metadata = url::Url::parse(&format!(
            "{}/messaging/rooms/{room}/files/{file}",
            self.base
        ))
        .ok()?;
        let metadata = self
            .preview_bytes(Download::Content(metadata), 64 * 1024, retry)
            .await?;
        let location: Location = serde_json::from_slice(&metadata).ok()?;
        if location.id != file {
            return None;
        }
        let preview = async {
            if is_image_type(&location.mime_type) != Some(true) {
                return None;
            }
            let source = download_location(&self.base, &location.download_url)?;
            let bytes = self.preview_bytes(source, MAX_IMAGE_BYTES, retry).await?;
            let permit = decoder.0.clone().acquire_owned().await.ok()?;
            PreviewDecoder::decode(permit, bytes, location.name.clone())
                .await
                .ok()?
        }
        .await;
        self.check_login().await.ok()?;
        preview
            .map(ReceivedFile::Image)
            .or_else(|| location.name.map(ReceivedFile::Label))
    }

    /// Keeps the completed prefix if a later upload fails. A replaced source file starts a
    /// new publication so a prior acknowledged message cannot swallow the edited submission.
    pub(crate) async fn upload_image(
        &self,
        room: &str,
        (path, filename): (&Path, Option<String>),
        index: usize,
        completed: &mut Vec<UploadedImage>,
        publication: &mut Uuid,
        on_preview: Option<(&PreviewDecoder, impl FnOnce(Preview) + Send + 'static)>,
    ) -> Result<()> {
        let name = filename.context("Invalid filename")?;
        ensure!(
            name.chars().count() <= 128 && !name.chars().any(char::is_control),
            "Unsupported filename"
        );
        let metadata = tokio::fs::metadata(path)
            .await
            .context("Cannot read this file")?;
        ensure!(metadata.is_file(), "Choose a regular image file");
        ensure!(metadata.len() <= MAX_IMAGE_BYTES, "Image exceeds 20 MiB");
        let mut bytes = Vec::new();
        tokio::fs::File::open(path)
            .await
            .context("Cannot open this file")?
            .take(MAX_IMAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .context("Cannot read this file")?;
        ensure!(
            bytes.len() as u64 <= MAX_IMAGE_BYTES,
            "Image exceeds 20 MiB"
        );
        let mime = match image::guess_format(&bytes) {
            Ok(
                format @ (ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::WebP
                | ImageFormat::Gif),
            ) => format.to_mime_type(),
            _ if bytes.get(4..8) == Some(b"ftyp") => match bytes.get(8..12) {
                Some(b"heic" | b"heix" | b"hevc" | b"hevx") => "image/heic",
                Some(b"mif1" | b"msf1") => "image/heif",
                _ => anyhow::bail!("Unsupported image format"),
            },
            _ => anyhow::bail!("Unsupported image format"),
        };
        let digest = Sha256::digest(&bytes).into();
        if let Some((decoder, on_preview)) = on_preview
            && let Some(job) = decoder.decode_upload(&bytes, &name)
        {
            tokio::spawn(async move {
                if let Ok(Some(pixels)) = job.await {
                    on_preview(pixels);
                }
            });
        }
        if let Some(previous) = completed.get(index) {
            if previous.digest == digest {
                return Ok(());
            }
            *publication = Uuid::new_v4();
            completed.truncate(index);
        }
        let boundary = Uuid::new_v4().to_string();
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{escaped}\"\r\nContent-Type: {mime}\r\n\r\n").into_bytes();
        body.extend_from_slice(&bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let reply: UploadResponse = self
            .json_with_timeout(
                self.http
                    .post(format!("{}/messaging/rooms/{room}/files", self.base))
                    .header(
                        "Content-Type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(body),
                std::time::Duration::from_secs(180),
            )
            .await?;
        ensure!(!reply.id.is_empty(), "Upload returned no file ID");
        completed.push(UploadedImage {
            id: reply.id,
            digest,
        });
        Ok(())
    }
}
#[cfg(test)]
#[path = "upload_tests.rs"]
mod tests;
