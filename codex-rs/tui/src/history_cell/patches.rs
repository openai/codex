//! Patch summaries and image-tool transcript helpers.

use super::*;
use crate::diff_render::compact_change_label;
use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::markdown_render::FileLink;
use crate::terminal_hyperlinks::TerminalHyperlink;
use crate::terminal_hyperlinks::adaptive_wrap_hyperlink_lines;
use crate::terminal_hyperlinks::file_url;
use crate::terminal_hyperlinks::preview_uri;
use crate::terminal_hyperlinks::reader_path;
use codex_ansi_escape::ansi_escape;
use codex_app_server_protocol::ImageGenerationItem;
use codex_utils_path_uri::EnvironmentPathUri;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;

#[cfg(test)]
#[path = "patches_tests.rs"]
mod tests;

#[derive(Debug)]
pub(crate) struct PatchHistoryCell {
    activity_id: String,
    changes: Vec<FileUpdateChange>,
    cwd: PathBuf,
}

impl PatchHistoryCell {
    pub(crate) fn with_activity_id(mut self, id: String) -> Self {
        self.activity_id = format!("patch:{id}");
        self
    }
}

impl HistoryCell for PatchHistoryCell {
    fn tool_call_labels(&self) -> Vec<String> {
        let label = match self.changes.as_slice() {
            [change] => {
                format!("Edited {}", compact_change_label(change, &self.cwd))
            }
            _ => "Edited files".into(),
        };
        vec![label]
    }

    fn activity_ids(&self) -> Vec<String> {
        vec![self.activity_id.clone()]
    }

    fn compact_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        crate::diff_render::create_diff_preview_with_links(
            &self.changes,
            &self.cwd,
            usize::from(width),
            super::activity_preview::DETAIL_PREVIEW_LINES,
        )
    }

    fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
        visible_lines(self.display_hyperlink_lines(width))
    }

    fn display_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        crate::diff_render::create_diff_summary_with_links(
            &self.changes,
            &self.cwd,
            usize::from(width),
        )
    }

    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.display_hyperlink_lines(width)
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        plain_lines(create_diff_summary(
            &self.changes,
            &self.cwd,
            RAW_DIFF_SUMMARY_WIDTH,
        ))
    }
}
/// Create a new `PendingPatch` cell that lists the file‑level summary of
/// a proposed patch. The summary lines should already be formatted (e.g.
/// "A path/to/file.rs").
pub(crate) fn new_patch_event(changes: Vec<FileUpdateChange>, cwd: &Path) -> PatchHistoryCell {
    PatchHistoryCell {
        activity_id: format!("patch:{}", uuid::Uuid::new_v4()),
        changes,
        cwd: cwd.to_path_buf(),
    }
}

pub(crate) fn new_patch_apply_failure(stderr: String) -> PatchFailureCell {
    PatchFailureCell {
        activity_id: format!("patch-failure:{}", uuid::Uuid::new_v4()),
        stderr,
    }
}

/// Failed patch attempts retain available diagnostics for local disclosure and full transcript.
#[derive(Debug)]
pub(crate) struct PatchFailureCell {
    activity_id: String,
    stderr: String,
}

impl HistoryCell for PatchFailureCell {
    fn tool_call_labels(&self) -> Vec<String> {
        vec!["Failed to apply patch".into()]
    }

    fn activity_ids(&self) -> Vec<String> {
        vec![self.activity_id.clone()]
    }

    fn compact_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        let mut lines = self.transcript_hyperlink_lines(width);
        lines.truncate(1 + super::activity_preview::DETAIL_PREVIEW_LINES);
        lines
            .into_iter()
            .map(|line| super::activity_preview::clipped_line(line.line, width))
            .collect()
    }

    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        let mut lines = vec![Line::from("✘ Failed to apply patch".magenta().bold()).into()];
        let error = if self.stderr.trim().is_empty() {
            "(error details unavailable)"
        } else {
            &self.stderr
        };
        let mut diagnostics = ansi_escape(&error.replace('\t', "    ")).lines;
        for line in &mut diagnostics {
            for span in &mut line.spans {
                span.style = span.style.add_modifier(Modifier::DIM);
            }
        }
        lines.extend(crate::terminal_hyperlinks::adaptive_wrap_hyperlink_lines(
            &plain_hyperlink_lines(diagnostics),
            RtOptions::new(usize::from(width).max(/*other*/ 1))
                .initial_indent("  └ ".dim().into())
                .subsequent_indent("    ".into()),
        ));
        lines
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        let mut lines = vec![Line::from("Failed to apply patch")];
        lines.extend(plain_lines(ansi_escape(&self.stderr).lines));
        lines
    }

    fn display_lines(&self, _width: u16) -> Vec<Line<'static>> {
        let mut lines: Vec<Line<'static>> = Vec::new();

        // Failure title
        lines.push(Line::from("✘ Failed to apply patch".magenta().bold()));

        if !self.stderr.trim().is_empty() {
            let output = output_lines(
                Some(&CommandOutput::new(
                    /*exit_code*/ 1,
                    self.stderr.clone(),
                )),
                OutputLinesParams {
                    line_limit: TOOL_CALL_MAX_LINES,
                    only_err: true,
                    include_angle_pipe: true,
                    include_prefix: true,
                },
            );
            lines.extend(output.lines);
        }

        lines
    }
}

#[derive(Debug)]
pub(crate) struct ViewImageHistoryCell {
    activity_id: String,
    filename: String,
    path_label: String,
    local_path: Option<AbsolutePathBuf>,
    link: Option<TerminalHyperlink>,
}

impl ViewImageHistoryCell {
    pub(crate) fn link_local_image(&mut self) {
        let start = "Viewed image ".len();
        let end = start + crate::width::display_width(&self.path_label);
        self.link = self
            .image_path()
            .and_then(|path| TerminalHyperlink::viewed_image(start..end, path.as_path()));
    }
}

impl HistoryCell for ViewImageHistoryCell {
    fn tool_call_labels(&self) -> Vec<String> {
        vec![format!("Viewed image {}", self.path_label)]
    }

    fn activity_ids(&self) -> Vec<String> {
        vec![self.activity_id.clone()]
    }

    fn image_path(&self) -> Option<AbsolutePathBuf> {
        self.local_path.clone()
    }

    fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
        let line = vec![
            "• ".dim(),
            "Viewed image ".bold(),
            self.filename.replace(['\n', '\r', '\t'], " ").dim(),
        ]
        .into();
        vec![truncate_line_with_ellipsis_if_overflow(
            line,
            width as usize,
        )]
    }

    fn display_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        let mut lines = plain_hyperlink_lines(self.display_lines(width));
        if let ([line], Some(link)) = (lines.as_mut_slice(), &self.link) {
            let start = crate::width::display_width("• Viewed image ");
            if start < line.width() {
                line.hyperlinks.push(link.with_columns(start..line.width()));
            }
        }
        lines
    }

    fn transcript_lines(&self, width: u16) -> Vec<Line<'static>> {
        visible_lines(self.transcript_hyperlink_lines(width))
    }

    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        if width == 0 {
            return Vec::new();
        }
        let mut line = HyperlinkLine::new(Line::from(vec![
            "Viewed image ".bold(),
            self.path_label.clone().dim(),
        ]));
        line.hyperlinks.extend(self.link.iter().cloned());
        adaptive_wrap_hyperlink_lines(
            &[line],
            RtOptions::new(usize::from(width))
                .initial_indent("• ".dim().into())
                .subsequent_indent("  ".into()),
        )
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        vec![Line::from(format!("Viewed image {}", self.path_label))]
    }
}

fn image_preview(
    path: Option<&LegacyAppPathString>,
    owner: Option<&EnvironmentPathUri>,
) -> Option<PathUri> {
    match owner {
        Some(file) if file.environment_id() == "local" => preview_uri(file.path().clone()),
        Some(_) => None,
        None => preview_uri(path?.to_inferred_path_uri()?),
    }
}

pub(crate) fn saved_image_preview(item: &ImageGenerationItem) -> Option<PathUri> {
    // A legacy output path may belong to an executor with the same filename.
    image_preview(/*path*/ None, item.saved_path_uri.as_deref())
}

pub(crate) fn new_view_image_tool_call(
    id: String,
    path: LegacyAppPathString,
    owner: Option<&EnvironmentPathUri>,
) -> ViewImageHistoryCell {
    let preview = image_preview(Some(&path), owner);
    let path_label = match owner {
        Some(file) => preview
            .as_ref()
            .and_then(reader_path)
            .unwrap_or_else(|| file.to_string()),
        None => path.into_string(),
    };
    // The legacy name can belong to another machine. Derive both labels
    // from the same source as the preview.
    let filename = preview
        .as_ref()
        .and_then(PathUri::basename)
        .unwrap_or_else(|| path_label.clone());
    ViewImageHistoryCell {
        activity_id: format!("image-view:{id}"),
        filename,
        path_label,
        // Older inspections recorded an executor path without its owner. Keep it as a label only.
        local_path: owner.and(preview).and_then(|uri| uri.to_abs_path().ok()),
        link: None,
    }
}

pub(crate) fn new_image_generation_call(
    item: ImageGenerationItem,
    server: Option<PathConvention>,
) -> ImageGenerationHistoryCell {
    let preview = saved_image_preview(&item).filter(|uri| uri.infer_path_convention() == server);
    let label = match (item.saved_path_uri, item.saved_path) {
        (Some(uri), _) => {
            let url = preview
                .as_ref()
                .and_then(reader_path)
                .and_then(|path| file_url(path.as_ref()));
            Some(url.map_or_else(|| uri.to_string(), String::from))
        }
        (None, Some(path)) => Some(path.into_string()),
        (None, None) => item.saved_path_display.map(String::from),
    };
    let detail = item.revised_prompt.unwrap_or_else(|| item.id.clone());
    let failed = item.status == "failed";
    let heading = if failed {
        vec!["✗ ".red().bold(), "Image generation failed".bold()].into()
    } else {
        vec!["• ".dim(), "Generated Image:".bold()].into()
    };
    let mut lines: Vec<Line<'static>> = vec![heading, vec!["  └ ".dim(), detail.dim()].into()];
    let saved = item.status == "completed" && label.is_some();
    let preview = preview.filter(|_| saved);
    if let Some(saved_path) = label {
        lines.push(vec!["  └ ".dim(), "Saved to: ".dim(), saved_path.into()].into());
    }

    ImageGenerationHistoryCell {
        id: item.id,
        lines,
        failed,
        saved,
        link: preview.as_ref().and_then(reader_path).map(|path| FileLink {
            path,
            location: None,
            environment: None,
        }),
        saved_path: preview.and_then(|uri| uri.to_abs_path().ok()),
    }
}

#[derive(Debug)]
pub(crate) struct ImageGenerationHistoryCell {
    pub(crate) id: String,
    failed: bool,
    lines: Vec<Line<'static>>,
    saved: bool,
    link: Option<FileLink>,
    saved_path: Option<AbsolutePathBuf>,
}

impl ImageGenerationHistoryCell {
    /// A completed generation with a saved artifact belongs to the answer.
    pub(crate) fn is_turn_output(&self) -> bool {
        self.saved
    }
}

/// Hold saved results until the turn can place them after the answer.
#[derive(Debug, Default)]
pub(crate) struct PendingGeneratedImages(HashMap<String, Vec<ImageGenerationHistoryCell>>);

impl PendingGeneratedImages {
    pub(crate) fn record(&mut self, turn_id: String, image: ImageGenerationHistoryCell) {
        let images = self.0.entry(turn_id).or_default();
        if let Some(existing) = images.iter_mut().find(|existing| existing.id == image.id) {
            *existing = image;
        } else {
            images.push(image);
        }
    }

    pub(crate) fn take(&mut self, turn_id: &str) -> Vec<ImageGenerationHistoryCell> {
        self.0.remove(turn_id).unwrap_or_default()
    }
}

impl HistoryCell for ImageGenerationHistoryCell {
    fn tool_call_labels(&self) -> Vec<String> {
        if self.is_turn_output() {
            return Vec::new();
        }
        let label = if self.failed {
            "Image generation failed"
        } else {
            "Generated image"
        };
        vec![label.into()]
    }

    fn display_lines(&self, _width: u16) -> Vec<Line<'static>> {
        self.lines.clone()
    }

    fn display_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        let mut lines =
            crate::terminal_hyperlinks::plain_hyperlink_lines(self.display_lines(width));
        if let (Some(link), Some(line)) = (&self.link, lines.last_mut())
            && let Some(span) = line.line.spans.last()
        {
            let width = crate::line_truncation::span_width(span);
            let start = line.line.width().saturating_sub(width);
            line.hyperlinks.push(TerminalHyperlink::document(
                start..start + width,
                link.clone(),
            ));
        }
        lines
    }

    fn compact_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        let Some(link) = &self.link else {
            return self.display_hyperlink_lines(width);
        };
        let mut line = HyperlinkLine::from(Line::from("  Generated image".dim()));
        line.hyperlinks.push(TerminalHyperlink::document(
            2..line.line.width(),
            link.clone(),
        ));
        vec![line]
    }

    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.display_hyperlink_lines(width)
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        plain_lines(self.lines.clone())
    }

    fn image_path(&self) -> Option<AbsolutePathBuf> {
        self.saved_path.clone()
    }
}
