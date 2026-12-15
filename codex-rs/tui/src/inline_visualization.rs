//! Terminal fallback for assistant-authored inline visualization directives.

mod viewer;

use crate::legacy_core::config::Config;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::DateTime;
use codex_protocol::ThreadId;
use codex_protocol::items::AsyncUserInputQuestion;
use codex_protocol::permissions::FileSystemPolicyProjection;
use pulldown_cmark::Event;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;
use rand::RngCore as _;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use url::Url;
use uuid::Uuid;

use self::viewer::materialize_document;

const DIRECTIVE_PREFIX: &str = "::codex-inline-vis{";
const CONTENT_REFERENCE_PREFIX: &str = "\u{e200}visualize\u{e202}";
const CONTENT_REFERENCE_SUFFIX: char = '\u{e201}';
const MAX_FRAGMENT_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const LINK_PLACEHOLDER_PREFIX: &str = "https://codex.invalid/inline-visualization/";

#[cfg(test)]
thread_local! {
    pub(crate) static ROOT_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static CODE_BLOCK_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Debug)]
pub(crate) struct InlineVisualizationContext {
    visualizations_dir: PathBuf,
    thread_dir: PathBuf,
    viewer_dir: PathBuf,
    materialized_viewers: Arc<Mutex<HashMap<PathBuf, String>>>,
}

impl InlineVisualizationContext {
    #[cfg(test)]
    pub(crate) fn new(codex_home: &Path, thread_id: ThreadId) -> Option<Self> {
        Self::new_with_writable_roots(
            codex_home,
            &relative_thread_dir(thread_id)?,
            std::iter::empty(),
        )
    }

    pub(crate) fn from_config(config: &Config, thread_id: ThreadId) -> Option<Self> {
        Self::resolve(config, &relative_thread_dir(thread_id)?)
    }

    fn resolve(config: &Config, default_dir: &Path) -> Option<Self> {
        let file_system_policy = config.permissions.file_system_sandbox_policy();
        if file_system_policy.has_full_disk_write_access() {
            return None;
        }
        #[cfg(test)]
        ROOT_RESOLUTIONS.set(ROOT_RESOLUTIONS.get() + 1);
        let writable_roots = file_system_policy
            .resolve_for_enforcement(config.cwd.as_path(), FileSystemPolicyProjection::Native)
            .ok()?
            .writable_roots;
        let context = Self::new_with_writable_roots(
            config.codex_home.as_path(),
            default_dir,
            writable_roots.iter().map(|root| root.root.as_path()),
        )?;
        let viewer_caches = [
            config.codex_home.as_path().join("visualization-viewers"),
            context.viewer_dir.parent()?.parent()?.to_path_buf(),
        ];
        for viewer_cache in viewer_caches {
            if file_system_policy.can_write_local_path_with_cwd(&viewer_cache, config.cwd.as_path())
                || file_system_policy
                    .can_write_local_path_with_cwd(viewer_cache.parent()?, config.cwd.as_path())
                || writable_roots.iter().any(|root| {
                    root.is_path_writable(&viewer_cache)
                        || root.root.as_path().starts_with(&viewer_cache)
                })
            {
                return None;
            }
        }
        Some(context)
    }

    fn new_with_writable_roots<'a>(
        codex_home: &Path,
        default_dir: &Path,
        writable_roots: impl IntoIterator<Item = &'a Path>,
    ) -> Option<Self> {
        let codex_home = fs::canonicalize(codex_home).ok()?;
        let visualizations_dir = codex_home.join("visualizations");
        let granted_thread_dirs = writable_roots
            .into_iter()
            .filter(|root| is_visualization_thread_dir(&visualizations_dir, root))
            .collect::<Vec<_>>();
        let thread_dir = match granted_thread_dirs.as_slice() {
            [thread_dir] => (*thread_dir).to_path_buf(),
            _ => visualizations_dir.join(default_dir),
        };
        let artifact_thread_id = thread_dir.file_name()?.to_owned();
        Some(Self {
            visualizations_dir,
            thread_dir,
            viewer_dir: codex_home
                .join("visualization-viewers")
                .join(default_dir.file_name()?)
                .join(artifact_thread_id),
            materialized_viewers: Arc::default(),
        })
    }

    fn link_for(&self, file: &str) -> Option<Url> {
        let path = Path::new(file);
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.thread_dir).ok()?
        } else {
            path
        };
        if relative
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("html")
            || !matches!(
                relative.components().collect::<Vec<_>>().as_slice(),
                [Component::Normal(_)]
            )
        {
            return None;
        }

        let visualizations_dir = fs::canonicalize(&self.visualizations_dir).ok()?;
        let thread_dir = fs::canonicalize(&self.thread_dir).ok()?;
        if !thread_dir.starts_with(&visualizations_dir) {
            return None;
        }
        let fragment_path = fs::canonicalize(thread_dir.join(relative)).ok()?;
        if !fragment_path.starts_with(&thread_dir) {
            return None;
        }
        let viewer_path =
            materialize_document(&fragment_path, &self.viewer_dir, &self.materialized_viewers)
                .ok()?;
        Url::from_file_path(viewer_path).ok()
    }
}

fn relative_thread_dir(thread_id: ThreadId) -> Option<PathBuf> {
    let thread_id = thread_id.to_string();
    let (seconds, nanos) = Uuid::parse_str(&thread_id).ok()?.get_timestamp()?.to_unix();
    let created_at = DateTime::from_timestamp(i64::try_from(seconds).ok()?, nanos)?;
    Some(PathBuf::from(created_at.format("%Y/%m/%d").to_string()).join(thread_id))
}

fn is_visualization_thread_dir(visualizations_dir: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(visualizations_dir) else {
        return false;
    };
    let components = relative.components().collect::<Vec<_>>();
    matches!(
        components.as_slice(),
        [
            Component::Normal(_),
            Component::Normal(_),
            Component::Normal(_),
            Component::Normal(thread_id)
        ] if Uuid::parse_str(&thread_id.to_string_lossy()).is_ok()
    )
}

pub(crate) struct InlineVisualizationRewrite<'a> {
    pub(crate) markdown: Cow<'a, str>,
    // Markdown rendering only recognizes web links. Random placeholders let the renderer build the
    // link ranges normally, then allow the caller to retarget only links created from directives.
    pub(crate) trusted_file_links: HashMap<String, TrustedFileLink>,
}

pub(crate) struct TrustedFileLink {
    pub(crate) destination: Url,
    pub(crate) markdown_label: String,
    pub(crate) display_label: String,
    pub(crate) markdown_destination_label: String,
}

pub(crate) fn contains_inline_visualization(markdown: &str) -> bool {
    markdown.contains(DIRECTIVE_PREFIX) || markdown.contains(CONTENT_REFERENCE_PREFIX)
}

/// Share one permission check within a batch, only if a message needs a viewer.
pub(crate) struct MessageVisualizations<'a> {
    thread: Option<(&'a Config, ThreadId)>,
    context: OnceCell<Option<InlineVisualizationContext>>,
}

impl<'a> MessageVisualizations<'a> {
    pub(crate) fn new(config: Option<&'a Config>, thread_id: Option<ThreadId>) -> Self {
        Self {
            thread: config.zip(thread_id),
            context: OnceCell::new(),
        }
    }

    pub(crate) fn for_message(
        &self,
        markdown: &str,
        questions: &[AsyncUserInputQuestion],
    ) -> Option<InlineVisualizationContext> {
        let (config, thread_id) = self.thread?;
        if !contains_inline_visualization(markdown) {
            return None;
        }
        // A timestamp-less thread has no local viewer. Skip the Markdown scan too.
        let default_dir = relative_thread_dir(thread_id)?;
        if !needs_viewer(markdown, questions) {
            return None;
        }
        self.context
            .get_or_init(|| InlineVisualizationContext::resolve(config, &default_dir))
            .clone()
    }
}

fn needs_viewer(markdown: &str, questions: &[AsyncUserInputQuestion]) -> bool {
    // Question titles and bodies render separately, so fences cannot span them.
    !questions.is_empty()
        || lines_with_code_blocks(markdown)
            .any(|(line, is_code)| !is_code && parse_directive_file(line.trim()).is_some())
}

fn lines_with_code_blocks(markdown: &str) -> impl Iterator<Item = (&str, bool)> {
    #[cfg(test)]
    CODE_BLOCK_SCANS.set(CODE_BLOCK_SCANS.get() + 1);
    let mut code_block_ranges = Vec::<Range<usize>>::new();
    let mut code_block_start = None;
    for (event, range) in Parser::new_ext(markdown, Options::empty()).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => code_block_start = Some(range.start),
            Event::End(TagEnd::CodeBlock) => {
                if let Some(start) = code_block_start.take() {
                    code_block_ranges.push(start..range.end);
                }
            }
            _ => {}
        }
    }
    if let Some(start) = code_block_start {
        code_block_ranges.push(start..markdown.len());
    }

    // Both ranges and lines are ordered. Discard finished blocks as we go.
    let mut blocks = code_block_ranges.into_iter().peekable();
    let mut source_offset = 0;
    markdown.split_inclusive('\n').map(move |source_line| {
        let line_start = source_offset;
        source_offset += source_line.len();
        while blocks.next_if(|range| range.end <= line_start).is_some() {}
        let is_code = blocks
            .peek()
            .is_some_and(|range| range.start < source_offset);
        (source_line, is_code)
    })
}

pub(crate) fn rewrite_inline_visualizations<'a>(
    markdown: &'a str,
    context: Option<&InlineVisualizationContext>,
) -> InlineVisualizationRewrite<'a> {
    if !contains_inline_visualization(markdown) {
        return InlineVisualizationRewrite {
            markdown: Cow::Borrowed(markdown),
            trusted_file_links: HashMap::new(),
        };
    }

    let mut rewritten = String::with_capacity(markdown.len());
    let mut trusted_file_links = HashMap::new();
    for (source_line, is_code) in lines_with_code_blocks(markdown) {
        let (line, newline) = source_line
            .strip_suffix('\n')
            .map_or((source_line, ""), |line| (line, "\n"));
        let trimmed = line.trim();
        if is_code
            || (!trimmed.starts_with(DIRECTIVE_PREFIX)
                && !trimmed.starts_with(CONTENT_REFERENCE_PREFIX))
        {
            rewritten.push_str(line);
        } else if let Some(file) = parse_directive_file(trimmed) {
            if let Some(destination) = context.and_then(|context| context.link_for(&file)) {
                let placeholder = link_placeholder();
                let (markdown_label, display_label) = visualization_link_labels(&file);
                let markdown_destination_label = escape_markdown_label(destination.as_str());
                rewritten.push_str(&format!(
                    "{markdown_label}  \n[{markdown_destination_label}]({placeholder})"
                ));
                trusted_file_links.insert(
                    placeholder,
                    TrustedFileLink {
                        destination,
                        markdown_label,
                        display_label,
                        markdown_destination_label,
                    },
                );
            } else {
                rewritten.push_str("_Visualization unavailable on this device._");
            }
        } else if trimmed.ends_with(CONTENT_REFERENCE_SUFFIX)
            || (trimmed.starts_with(DIRECTIVE_PREFIX) && trimmed.ends_with('}'))
        {
            rewritten.push_str("_Visualization unavailable on this device._");
        }
        rewritten.push_str(newline);
    }
    InlineVisualizationRewrite {
        markdown: Cow::Owned(rewritten),
        trusted_file_links,
    }
}

fn visualization_link_labels(file: &str) -> (String, String) {
    let name = Path::new(file)
        .file_stem()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("generated");
    let escaped_name = escape_markdown_label(name);
    (
        format!("Open {escaped_name} visualization in the browser"),
        format!("Open {name} visualization in the browser"),
    )
}

fn escape_markdown_label(label: &str) -> String {
    let mut escaped = String::with_capacity(label.len());
    for character in label.chars() {
        if character.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn link_placeholder() -> String {
    let mut bytes = [0_u8; 24];
    rand::rng().fill_bytes(&mut bytes);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    format!("{LINK_PLACEHOLDER_PREFIX}{token}")
}

fn parse_directive_file(directive: &str) -> Option<Cow<'_, str>> {
    if let Some(attributes) = directive.strip_prefix(DIRECTIVE_PREFIX) {
        let attributes = attributes.strip_suffix('}')?.trim();
        let value = attributes.strip_prefix("file=\"")?.strip_suffix('"')?;
        return (!value.is_empty() && !value.contains('"')).then_some(Cow::Borrowed(value));
    }

    let payload = directive
        .strip_prefix(CONTENT_REFERENCE_PREFIX)?
        .strip_suffix(CONTENT_REFERENCE_SUFFIX)?;
    let payload = serde_json::from_str::<serde_json::Value>(payload).ok()?;
    let path = payload.get("path")?.as_str()?;
    Path::new(path)
        .is_absolute()
        .then(|| Cow::Owned(path.to_string()))
}

#[cfg(test)]
#[path = "inline_visualization_tests.rs"]
mod tests;
