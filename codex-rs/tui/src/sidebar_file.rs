//! Bind explicit desktop requests to the regular file observed during the preview read.
//! A failed decoder doesn't prevent the file manager from selecting the file.

use crate::terminal_hyperlinks::SAFE_WORKSPACE_EXTENSIONS;
#[cfg(not(windows))]
use codex_utils_path_uri::PathUri;
#[cfg(not(windows))]
use std::path::Path;

#[cfg(target_os = "linux")]
mod linux;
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LocalFile {
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    identity: (u32, u64, u64, u64),
    pub(crate) viewer: Option<Viewer>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Open,
    Reveal,
}

impl LocalFile {
    pub(crate) fn actions(self) -> impl Iterator<Item = (char, &'static str, Action)> {
        let open = self.viewer.map(|viewer| {
            let label = match viewer {
                Viewer::Default | Viewer::Preview if cfg!(target_os = "linux") => "open with…",
                Viewer::Default if cfg!(windows) => "open in Notepad",
                Viewer::Default => "open",
                Viewer::Preview => "open in Preview",
            };
            ('o', label, Action::Open)
        });
        let reveal = if cfg!(windows) {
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
        if !metadata.is_file() {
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
            identity: (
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
        canceled: impl Fn() -> bool,
    ) -> Result<(), &'static str> {
        self.open_command(action, path, canceled)?
            .output()
            .is_ok_and(|output| output.status.success())
            .then_some(())
            .ok_or(match action {
                Action::Reveal => "Could not show in Finder",
                Action::Open => "Could not open file",
            })
    }

    #[cfg(target_os = "macos")]
    fn open_command(
        self,
        action: Action,
        path: &PathUri,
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
                    let observed = Self::from_metadata(current, &metadata).ok_or(CHANGED)?;
                    if !self.matches(observed) {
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
            if action == Action::Reveal {
                // NSWorkspace can queue a worker's reveal on the main run loop,
                // which the TUI doesn't drive. Give open the same file reference.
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
            let app = match self.viewer.ok_or("Could not open file")? {
                Viewer::Preview => "/System/Applications/Preview.app".into(),
                Viewer::Default => NSWorkspace::sharedWorkspace()
                    .URLForApplicationToOpenURL(&reference)
                    .and_then(|url| url.to_file_path())
                    .filter(|app| app.to_str().is_some_and(|path| VIEWERS.contains(&path)))
                    .ok_or("No supported app. Use Finder.")?,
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
