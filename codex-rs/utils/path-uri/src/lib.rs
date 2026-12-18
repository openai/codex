//! Typed, immutable `file:` URIs with cross-platform path inspection.
//!
//! See [`PathUri`] for scheme, normalization, and serialization behavior.

use crate::PathUriParseError::InvalidReference;
use base64::Engine;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::normalize_windows_device_path;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use std::borrow::Cow;
use std::fmt;
use std::hash::Hash;
use std::hash::Hasher;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use thiserror::Error;
use ts_rs::TS;
use url::Url;

mod absolute_path_normalization;
mod api_path_string;
mod config_path;
mod environment_path_uri;
mod native_path_bytes;
mod platform;
mod registered_path;
mod windows;

use absolute_path_normalization::append_segment;
use absolute_path_normalization::normalize_segments;
use absolute_path_normalization::path_uri_from_segments;

pub use api_path_string::LegacyAppPathString;
pub use api_path_string::LegacyAppPathStringError;
pub use environment_path_uri::EnvironmentFileOwner;
pub use environment_path_uri::EnvironmentPathUri;
pub use environment_path_uri::parse_environment_path;
pub use platform::Platform;
pub use registered_path::RegisteredPath;
pub use windows::is_windows_device_name;

pub const FILE_SCHEME: &str = "file";
const BAD_PATH_URI_PREFIX: &str = "file:///%00/bad/path/";

/// An immutable, cross-platform representation of a `file:` URI.
///
/// Only the `file:` scheme is currently accepted. Construction validates the
/// URL, and the URI cannot be mutated after construction. [`Self::basename`],
/// [`Self::parent`], and [`Self::join`] operate on URI path segments without
/// interpreting them using the operating system running Codex. Fallback URIs
/// created by [`Self::from_abs_path`] are opaque to these lexical operations.
///
/// `file:` paths retain their URI spelling so they can be parsed independently
/// of the current host, except that Windows drive letters are canonicalized to
/// uppercase. A local POSIX `file:` URI can also retain percent-encoded non-UTF-8
/// bytes for lossless native round trips.
///
/// Like [VS Code resources], path operations use `/` URI separators on every
/// host. Lexical path operations preserve a URL authority without interpreting
/// Windows drive or UNC roots from path text. Windows path equality and hashing
/// ignore ASCII case, while POSIX paths remain case-sensitive. Native path
/// normalization, filesystem aliases, symlinks, and Unicode normalization are
/// not resolved.
///
/// Serde represents a `PathUri` as its canonical URI string. Deserialization
/// accepts only valid `file:` URI strings. These strings round-trip through
/// their canonical URL form, including encoded non-UTF-8 path bytes.
///
/// [VS Code resources]: https://github.com/microsoft/vscode/blob/main/src/vs/base/common/resources.ts
#[derive(Clone, Debug, TS)]
#[ts(type = "string")]
pub struct PathUri(Url);

impl PartialEq for PathUri {
    fn eq(&self, other: &Self) -> bool {
        if self.0 == other.0 {
            return true;
        }
        let (Some(path), Some(other_path)) = (
            self.windows_identity_path_bytes(),
            other.windows_identity_path_bytes(),
        ) else {
            return false;
        };
        self.0.host_str() == other.0.host_str() && path.eq_ignore_ascii_case(&other_path)
    }
}

impl Eq for PathUri {}

impl Hash for PathUri {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Preserve URL hashing for POSIX paths; Windows paths must hash the
        // same decoded, ASCII-folded identity that `PartialEq` compares.
        let Some(path) = self.windows_identity_path_bytes() else {
            self.0.hash(state);
            return;
        };
        self.0.host_str().hash(state);
        path.len().hash(state);
        for byte in path.as_ref() {
            byte.to_ascii_lowercase().hash(state);
        }
    }
}

impl PathUri {
    /// Parses and validates a `file:` URI.
    pub fn parse(uri: &str) -> Result<Self, PathUriParseError> {
        Url::parse(uri)?.try_into()
    }

    /// Parse the part after the owner slash. Reject URL rewrites such as
    /// a parent segment disappearing, C| becoming C: or server 1 becoming 0.0.0.1.
    fn parse_link_path(text: &str) -> Result<Self, PathUriParseError> {
        let (server, path) = if let Some(unc) = text.strip_prefix('/') {
            let (server, path) = unc
                .split_once('/')
                .ok_or(InvalidReference("missing UNC share"))?;
            (Some(server), path)
        } else {
            (None, text)
        };
        // Only wire input promises percent escapes. A typed PathUri can
        // already contain a literal '%', which we quote when writing the link.
        if text.split('%').skip(1).any(|part| {
            !matches!(part.as_bytes(), [a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())
        }) {
            return Err(InvalidReference("malformed percent escape"));
        }
        let url = Url::parse(&format!("file:/{text}"))?;
        let raw = urlencoding::decode_binary(path.as_bytes());
        if text.bytes().any(|b| matches!(b, 0..=b' ' | b'\\' | 0x7f))
            || raw != urlencoding::decode_binary(&url.path().as_bytes()[1..])
        {
            return Err(InvalidReference("file URL would change the path"));
        }
        let uri = Self::try_from(url)?;
        if server.is_some_and(|host| !uri.has_unc_server(host)) {
            return Err(InvalidReference("file URL would change the UNC server"));
        }
        Ok(uri)
    }

    /// Reject Windows device, stream and IPC targets before offering or following
    /// a file link. This does not authorize access to the file.
    pub fn check_file_link_target(&self) -> Result<(), PathUriParseError> {
        if self.infer_path_convention() == Some(PathConvention::Windows) {
            windows::check_file_access(self)?;
        }
        Ok(())
    }

    /// Give equivalent file references one key without changing the file they name.
    fn into_file_link(mut self) -> Result<Self, PathUriParseError> {
        let depth = self
            .lexical_depth()
            .ok_or(InvalidReference("ambiguous file path"))?;
        let convention = self.infer_path_convention();
        // A drive or UNC share contributes the first path component.
        let drive_or_share = convention == Some(PathConvention::Windows);
        let root = depth == usize::from(drive_or_share);
        let encoded = self.encoded_path();
        if encoded.starts_with("//") || (drive_or_share && depth == 0) {
            return Err(InvalidReference("ambiguous UNC server"));
        }
        if encoded.ends_with('/') && (!root || encoded.ends_with("//")) {
            return Err(InvalidReference("unexpected trailing separator"));
        }
        // Collapse /work//%61 and /work/a to one key without losing Unix bytes.
        let bytes = self.decoded_path_bytes();
        let parts = bytes.split(|&b| b == b'/').filter(|s| !s.is_empty());
        let mut canonical = String::with_capacity(encoded.len());
        for (index, part) in parts.enumerate() {
            absolute_path_normalization::append_segment(&mut canonical, part, index == 0);
        }
        if root {
            canonical.push('/');
        }
        self.0.set_path(&canonical);
        if self.infer_path_convention() != convention {
            return Err(InvalidReference("ambiguous drive letter"));
        }
        Ok(self)
    }

    fn has_unc_server(&self, server: &str) -> bool {
        self.0
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(server))
    }

    /// Converts an absolute path on the current host to a `file:` URI.
    ///
    /// Paths without a valid URI representation are replaced by
    /// `file:///%00/bad/path/<base64>`, where `<base64>` is the URL-safe, unpadded
    /// encoding of the original path (Unix bytes or Windows UTF-16LE). This
    /// includes paths containing nulls, paths whose URI spelling would imply a
    /// different convention, and, on Windows, unsupported prefix
    /// kinds such as device and generic verbatim namespaces, non-Unicode path
    /// or UNC components, and UNC server names that are not valid URL hosts.
    /// The encoded null reserves a URI namespace that cannot collide with a
    /// real path on Unix or Windows.
    pub fn from_abs_path(path: &AbsolutePathBuf) -> Self {
        if let Ok(url) = Url::from_file_path(path.as_path())
            && let Ok(uri) = Self::try_from(url)
            && uri.0.host_str() != Some("")
            && uri.infer_path_convention() == Some(PathConvention::native())
        {
            return uri;
        }

        #[cfg(unix)]
        let path_bytes = {
            use std::os::unix::ffi::OsStrExt;
            path.as_path().as_os_str().as_bytes().to_vec()
        };
        #[cfg(windows)]
        let path_bytes = {
            use std::os::windows::ffi::OsStrExt;
            path.as_path()
                .as_os_str()
                .encode_wide()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        Self::from_opaque_path_bytes(&path_bytes)
    }

    /// Parses an absolute native path using the specified path convention,
    /// falling back to an opaque URI when its ordinary URI spelling would
    /// imply a different convention.
    pub(crate) fn from_absolute_native_path(
        path: &str,
        convention: PathConvention,
    ) -> Option<Self> {
        let uri = match convention {
            PathConvention::Posix => parse_posix_path(path),
            PathConvention::Windows => parse_windows_path(path),
        }?;
        if uri.0.host_str() != Some("") && uri.infer_path_convention() == Some(convention) {
            return Some(uri);
        }
        Some(match convention {
            PathConvention::Posix => Self::from_opaque_path_bytes(path.as_bytes()),
            PathConvention::Windows => windows_opaque_path_uri(path),
        })
    }

    fn from_opaque_path_bytes(path_bytes: &[u8]) -> Self {
        let encoded_path = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(path_bytes);
        let Ok(uri) = Self::parse(&format!("{BAD_PATH_URI_PREFIX}{encoded_path}")) else {
            unreachable!("URL-safe base64 always produces a valid fallback path URI");
        };
        uri
    }

    /// Converts a path on the current host to a `file:` URI.
    ///
    /// Relative paths are reported as invalid input. Absolute paths without a
    /// valid URI representation use the fallback documented on
    /// [`Self::from_abs_path`].
    pub fn from_host_native_path(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = AbsolutePathBuf::from_absolute_path_checked(path)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        Ok(Self::from_abs_path(&path))
    }

    /// Return a clickable URL only if opening it preserves the original filename.
    pub fn for_file_link(path: &Path) -> Option<Self> {
        if PathConvention::native() == PathConvention::Posix {
            // A parent can cross a symlink. A trailing slash requires a directory.
            let uri = Self::from_host_native_path(path).ok()?;
            if uri.decoded_path_bytes().as_ref() != path.as_os_str().as_encoded_bytes() {
                return None;
            }
            return uri.into_file_link().ok();
        }
        let name = path.to_str()?;
        let verbatim = name.strip_prefix(r"\\?\");
        if name
            .split(is_windows_separator_char)
            .any(|p| matches!(p, "." | ".."))
            || verbatim.is_some_and(|p| p.contains('/') || p.contains(r"\\"))
        {
            return None;
        }
        let uri = parse_windows_path(name)?.into_file_link().ok()?;
        uri.check_file_link_target().ok()?;
        // Ordinary Windows link handlers can still be limited to MAX_PATH.
        if verbatim.is_some() && uri.inferred_native_path_string().encode_utf16().count() >= 260 {
            return None;
        }
        Some(uri)
    }

    /// Returns the percent-encoded URI path.
    ///
    /// The URL authority is not included. For example,
    /// `file://server/share/file.rs` has the path `/share/file.rs`.
    pub fn encoded_path(&self) -> &str {
        self.0.path()
    }

    /// Returns the percent-decoded URI path without requiring valid UTF-8.
    ///
    /// The URL authority is not included.
    pub fn decoded_path_bytes(&self) -> Cow<'_, [u8]> {
        urlencoding::decode_binary(self.encoded_path().as_bytes())
    }

    fn windows_identity_path_bytes(&self) -> Option<Cow<'_, [u8]>> {
        if self.infer_path_convention() != Some(PathConvention::Windows)
            || self.opaque_fallback_bytes().is_some()
            || self.0.path_segments()?.any(|segment| {
                urlencoding::decode_binary(segment.as_bytes())
                    .iter()
                    .any(|byte| matches!(byte, b'/' | b'\\'))
            })
        {
            return None;
        }
        // Decode equivalent URI spellings here; comparisons and hashing apply
        // ASCII case folding to these shared Windows identity bytes.
        Some(urlencoding::decode_binary(self.0.path().as_bytes()))
    }

    fn opaque_fallback_bytes(&self) -> Option<Vec<u8>> {
        decode_bad_path_uri(&self.0)
    }

    /// Infers the native path convention represented by this URI.
    ///
    /// A URI authority is treated as a Windows UNC host, and a leading
    /// drive-letter segment such as `C:` is treated as a Windows drive. All
    /// other ordinary file URIs are treated as POSIX paths. This deliberately
    /// classifies `file:///C:/src` as Windows even though `/C:/src` is also a
    /// valid POSIX path. In practice, POSIX paths with a drive-shaped first
    /// component are rare enough that recognizing foreign Windows paths is the
    /// more useful default.
    ///
    /// Opaque fallback URIs are inspected for an absolute POSIX byte prefix or
    /// an absolute Windows UTF-16LE prefix. `None` is returned when their
    /// payload does not identify either convention.
    ///
    /// TODO(anp): Once `PathUri` carries an environment identifier, prefer the
    /// environment's declared convention over this spelling-based heuristic.
    pub fn infer_path_convention(&self) -> Option<PathConvention> {
        if let Some(path_bytes) = self.opaque_fallback_bytes() {
            return infer_opaque_path_convention(&path_bytes);
        }
        if self.0.host_str().is_some() {
            return Some(PathConvention::Windows);
        }

        let has_windows_drive = self
            .0
            .path_segments()
            .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
            .is_some_and(is_windows_drive_uri_segment);
        if has_windows_drive {
            Some(PathConvention::Windows)
        } else {
            Some(PathConvention::Posix)
        }
    }

    /// Renders this URI using the native path syntax inferred from its shape.
    ///
    /// This is independent of the current host: a Windows URI renders with
    /// Windows separators on every host. If the convention cannot be inferred
    /// or the URI cannot be represented using that convention, the canonical
    /// URI string is returned instead.
    pub fn inferred_native_path_string(&self) -> String {
        self.infer_path_convention()
            .and_then(|convention| LegacyAppPathString::from_path_uri(self, convention).ok())
            .map(LegacyAppPathString::into_string)
            .unwrap_or_else(|| self.to_string())
    }

    /// Returns the decoded final URI path segment, or `None` for the URI root
    /// or an opaque fallback URI created by [`Self::from_abs_path`].
    ///
    /// If the segment contains non-UTF-8 encoded bytes, its percent-encoded
    /// spelling is returned instead.
    pub fn basename(&self) -> Option<String> {
        if decode_bad_path_uri(&self.0).is_some() {
            return None;
        }

        self.0
            .path_segments()?
            .rfind(|segment| !segment.is_empty())
            .map(decode_uri_path)
    }

    /// Renders this URI as a path-flavored string using its inferred convention.
    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(self.inferred_native_path_string())
    }

    /// Returns the lexical parent without crossing the inferred native path root.
    ///
    /// POSIX `/`, Windows drive roots, Windows UNC share roots, and opaque fallback
    /// URIs created by [`Self::from_abs_path`] have no parent.
    pub fn parent(&self) -> Option<Self> {
        if decode_bad_path_uri(&self.0).is_some() {
            return None;
        }

        let convention = self.infer_path_convention()?;
        // In URI form, both a Windows drive root (`file:///C:`) and a UNC share root
        // (`file://server/share`) retain one non-empty path segment. Keep that segment as the
        // anchor so parent traversal cannot produce a URI that is not an absolute Windows path.
        let anchor_depth = usize::from(convention == PathConvention::Windows);
        let depth = self
            .0
            .path_segments()?
            .filter(|segment| !segment.is_empty())
            .count();
        if depth <= anchor_depth {
            return None;
        }
        let mut url = self.0.clone();
        {
            let mut segments = match url.path_segments_mut() {
                Ok(segments) => segments,
                Err(()) => unreachable!("validated file URLs support hierarchical path segments"),
            };
            segments.pop_if_empty().pop();
        }
        Some(Self(url))
    }

    /// Returns this URI and each lexical parent up to its inferred native path root.
    pub fn ancestors(&self) -> impl Iterator<Item = Self> {
        std::iter::successors(Some(self.clone()), Self::parent)
    }

    /// Returns true when this URI is lexically equal to or below `base`.
    ///
    /// Containment is computed using URI authority and path-segment boundaries,
    /// without consulting the host filesystem. Windows path segments are
    /// compared ASCII-case-insensitively; POSIX path segments remain case-sensitive.
    /// Percent-encoded native path separators fail closed because native path
    /// conversion may interpret them as segment boundaries. Opaque fallback
    /// URIs created by [`Self::from_abs_path`] only contain themselves.
    pub fn starts_with(&self, base: &Self) -> bool {
        if self == base {
            return true;
        }
        if decode_bad_path_uri(&self.0).is_some() || decode_bad_path_uri(&base.0).is_some() {
            return false;
        }
        if self.0.host_str() != base.0.host_str() {
            return false;
        }

        let convention = self.infer_path_convention();
        if convention != base.infer_path_convention() {
            return false;
        }
        let convention = convention.unwrap_or(PathConvention::Posix);
        let Some(mut path_segments) = containment_path_segments(&self.0, convention) else {
            return false;
        };
        let Some(base_segments) = containment_path_segments(&base.0, convention) else {
            return false;
        };
        strip_native_path_segments_prefix(&mut path_segments, base_segments, convention)
    }

    /// Returns whether the lexical subtrees rooted at these URIs overlap.
    ///
    /// Returns `None` when either URI does not expose unambiguous lexical
    /// components. Equal URIs are known to overlap even when they are opaque.
    pub fn overlaps(&self, other: &Self) -> Option<bool> {
        if self == other {
            return Some(true);
        }
        self.lexical_depth()?;
        other.lexical_depth()?;
        Some(self.starts_with(other) || other.starts_with(self))
    }

    /// Returns true for a fallback URI that losslessly stores native path bytes.
    pub fn is_opaque(&self) -> bool {
        self.opaque_fallback_bytes().is_some()
    }

    /// Returns the number of non-empty path segments when this URI is safe for
    /// lexical containment.
    ///
    /// Opaque fallback URIs and segments containing encoded native separators
    /// return `None` because they do not expose unambiguous component boundaries.
    pub fn lexical_depth(&self) -> Option<usize> {
        if decode_bad_path_uri(&self.0).is_some() {
            return None;
        }
        let convention = self.infer_path_convention()?;
        containment_path_segments(&self.0, convention).map(Iterator::count)
    }

    /// Returns the decoded relative path from `base` to this URI.
    ///
    /// The result uses the separators of the inferred path convention,
    /// independently of the current host. Both URIs must use the same inferred
    /// path convention and authority, and this URI must be equal to or below
    /// `base` under that convention's case sensitivity. Percent-encoded native
    /// path separators fail closed.
    /// Opaque fallback URIs created by [`Self::from_abs_path`] are only relative
    /// to themselves.
    pub fn relative_path_from(&self, base: &Self) -> Option<String> {
        if self == base {
            return Some(String::new());
        }
        if decode_bad_path_uri(&self.0).is_some()
            || decode_bad_path_uri(&base.0).is_some()
            || self.0.host_str() != base.0.host_str()
            || self.infer_path_convention() != base.infer_path_convention()
        {
            return None;
        }

        let convention = self.infer_path_convention()?;
        let mut path_segments = containment_path_segments(&self.0, convention)?;
        let base_segments = containment_path_segments(&base.0, convention)?;
        if !strip_native_path_segments_prefix(&mut path_segments, base_segments, convention) {
            return None;
        }
        let separator = match convention {
            PathConvention::Posix => "/",
            PathConvention::Windows => "\\",
        };
        Some(
            path_segments
                .map(decode_uri_path)
                .collect::<Vec<_>>()
                .join(separator),
        )
    }

    /// Lexically resolves native absolute or relative path text against this URI.
    ///
    /// Path text is interpreted using the POSIX or Windows convention inferred
    /// from the base URI. An absolute path replaces the base URI's path, while a
    /// relative path is appended lexically. Windows root-relative paths retain
    /// the base drive or UNC share. Same-drive relative paths are appended to
    /// the base, while other-drive relative paths are rejected because their
    /// current directory belongs to the executor.
    /// Empty and `.` segments are ignored, while `..` removes one segment
    /// without escaping the POSIX root, Windows drive, or UNC share. Literal
    /// `%`, `?`, and `#` characters are percent-encoded as filename text. Paths
    /// containing a null character are rejected because they cannot be safely
    /// converted to native paths.
    /// Opaque fallback URIs created by [`Self::from_abs_path`] reject non-empty
    /// joins. Home-directory expansion also requires executor-native context
    /// and is intentionally not performed.
    pub fn join(&self, path: &str) -> Result<Self, PathUriParseError> {
        if path.contains('\0') {
            return Err(PathUriParseError::InvalidFileUriPath {
                path: path.to_string(),
            });
        }
        if path.is_empty() {
            return Ok(self.clone());
        }
        let convention =
            self.infer_path_convention()
                .ok_or_else(|| PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                })?;
        // An absolute native path is already fully resolved, so replace the base URI's main path
        // instead of appending it.
        if let Some(absolute) = Self::from_absolute_native_path(path, convention) {
            return Ok(absolute);
        }
        let path_bytes = path.as_bytes();
        let path = if convention == PathConvention::Windows
            && matches!(path_bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
        {
            let same_drive = self
                .0
                .path_segments()
                .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
                .is_some_and(|segment| {
                    is_windows_drive_uri_segment(segment)
                        && segment.as_bytes()[0].eq_ignore_ascii_case(&path_bytes[0])
                });
            if !same_drive {
                return Err(PathUriParseError::InvalidFileUriPath {
                    path: path.to_string(),
                });
            }
            &path[2..]
        } else {
            path
        };
        let path_bytes = path.as_bytes();
        if decode_bad_path_uri(&self.0).is_some() {
            return Err(PathUriParseError::InvalidFileUriPath {
                path: self.to_string(),
            });
        }

        let windows_root_relative = convention == PathConvention::Windows
            && matches!(path_bytes, [b'\\' | b'/', rest @ ..] if !matches!(rest, [b'\\' | b'/', ..]));
        // Keep the URL prefix verbatim (it can contain non-UTF-8 bytes).
        // Only newly appended names need escaping.
        let base = self.encoded_path().trim_end_matches('/').split('/').skip(1);
        let limit = if windows_root_relative { 1 } else { usize::MAX };
        let (parts, retained, _) =
            normalize_segments(convention, base.take(limit), convention.path_segments(path));
        if retained == 0 && convention == PathConvention::Posix {
            // The absolute parser preserves a drive-shaped POSIX name like /C:/work.
            return Self::from_absolute_native_path(&format!("/{}", parts.join("/")), convention)
                .ok_or_else(|| PathUriParseError::InvalidFileUriPath {
                    path: path.to_string(),
                });
        }
        let mut suffix = String::new();
        for (index, name) in parts.iter().enumerate().skip(retained) {
            append_segment(&mut suffix, name, index == 0);
        }
        let mut url = self.0.clone();
        {
            let Ok(mut segments) = url.path_segments_mut() else {
                unreachable!("validated file URLs support hierarchical path segments");
            };
            for _ in self.encoded_path().split('/').skip(1 + retained) {
                segments.pop();
            }
            if !suffix.is_empty() {
                segments.push("");
            }
        }
        if !suffix.is_empty() {
            url = url.join(&format!(".{suffix}"))?;
        }
        Self::try_from(url)
    }

    /// Lexically resolves a relative native path that remains at or below this URI.
    ///
    /// Absolute, Windows root- or drive-relative, and escaping paths are rejected.
    pub fn join_descendant(&self, path: &str) -> Result<Self, PathUriParseError> {
        let descendant = self.join(path)?;
        let windows = self.infer_path_convention() == Some(PathConvention::Windows);
        if path.starts_with('/')
            || windows
                && (path.starts_with('\\')
                    || PathConvention::Windows
                        .path_segments(path)
                        .any(|segment| segment.contains(':')))
            || !descendant.starts_with(self)
        {
            return Err(PathUriParseError::JoinPathMustBeDescendant(
                path.to_string(),
            ));
        }
        Ok(descendant)
    }

    /// Converts this file URI to a path using the current host's path rules.
    ///
    /// The URI's inferred path convention must match the current host. Conversion should succeed
    /// when the URI was created from an [`AbsolutePathBuf`] on the current host, including fallback
    /// URIs created by [`Self::from_abs_path`]. Foreign conventions are rejected rather than being
    /// projected onto a syntactically valid but unrelated host path. Encoded Windows path
    /// separators are rejected before native conversion can reinterpret URI segment boundaries.
    pub fn to_abs_path(&self) -> io::Result<AbsolutePathBuf> {
        if self.infer_path_convention() != Some(PathConvention::native())
            || (PathConvention::native() == PathConvention::Windows
                && containment_path_segments(&self.0, PathConvention::Windows).is_none())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            ));
        }
        if let Some(path_bytes) = decode_bad_path_uri(&self.0) {
            #[cfg(unix)]
            let decoded_path = {
                use std::os::unix::ffi::OsStringExt;
                Some(std::path::PathBuf::from(std::ffi::OsString::from_vec(
                    path_bytes,
                )))
            };
            #[cfg(windows)]
            let decoded_path = {
                use std::os::windows::ffi::OsStringExt;
                path_bytes.len().is_multiple_of(2).then(|| {
                    let (units, _) = path_bytes.as_chunks();
                    let path_wide: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
                    std::path::PathBuf::from(std::ffi::OsString::from_wide(&path_wide))
                })
            };
            if let Some(decoded_path) = decoded_path
                && let Ok(path) = AbsolutePathBuf::from_absolute_path_checked(decoded_path)
                && Self::from_abs_path(&path).eq(self)
            {
                return Ok(path);
            }

            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            ));
        }

        // parent() may return file:///C:. Windows requires the root separator.
        let mut url = Cow::Borrowed(&self.0);
        if self.0.host_str().is_none()
            && let Some(drive) = self.encoded_path().strip_prefix('/')
            && is_windows_drive_uri_segment(drive)
        {
            url.to_mut().set_path(&format!("/{drive}/"));
        }
        let path = url.to_file_path().map_err(|()| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            )
        })?;
        AbsolutePathBuf::from_absolute_path_checked(path).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            )
        })
    }

    /// Returns a clone of the canonical URL.
    pub fn to_url(&self) -> Url {
        self.0.clone()
    }
}

impl TryFrom<Url> for PathUri {
    type Error = PathUriParseError;

    fn try_from(url: Url) -> Result<Self, Self::Error> {
        if url.scheme() != FILE_SCHEME {
            return Err(PathUriParseError::UnsupportedScheme(
                url.scheme().to_string(),
            ));
        }
        validate_file_url(&url)?;
        let url = without_localhost_authority(url);
        // Native path constructors can keep a literal pipe. Re-parsing
        // file:///C|/a would silently select the Windows drive instead.
        let mut path = Self(with_normalized_windows_drive_letter(url));
        if path
            .encoded_path()
            .strip_prefix('/')
            .is_some_and(starts_with_drive_pipe)
        {
            let escaped = path.encoded_path().replacen('|', "%7C", 1);
            path.0.set_path(&escaped);
        }
        Ok(path)
    }
}

impl TryFrom<String> for PathUri {
    type Error = PathUriParseError;

    fn try_from(uri: String) -> Result<Self, Self::Error> {
        Self::parse(&uri)
    }
}

impl From<AbsolutePathBuf> for PathUri {
    fn from(p: AbsolutePathBuf) -> Self {
        Self::from_abs_path(&p)
    }
}

impl<'de> Deserialize<'de> for PathUri {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl FromStr for PathUri {
    type Err = PathUriParseError;

    fn from_str(uri: &str) -> Result<Self, Self::Err> {
        Self::parse(uri)
    }
}

impl fmt::Display for PathUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for PathUri {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.0.as_str())
    }
}

impl JsonSchema for PathUri {
    fn schema_name() -> String {
        "PathUri".to_string()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        String::json_schema(generator)
    }
}

/// Removes the local `localhost` alias while retaining non-local UNC authority.
fn without_localhost_authority(mut url: Url) -> Url {
    if url.host_str() == Some("localhost") {
        let Ok(()) = url.set_host(None) else {
            unreachable!("validated file URLs can remove a localhost authority");
        };
    }
    url
}

fn with_normalized_windows_drive_letter(mut url: Url) -> Url {
    if url.host_str().is_some() {
        return url;
    }

    let path = url.path();
    let Some(drive_start) = path.bytes().position(|byte| byte != b'/') else {
        return url;
    };
    let Some(drive) = path[drive_start..].split('/').next() else {
        return url;
    };
    if !is_windows_drive_uri_segment(drive) || drive.as_bytes()[0].is_ascii_uppercase() {
        return url;
    }

    let drive_letter = char::from(drive.as_bytes()[0]).to_ascii_uppercase();
    let normalized_path = format!(
        "{}{drive_letter}{}",
        &path[..drive_start],
        &path[drive_start + 1..]
    );
    url.set_path(&normalized_path);
    url
}

/// Percent-decodes a URI path when it is valid UTF-8.
///
/// `file:` URLs may contain encoded non-UTF-8 bytes. In that case the encoded
/// spelling remains available for lexical inspection while the original `Url`
/// is retained for lossless native conversion.
fn decode_uri_path(path: &str) -> String {
    urlencoding::decode(path)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_else(|_| path.to_string())
}

/// Returns the original platform path bytes from a canonical bad-path URI.
fn decode_bad_path_uri(url: &Url) -> Option<Vec<u8>> {
    let encoded_path = url.as_str().strip_prefix(BAD_PATH_URI_PREFIX)?;
    if encoded_path.is_empty() || encoded_path.contains('/') {
        return None;
    }

    let path_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded_path)
        .ok()?;
    (base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&path_bytes) == encoded_path)
        .then_some(path_bytes)
}

// URL parsers treat a leading `C|` as a drive even in a POSIX filename.
fn starts_with_drive_pipe(path: impl AsRef<[u8]>) -> bool {
    matches!(path.as_ref(), [letter, b'|'] | [letter, b'|', b'/', ..] if letter.is_ascii_alphabetic())
}

fn is_windows_drive_uri_segment(segment: &str) -> bool {
    matches!(
        segment.as_bytes(),
        [drive, b':'] | [drive, b'%', b'3', b'A' | b'a'] if drive.is_ascii_alphabetic()
    )
}

fn containment_path_segments(
    url: &Url,
    convention: PathConvention,
) -> Option<impl Iterator<Item = &str>> {
    let segments = url.path_segments()?.filter(|segment| !segment.is_empty());
    let windows = convention == PathConvention::Windows;
    // Check the whole path, including any suffix beyond a matched prefix. Plain URI
    // paths already use slash boundaries and do not need per-segment decoding.
    if url
        .path()
        .bytes()
        .any(|byte| byte == b'%' || (windows && byte == b'\\'))
        && segments.clone().any(|segment| {
            urlencoding::decode_binary(segment.as_bytes())
                .iter()
                .any(|byte| *byte == b'/' || (windows && *byte == b'\\'))
        })
    {
        return None;
    }
    Some(segments)
}

fn strip_native_path_segments_prefix<'a, 'b>(
    path: &mut impl Iterator<Item = &'a str>,
    mut base: impl Iterator<Item = &'b str>,
    convention: PathConvention,
) -> bool {
    base.all(|base| {
        path.next().is_some_and(|path| match convention {
            PathConvention::Posix => {
                path == base
                    || ((path.contains('%') || base.contains('%'))
                        && urlencoding::decode_binary(path.as_bytes())
                            == urlencoding::decode_binary(base.as_bytes()))
            }
            PathConvention::Windows => {
                path.eq_ignore_ascii_case(base)
                    || decode_uri_path(path).eq_ignore_ascii_case(&decode_uri_path(base))
            }
        })
    })
}

fn infer_opaque_path_convention(path_bytes: &[u8]) -> Option<PathConvention> {
    // A UTF-16LE Windows slash starts with `/\0`, unlike a POSIX root.
    if path_bytes.starts_with(b"/") && !path_bytes.starts_with(b"/\0") {
        return Some(PathConvention::Posix);
    }
    if !path_bytes.len().is_multiple_of(2) {
        return None;
    }

    let (units, _) = path_bytes.as_chunks();
    let mut path_wide = units.iter().copied().map(u16::from_le_bytes);
    let first = path_wide.next()?;
    let second = path_wide.next()?;
    let has_drive = u8::try_from(first).is_ok_and(|drive| drive.is_ascii_alphabetic())
        && second == u16::from(b':');
    let is_separator = |character| character == u16::from(b'\\') || character == u16::from(b'/');
    let has_unc_prefix = is_separator(first) && is_separator(second);
    (has_drive || has_unc_prefix).then_some(PathConvention::Windows)
}

fn parse_posix_path(path: &str) -> Option<PathUri> {
    let path = path.strip_prefix('/')?;
    if path.contains('\0') {
        return Some(PathUri::from_opaque_path_bytes(
            format!("/{path}").as_bytes(),
        ));
    }
    path_uri_from_segments(PathConvention::Posix, /*host*/ None, path.split('/'))
}

fn parse_windows_path(path: &str) -> Option<PathUri> {
    if let Some(normalized_path) = normalize_windows_device_path(path) {
        if let Some(unc_path) = normalized_path.strip_prefix(r"\\") {
            let mut components = unc_path.split(is_windows_separator_char);
            if matches!(components.next(), None | Some("" | "." | ".."))
                || matches!(components.next(), None | Some("" | "." | ".."))
            {
                return Some(windows_opaque_path_uri(path));
            }
        }
        return Some(
            parse_unnormalized_windows_path(&normalized_path)
                .filter(|uri| {
                    uri.infer_path_convention() == Some(PathConvention::Windows)
                        && uri.opaque_fallback_bytes().is_none()
                        && (!normalized_path.starts_with(r"\\")
                            || uri.0.host_str().is_some_and(|host| !host.is_empty()))
                })
                .unwrap_or_else(|| windows_opaque_path_uri(path)),
        );
    }
    parse_unnormalized_windows_path(path)
}

fn parse_unnormalized_windows_path(path: &str) -> Option<PathUri> {
    let bytes = path.as_bytes();
    let uses_namespace = matches!(
        bytes,
        [first, second, namespace @ (b'.' | b'?'), separator, ..]
            if is_windows_separator_byte(*first)
                && is_windows_separator_byte(*second)
                && is_windows_separator_byte(*separator)
                && matches!(*namespace, b'.' | b'?')
    );
    if uses_namespace || path.contains('\0') {
        return Some(windows_opaque_path_uri(path));
    }

    if matches!(
        bytes,
        [drive, b':', separator, ..]
            if drive.is_ascii_alphabetic() && is_windows_separator_byte(*separator)
    ) {
        return path_uri_from_segments(
            PathConvention::Windows,
            /*host*/ None,
            std::iter::once(&path[..2]).chain(path[3..].split(is_windows_separator_char)),
        );
    }

    if matches!(bytes, [first, second, ..]
        if is_windows_separator_byte(*first) && is_windows_separator_byte(*second))
    {
        let mut components = path[2..].split(is_windows_separator_char);
        let host = components.next().filter(|host| !host.is_empty())?;
        let share = components.next().filter(|share| !share.is_empty())?;
        if matches!(host, "." | "..") || matches!(share, "." | "..") {
            return Some(windows_opaque_path_uri(path));
        }
        return path_uri_from_segments(
            PathConvention::Windows,
            Some(host),
            std::iter::once(share).chain(components),
        )
        .filter(|uri| uri.has_unc_server(host))
        .or_else(|| Some(windows_opaque_path_uri(path)));
    }

    None
}

fn windows_opaque_path_uri(path: &str) -> PathUri {
    let path_bytes = path
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    PathUri::from_opaque_path_bytes(&path_bytes)
}

fn is_windows_separator_char(character: char) -> bool {
    matches!(character, '\\' | '/')
}

pub(crate) fn is_windows_separator_byte(character: u8) -> bool {
    matches!(character, b'\\' | b'/')
}

/// Rejects URI metadata that has no defined meaning for `file:` URIs.
fn validate_common_known_uri(url: &Url) -> Result<(), PathUriParseError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PathUriParseError::CredentialsNotAllowed);
    }
    if url.port().is_some() {
        return Err(PathUriParseError::PortNotAllowed);
    }
    if url.query().is_some() {
        return Err(PathUriParseError::QueryNotAllowed);
    }
    if url.fragment().is_some() {
        return Err(PathUriParseError::FragmentNotAllowed);
    }
    Ok(())
}

/// Applies the common URI checks plus `file:` path-byte restrictions.
fn validate_file_url(url: &Url) -> Result<(), PathUriParseError> {
    validate_common_known_uri(url)?;
    // Native parents can disappear on readback, and NUL is reserved for
    // the opaque encoding of paths that have no ordinary URI spelling.
    if url.path().split('/').any(|part| matches!(part, "." | ".."))
        || (urlencoding::decode_binary(url.path().as_bytes()).contains(&0)
            && decode_bad_path_uri(url).is_none())
    {
        return Err(PathUriParseError::InvalidFileUriPath {
            path: url.to_string(),
        });
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathUriParseError {
    #[error("{0}")]
    InvalidReference(&'static str),
    #[error("invalid URI: {0}")]
    InvalidUri(#[from] url::ParseError),
    #[error("unsupported path URI scheme `{0}`")]
    UnsupportedScheme(String),
    #[error("'{path}' is invalid on '{os}'", os = std::env::consts::OS)]
    InvalidFileUriPath { path: String },
    #[error("credentials are not allowed in path URIs")]
    CredentialsNotAllowed,
    #[error("ports are not allowed in path URIs")]
    PortNotAllowed,
    #[error("query parameters are not allowed in path URIs")]
    QueryNotAllowed,
    #[error("fragments are not allowed in path URIs")]
    FragmentNotAllowed,
    #[error("path `{0}` must resolve to a relative descendant when joining a path URI")]
    JoinPathMustBeDescendant(String),
    #[error("path contains a parent component: {0}")]
    ParentComponent(String),
}

/// Path syntax used to render a [`PathUri`] as an operating-system path.
///
/// This describes path grammar rather than a specific operating system because
/// Linux and macOS share the POSIX representation relevant here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum PathConvention {
    Posix,
    Windows,
}

impl PathConvention {
    /// Returns the path convention used by the current process.
    #[cfg(windows)]
    pub const fn native() -> Self {
        Self::Windows
    }

    /// Returns the path convention used by the current process.
    #[cfg(unix)]
    pub const fn native() -> Self {
        Self::Posix
    }

    /// Returns the suffix of `~` paths using this grammar's separators.
    /// Named-user paths such as `~someone/private` are not home-relative.
    pub fn home_relative_suffix(self, path: &str) -> Option<&str> {
        let suffix = path.strip_prefix('~')?;
        (suffix.is_empty()
            || suffix.starts_with('/')
            || self == Self::Windows && suffix.starts_with('\\'))
        .then_some(suffix)
    }

    /// Splits absolute or relative native path text into lexical segments.
    ///
    /// This does not validate the path or require it to be absolute. POSIX paths split on `/`,
    /// while Windows paths split on both `\\` and `/`. Empty segments are retained.
    pub fn path_segments(self, path: &str) -> impl DoubleEndedIterator<Item = &str> {
        path.split(move |character| match self {
            Self::Posix => character == '/',
            Self::Windows => matches!(character, '/' | '\\'),
        })
    }
}

impl fmt::Display for PathConvention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Posix => f.write_str("POSIX"),
            Self::Windows => f.write_str("Windows"),
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
