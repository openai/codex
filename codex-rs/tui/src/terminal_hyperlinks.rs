//! Semantic terminal hyperlinks carried separately from visible TUI text.
//!
//! Layout code measures and wraps ordinary ratatui lines. Hyperlink annotations are applied only
//! when text reaches a terminal buffer or scrollback writer so OSC 8 bytes never affect geometry.

pub(crate) mod bidi;
mod paragraph;
mod source;

pub(crate) use paragraph::HyperlinkParagraph;
pub(crate) use paragraph::HyperlinkRows;
pub(crate) use paragraph::HyperlinkText;
pub(crate) use paragraph::mark_hyperlink_cells;
pub(crate) use source::LineWrapPolicy;
pub(crate) use source::LogicalLineSource;

use std::num::NonZeroU16;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use ratatui::buffer::Buffer;
use ratatui::buffer::CellDiffOption;
use ratatui::buffer::CellWidth;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use ratatui::widgets::Wrap;
use unicode_segmentation::UnicodeSegmentation;
use url::Url;

use crate::line_truncation::line_width;
use crate::markdown_render::FileLink;
use crate::markdown_render::SourceLocation;
use crate::render::line_utils::line_to_borrowed;
use crate::render::line_utils::line_to_static;
use crate::width::display_width;
use crate::wrapping::RtOptions;

// Destinations are repeated in every linked buffer cell. Leave oversized URLs as plain text.
const MAX_HYPERLINK_DESTINATION_BYTES: usize = 8 * 1024;

/// A Cloud reply can receive its computer after a link has scrolled into history.
/// Every copy of the link reads the same binding, which cannot be redirected.
pub(crate) type FileEnvironment =
    Arc<std::sync::OnceLock<codex_protocol::items::MessageFileEnvironment>>;

/// A link's spans and wrapped fragments share an occurrence. Bare URLs also
/// need a source byte during streaming, but keep their original Tab behavior.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LinkSource {
    pub(crate) id: Arc<()>,
    pub(crate) origin: LinkOrigin,
    pub(crate) file_environment: Option<FileEnvironment>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum LinkOrigin {
    #[default]
    Plain,
    Markdown(usize),
    Bare(usize),
}

impl LinkSource {
    pub(crate) fn markdown(offset: usize) -> Self {
        Self {
            origin: LinkOrigin::Markdown(offset),
            ..Self::default()
        }
    }

    pub(crate) fn markdown_offset(&self) -> Option<usize> {
        match self.origin {
            LinkOrigin::Markdown(offset) => Some(offset),
            LinkOrigin::Bare(_) | LinkOrigin::Plain => None,
        }
    }
}

/// Bind links in both incremental and completed output to their originating computer.
pub(crate) fn bind_file_environment(
    lines: &mut [HyperlinkLine],
    environment: &Option<FileEnvironment>,
) {
    if let Some(environment) = environment {
        for link in lines.iter_mut().flat_map(|line| &mut line.hyperlinks) {
            if link.is_document() {
                link.source.file_environment = Some(Arc::clone(environment));
            }
        }
    }
}

#[derive(Clone, Eq)]
pub(crate) struct TerminalHyperlink {
    pub(crate) columns: Range<usize>,
    pub(crate) destination: String,
    destination_kind: DestinationKind,
    pub(crate) source: LinkSource,
}

// Rendering equality excludes source provenance, which can differ between streaming and full renders.
impl PartialEq for TerminalHyperlink {
    fn eq(&self, other: &Self) -> bool {
        self.columns == other.columns
            && self.destination == other.destination
            && self.destination_kind == other.destination_kind
    }
}

// The link offset is layout metadata, like HyperlinkLine source provenance.
impl std::fmt::Debug for TerminalHyperlink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalHyperlink")
            .field("columns", &self.columns)
            .field("destination", &self.destination)
            .field("destination_kind", &self.destination_kind)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DestinationKind {
    Agent(codex_protocol::ThreadId),
    DotExchange,
    Web,
    /// A generated visualization, validated workspace artifact, or locally viewed image.
    TrustedFile,
    /// A local document target used only by an enabled workspace transcript.
    Document(Option<SourceLocation>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ReaderLink {
    Agent(codex_protocol::ThreadId),
    External(String),
    Document(FileLink),
}

impl ReaderLink {
    pub(crate) fn into_destination(self) -> String {
        match self {
            Self::Agent(id) => format!("codex-agent:{id}"),
            Self::External(url) => url,
            Self::Document(mut link) => {
                if let Some(location) = link.location {
                    for (separator, point) in [(':', Some(location.start)), ('-', location.end)] {
                        let Some(point) = point else { break };
                        link.path.push(separator);
                        link.path.push_str(&point.line.to_string());
                        if let Some(column) = point.column {
                            link.path.push(':');
                            link.path.push_str(&column.to_string());
                        }
                    }
                }
                link.path
            }
        }
    }
}

/// An existing, inert source file proven to remain inside its session workspace.
pub(crate) struct TrustedWorkspaceFile(Url);

pub(crate) const SAFE_WORKSPACE_EXTENSIONS: &[&str] = &[
    "rs", "go", "c", "cc", "cpp", "h", "hpp", "java", "kt", "swift", "toml", "json", "yaml", "yml",
    "md", "txt", "css",
];

/// Replaying history is not permission to connect to a network share.
/// Even a file owned by the local app server can name a remote UNC host.
pub(crate) fn preview_uri(uri: PathUri) -> Option<PathUri> {
    uri.check_file_link_target().ok()?;
    (!uri.to_url().has_host()).then_some(uri)
}

/// The reader infers UNC from two leading separators, even /\ on POSIX.
pub(crate) fn reader_path(uri: &PathUri) -> Option<String> {
    let native = LegacyAppPathString::from_inferred_path_uri_exact(uri)?;
    (native.infer_absolute_path_convention() == uri.infer_path_convention())
        .then(|| native.into_string())
}

/// A terminal-local file URL can represent POSIX `/C:/` even though a
/// cross-platform file reference would read it as a Windows drive.
pub(crate) fn file_url(path: &Path) -> Option<Url> {
    if cfg!(unix) {
        let url = Url::from_file_path(path).ok()?;
        // A browser interprets a literal `C|` as `C:`. Check the URL as it will be opened.
        let url = Url::parse(&url.as_str().replace('|', "%7C")).ok()?;
        return (!url.path().contains("%00")
            && url.to_file_path().ok()?.as_os_str() == path.as_os_str())
        .then_some(url);
    }
    PathUri::for_file_link(path).map(|uri| uri.to_url())
}

impl TrustedWorkspaceFile {
    pub(crate) fn validate(workspace: &Path, candidate: &str) -> Option<Self> {
        if candidate.is_empty()
            || candidate.len() > 512
            || candidate.contains(':')
            || candidate.chars().any(char::is_control)
        {
            return None;
        }
        let normalized = candidate.replace('\\', "/");
        let path = Path::new(&normalized);
        if path.is_absolute()
            || normalized
                .split('/')
                .any(|part| part.is_empty() || part.starts_with('.'))
            || !SAFE_WORKSPACE_EXTENSIONS.contains(&path.extension()?.to_str()?)
        {
            return None;
        }
        let workspace = workspace.canonicalize().ok()?;
        let target = workspace.join(path).canonicalize().ok()?;
        let relative = target.strip_prefix(&workspace).ok()?;
        if !target.metadata().ok()?.is_file()
            || target.extension() != path.extension()
            || relative
                .iter()
                .any(|part| part.to_string_lossy().starts_with('.'))
        {
            return None;
        }
        Url::from_file_path(target).ok().map(Self)
    }
}

impl TerminalHyperlink {
    pub(crate) fn same_occurrence(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.source.id, &other.source.id)
            && self.destination_kind == other.destination_kind
            && self.destination == other.destination
    }

    pub(crate) fn web(columns: Range<usize>, destination: String) -> Self {
        Self {
            columns,
            destination,
            destination_kind: DestinationKind::Web,
            source: LinkSource::default(),
        }
    }

    pub(crate) fn retarget_to_trusted_file(&mut self, destination: &Url) {
        // General Markdown never promotes file URLs. Only generated visualization links use this
        // path; spoken workspace artifacts require a separately validated capability.
        debug_assert_eq!(destination.scheme(), "file");
        self.destination = destination.to_string();
        self.destination_kind = DestinationKind::TrustedFile;
    }

    /// A viewed image can live outside the workspace. Only link a local regular file whose
    /// resolved extension opens as an image (a symlink named screenshot.png may target a script).
    pub(crate) fn viewed_image(columns: Range<usize>, path: &Path) -> Option<Self> {
        let local_image_url = |path: &Path| {
            image::ImageFormat::from_path(path).ok()?;
            file_url(path).filter(|url| !url.has_host())
        };
        local_image_url(path)?;
        // A Windows junction can lead to a UNC share. Check parents before following any of them.
        #[cfg(windows)]
        for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if ancestor.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT
                != 0
            {
                return None;
            }
        }
        let target = path.canonicalize().ok()?;
        let url = local_image_url(&target)?;
        if !target.is_file() {
            return None;
        }
        Some(Self {
            columns,
            destination: url.into(),
            destination_kind: DestinationKind::TrustedFile,
            source: LinkSource::default(),
        })
    }

    pub(crate) fn trusted_workspace_file(
        columns: Range<usize>,
        file: TrustedWorkspaceFile,
    ) -> Self {
        Self {
            columns,
            destination: file.0.to_string(),
            destination_kind: DestinationKind::TrustedFile,
            source: LinkSource::default(),
        }
    }

    pub(crate) fn agent(columns: Range<usize>, id: codex_protocol::ThreadId) -> Self {
        Self {
            columns,
            destination: id.to_string(),
            destination_kind: DestinationKind::Agent(id),
            source: LinkSource::default(),
        }
    }

    pub(crate) fn agent_id(&self) -> Option<codex_protocol::ThreadId> {
        match self.destination_kind {
            DestinationKind::Agent(id) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn document(columns: Range<usize>, link: FileLink) -> Self {
        Self {
            columns,
            destination: link.path,
            destination_kind: DestinationKind::Document(link.location),
            source: LinkSource {
                file_environment: link.environment,
                ..LinkSource::default()
            },
        }
    }

    pub(crate) fn is_document(&self) -> bool {
        matches!(self.destination_kind, DestinationKind::Document(_))
    }

    pub(crate) fn reader_destination(&self, documents: bool) -> Option<ReaderLink> {
        if documents && let DestinationKind::Document(location) = self.destination_kind {
            Some(ReaderLink::Document(FileLink {
                path: self.destination.clone(),
                location,
                environment: self.source.file_environment.clone(),
            }))
        } else {
            self.terminal_destination().map(ReaderLink::External)
        }
    }

    pub(crate) fn with_columns(&self, columns: Range<usize>) -> Self {
        Self {
            columns,
            ..self.clone()
        }
    }

    pub(crate) fn sidebar_destination(&self) -> Option<ReaderLink> {
        match self.destination_kind {
            DestinationKind::Document(_) if self.destination.ends_with('/') => None,
            DestinationKind::TrustedFile | DestinationKind::Agent(_) => None,
            DestinationKind::DotExchange => None,
            DestinationKind::Document(_) | DestinationKind::Web => {
                self.reader_destination(/*documents*/ true)
            }
        }
    }

    pub(crate) fn interaction_destination(&self) -> Option<String> {
        if self.destination_kind == DestinationKind::DotExchange {
            return Some(self.destination.clone());
        }
        if crate::thread_links::thread_id(&self.destination).is_some() {
            return Some(self.destination.clone());
        }
        self.terminal_destination()
    }

    pub(crate) fn dot_exchange(columns: Range<usize>, message: &str) -> Self {
        Self {
            columns,
            destination: format!("codex-dot-replies:{message}"),
            destination_kind: DestinationKind::DotExchange,
            source: LinkSource::default(),
        }
    }

    pub(crate) fn terminal_destination(&self) -> Option<String> {
        match self.destination_kind {
            DestinationKind::Document(_) | DestinationKind::Agent(_) => None,
            DestinationKind::DotExchange => None,
            DestinationKind::Web => web_destination(&self.destination),
            DestinationKind::TrustedFile => trusted_file_destination(&self.destination),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct HyperlinkLine {
    pub(crate) line: Line<'static>,
    pub(crate) hyperlinks: Vec<TerminalHyperlink>,
    pub(crate) source: Option<LogicalLineSource>,
}

// Source provenance is shared layout metadata; omit it from visual diagnostics to avoid
// repeating an entire logical line for every wrapped fragment.
impl std::fmt::Debug for HyperlinkLine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HyperlinkLine")
            .field("line", &self.line)
            .field("hyperlinks", &self.hyperlinks)
            .finish()
    }
}

impl PartialEq for HyperlinkLine {
    fn eq(&self, other: &Self) -> bool {
        self.line == other.line && self.hyperlinks == other.hyperlinks
    }
}

impl Eq for HyperlinkLine {}

/// Cache equality also tracks source whitespace hidden by display wrapping.
pub(crate) fn lines_with_sources_eq(left: &[HyperlinkLine], right: &[HyperlinkLine]) -> bool {
    left == right
        && left.iter().zip(right).all(|(left, right)| {
            left.source == right.source
                && left
                    .hyperlinks
                    .iter()
                    .zip(&right.hyperlinks)
                    .all(|(left, right)| left.source == right.source)
        })
}

pub(crate) fn source_span_width(span: &Span<'_>) -> usize {
    source_text_width(&span.content)
}

/// Link columns count painted graphemes, even when adjacent letters (lam-alef)
/// measure as a single ligature in the whole string.
pub(crate) fn source_text_width(text: &str) -> usize {
    if text.is_ascii() {
        return display_width(text);
    }
    text.graphemes(/*is_extended*/ true)
        .map(display_width)
        .sum()
}

impl HyperlinkLine {
    pub(crate) fn new(line: Line<'static>) -> Self {
        Self {
            line,
            hyperlinks: Vec::new(),
            source: None,
        }
    }

    pub(crate) fn width(&self) -> usize {
        line_width(&self.line)
    }

    /// The transcript expands tabs after wrapping. Keep their source columns until then.
    pub(crate) fn source_width(&self) -> usize {
        self.line.iter().map(source_span_width).sum()
    }

    pub(crate) fn push_span(&mut self, span: Span<'static>, destination: Option<&str>) {
        if let Some(destination) = destination.and_then(markdown_destination) {
            self.push_linked_span(span, self.source_width(), destination);
        } else {
            self.source = None;
            self.line.push_span(span);
        }
    }

    pub(crate) fn push_linked_span(
        &mut self,
        span: Span<'static>,
        start: usize,
        destination: String,
    ) {
        self.source = None;
        let end = start + source_span_width(&span);
        self.line.push_span(span);
        if end > start {
            self.hyperlinks
                .push(TerminalHyperlink::web(start..end, destination));
        }
    }

    pub(crate) fn clip_hyperlinks_to_width(&mut self, width: usize) {
        self.hyperlinks.retain_mut(|link| {
            link.columns.end = link.columns.end.min(width);
            !link.columns.is_empty()
        });
    }

    /// Native scrollback paints the row style last. Resolve text styles onto the spans so
    /// inline Markdown and gutter overrides survive, keeping the background for empty columns.
    pub(crate) fn resolve_span_styles(mut self) -> Self {
        let style = std::mem::take(&mut self.line.style);
        self.line.style.bg = style.bg;
        for span in &mut self.line.spans {
            span.style = style.patch(span.style);
        }
        self
    }

    pub(crate) fn style(mut self, style: ratatui::style::Style) -> Self {
        self.line = self.line.style(style);
        if let Some(source) = &mut self.source {
            source.line_style = style;
        }
        self
    }
}

impl From<Line<'static>> for HyperlinkLine {
    fn from(line: Line<'static>) -> Self {
        Self::new(line)
    }
}

impl From<&'static str> for HyperlinkLine {
    fn from(text: &'static str) -> Self {
        Self::new(Line::from(text))
    }
}

impl From<String> for HyperlinkLine {
    fn from(text: String) -> Self {
        Self::new(Line::from(text))
    }
}

pub(crate) fn visible_lines(lines: Vec<HyperlinkLine>) -> Vec<Line<'static>> {
    lines.into_iter().map(|line| line.line).collect()
}

pub(crate) fn visible_lines_ref(lines: &[HyperlinkLine]) -> Vec<Line<'_>> {
    lines
        .iter()
        .map(|line| line_to_borrowed(&line.line))
        .collect()
}

pub(crate) fn plain_hyperlink_lines(lines: Vec<Line<'static>>) -> Vec<HyperlinkLine> {
    lines.into_iter().map(HyperlinkLine::new).collect()
}

pub(crate) fn prefix_hyperlink_lines(
    lines: Vec<HyperlinkLine>,
    initial_prefix: Span<'static>,
    subsequent_prefix: Span<'static>,
) -> Vec<HyperlinkLine> {
    lines
        .into_iter()
        .enumerate()
        .map(|(index, mut line)| {
            let prefix = if index == 0 {
                initial_prefix.clone()
            } else {
                subsequent_prefix.clone()
            };
            let shift = display_width(prefix.content.as_ref());
            let mut source = line
                .source
                .take()
                .unwrap_or_else(|| LogicalLineSource::from_line(&line.line));
            source.prefix_bytes += prefix.content.len();
            source
                .continuation_indent
                .spans
                .insert(/*index*/ 0, subsequent_prefix.clone());
            line.source = Some(source);
            let mut spans = Vec::with_capacity(line.line.spans.len() + 1);
            spans.push(prefix);
            spans.extend(line.line.spans);
            line.line = Line::from(spans).style(line.line.style);
            for hyperlink in &mut line.hyperlinks {
                hyperlink.columns = hyperlink.columns.start + shift..hyperlink.columns.end + shift;
            }
            line
        })
        .collect()
}

/// Retain a known first-line label in copy text without changing the existing wrapping.
///
/// The label may precede Markdown indentation or follow a display-only gutter.
/// Only the first row's shared logical source is updated.
pub(crate) fn retain_initial_prefix(lines: &mut [HyperlinkLine], prefix: &str) {
    let Some(origin) = lines.first().and_then(|line| line.source.clone()) else {
        return;
    };
    let first = LogicalLineSource::from_line(&lines[0].line);
    let indent = &first.text[..origin.prefix_bytes];
    let Some(label_start) = indent.rfind(prefix) else {
        return;
    };
    let retained = &indent[label_start..];
    let prefix_line = first.styled_range(label_start..origin.prefix_bytes);
    let mut styles = LogicalLineSource::from_line(&prefix_line).styles.to_vec();
    styles.extend(origin.styles.iter().map(|(range, style)| {
        (
            range.start + retained.len()..range.end + retained.len(),
            origin.line_style.patch(*style).patch(origin.span_style),
        )
    }));
    let styles = std::sync::Arc::from(styles);
    let text: std::sync::Arc<str> = format!("{retained}{}", origin.text).into();
    let labelled_body = origin
        .copy
        .as_ref()
        .map(|_| std::sync::Arc::new((prefix.len(), origin.clone())));
    for (index, line) in lines.iter_mut().enumerate() {
        let Some(source) = line
            .source
            .as_mut()
            .filter(|source| std::sync::Arc::ptr_eq(&source.text, &origin.text))
        else {
            continue;
        };
        source.text = std::sync::Arc::clone(&text);
        source.styles = std::sync::Arc::clone(&styles);
        source.labelled_body = labelled_body.clone();
        source.line_style = ratatui::style::Style::default();
        source.span_style = ratatui::style::Style::default();
        source.range = source.range.start + retained.len()..source.range.end + retained.len();
        if index == 0 {
            source.range.start = 0;
            source.prefix_bytes -= retained.len();
        }
    }
}

pub(crate) fn adaptive_wrap_hyperlink_lines(
    lines: &[HyperlinkLine],
    options: RtOptions<'static>,
) -> Vec<HyperlinkLine> {
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let options = if index == 0 {
            options.clone()
        } else {
            options
                .clone()
                .initial_indent(options.subsequent_indent.clone())
        };
        let mut source = line.clone();
        source
            .source
            .get_or_insert_with(|| LogicalLineSource::from_line(&line.line))
            .continuation_indent = options.subsequent_indent.clone();
        out.extend(remap_source_wrapped_line(
            &source,
            crate::wrapping::adaptive_wrap_line_with_source(&line.line, options),
        ));
    }
    out
}

pub(crate) fn annotate_web_urls(lines: Vec<Line<'static>>) -> Vec<HyperlinkLine> {
    lines.into_iter().map(annotate_web_urls_in_line).collect()
}

pub(crate) fn annotate_web_urls_in_line(line: Line<'static>) -> HyperlinkLine {
    let text = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    let mut out = HyperlinkLine::new(line);
    out.hyperlinks = web_links_in_text(&text);
    out
}

/// Hard newlines defeat terminal URL detection. Discover destinations on the source
/// before projecting them onto wrapped rows, preserving any explicit link targets.
pub(crate) fn with_detected_web_links(
    line: &HyperlinkLine,
    truncated: bool,
) -> std::borrow::Cow<'_, HyperlinkLine> {
    use std::borrow::Cow;

    let mut text = line_text(&line.line);
    if truncated {
        // The final whitespace-delimited token may be only a prefix of a URL.
        text.truncate(text.rfind(char::is_whitespace).unwrap_or_default());
    }
    let mut source = Cow::Borrowed(line);
    for link in web_links_in_text(&text) {
        if !line.hyperlinks.iter().any(|existing| {
            existing.columns.start < link.columns.end && link.columns.start < existing.columns.end
        }) {
            source.to_mut().hyperlinks.push(link);
        }
    }
    if let Cow::Owned(annotated) = &mut source {
        annotated.hyperlinks.sort_by_key(|link| link.columns.start);
    }
    source
}

/// Project annotations from the exact source slices used by the existing wrapping algorithm.
pub(crate) fn remap_source_wrapped_line(
    source: &HyperlinkLine,
    wrapped: Vec<crate::wrapping::WrappedLine<'_>>,
) -> Vec<HyperlinkLine> {
    let text = line_text(&source.line);
    let mut logical = source
        .source
        .clone()
        .unwrap_or_else(|| LogicalLineSource::from_line(&source.line));
    // Wrapping bakes the row style into each span; mirror it once for all source fragments.
    if logical.line_style != ratatui::style::Style::default() {
        logical.styles = logical
            .styles
            .iter()
            .map(|(range, style)| (range.clone(), logical.line_style.patch(*style)))
            .collect::<Vec<_>>()
            .into();
    }
    let mut source_byte = 0;
    let mut source_column = 0;
    wrapped
        .into_iter()
        .map(|wrapped| {
            let line = line_to_static(&wrapped.line);
            let displayed = line_text(&line);
            let prefix_columns = source_text_width(&displayed[..wrapped.prefix_bytes]);
            // Some wrapping paths retain a one-past-the-end cursor sentinel. Span slicing already
            // clips that sentinel to the visible line; keep hyperlink and source projection on the
            // same bounded range instead of indexing past the flattened text.
            let range = wrapped.range.start.min(text.len())..wrapped.range.end.min(text.len());
            let hyperlinks = if source.hyperlinks.is_empty() {
                Vec::new()
            } else {
                source_column += source_text_width(&text[source_byte..range.start]);
                let start = source_column;
                let end = start + source_text_width(&text[range.clone()]);
                source_byte = range.end;
                source_column = end;
                project_hyperlink_columns(&source.hyperlinks, start..end, prefix_columns)
            };
            HyperlinkLine {
                line,
                hyperlinks,
                source: Some(logical.wrapped(range, wrapped.prefix_bytes)),
            }
        })
        .collect()
}

/// Translate links intersecting a source fragment into columns on the displayed row.
pub(crate) fn project_hyperlink_columns(
    links: &[TerminalHyperlink],
    source: Range<usize>,
    prefix: usize,
) -> Vec<TerminalHyperlink> {
    links
        .iter()
        .filter_map(|link| {
            let first = link.columns.start.max(source.start);
            let last = link.columns.end.min(source.end);
            (first < last).then(|| {
                link.with_columns(prefix + first - source.start..prefix + last - source.start)
            })
        })
        .collect()
}

/// Re-attach source hyperlink ranges after visible-text wrapping has split a line.
///
/// Link text is matched in display order so a URL split across table rows retains the complete
/// destination on every rendered fragment. Whitespace inserted or removed at line boundaries is
/// ignored while matching; hyperlink destinations themselves are never reconstructed from output.
/// This legacy projection does not infer logical source provenance. New wrapping callers should
/// pass authoritative ranges to [`remap_source_wrapped_line`].
pub(crate) fn remap_wrapped_line(
    source: &HyperlinkLine,
    wrapped: Vec<Line<'static>>,
) -> Vec<HyperlinkLine> {
    let mut out = plain_hyperlink_lines(wrapped);
    if source.hyperlinks.is_empty() && source.source.is_none() {
        return out;
    }
    let source_text = line_text(&source.line);
    if source_text.trim().is_empty() {
        for line in &mut out {
            line.source = source.source.clone();
        }
        return out;
    }
    let mut source_byte = 0usize;
    let mut source_column = 0usize;
    let mut link_index = 0usize;
    for (index, line) in out.iter_mut().enumerate() {
        if index > 0 {
            let trimmed = source_text[source_byte..].trim_start_matches(char::is_whitespace);
            let skipped = source_text[source_byte..].len() - trimmed.len();
            source_column += display_width(&source_text[source_byte..source_byte + skipped]);
            source_byte += skipped;
        }

        let rendered = line_text(&line.line);
        let remaining = &source_text[source_byte..];
        let Some(rendered_start) = longest_suffix_matching_prefix(&rendered, remaining) else {
            continue;
        };
        let mapped = &rendered[rendered_start..];
        line.source = source
            .source
            .as_ref()
            .map(|source| source.wrapped(source_byte..source_byte + mapped.len(), rendered_start));
        let mut output_column = display_width(&rendered[..rendered_start]);
        for grapheme in mapped.graphemes(/*is_extended*/ true) {
            let width = display_width(grapheme);
            while source
                .hyperlinks
                .get(link_index)
                .is_some_and(|link| link.columns.end <= source_column)
            {
                link_index += 1;
            }
            if let Some(link) = source
                .hyperlinks
                .get(link_index)
                .filter(|link| link.columns.contains(&source_column))
            {
                push_link_range(line, output_column..output_column + width, link);
            }
            source_column += width;
            output_column += width;
        }
        source_byte += mapped.len();
    }
    out
}

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn longest_suffix_matching_prefix(rendered: &str, source: &str) -> Option<usize> {
    rendered
        .grapheme_indices(/*is_extended*/ true)
        .map(|(index, _)| index)
        .chain(std::iter::once(rendered.len()))
        .find(|index| source.starts_with(&rendered[*index..]) && *index < rendered.len())
}

fn push_link_range(line: &mut HyperlinkLine, range: Range<usize>, link: &TerminalHyperlink) {
    if range.is_empty() {
        return;
    }
    if let Some(previous) = line.hyperlinks.last_mut()
        && previous.same_occurrence(link)
        && previous.columns.end == range.start
    {
        previous.columns.end = range.end;
        return;
    }
    line.hyperlinks.push(link.with_columns(range));
}

fn web_link_ranges(text: &str) -> impl Iterator<Item = (Range<usize>, String)> + '_ {
    let mut search_from = 0;
    text.split_whitespace().filter_map(move |raw_token| {
        let relative_start = text[search_from..].find(raw_token)?;
        let raw_start = search_from + relative_start;
        search_from = raw_start + raw_token.len();
        let trimmed_start = raw_token
            .find(|ch: char| !is_leading_punctuation(ch))
            .unwrap_or(raw_token.len());
        let trimmed_end = trailing_url_end(&raw_token[trimmed_start..]) + trimmed_start;
        if trimmed_start >= trimmed_end {
            return None;
        }
        let range = raw_start + trimmed_start..raw_start + trimmed_end;
        let destination = web_destination(&text[range.clone()])?;
        Some((range, destination))
    })
}

pub(crate) fn web_links_in_text(text: &str) -> Vec<TerminalHyperlink> {
    web_links_in_text_at(text, /*markdown_offset*/ None)
}

pub(crate) fn web_links_in_text_at(
    text: &str,
    markdown_offset: Option<usize>,
) -> Vec<TerminalHyperlink> {
    let mut links = Vec::new();
    let mut source_byte = 0usize;
    let mut source_column = 0usize;
    for (range, destination) in web_link_ranges(text) {
        let candidate_start = range.start;
        // Measure disjoint prefixes so scanning a draft with many URLs stays linear.
        source_column += source_text_width(&text[source_byte..candidate_start]);
        source_byte = candidate_start;
        let end = source_column + source_text_width(&text[range]);
        let mut link = TerminalHyperlink::web(source_column..end, destination);
        if let Some(offset) = markdown_offset {
            link.source.origin = LinkOrigin::Bare(offset + candidate_start);
        }
        links.push(link);
    }
    links
}

fn is_leading_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | '.' | ';' | '!' | '\'' | '"'
    )
}

fn trailing_url_end(candidate: &str) -> usize {
    // Count delimiter balances once rather than rescanning for every trailing closer.
    let mut balances = [0isize; 4];
    for ch in candidate.chars() {
        match ch {
            '(' => balances[0] += 1,
            ')' => balances[0] -= 1,
            '[' => balances[1] += 1,
            ']' => balances[1] -= 1,
            '{' => balances[2] += 1,
            '}' => balances[2] -= 1,
            '<' => balances[3] += 1,
            '>' => balances[3] -= 1,
            _ => {}
        }
    }
    let mut end = candidate.len();
    while end > 0 {
        let remaining = &candidate[..end];
        let Some(ch) = remaining.chars().next_back() else {
            break;
        };
        let balance = match ch {
            ')' => Some(&mut balances[0]),
            ']' => Some(&mut balances[1]),
            '}' => Some(&mut balances[2]),
            '>' => Some(&mut balances[3]),
            _ => None,
        };
        let trim = if let Some(balance) = balance {
            let unmatched = *balance < 0;
            *balance += 1;
            unmatched
        } else {
            matches!(ch, ',' | '.' | ';' | '!' | '\'' | '"')
                || ch == '?'
                    && match remaining.chars().rev().nth(1) {
                        Some(')') => balances[0] < 0,
                        Some(']') => balances[1] < 0,
                        Some('}') => balances[2] < 0,
                        Some('>') => balances[3] < 0,
                        _ => false,
                    }
        };
        if !trim {
            break;
        }
        end -= ch.len_utf8();
    }
    end
}

pub(crate) fn markdown_destination(destination: &str) -> Option<String> {
    if crate::thread_links::thread_id(destination).is_some() {
        return Some(destination.to_string());
    }
    web_destination(destination)
}

pub(crate) fn web_destination(destination: &str) -> Option<String> {
    let safe_destination = sanitized_destination(destination)?;
    let parsed = Url::parse(&safe_destination).ok()?;
    matches!(parsed.scheme(), "http" | "https")
        .then(|| parsed.host_str())
        .flatten()?;
    Some(safe_destination)
}

fn trusted_file_destination(destination: &str) -> Option<String> {
    let safe_destination = sanitized_destination(destination)?;
    let parsed = Url::parse(&safe_destination).ok()?;
    (parsed.scheme() == "file" && parsed.to_file_path().is_ok()).then_some(safe_destination)
}

fn sanitized_destination(destination: &str) -> Option<String> {
    if destination.len() > MAX_HYPERLINK_DESTINATION_BYTES {
        return None;
    }
    Some(destination.chars().filter(|ch| !ch.is_control()).collect())
}

pub(crate) fn osc8_hyperlink(destination: &str, text: &str) -> String {
    let Some(safe_destination) = web_destination(destination) else {
        return text.to_string();
    };
    format!("\x1b]8;;{safe_destination}\x07{text}\x1b]8;;\x07")
}

#[cfg(test)]
pub(crate) fn strip_osc8(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut stripped = String::with_capacity(text.len());
    let mut index = 0usize;

    while index < bytes.len() {
        if bytes[index..].starts_with(b"\x1b]8;;") {
            index += 5;
            while index < bytes.len() {
                if bytes[index] == b'\x07' {
                    index += 1;
                    break;
                }
                if index + 1 < bytes.len() && bytes[index] == b'\x1b' && bytes[index + 1] == b'\\' {
                    index += 2;
                    break;
                }
                index += 1;
            }
            continue;
        }
        let ch = text[index..]
            .chars()
            .next()
            .expect("current byte index starts a character");
        stripped.push(ch);
        index += ch.len_utf8();
    }

    stripped
}

pub(crate) fn decorate_spans(line: &HyperlinkLine) -> Vec<Span<'static>> {
    if line.hyperlinks.is_empty() {
        return line
            .line
            .spans
            .iter()
            .map(|span| Span {
                style: span.style,
                content: if span.content.contains(char::is_control) {
                    span.content
                        .graphemes(/*is_extended*/ true)
                        .filter(|grapheme| !grapheme.contains(char::is_control))
                        .collect::<String>()
                        .into()
                } else {
                    span.content.clone()
                },
            })
            .collect();
    }

    let mut out = Vec::new();
    let mut column = 0usize;
    let mut link_index = 0usize;
    let mut active_link_index = None;
    let mut active_destination: Option<String> = None;
    for span in &line.line.spans {
        for grapheme in span.content.graphemes(/*is_extended*/ true) {
            let width = display_width(grapheme);
            // Match ratatui's filtering, retaining source columns for semantic links.
            // Only the hyperlink metadata below may introduce terminal escapes.
            if grapheme.contains(char::is_control) {
                column += width;
                continue;
            }
            while line
                .hyperlinks
                .get(link_index)
                .is_some_and(|link| link.columns.end <= column)
            {
                link_index += 1;
            }
            let selected_link_index = line
                .hyperlinks
                .get(link_index)
                .and_then(|link| link.columns.contains(&column).then_some(link_index));
            if active_link_index != selected_link_index {
                if active_destination.is_some() {
                    append_to_last_span(&mut out, "\x1b]8;;\x07");
                }
                active_destination = selected_link_index
                    .and_then(|index| line.hyperlinks[index].terminal_destination());
                if let Some(destination) = active_destination.as_ref() {
                    push_styled_content(
                        &mut out,
                        &format!("\x1b]8;;{destination}\x07"),
                        span.style,
                    );
                }
                active_link_index = selected_link_index;
            }
            push_styled_content(&mut out, grapheme, span.style);
            column += width;
        }
    }
    if active_destination.is_some() {
        append_to_last_span(&mut out, "\x1b]8;;\x07");
    }
    out
}

fn push_styled_content(out: &mut Vec<Span<'static>>, content: &str, style: ratatui::style::Style) {
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(content);
        return;
    }
    out.push(Span::styled(content.to_string(), style));
}

fn append_to_last_span(out: &mut [Span<'static>], content: &str) {
    if let Some(last) = out.last_mut() {
        last.content.to_mut().push_str(content);
    }
}

pub(crate) fn mark_buffer_hyperlinks(
    buf: &mut Buffer,
    area: Rect,
    lines: &[HyperlinkLine],
    scroll_rows: usize,
) {
    if area.width == 0 || area.height == 0 || lines.iter().all(|line| line.hyperlinks.is_empty()) {
        return;
    }
    let viewport_end = scroll_rows.saturating_add(usize::from(area.height));
    let mut logical_row = 0usize;
    for line in lines {
        if logical_row >= viewport_end {
            break;
        }
        let paragraph =
            Paragraph::new(Text::from(line_to_borrowed(&line.line))).wrap(Wrap { trim: false });
        let rendered_height = paragraph.line_count(area.width).max(/*other*/ 1);
        if line.hyperlinks.is_empty() || logical_row.saturating_add(rendered_height) <= scroll_rows
        {
            logical_row += rendered_height;
            continue;
        }

        let layout_area = Rect::new(
            /*x*/ 0,
            /*y*/ 0,
            area.width,
            u16::try_from(rendered_height).unwrap_or(u16::MAX),
        );
        let mut layout = Buffer::empty(layout_area);
        paragraph.render(layout_area, &mut layout);
        let rendered_lines = (0..layout_area.height)
            .map(|row| {
                let mut trailing_columns = 0usize;
                let text = (0..layout_area.width)
                    .filter_map(|column| {
                        if trailing_columns > 0 {
                            trailing_columns -= 1;
                            return None;
                        }
                        let cell = &layout[(column, row)];
                        if cell.diff_option == CellDiffOption::Skip {
                            return None;
                        }
                        trailing_columns = usize::from(cell.cell_width()).saturating_sub(1);
                        Some(cell.symbol())
                    })
                    .collect::<String>();
                Line::from(text.trim_end().to_string())
            })
            .collect();
        for (row, rendered) in remap_wrapped_line(line, rendered_lines).iter().enumerate() {
            let row = logical_row + row;
            if row < scroll_rows || row >= viewport_end {
                continue;
            }
            for link in &rendered.hyperlinks {
                let Some(destination) = link.terminal_destination() else {
                    continue;
                };
                let mut trailing_columns = 0usize;
                for column in link.columns.clone() {
                    if trailing_columns > 0 {
                        trailing_columns -= 1;
                        continue;
                    }
                    let x = area.x + column as u16;
                    let y = area.y + (row - scroll_rows) as u16;
                    let cell = &mut buf[(x, y)];
                    if cell.diff_option == CellDiffOption::Skip {
                        continue;
                    }
                    trailing_columns = usize::from(cell.cell_width()).saturating_sub(1);
                    let symbol = format!("\x1b]8;;{destination}\x07{}\x1b]8;;\x07", cell.symbol());
                    let width = NonZeroU16::new(cell.cell_width()).unwrap_or(NonZeroU16::MIN);
                    cell.set_symbol(&symbol)
                        .set_diff_option(CellDiffOption::ForcedWidth(width));
                }
            }
        }
        logical_row += rendered_height;
    }
}

pub(crate) fn mark_url_hyperlink(buf: &mut Buffer, area: Rect, destination: &str) {
    mark_matching_cells(buf, area, destination, |cell| {
        cell.fg == Color::Cyan && cell.modifier.contains(Modifier::UNDERLINED)
    });
}

pub(crate) fn mark_underlined_hyperlink(buf: &mut Buffer, area: Rect, destination: &str) {
    mark_matching_cells(buf, area, destination, |cell| {
        cell.modifier.contains(Modifier::UNDERLINED)
    });
}

fn mark_matching_cells(
    buf: &mut Buffer,
    area: Rect,
    destination: &str,
    matches: impl Fn(&ratatui::buffer::Cell) -> bool,
) {
    if web_destination(destination).is_none() {
        return;
    }
    for position in area.positions() {
        let cell = &mut buf[position];
        if cell.diff_option != CellDiffOption::Skip
            && !cell.symbol().trim().is_empty()
            && matches(cell)
        {
            let width = NonZeroU16::new(cell.cell_width()).unwrap_or(NonZeroU16::MIN);
            let symbol = osc8_hyperlink(destination, cell.symbol());
            cell.set_symbol(&symbol)
                .set_diff_option(CellDiffOption::ForcedWidth(width));
        }
    }
}

#[cfg(test)]
#[path = "terminal_hyperlinks_tests.rs"]
mod regression_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use ratatui::style::Style;

    #[cfg(windows)]
    #[test]
    fn terminal_links_exclude_devices_and_pipes() {
        for name in [r"C:\work\NUL.txt", r"\\server\pipe\status"] {
            assert_eq!(file_url(Path::new(name)), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_file_links_keep_drive_like_posix_directories_distinct() {
        for name in ["C|", "C:", "c:"] {
            let path = std::path::PathBuf::from(format!("/{name}/work/chart.png"));
            let url = file_url(&path).unwrap();
            let reopened = url::Url::parse(url.as_str())
                .unwrap()
                .to_file_path()
                .unwrap();
            assert_eq!(reopened, path);
        }
    }

    #[test]
    fn only_web_destinations_receive_osc8() {
        assert!(osc8_hyperlink("https://example.com/a", "a").contains("\x1b]8;;"));
        assert_eq!(osc8_hyperlink("mailto:a@example.com", "a"), "a");
        assert_eq!(
            osc8_hyperlink("https://example.com/\u{7}safe", "a"),
            "\x1b]8;;https://example.com/safe\x07a\x1b]8;;\x07"
        );
        assert_eq!(
            strip_osc8(&osc8_hyperlink("https://example.com/a", "visible")),
            "visible"
        );
    }

    #[test]
    fn discovers_punctuated_web_url_columns() {
        for text in [
            "See (https://example.com/a).",
            "See (https://example.com/a)?",
        ] {
            assert_eq!(
                web_links_in_text(text),
                vec![TerminalHyperlink::web(
                    /*columns*/ 5..26,
                    "https://example.com/a".to_string(),
                )]
            );
        }
    }

    #[test]
    fn hyperlink_columns_follow_a_long_prefix_without_wrapping() {
        let prefix = "a".repeat(65_536);
        let destination = "https://example.com/long-prefix";
        let text = format!("{prefix} {destination}");

        assert_eq!(
            HyperlinkLine::new(Line::from(text.clone())).width(),
            text.len()
        );
        assert_eq!(
            web_links_in_text(&text),
            vec![TerminalHyperlink::web(
                /*columns*/ 65_537..65_537 + destination.len(),
                destination.to_string(),
            )]
        );
    }

    #[test]
    fn preserves_balanced_parentheses_in_bare_web_urls() {
        for destination in [
            "https://en.wikipedia.org/wiki/Function_(mathematics)",
            "https://en.wikipedia.org/wiki/Function_(mathematics)?q=(alpha)?",
        ] {
            assert_eq!(
                web_links_in_text(&format!("See ({destination}).")),
                vec![TerminalHyperlink::web(
                    /*columns*/ 5..5 + usize::from(destination.cell_width()),
                    destination.to_string(),
                )]
            );
        }
    }

    #[test]
    fn decorates_a_contiguous_web_link_with_one_osc8_pair() {
        let destination = "https://example.com/a/very/long/path";
        let line = HyperlinkLine {
            source: None,
            line: Line::from(destination),
            hyperlinks: vec![TerminalHyperlink::web(
                /*columns*/ 0..usize::from(destination.cell_width()),
                destination.to_string(),
            )],
        };

        assert_eq!(
            decorate_spans(&line),
            vec![Span::from(osc8_hyperlink(destination, destination))]
        );
        assert_eq!(
            decorate_spans(&HyperlinkLine::new(Line::from("not linked"))),
            vec![Span::from("not linked")]
        );
    }

    #[test]
    fn wrapping_maps_repeated_link_labels_by_source_position() {
        let mut source = HyperlinkLine::new(Line::from("here here"));
        source.hyperlinks.push(TerminalHyperlink::web(
            /*columns*/ 5..9,
            "https://example.com".to_string(),
        ));

        let wrapped = remap_wrapped_line(&source, vec![Line::from("here here")]);

        assert_eq!(
            wrapped[0].hyperlinks,
            vec![TerminalHyperlink::web(
                /*columns*/ 5..9,
                "https://example.com".to_string(),
            )]
        );
    }

    #[test]
    fn wrapping_maps_multiple_links_across_indented_unicode_lines() {
        let text = "alpha 😀here middle there end";
        let first_start = text.find("here").expect("first link");
        let second_start = text.find("there").expect("second link");
        let first_column = usize::from(text[..first_start].cell_width());
        let second_column = usize::from(text[..second_start].cell_width());
        let mut source = HyperlinkLine::new(Line::from(text));
        source.hyperlinks.push(TerminalHyperlink::web(
            first_column..first_column + usize::from("here".cell_width()),
            "https://example.com/first".to_string(),
        ));
        source.hyperlinks.push(TerminalHyperlink::web(
            second_column..second_column + usize::from("there".cell_width()),
            "https://example.com/second".to_string(),
        ));

        let wrapped = remap_wrapped_line(
            &source,
            vec![
                Line::from("  alpha 😀here"),
                Line::from("    middle there end"),
            ],
        );

        assert_eq!(
            wrapped,
            vec![
                HyperlinkLine {
                    source: None,
                    line: Line::from("  alpha 😀here"),
                    hyperlinks: vec![TerminalHyperlink::web(
                        /*columns*/ 10..14,
                        "https://example.com/first".to_string(),
                    )],
                },
                HyperlinkLine {
                    source: None,
                    line: Line::from("    middle there end"),
                    hyperlinks: vec![TerminalHyperlink::web(
                        /*columns*/ 11..16,
                        "https://example.com/second".to_string(),
                    )],
                },
            ]
        );
    }

    #[test]
    fn buffer_hyperlinks_follow_word_wrapping() {
        let destination = "https://example.com/path";
        let mut line = HyperlinkLine::new(Line::from(format!("See {destination} now")));
        line.hyperlinks.push(TerminalHyperlink::web(
            /*columns*/ 4..4 + usize::from(destination.cell_width()),
            destination.to_string(),
        ));
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 18, /*height*/ 4,
        );
        let mut buf = Buffer::empty(area);

        HyperlinkParagraph::new(&[line], Style::default()).render(area, &mut buf);

        let linked_text = area
            .positions()
            .filter_map(|position| {
                let symbol = buf[position].symbol();
                symbol
                    .contains(&format!("\x1b]8;;{destination}\x07"))
                    .then(|| strip_osc8(symbol))
            })
            .collect::<String>();
        assert_eq!(linked_text, destination);
    }

    #[test]
    fn buffer_hyperlinks_follow_scrolled_wrapped_rows() {
        let hidden_destination = "https://example.com/hidden";
        let visible_destination = "https://example.com/visible";
        let trailing_destination = "https://example.com/trailing";

        let mut hidden = HyperlinkLine::new(Line::default());
        hidden.push_span("hidden".into(), Some(hidden_destination));
        let mut visible = HyperlinkLine::new(Line::from("prefix "));
        visible.push_span("visible-link".into(), Some(visible_destination));
        let mut trailing = HyperlinkLine::new(Line::default());
        trailing.push_span("trailing".into(), Some(trailing_destination));
        let lines = vec![hidden, visible, trailing];

        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 8, /*height*/ 2,
        );
        let backend = crate::test_backend::VT100Backend::new(area.width, area.height);
        let mut terminal =
            crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(area);
        terminal
            .draw(|frame| {
                let buf = frame.buffer_mut();
                HyperlinkParagraph::new(&lines, Style::default())
                    .scroll(/*rows*/ 2)
                    .render(area, buf);

                let linked_text = area
                    .positions()
                    .filter_map(|position| {
                        let symbol = buf[position].symbol();
                        symbol
                            .contains(&format!("\x1b]8;;{visible_destination}\x07"))
                            .then(|| strip_osc8(symbol))
                    })
                    .collect::<String>();
                assert_eq!(linked_text, "visible-link");
            })
            .expect("render scrolled hyperlinks");

        insta::assert_snapshot!(
            "buffer_hyperlinks_follow_scrolled_wrapped_rows",
            terminal.backend()
        );
    }

    #[test]
    fn buffer_hyperlinks_follow_wrapped_wide_glyphs() {
        let destination = "https://example.com/wide";
        let mut line = HyperlinkLine::new(Line::from("前文 "));
        line.push_span("漢字漢字".into(), Some(destination));
        line.push_span(" 後文".into(), /*destination*/ None);
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 6, /*height*/ 4,
        );
        let mut buf = Buffer::empty(area);

        Paragraph::new(Text::from(line.line.clone()))
            .wrap(Wrap { trim: false })
            .render(area, &mut buf);
        mark_buffer_hyperlinks(&mut buf, area, &[line], /*scroll_rows*/ 0);

        let linked_text = area
            .positions()
            .filter_map(|position| {
                let symbol = buf[position].symbol();
                symbol
                    .contains(&format!("\x1b]8;;{destination}\x07"))
                    .then(|| strip_osc8(symbol))
            })
            .collect::<String>();
        assert_eq!(linked_text, "漢字漢字");
    }

    #[test]
    fn buffer_hyperlinks_follow_wrapped_halfwidth_dakuten() {
        let destination = "https://example.com/dakuten";
        let mut line = HyperlinkLine::new(Line::from("ｶﾞ "));
        line.push_span("ﾊﾟlink".into(), Some(destination));
        line.push_span(" tail".into(), /*destination*/ None);
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 5, /*height*/ 4,
        );
        let mut buf = Buffer::empty(area);

        Paragraph::new(Text::from(line.line.clone()))
            .wrap(Wrap { trim: false })
            .render(area, &mut buf);
        mark_buffer_hyperlinks(&mut buf, area, &[line], /*scroll_rows*/ 0);

        let linked_text = area
            .positions()
            .filter_map(|position| {
                let symbol = buf[position].symbol();
                symbol
                    .contains(&format!("\x1b]8;;{destination}\x07"))
                    .then(|| strip_osc8(symbol))
            })
            .collect::<String>();
        assert_eq!(linked_text, "ﾊﾟlink");
    }

    #[test]
    fn forced_width_hyperlinks_render_wide_and_halfwidth_cells_snapshot() {
        let destination = "https://example.com/rendered";
        let mut line = HyperlinkLine::new(Line::from("prefix "));
        line.push_span("漢字 ｶﾞ".into(), Some(destination));
        line.push_span(" tail".into(), /*destination*/ None);

        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 14, /*height*/ 3,
        );
        let backend = crate::test_backend::VT100Backend::new(area.width, area.height);
        let mut terminal =
            crate::custom_terminal::Terminal::with_options(backend).expect("terminal");
        terminal.set_viewport_area(area);

        terminal
            .draw(|frame| {
                Paragraph::new(Text::from(line.line.clone()))
                    .wrap(Wrap { trim: false })
                    .render(area, frame.buffer_mut());
                mark_buffer_hyperlinks(
                    frame.buffer_mut(),
                    area,
                    &[line.clone()],
                    /*scroll_rows*/ 0,
                );
            })
            .expect("render hyperlinks");

        insta::assert_snapshot!(
            "forced_width_hyperlinks_render_wide_and_halfwidth_cells",
            terminal.backend()
        );
    }

    #[test]
    fn buffer_hyperlinks_preserve_visible_cell_width_for_ratatui_diff() {
        let destination = "https://example.com/dakuten";
        let mut line = HyperlinkLine::new(Line::from("ｶﾞ tail"));
        line.hyperlinks.push(TerminalHyperlink::web(
            /*columns*/ 0..2,
            destination.to_string(),
        ));
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 7, /*height*/ 1,
        );
        let previous = Buffer::with_lines(["       "]);
        let mut next = Buffer::empty(area);

        Paragraph::new(Text::from(line.line.clone())).render(area, &mut next);
        mark_buffer_hyperlinks(&mut next, area, &[line], /*scroll_rows*/ 0);

        assert_eq!(next[(0, 0)].cell_width(), 2);
        assert!(matches!(
            next[(0, 0)].diff_option,
            CellDiffOption::ForcedWidth(width) if width.get() == 2
        ));
        assert_eq!(
            previous
                .diff_iter(&next)
                .map(|(x, _, cell)| (x, strip_osc8(cell.symbol())))
                .collect::<Vec<_>>(),
            vec![
                (0, "ｶﾞ".to_string()),
                (3, "t".to_string()),
                (4, "a".to_string()),
                (5, "i".to_string()),
                (6, "l".to_string()),
            ]
        );
    }

    #[test]
    fn matching_hyperlinks_preserve_visible_cell_width_for_ratatui_diff() {
        let destination = "https://example.com/dakuten";
        let area = Rect::new(
            /*x*/ 0, /*y*/ 0, /*width*/ 7, /*height*/ 1,
        );
        let previous = Buffer::with_lines(["       "]);
        let mut next = Buffer::empty(area);
        next.set_string(
            /*x*/ 0,
            /*y*/ 0,
            "ｶﾞ tail",
            Style::default().add_modifier(Modifier::UNDERLINED),
        );

        mark_underlined_hyperlink(&mut next, area, destination);

        assert_eq!(next[(0, 0)].cell_width(), 2);
        assert!(matches!(
            next[(0, 0)].diff_option,
            CellDiffOption::ForcedWidth(width) if width.get() == 2
        ));
        assert_eq!(
            previous
                .diff_iter(&next)
                .map(|(x, _, cell)| (x, strip_osc8(cell.symbol())))
                .collect::<Vec<_>>(),
            vec![
                (0, "ｶﾞ".to_string()),
                (2, " ".to_string()),
                (3, "t".to_string()),
                (4, "a".to_string()),
                (5, "i".to_string()),
                (6, "l".to_string()),
            ]
        );
    }

    #[test]
    fn trusted_file_destination_receives_osc8_without_enabling_plain_file_links() {
        let temp_dir = tempfile::tempdir().expect("temp directory");
        let file_url = Url::from_file_path(temp_dir.path().join("viewer.html"))
            .expect("test path should convert to file URL");
        let mut link = TerminalHyperlink::web(
            /*columns*/ 0..4,
            "https://codex.invalid/viewer".to_string(),
        );
        link.retarget_to_trusted_file(&file_url);
        let line = HyperlinkLine {
            source: None,
            line: Line::from("view"),
            hyperlinks: vec![link],
        };

        assert_eq!(
            decorate_spans(&line),
            vec![Span::from(format!(
                "\x1b]8;;{file_url}\x07view\x1b]8;;\x07"
            ))]
        );
        assert_eq!(osc8_hyperlink(file_url.as_str(), "view"), "view");
    }

    #[test]
    fn trusted_workspace_files_require_confined_regular_inert_sources() {
        let workspace = tempfile::tempdir().expect("workspace");
        let source_directory = workspace.path().join("src");
        std::fs::create_dir(&source_directory).expect("source directory");
        std::fs::write(source_directory.join("safe.rs"), "fn safe() {}").expect("source");
        std::fs::write(source_directory.join("run.py"), "print('no')").expect("script");
        std::fs::write(source_directory.join(".hidden.rs"), "hidden").expect("hidden");
        std::fs::create_dir(source_directory.join("directory.rs")).expect("directory");

        let file = TrustedWorkspaceFile::validate(workspace.path(), "src/safe.rs")
            .expect("workspace source should be trusted");
        let windows_file = TrustedWorkspaceFile::validate(workspace.path(), "src\\safe.rs")
            .expect("relative Windows separators should be trusted");
        assert_eq!(file.0, windows_file.0);
        let link = TerminalHyperlink::trusted_workspace_file(/*columns*/ 0..11, file);
        assert!(link.destination.starts_with("file://"));
        assert_eq!(osc8_hyperlink(&link.destination, "safe.rs"), "safe.rs");

        for candidate in [
            "../safe.rs",
            "src/../src/safe.rs",
            "/src/safe.rs",
            "src\\\\safe.rs",
            "src\\..\\safe.rs",
            "\\src\\safe.rs",
            "\\\\server\\share\\safe.rs",
            "C:\\src\\safe.rs",
            "file://src/safe.rs",
            "src/safe.rs\u{7}",
            "src/.hidden.rs",
            "src/missing.rs",
            "src/directory.rs",
            "src/run.py",
        ] {
            assert!(
                TrustedWorkspaceFile::validate(workspace.path(), candidate).is_none(),
                "unsafe artifact was accepted: {candidate}"
            );
        }

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().expect("outside directory");
            let outside_file = outside.path().join("outside.rs");
            std::fs::write(&outside_file, "outside").expect("outside source");
            std::os::unix::fs::symlink(&outside_file, source_directory.join("escape.rs"))
                .expect("escape symlink");
            std::os::unix::fs::symlink(
                source_directory.join("run.py"),
                source_directory.join("disguised.rs"),
            )
            .expect("disguised script symlink");
            for candidate in ["src/escape.rs", "src/disguised.rs"] {
                assert!(TrustedWorkspaceFile::validate(workspace.path(), candidate).is_none());
            }
        }
    }
}
