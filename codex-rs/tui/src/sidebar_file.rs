//! Choose a destination for a transcript click and bind desktop requests to the inspected file.

use crate::markdown_render::FileLink;
use crate::terminal_hyperlinks::SAFE_WORKSPACE_EXTENSIONS;
use codex_utils_path_uri::PathUri;
use std::path::Path;

/// The explicit Linux chooser can outlive its tab only once the tab accepts
/// the handoff. The monitor can still report failure until that point.
#[derive(Debug)]
pub(crate) struct ChooserAck {
    pub(crate) accepted: tokio::sync::oneshot::Sender<()>,
    pub(crate) status: std::sync::Arc<std::sync::OnceLock<Result<(), &'static str>>>,
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::CHOOSER_TIMEOUT;
#[cfg(target_os = "linux")]
pub(crate) use linux::perform;
#[cfg(all(test, target_os = "macos"))]
#[path = "sidebar_file/macos_tests.rs"]
mod macos_tests;
#[cfg(windows)]
mod windows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Viewer {
    Default,
    Preview,
    /// Eligible for a guarded text read, with no desktop viewer action.
    #[cfg(windows)]
    SidebarOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Identity {
    #[cfg(unix)]
    File(u64, u64, i64, i64),
    #[cfg(windows)]
    File(u32, u64, u64, u64),
    // Changing the contents of a listed directory doesn't replace the directory.
    Folder((u64, u64)),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalFile {
    identity: Identity,
    pub(crate) viewer: Option<Viewer>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// The explicit sidebar action uses the viewer permitted by the preview.
    Open,
    OpenDefault,
    OpenBrowser,
    Reveal,
}

/// Source locations always navigate in the reader, even for HTML reports.
pub(crate) fn transcript_action(link: &FileLink, image_preview: bool) -> Option<Action> {
    if link.target() != crate::markdown_render::PreviewTarget::Unknown {
        return None;
    }
    default_action(Path::new(&link.path), image_preview)
}

/// Unlisted files (including source, Markdown and tabular text) stay in the sidebar.
pub(crate) fn default_action(path: &Path, image_preview: bool) -> Option<Action> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => Some(Action::OpenBrowser),
        "png" | "jpg" | "jpeg" | "webp" => (!image_preview).then_some(Action::OpenDefault),
        "svg" | "gif" | "heic" | "heif" | "tif" | "tiff" | "bmp" | "avif" | "pdf" | "doc"
        | "docx" | "odt" | "rtf" | "xls" | "xlsx" | "ods" | "ppt" | "pptx" | "odp" | "mp4"
        | "mov" | "webm" | "mkv" | "m4v" | "avi" | "mp3" | "wav" | "m4a" | "ogg" | "flac"
        | "aac" => Some(Action::OpenDefault),
        "zip" | "tar" | "gz" | "tgz" | "7z" | "rar" | "exe" | "app" | "dmg" | "pkg" | "msi"
        | "msix" | "command" => Some(Action::Reveal),
        "xz" if path
            .file_stem()
            .and_then(|stem| Path::new(stem).extension())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("tar")) =>
        {
            Some(Action::Reveal)
        }
        _ => None,
    }
}

impl LocalFile {
    pub(crate) fn folder(identity: (u64, u64)) -> Self {
        Self {
            identity: Identity::Folder(identity),
            viewer: None,
        }
    }

    pub(crate) fn is_folder(self) -> bool {
        matches!(self.identity, Identity::Folder(_))
    }

    // Folder listings follow symlinks. Resolve them on the worker, then check the
    // listed identity against the path and the platform handle before dispatch.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn desktop_path(self, path: &Path) -> std::io::Result<std::path::PathBuf> {
        if self.is_folder() {
            path.canonicalize()
        } else {
            Ok(path.to_owned())
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn matches_metadata(self, path: &Path, metadata: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        match self.identity {
            Identity::Folder(id) => metadata.is_dir() && (metadata.dev(), metadata.ino()) == id,
            Identity::File(..) => {
                Self::from_metadata(path, metadata).is_some_and(|file| self.matches(file))
            }
        }
    }

    /// A transcript click has no previous preview. Establish file identity now,
    /// before the platform rechecks it at handoff. Never launch executable files.
    pub(crate) async fn inspect_transcript(path: &PathUri, action: Action) -> Option<Self> {
        let native = path.to_abs_path().ok()?;
        let native = native.as_path();
        #[cfg(windows)]
        if !Self::supports_explorer(path) {
            return None;
        }
        if default_action(native, /*image_preview*/ false) != Some(action) {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = tokio::fs::symlink_metadata(native).await.ok()?;
            if action != Action::Reveal && metadata.mode() & 0o111 != 0 {
                return None;
            }
            Self::from_metadata(native, &metadata)
        }
        #[cfg(not(unix))]
        Self::inspect(path).await
    }

    pub(crate) fn actions(self) -> impl Iterator<Item = (char, &'static str, Action)> {
        let open = match self.viewer {
            None => None,
            #[cfg(windows)]
            Some(Viewer::SidebarOnly) => None,
            Some(Viewer::Default | Viewer::Preview) if cfg!(target_os = "linux") => {
                Some("open with…")
            }
            Some(Viewer::Default) if cfg!(windows) => Some("open in Notepad"),
            Some(Viewer::Default) => Some("open"),
            Some(Viewer::Preview) => Some("open in Preview"),
        }
        .map(|label| ('o', label, Action::Open));
        let reveal = if cfg!(windows) && self.is_folder() {
            "open in Explorer"
        } else if cfg!(target_os = "linux") && self.is_folder() {
            "open in file manager"
        } else if cfg!(windows) {
            "show in Explorer"
        } else if cfg!(target_os = "linux") {
            "show in folder"
        } else {
            "show in Finder"
        };
        open.into_iter().chain([('f', reveal, Action::Reveal)])
    }

    // A preview may have restricted the file to Finder. Never upgrade that decision.
    pub(crate) fn matches(self, mut current: Self) -> bool {
        if self.viewer.is_none() {
            current.viewer = None;
        }
        self == current
    }

    #[cfg(not(windows))]
    pub(crate) async fn inspect(path: &PathUri) -> Option<Self> {
        let path = path.to_abs_path().ok()?;
        let metadata = tokio::fs::symlink_metadata(path.as_path()).await.ok()?;
        Self::from_metadata(path.as_path(), &metadata)
    }

    #[cfg(not(windows))]
    pub(crate) fn from_metadata(path: &Path, metadata: &std::fs::Metadata) -> Option<Self> {
        Self::from_cap_metadata(
            path,
            &cap_std::fs::Metadata::from_just_metadata(metadata.clone()),
        )
    }

    #[cfg(not(windows))]
    pub(crate) fn from_cap_metadata(path: &Path, metadata: &cap_std::fs::Metadata) -> Option<Self> {
        let bundle = cfg!(target_os = "macos")
            && metadata.is_dir()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
        if !metadata.is_file() && !bundle {
            return None;
        }
        let name = path.file_name()?.to_str()?;
        let ext = path
            .extension()
            .unwrap_or_default()
            .to_str()?
            .to_ascii_lowercase();
        let mut viewer = match ext.as_str() {
            "webm" | "mp4" | "m4v" | "mov" | "mkv" | "mp3" | "m4a" | "wav" | "pdf" | "csv"
            | "markdown" | "docx" | "xlsx" | "pptx" => Some(Viewer::Default),
            ext if SAFE_WORKSPACE_EXTENSIONS.contains(&ext) => Some(Viewer::Default),
            _ if crate::sidebar_image::supports_path(name) && metadata.len() <= 50 << 20 => {
                Some(Viewer::Preview)
            }
            _ => None,
        };
        #[cfg(unix)]
        use cap_std::fs::MetadataExt;
        #[cfg(unix)]
        if metadata.mode() & 0o111 != 0 {
            viewer = None;
        }
        if name.chars().any(char::is_control) {
            viewer = None;
        }
        Some(Self {
            #[cfg(unix)]
            identity: Identity::File(
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
            viewer,
        })
    }

    pub(crate) fn for_preview(
        mut self,
        result: &color_eyre::Result<crate::sidebar_image::DocumentContent>,
    ) -> Self {
        if self.viewer == Some(Viewer::Preview)
            && !matches!(result, Ok(crate::sidebar_image::DocumentContent::Image(_)))
        {
            self.viewer = None;
        }
        self
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn perform(
        self,
        action: Action,
        path: &PathUri,
        selected_entry: Option<&str>,
        canceled: impl Fn() -> bool,
    ) -> Result<(), &'static str> {
        self.open_command(action, path, selected_entry, canceled)?
            .output()
            .is_ok_and(|output| output.status.success())
            .then_some(())
            .ok_or(match action {
                Action::Reveal => "Could not show in Finder",
                Action::Open | Action::OpenBrowser | Action::OpenDefault => "Could not open file",
            })
    }

    #[cfg(target_os = "macos")]
    fn open_command(
        self,
        action: Action,
        path: &PathUri,
        selected_entry: Option<&str>,
        canceled: impl Fn() -> bool,
    ) -> Result<std::process::Command, &'static str> {
        use objc2_app_kit::NSWorkspace;
        use objc2_foundation::NSArray;
        use objc2_foundation::NSNumber;
        use objc2_foundation::NSURL;
        use objc2_foundation::NSURLIsAliasFileKey;

        const CHANGED: &str = "File changed. Reopen preview.";
        const VIEWERS: &[&str] = &[
            "/System/Applications/Preview.app",
            "/System/Applications/TextEdit.app",
            "/System/Applications/QuickTime Player.app",
            "/System/Applications/Music.app",
            "/Applications/VLC.app",
            "/Applications/IINA.app",
            "/Applications/Visual Studio Code.app",
            "/Applications/Xcode.app",
            "/Applications/Pages.app",
            "/Applications/Numbers.app",
            "/Applications/Keynote.app",
            "/Applications/Microsoft Word.app",
            "/Applications/Microsoft Excel.app",
            "/Applications/Microsoft PowerPoint.app",
        ];
        objc2::rc::autoreleasepool(|_| {
            let path = path.to_abs_path().map_err(|_| CHANGED)?;
            let path = self.desktop_path(path.as_path()).map_err(|_| CHANGED)?;
            let path = path.as_path();
            let reference = NSURL::from_file_path(path)
                .and_then(|url| url.fileReferenceURL())
                .ok_or(CHANGED)?;
            let check = || {
                let resolved = reference
                    .filePathURL()
                    .and_then(|url| url.to_file_path())
                    .ok_or(CHANGED)?;
                for current in [path, resolved.as_path()] {
                    let metadata = current.symlink_metadata().map_err(|_| CHANGED)?;
                    if !self.matches_metadata(current, &metadata) {
                        return Err(CHANGED);
                    }
                }
                if canceled() {
                    return Err("Request canceled");
                }
                Ok(())
            };
            let url = reference.absoluteString().ok_or(CHANGED)?.to_string();
            let mut command = codex_utils_process::background_command("/usr/bin/open");
            command.current_dir("/");
            check()?;
            // Revealing a folder stays safe if it is renamed to an application bundle.
            if action == Action::Reveal {
                // NSWorkspace can queue a worker's reveal on the main run loop,
                // which the TUI doesn't drive. Give open the same file reference.
                let url = if let Some(name) = selected_entry {
                    // Reveal only a direct child of the verified listing. A file
                    // reference must not resolve through a link to another folder.
                    let child = path.join(name);
                    let item = NSURL::from_file_path(&child)
                        .and_then(|url| url.fileReferenceURL())
                        .ok_or(CHANGED)?;
                    let resolved = item
                        .filePathURL()
                        .and_then(|url| url.to_file_path())
                        .ok_or(CHANGED)?;
                    if !self.is_folder() || child.parent() != Some(path) || resolved != child {
                        return Err(CHANGED);
                    }
                    check()?;
                    item.absoluteString().ok_or(CHANGED)?.to_string()
                } else {
                    url
                };
                command.args(["-R", "--", &url]);
                return Ok(command);
            }
            // Finder aliases are regular files. Never ask Launch Services to follow one.
            // SAFETY: Foundation exports this immutable key for the process lifetime.
            let key = unsafe { NSURLIsAliasFileKey };
            let alias = reference
                .resourceValuesForKeys_error(&NSArray::from_slice(&[key]))
                .ok()
                .and_then(|values| values.objectForKey(key))
                .and_then(|value| value.downcast::<NSNumber>().ok());
            if alias.is_none_or(|v| v.boolValue()) {
                return Err("Cannot open an alias");
            }
            let app = if action == Action::Open && self.viewer == Some(Viewer::Preview) {
                "/System/Applications/Preview.app".into()
            } else {
                // Ask Launch Services for the HTTPS handler without navigating anywhere.
                let target = match action {
                    Action::OpenBrowser => {
                        NSURL::URLWithString(objc2_foundation::ns_string!("https://example.com/"))
                            .ok_or(CHANGED)?
                    }
                    Action::OpenDefault => reference.clone(),
                    Action::Open if self.viewer == Some(Viewer::Default) => reference.clone(),
                    Action::Open | Action::Reveal => return Err("Could not open file"),
                };
                NSWorkspace::sharedWorkspace()
                    .URLForApplicationToOpenURL(&target)
                    .and_then(|url| url.to_file_path())
                    .filter(|app| {
                        if action == Action::Open {
                            app.to_str().is_some_and(|path| VIEWERS.contains(&path))
                        } else {
                            installed_viewer(app)
                        }
                    })
                    .ok_or("No supported app. Use Finder.")?
            };
            check()?;
            // Pin both the viewer and the file reference. No shell or PATH lookup.
            command.arg("-a").arg(app).arg("--").arg(url);
            Ok(command)
        })
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    pub(crate) fn perform(
        self,
        _: Action,
        _: &PathUri,
        _: impl Fn() -> bool,
    ) -> Result<(), &'static str> {
        Err("Desktop actions unavailable")
    }
}

#[cfg(target_os = "macos")]
fn installed_viewer(app: &Path) -> bool {
    // Launch Services reports Safari on the signed cryptex volume on recent macOS.
    app.starts_with("/Applications")
        || app.starts_with("/System/Applications")
        || app.starts_with("/System/Volumes/Preboot/Cryptexes/App/System/Applications")
}
