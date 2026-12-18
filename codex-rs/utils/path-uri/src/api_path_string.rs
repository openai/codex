use crate::EnvironmentPathUri;
use crate::PathConvention;
use crate::PathUri;
use crate::PathUriParseError;
use crate::is_windows_separator_byte;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use thiserror::Error;
use ts_rs::TS;

/// A UTF-8 path for preserving raw path compatibility at the app-server API
/// boundary while Codex migrates to [`PathUri`].
///
/// Supports storing arbitrary strings read from the API and converting to and
/// from [`PathUri`] using an explicitly selected native path convention.
///
/// When converting from [`PathUri`], "native" refers to the supplied
/// [`PathConvention`], which may be foreign to the operating system running
/// this process. The inner string is private so path-producing code must use a
/// path conversion method instead of bypassing the intended conversion
/// boundary. Non-UTF-8 paths are converted to UTF-8 lossily because this API
/// value is serialized as a JSON string.
///
/// Deserialization and [`Self::from_string`] accept any UTF-8 string without
/// interpreting or validating it. Use [`Self::from_string`] when a caller
/// already owns legacy app-server path text and needs to preserve its wire
/// spelling; use [`Self::from_path`], [`Self::from_abs_path`], or
/// [`Self::from_path_uri`] when converting an actual path value. Relative
/// path text remains valid until an operation such as [`Self::to_path_uri`]
/// requires an absolute path.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, TS)]
#[serde(transparent)]
#[ts(type = "string")]
pub struct LegacyAppPathString(String);

impl LegacyAppPathString {
    /// Preserves already-legacy app-server path text without interpreting it
    /// using the current host.
    ///
    /// This is for API-boundary values that are already strings, including
    /// relative or foreign-platform spellings. Callers with a local
    /// [`Path`], [`AbsolutePathBuf`], or [`PathUri`] should use the
    /// corresponding typed constructor instead.
    pub fn from_string(path: impl Into<String>) -> Self {
        Self(path.into())
    }

    /// Preserves path text without interpreting it using the current host.
    pub fn from_path(path: &Path) -> Self {
        Self(path.to_string_lossy().into_owned())
    }

    /// Renders an absolute path using the current host's path convention.
    pub fn from_abs_path(path: &AbsolutePathBuf) -> Self {
        Self::from_path(path.as_path())
    }

    /// Renders host-native absolute paths for a legacy API path list.
    pub fn from_abs_paths(paths: &[AbsolutePathBuf]) -> Vec<Self> {
        paths.iter().map(Self::from_abs_path).collect()
    }

    /// Renders a path URI using the requested native path convention.
    ///
    /// Rendering fails when the URI shape does not match the convention, such
    /// as a POSIX path rendered as Windows or a UNC path rendered as POSIX. It
    /// also fails when an opaque fallback does not encode an absolute path for
    /// the convention. Non-UTF-8 segments are rendered lossily, and encoded
    /// separators are emitted as native path text.
    pub fn from_path_uri(
        path: &PathUri,
        convention: PathConvention,
    ) -> Result<Self, LegacyAppPathStringError> {
        if let Some(path_bytes) = path.opaque_fallback_bytes() {
            return render_opaque_fallback(path, &path_bytes, convention).map(Self);
        }
        match convention {
            PathConvention::Posix => render_posix_path(path),
            PathConvention::Windows => render_windows_path(path),
        }
        .map(Self)
    }

    /// Return native text only if it still names the same file. Comparing
    /// path components allows equivalent URL escapes, such as `(` and `%28`.
    pub fn from_path_uri_exact(path: &PathUri, convention: PathConvention) -> Option<Self> {
        let native = Self::from_path_uri(path, convention).ok()?;
        let parsed = native.to_path_uri(convention).ok()?;
        parsed
            .relative_path_from(path)?
            .is_empty()
            .then_some(native)
    }

    /// Render exact native text using the path convention encoded by the URI.
    pub fn from_inferred_path_uri_exact(path: &PathUri) -> Option<Self> {
        Self::from_path_uri_exact(path, path.infer_path_convention()?)
    }

    /// Keep a successful image read visible even if there is no safe link.
    /// A remote filename alone could open a different file on this computer.
    pub fn with_file_reference(
        path: &PathUri,
        owner: Option<String>,
    ) -> (Self, Option<EnvironmentPathUri>) {
        let remote = owner.as_deref().is_some_and(|id| id != "local");
        let link = owner
            .and_then(|id| EnvironmentPathUri::new(id, path.clone()).ok())
            .filter(|uri| uri.path().check_file_link_target().is_ok());
        let label = Self::from_inferred_path_uri_exact(path)
            .unwrap_or_else(|| Self::from_string(path.to_string()));
        if remote && link.is_none() {
            return (Self::from_string(format!("[remote] {label}")), None);
        }
        (label, link)
    }

    /// Parses this API string as an absolute path using the requested native
    /// path convention and returns its canonical path URI.
    pub fn to_path_uri(
        &self,
        convention: PathConvention,
    ) -> Result<PathUri, LegacyAppPathStringError> {
        PathUri::from_absolute_native_path(&self.0, convention).ok_or_else(|| {
            LegacyAppPathStringError::InvalidNativePath {
                path: self.0.clone(),
                convention: Some(convention),
            }
        })
    }

    /// Resolves this raw API path spelling against an executor cwd.
    ///
    /// Relative paths use the cwd's inferred convention. Home-relative paths
    /// use the supplied executor home, and clearly foreign absolute paths are
    /// rejected rather than reinterpreted as relative path text.
    pub fn resolve_against(
        &self,
        cwd: &PathUri,
        user_home_dir: Option<&PathUri>,
    ) -> Result<PathUri, LegacyAppPathStringError> {
        let convention = cwd.infer_path_convention().ok_or_else(|| {
            LegacyAppPathStringError::MissingBaseConvention {
                cwd: cwd.to_string(),
            }
        })?;
        let is_windows = convention == PathConvention::Windows;
        let path = self.as_str();
        let home_relative = convention.home_relative_suffix(path);
        if let Some(suffix) = home_relative {
            let home =
                user_home_dir.ok_or_else(|| LegacyAppPathStringError::MissingHomeDirectory {
                    path: path.to_string(),
                })?;
            return Ok(home.join(suffix.trim_start_matches(|separator| {
                separator == '/' || is_windows && separator == '\\'
            }))?);
        }

        if is_windows && (path.starts_with("//") || path.starts_with(r"\\")) {
            return self.to_path_uri(PathConvention::Windows);
        }

        match self.infer_absolute_path_convention() {
            Some(path_convention) if path_convention == convention => self.to_path_uri(convention),
            Some(PathConvention::Posix) if is_windows => Ok(cwd.join(path)?),
            Some(path_convention) => Err(LegacyAppPathStringError::MismatchedConvention {
                path: path.to_string(),
                path_convention,
                cwd: cwd.to_string(),
                convention,
            }),
            None => Ok(cwd.join(path)?),
        }
    }

    /// Parses this API string as an absolute path using the convention inferred from its spelling.
    pub fn to_inferred_path_uri(&self) -> Option<PathUri> {
        PathUri::try_from(self.clone()).ok()
    }

    /// Renders this API path for display in a user interface.
    ///
    /// Absolute paths are normalized using their inferred native convention.
    /// Strings that cannot be interpreted as absolute paths retain their raw
    /// API spelling.
    pub fn render_for_ui(&self) -> String {
        self.to_inferred_path_uri()
            .map(|path| path.inferred_native_path_string())
            .unwrap_or_else(|| self.0.clone())
    }

    /// Parses this API string as a host-native absolute path.
    pub fn to_inferred_abs_path(&self) -> Option<AbsolutePathBuf> {
        AbsolutePathBuf::try_from(self.clone()).ok()
    }

    /// Infers the path convention of an absolute API path from its spelling.
    ///
    /// Two leading separators select Windows UNC or namespace syntax, including
    /// forward and mixed slashes, independently of the current host. This favors
    /// UNC paths over ambiguous double-slash POSIX paths. Call [`Self::to_path_uri`]
    /// with an explicit POSIX convention to preserve that interpretation.
    /// Relative paths return `None`; inferred prefixes still require validation.
    pub fn infer_absolute_path_convention(&self) -> Option<PathConvention> {
        let bytes = self.0.as_bytes();
        let has_windows_drive_root = matches!(
            bytes,
            [drive, b':', separator, ..]
                if drive.is_ascii_alphabetic() && is_windows_separator_byte(*separator)
        );
        let has_windows_unc_root = matches!(
            bytes,
            [first, second, ..]
                if is_windows_separator_byte(*first) && is_windows_separator_byte(*second)
        );
        if has_windows_drive_root || has_windows_unc_root {
            Some(PathConvention::Windows)
        } else if self.0.starts_with('/') {
            Some(PathConvention::Posix)
        } else {
            None
        }
    }

    /// Borrows the API string as a path without validating it for this host.
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }

    /// Copies the API path text into a path buffer without normalization.
    pub fn to_path_buf(&self) -> PathBuf {
        self.as_path().to_owned()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<AbsolutePathBuf> for LegacyAppPathString {
    fn from(path: AbsolutePathBuf) -> Self {
        Self::from_abs_path(&path)
    }
}

impl From<PathUri> for LegacyAppPathString {
    fn from(path: PathUri) -> Self {
        Self(path.inferred_native_path_string())
    }
}

impl TryFrom<LegacyAppPathString> for PathUri {
    type Error = LegacyAppPathStringError;

    fn try_from(path: LegacyAppPathString) -> Result<Self, Self::Error> {
        let Some(convention) = path.infer_absolute_path_convention() else {
            return Err(LegacyAppPathStringError::InvalidNativePath {
                path: path.0,
                convention: None,
            });
        };
        PathUri::from_absolute_native_path(path.as_str(), convention).ok_or({
            LegacyAppPathStringError::InvalidNativePath {
                path: path.0,
                convention: Some(convention),
            }
        })
    }
}

impl TryFrom<LegacyAppPathString> for AbsolutePathBuf {
    type Error = LegacyAppPathStringError;

    fn try_from(path: LegacyAppPathString) -> Result<Self, Self::Error> {
        AbsolutePathBuf::from_absolute_path_checked(path.as_str()).map_err(|_| {
            LegacyAppPathStringError::InvalidNativePath {
                path: path.0,
                convention: None,
            }
        })
    }
}

fn render_opaque_fallback(
    path: &PathUri,
    path_bytes: &[u8],
    convention: PathConvention,
) -> Result<String, LegacyAppPathStringError> {
    let rendered = match convention {
        PathConvention::Posix if path_bytes.starts_with(b"/") => {
            Some(String::from_utf8_lossy(path_bytes).into_owned())
        }
        PathConvention::Windows => render_windows_opaque_fallback(path_bytes),
        PathConvention::Posix => None,
    };
    rendered.ok_or_else(|| LegacyAppPathStringError::OpaqueFallback {
        path: path.to_string(),
    })
}

fn render_windows_opaque_fallback(path_bytes: &[u8]) -> Option<String> {
    if !path_bytes.len().is_multiple_of(2) {
        return None;
    }
    let (units, _) = path_bytes.as_chunks();
    let path_wide: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();

    // Windows absolute paths either have a rooted drive prefix (`C:\\`) or a
    // rooted namespace/UNC prefix (`\\server`, `\\.\\`, or `\\?\\`).
    let has_drive_root = matches!(
        path_wide.as_slice(),
        [drive, colon, separator, ..]
            if ((u16::from(b'A')..=u16::from(b'Z')).contains(drive)
                || (u16::from(b'a')..=u16::from(b'z')).contains(drive))
                && *colon == u16::from(b':')
                && is_windows_separator(*separator)
    );
    let has_namespace_or_unc_root = matches!(
        path_wide.as_slice(),
        [first, second, ..]
            if is_windows_separator(*first) && is_windows_separator(*second)
    );
    (has_drive_root || has_namespace_or_unc_root).then(|| String::from_utf16_lossy(&path_wide))
}

fn is_windows_separator(character: u16) -> bool {
    character == u16::from(b'\\') || character == u16::from(b'/')
}

impl fmt::Display for LegacyAppPathString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for LegacyAppPathString {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl JsonSchema for LegacyAppPathString {
    fn schema_name() -> String {
        "LegacyAppPathString".to_string()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        String::json_schema(generator)
    }
}

fn render_posix_path(path: &PathUri) -> Result<String, LegacyAppPathStringError> {
    let url = path.to_url();
    // POSIX file paths do not have a UNC authority, so `file://server/share`
    // cannot be represented as `/share` without losing the server identity.
    if url.host_str().is_some() {
        return Err(incompatible_convention(path, PathConvention::Posix));
    }

    // URI segments are already separated with `/` on every host. Decode each
    // one independently so `file:///a%20dir/file` becomes `/a dir/file`.
    let mut rendered = String::new();
    for segment in path_segments(&url) {
        rendered.push('/');
        rendered.push_str(&decode_native_segment(segment));
    }
    Ok(rendered)
}

fn render_windows_path(path: &PathUri) -> Result<String, LegacyAppPathStringError> {
    let url = path.to_url();
    let mut segments = path_segments(&url);
    let mut rendered = String::new();
    if let Some(host) = url.host_str() {
        // A URI authority selects the UNC form: `file://server/share/file`
        // becomes `\\server\share\file`. The first segment is the share name,
        // which must be present.
        let Some(share) = segments.next() else {
            return Err(incompatible_convention(path, PathConvention::Windows));
        };
        let share = decode_native_segment(share);
        if share.is_empty() {
            return Err(incompatible_convention(path, PathConvention::Windows));
        }
        rendered.push_str(r"\\");
        rendered.push_str(host);
        rendered.push('\\');
        rendered.push_str(&share);
    } else {
        // Without an authority, Windows requires a drive root. For example,
        // `file:///C:/src/main.rs` begins with the `C:` URI segment and renders
        // as `C:\src\main.rs`; a POSIX URI such as `file:///usr/bin` is rejected.
        let Some(drive) = segments.next() else {
            return Err(incompatible_convention(path, PathConvention::Windows));
        };
        let drive = decode_native_segment(drive);
        let bytes = drive.as_bytes();
        if bytes.len() != 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
            return Err(incompatible_convention(path, PathConvention::Windows));
        }
        rendered.push_str(&drive);
    }

    for segment in segments {
        // URL path separators become Windows separators after each component
        // has been decoded.
        let segment = decode_native_segment(segment);
        rendered.push('\\');
        rendered.push_str(&segment);
    }
    // `file:///C:` and `file:///C:/` both identify the drive root, never the
    // drive-relative path `C:`.
    if rendered.len() == 2 && rendered.as_bytes()[1] == b':' {
        rendered.push('\\');
    }
    Ok(rendered)
}

fn path_segments(url: &url::Url) -> std::str::Split<'_, char> {
    url.path_segments()
        .unwrap_or_else(|| unreachable!("validated file URLs have path segments"))
}

fn decode_native_segment(segment: &str) -> String {
    // Decode exactly once. Thus `%20` becomes a space and `%252F` becomes the
    // literal text `%2F`, rather than being decoded a second time into `/`.
    let bytes = urlencoding::decode_binary(segment.as_bytes());
    String::from_utf8_lossy(&bytes).into_owned()
}

fn incompatible_convention(path: &PathUri, convention: PathConvention) -> LegacyAppPathStringError {
    LegacyAppPathStringError::IncompatibleConvention {
        path: path.to_string(),
        convention,
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LegacyAppPathStringError {
    #[error("opaque fallback path URI `{path}` cannot be recovered as a native path")]
    OpaqueFallback { path: String },
    #[error("path URI `{path}` cannot be rendered using {convention} path syntax")]
    IncompatibleConvention {
        path: String,
        convention: PathConvention,
    },
    #[error(
        "path `{path}` is not absolute{convention}",
        convention = .convention.map(|convention| format!(" using {convention} path syntax")).unwrap_or_default()
    )]
    InvalidNativePath {
        path: String,
        convention: Option<PathConvention>,
    },
    #[error("unsupported configuration path {path:?} using {convention} path syntax")]
    UnsupportedConfigPath {
        path: String,
        convention: PathConvention,
    },
    #[error("path URI `{cwd}` has no path convention")]
    MissingBaseConvention { cwd: String },
    #[error("cannot resolve home-relative path `{path}` without an executor home")]
    MissingHomeDirectory { path: String },
    #[error(
        "path {path} uses {path_convention} paths, but executor cwd {cwd} uses {convention} paths"
    )]
    MismatchedConvention {
        path: String,
        path_convention: PathConvention,
        cwd: String,
        convention: PathConvention,
    },
    #[error(transparent)]
    PathUri(#[from] PathUriParseError),
}

#[cfg(test)]
#[path = "api_path_string_tests.rs"]
mod tests;
