//! Read and persist pasted images on the TUI host. A pending paste owns its temporary
//! files until the originating composer accepts them into the session's image registry.

pub(crate) mod image_job;
#[cfg(target_os = "macos")]
mod macos;
pub(crate) mod text;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod wsl_image;

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use tempfile::Builder;

pub(crate) const MAX_PASTED_IMAGE_BYTES: u64 = 1024 * 1024 * 1024;

/// Hold unsent copies for the TUI session, including drafts restored by path.
#[derive(Debug, Default)]
pub(crate) struct PastedImages(Mutex<HashMap<PathBuf, (tempfile::TempPath, std::ffi::OsString)>>);

impl PastedImages {
    pub(crate) fn copy(
        &self,
        source: impl std::io::Read,
        source_path: &Path,
    ) -> std::io::Result<PathBuf> {
        let suffix = source_path
            .extension()
            .map(|extension| format!(".{}", extension.to_string_lossy()))
            .unwrap_or_default();
        Ok(self.register(Self::stage(source, &suffix, Ok)?, source_path))
    }

    // Hand off the cleanup guard before the possibly long write. A cancelled job drops it immediately.
    fn stage<T>(
        source: impl std::io::Read,
        suffix: &str,
        own: impl FnOnce(tempfile::TempPath) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let (mut tmp, path) = Builder::new()
            .prefix("codex-clipboard-")
            .suffix(suffix)
            .tempfile()?
            .into_parts();
        let owned = own(path)?;
        if std::io::copy(&mut source.take(MAX_PASTED_IMAGE_BYTES + 1), &mut tmp)?
            > MAX_PASTED_IMAGE_BYTES
        {
            return Err(std::io::Error::other("image exceeds the 1 GiB input limit"));
        }
        Ok(owned)
    }

    pub(crate) fn register_clipboard(&self, files: Vec<tempfile::TempPath>) -> Vec<PathBuf> {
        files
            .into_iter()
            .map(|file| self.register(file, Path::new("image.png")))
            .collect()
    }

    fn register(&self, tmp: tempfile::TempPath, source_path: &Path) -> PathBuf {
        let path = tmp.to_path_buf();
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                path.clone(),
                (tmp, source_path.file_name().unwrap_or_default().to_owned()),
            );
        path
    }

    /// Only publish the original basename. The staged path stays private and identifies the bytes.
    pub(crate) fn filename(&self, path: &Path) -> Option<String> {
        let images = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let name = match images.get(path) {
            Some((_, name)) => name.as_os_str(),
            None => path.file_name()?,
        };
        name.to_str().map(str::to_owned)
    }

    pub(crate) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    // The app server and saved turns can still reference a submitted path after exit.
    pub(crate) fn keep(&self, path: &Path) {
        let copy = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(path);
        if let Some((copy, _)) = copy
            && let Err(mut err) = copy.keep()
        {
            err.path.disable_cleanup(/*disable_cleanup*/ true);
            tracing::warn!("Failed to persist submitted image: {}", err.error);
        }
    }
}

#[derive(Debug, Clone)]
pub enum PasteImageError {
    ClipboardUnavailable(String),
    NoImage(String),
    ImageReadFailed(String),
    EncodeFailed(String),
    IoError(String),
    TimedOut,
    #[cfg(target_os = "linux")]
    Cancelled,
}

impl PasteImageError {
    pub(crate) fn allows_text_fallback(&self) -> bool {
        matches!(self, Self::NoImage(_) | Self::ImageReadFailed(_))
    }
}

impl std::fmt::Display for PasteImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasteImageError::ClipboardUnavailable(msg) => write!(f, "clipboard unavailable: {msg}"),
            PasteImageError::NoImage(msg) => write!(f, "no image on clipboard: {msg}"),
            PasteImageError::ImageReadFailed(msg) => write!(f, "could not read image: {msg}"),
            PasteImageError::EncodeFailed(msg) => write!(f, "could not encode image: {msg}"),
            PasteImageError::IoError(msg) => write!(f, "io error: {msg}"),
            PasteImageError::TimedOut => write!(f, "clipboard image read timed out"),
            #[cfg(target_os = "linux")]
            PasteImageError::Cancelled => write!(f, "clipboard image paste cancelled"),
        }
    }
}
impl std::error::Error for PasteImageError {}

impl From<std::io::Error> for PasteImageError {
    fn from(error: std::io::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodedImageFormat {
    Png,
    Jpeg,
    Other,
}

impl EncodedImageFormat {
    pub fn label(self) -> &'static str {
        match self {
            EncodedImageFormat::Png => "PNG",
            EncodedImageFormat::Jpeg => "JPEG",
            EncodedImageFormat::Other => "IMG",
        }
    }
}

/// Recognize the first image before checking model support so text pastes still fall back.
#[cfg(not(target_os = "android"))]
pub(crate) fn read_clipboard_images(
    keep_reading: impl Fn() -> bool + Copy,
) -> Result<impl Iterator<Item = image::DynamicImage>, PasteImageError> {
    let _span = tracing::debug_span!("read_clipboard_images").entered();
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|e| PasteImageError::ClipboardUnavailable(e.to_string()))?;
    let files = clipboard.get().file_list().unwrap_or_default();
    let files = files.into_iter().take_while(move |_| keep_reading());
    clipboard_images(files, move || {
        if !keep_reading() {
            return Err(PasteImageError::TimedOut);
        }
        read_clipboard_bitmap(&mut clipboard)
    })
}

/// Stage one PNG at a time. The caller owns each path before the write starts and
/// must discard the whole batch on error.
pub(crate) fn stage_images(
    images: impl IntoIterator<Item = image::DynamicImage>,
    mut own: impl FnMut(tempfile::TempPath) -> std::io::Result<()>,
) -> Result<(), PasteImageError> {
    let mut remaining = MAX_PASTED_IMAGE_BYTES;
    for image in images {
        let span = tracing::debug_span!(
            "encode_image",
            width = image.width(),
            height = image.height(),
            byte_length = tracing::field::Empty
        )
        .entered();
        let mut png = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut png, image::ImageFormat::Png)
            .map_err(|e| PasteImageError::EncodeFailed(e.to_string()))?;
        span.record("byte_length", png.get_ref().len());
        remaining = remaining
            .checked_sub(png.get_ref().len() as u64)
            .ok_or_else(|| std::io::Error::other("pasted images exceed the 1 GiB input limit"))?;
        PastedImages::stage(png.get_ref().as_slice(), ".png", &mut own)?;
    }
    Ok(())
}

/// A clipboard bitmap may be a preview of the copied files. Use it only if none decode.
#[cfg(not(target_os = "android"))]
fn clipboard_images(
    files: impl IntoIterator<Item = PathBuf>,
    bitmap: impl FnOnce() -> Result<image::DynamicImage, PasteImageError>,
) -> Result<impl Iterator<Item = image::DynamicImage>, PasteImageError> {
    let mut images = files.into_iter().filter_map(|path| {
        if !path.is_file() {
            return None;
        }
        let reader = image::ImageReader::open(path).ok()?;
        crate::image_decode::decode_oriented(reader, image::Limits::default()).ok()
    });
    let first = match images.next() {
        Some(image) => image,
        None => bitmap()?,
    };
    Ok(std::iter::once(first).chain(images))
}

#[cfg(not(target_os = "android"))]
fn read_clipboard_bitmap(
    clipboard: &mut arboard::Clipboard,
) -> Result<image::DynamicImage, PasteImageError> {
    #[cfg(target_os = "macos")]
    if let Some(image) = macos::clipboard_image() {
        return Ok(image);
    }

    #[cfg(windows)]
    if let Some(result) = windows::clipboard_image() {
        return result;
    }

    let _span = tracing::debug_span!("get_image").entered();
    let bitmap = clipboard.get_image().map_err(|e| {
        // X11 owners such as xclip can answer a PNG request with a text type,
        // which arboard reports as Unknown. A malformed PNG can also coexist with text.
        if cfg!(target_os = "linux")
            && matches!(
                e,
                arboard::Error::Unknown { .. } | arboard::Error::ConversionFailure
            )
        {
            PasteImageError::ImageReadFailed(e.to_string())
        } else if cfg!(any(windows, target_os = "linux"))
            && !matches!(e, arboard::Error::ContentNotAvailable)
        {
            PasteImageError::ClipboardUnavailable(e.to_string())
        } else {
            PasteImageError::NoImage(e.to_string())
        }
    })?;
    let width = bitmap.width as u32;
    let height = bitmap.height as u32;
    tracing::debug!("clipboard image opened from image: {width}x{height}");
    let rgba = image::RgbaImage::from_raw(width, height, bitmap.bytes.into_owned())
        .ok_or_else(|| PasteImageError::EncodeFailed("invalid RGBA buffer".into()))?;
    Ok(image::DynamicImage::ImageRgba8(rgba))
}

/// Android/Termux does not support arboard; return a clear error.
#[cfg(target_os = "android")]
pub(crate) fn read_clipboard_images(
    _keep_reading: impl Fn() -> bool,
) -> Result<std::iter::Empty<image::DynamicImage>, PasteImageError> {
    Err(PasteImageError::ClipboardUnavailable(
        "clipboard image paste is unsupported on Android".into(),
    ))
}

/// WSL can read the Windows clipboard even when arboard cannot.
#[cfg(target_os = "linux")]
fn try_wsl_clipboard_fallback(
    error: PasteImageError,
    deadline: std::time::Instant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, PasteImageError> {
    use PasteImageError::ClipboardUnavailable;
    use PasteImageError::NoImage;

    if !is_probably_wsl()
        || !matches!(
            error,
            ClipboardUnavailable(_) | NoImage(_) | PasteImageError::ImageReadFailed(_)
        )
    {
        return Err(error);
    }

    tracing::debug!("attempting Windows PowerShell clipboard fallback");
    // WinForms can read bitmaps in both Windows PowerShell 5.1 and PowerShell 7.
    // Return bytes so no Windows temp files are needed, even for a rejected paste.
    let script = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$img = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -eq $img) { exit 1 }
$png = New-Object System.IO.MemoryStream
$img.Save($png, [System.Drawing.Imaging.ImageFormat]::Png)
if ($png.Length -gt 1GB) { exit 1 }
$png.WriteTo([Console]::OpenStandardOutput())
"#;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let on_path = ["powershell.exe", "pwsh", "powershell", "pwsh.exe"]
        .into_iter()
        .map(|name| crate::command_output::wsl_command(Path::new(name)));
    // With Windows PATH import disabled, resolve the installed engines in the child
    // so even drive translation and executable lookup share the paste deadline.
    let installed = [
        "Windows/System32/WindowsPowerShell/v1.0/powershell.exe",
        "Program Files/PowerShell/7/pwsh.exe",
    ]
    .into_iter()
    .map(|location| {
        let mut command = crate::command_output::wsl_command(Path::new("/bin/sh"));
        command.args([
            "-c",
            r#"
if [ -x /bin/wslpath ]; then
    drive=$(/bin/wslpath -u 'C:\') || exit 1
else
    /usr/bin/mountpoint -q /mnt/c || exit 1
    drive=/mnt/c
fi
case "$drive" in /*) ;; *) exit 1 ;; esac
exe="${drive%/}/$1"
shift
[ "$exe" -ef "$(command -v "${exe##*/}")" ] && exit 1
exec "$exe" "$@"
"#,
            "codex-wsl-image",
            location,
        ]);
        command
    });
    for mut command in on_path.chain(installed) {
        // Avoid workspace-relative assembly loads and excessively long WSL working directories.
        command
            .current_dir("/")
            .args(["-NoProfile", "-Command", script]);
        let Some(output) = runtime.block_on(wsl_image::read_command(
            command,
            deadline,
            cancel,
            MAX_PASTED_IMAGE_BYTES,
        ))?
        else {
            continue;
        };
        let reader =
            image::ImageReader::with_format(std::io::Cursor::new(&output), image::ImageFormat::Png);
        if reader.into_dimensions().is_ok() {
            return Ok(output);
        }
    }
    Err(error)
}

/// Normalize pasted text for a single-line search query.
pub(crate) fn normalize_pasted_search_query(pasted: &str) -> Option<String> {
    let normalized = pasted.split_whitespace().collect::<Vec<_>>().join(" ");
    (!normalized.is_empty()).then_some(normalized)
}

/// Normalize pasted text that may represent a filesystem path.
///
/// Supports:
/// - `file://` URLs (converted to local paths)
/// - Windows/UNC paths
/// - shell-escaped single paths (via `shlex`)
/// - literal paths when shell quoting is invalid (for example, `O'Brien.png`)
pub fn normalize_pasted_path(pasted: &str) -> Option<PathBuf> {
    let pasted = pasted.trim();
    let unquoted = pasted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| pasted.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(pasted);

    // file:// URL → filesystem path
    if let Ok(url) = url::Url::parse(unquoted)
        && url.scheme() == "file"
    {
        return url.to_file_path().ok();
    }

    // TODO: We'll improve the implementation/unit tests over time, as appropriate.
    // Possibly use typed-path: https://github.com/openai/codex/pull/2567/commits/3cc92b78e0a1f94e857cf4674d3a9db918ed352e
    //
    // Bypass POSIX shlex for Windows paths, where backslashes are separators.
    let path = if is_windows_drive_path(unquoted) || unquoted.starts_with("\\\\") {
        unquoted.to_owned()
    } else {
        let mut parts = shlex::Shlex::new(pasted);
        let part = parts.next();
        // Exhaust the iterator: an unmatched quote may follow multiple complete words.
        let has_more_parts = parts.by_ref().count() > 0;
        // A filename can contain an unmatched quote. Keep the exact pasted spelling on a
        // parse error: a partial shell result could identify a different file.
        if parts.had_error {
            pasted.to_owned()
        } else if has_more_parts {
            return None;
        } else {
            part?
        }
    };

    #[cfg(target_os = "linux")]
    if is_windows_drive_path(&path) && is_probably_wsl() {
        return convert_windows_path_to_wsl(&path);
    }

    Some(PathBuf::from(path))
}

#[cfg(target_os = "linux")]
pub(crate) fn is_probably_wsl() -> bool {
    // Primary: Check /proc/version for "microsoft" or "WSL" (most reliable for standard WSL).
    if let Ok(version) = std::fs::read_to_string("/proc/version") {
        let version_lower = version.to_lowercase();
        if version_lower.contains("microsoft") || version_lower.contains("wsl") {
            return true;
        }
    }

    // Fallback: Check WSL environment variables. This handles edge cases like
    // custom Linux kernels installed in WSL where /proc/version may not contain
    // "microsoft" or "WSL".
    std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some()
}

#[cfg(target_os = "linux")]
fn convert_windows_path_to_wsl(input: &str) -> Option<PathBuf> {
    convert_windows_path(input, Path::new("/bin/wslpath"), || {
        std::fs::read("/proc/self/mountinfo")
    })
}

#[cfg(target_os = "linux")]
fn convert_windows_path(
    input: &str,
    wslpath: &Path,
    read_mountinfo: impl FnOnce() -> std::io::Result<Vec<u8>>,
) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::io::ErrorKind;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    if !is_windows_drive_path(input) {
        return None;
    }

    match std::fs::metadata(wslpath) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return windows_path_on_default_mount(input, &read_mountinfo().ok()?);
        }
        Err(_) => return None,
    }

    // Use the WSL-installed helper without looking in the working directory or PATH.
    let mut command = Command::new(wslpath);
    command
        .args(["-u", input])
        // wslpath reads its working directory even for absolute paths.
        .current_dir("/")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let output = crate::command_output::command_stdout_before_deadline(
        &mut command,
        Instant::now() + Duration::from_secs(/*secs*/ 1),
    )?;
    let path = Path::new(OsStr::from_bytes(output.strip_suffix(b"\n")?));
    path.is_absolute().then(|| path.to_path_buf())
}

#[cfg(target_os = "linux")]
fn windows_path_on_default_mount(input: &str, mountinfo: &[u8]) -> Option<PathBuf> {
    let drive = char::from(input.as_bytes()[0].to_ascii_lowercase());
    let mount_point = format!("/mnt/{drive}");
    // Field five is the mount point in this process's mount namespace.
    // An ordinary directory at the same path is insufficient.
    if !mountinfo
        .split(|byte| *byte == b'\n')
        .any(|line| line.split(|byte| *byte == b' ').nth(4) == Some(mount_point.as_bytes()))
    {
        return None;
    }

    let mut path = PathBuf::from(&mount_point);
    for component in input[2..].split(['\\', '/']) {
        match component {
            "" | "." => {}
            ".." => {
                if path == Path::new(&mount_point) {
                    return None;
                }
                path.pop();
            }
            component => path.push(component),
        }
    }
    Some(path)
}

fn is_windows_drive_path(input: &str) -> bool {
    matches!(input.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

/// Infer an image format for the provided path based on its extension.
pub fn pasted_image_format(path: &Path) -> EncodedImageFormat {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => EncodedImageFormat::Png,
        Some("jpg") | Some("jpeg") => EncodedImageFormat::Jpeg,
        _ => EncodedImageFormat::Other,
    }
}

#[cfg(all(test, not(target_os = "android")))]
#[path = "clipboard_paste_tests.rs"]
mod tests;

#[cfg(test)]
mod pasted_search_query_tests {
    use super::*;

    #[test]
    fn collapses_whitespace() {
        assert_eq!(
            normalize_pasted_search_query("  alpha\n\tbeta\r\n gamma  "),
            Some(String::from("alpha beta gamma"))
        );
    }
}

#[cfg(test)]
mod pasted_paths_tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[cfg(not(windows))]
    #[test]
    fn normalize_file_url() {
        let input = "file:///tmp/example.png";
        let result = normalize_pasted_path(input).expect("should parse file URL");
        assert_eq!(result, PathBuf::from("/tmp/example.png"));
    }

    #[test]
    fn normalize_shell_escaped_single_path() {
        let input = "/home/user/My\\ File.png";
        let result = normalize_pasted_path(input).expect("should unescape shell-escaped path");
        assert_eq!(result, PathBuf::from("/home/user/My File.png"));
    }

    #[test]
    fn normalize_simple_quoted_path_fallback() {
        let input = "\"/home/user/My File.png\"";
        let result = normalize_pasted_path(input).expect("should trim simple quotes");
        assert_eq!(result, PathBuf::from("/home/user/My File.png"));
    }

    #[test]
    fn normalize_single_quoted_unix_path() {
        let input = "'/home/user/My File.png'";
        let result = normalize_pasted_path(input).expect("should trim single quotes via shlex");
        assert_eq!(result, PathBuf::from("/home/user/My File.png"));
    }

    #[test]
    fn normalize_multiple_tokens_returns_none() {
        // Two tokens after shell splitting → not a single path
        let input = "/home/user/a\\ b.png /home/user/c.png";
        let result = normalize_pasted_path(input);
        assert!(result.is_none());
    }

    #[test]
    fn pasted_image_format_png_jpeg_unknown() {
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c.PNG")),
            EncodedImageFormat::Png
        );
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c.jpg")),
            EncodedImageFormat::Jpeg
        );
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c.JPEG")),
            EncodedImageFormat::Jpeg
        );
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c")),
            EncodedImageFormat::Other
        );
        assert_eq!(
            pasted_image_format(Path::new("/a/b/c.webp")),
            EncodedImageFormat::Other
        );
    }

    #[test]
    fn normalize_windows_paths_with_spaces() {
        let unquoted = r"C:\Users\Alice\My File.jpeg";
        let expected = Some(PathBuf::from(unquoted));
        #[cfg(target_os = "linux")]
        let expected = if is_probably_wsl() {
            use std::os::unix::ffi::OsStringExt;

            // A container on a WSL kernel may lack the distro's wslpath symlink.
            let Ok(mut output) = std::process::Command::new("/bin/wslpath")
                .args(["-u", unquoted])
                .current_dir("/")
                .output()
            else {
                return;
            };
            output.status.success().then(|| {
                assert_eq!(output.stdout.pop(), Some(b'\n'));
                PathBuf::from(std::ffi::OsString::from_vec(output.stdout))
            })
        } else {
            expected
        };

        for input in [
            unquoted,
            r"'C:\Users\Alice\My File.jpeg'",
            r#""C:\Users\Alice\My File.jpeg""#,
        ] {
            assert_eq!(normalize_pasted_path(input), expected, "{input}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn windows_path_fallback_requires_missing_wslpath_and_default_mount() {
        let directory = tempfile::tempdir().unwrap();
        let missing_wslpath = directory.path().join("wslpath");
        let mountinfo = b"24 23 0:21 / /mnt/c rw - 9p none rw\n\
                          25 23 0:22 / /mnt/d/Users rw - 9p none rw\n";

        assert_eq!(
            convert_windows_path(r"C:\Users\Alice/My File.jpeg", &missing_wslpath, || {
                Ok(mountinfo.to_vec())
            }),
            Some(PathBuf::from("/mnt/c/Users/Alice/My File.jpeg"))
        );
        assert_eq!(
            convert_windows_path(r"D:\Users\Alice\My File.jpeg", &missing_wslpath, || {
                Ok(mountinfo.to_vec())
            }),
            None
        );
        assert_eq!(
            convert_windows_path(r"C:\..\etc\image.png", &missing_wslpath, || {
                Ok(mountinfo.to_vec())
            }),
            None
        );
    }

    #[test]
    fn normalize_unc_windows_path() {
        let input = r"\\\\server\\share\\folder\\file.jpg";
        let result = normalize_pasted_path(input).expect("should accept UNC windows path");
        assert_eq!(
            result,
            PathBuf::from(r"\\\\server\\share\\folder\\file.jpg")
        );
    }

    #[test]
    fn pasted_image_format_with_windows_style_paths() {
        assert_eq!(
            pasted_image_format(Path::new(r"C:\\a\\b\\c.PNG")),
            EncodedImageFormat::Png
        );
        assert_eq!(
            pasted_image_format(Path::new(r"C:\\a\\b\\c.jpeg")),
            EncodedImageFormat::Jpeg
        );
        assert_eq!(
            pasted_image_format(Path::new(r"C:\\a\\b\\noext")),
            EncodedImageFormat::Other
        );
    }
}
