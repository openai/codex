//! Width-specific layouts for the visible transcript and nearby history.
//!
//! Mutable cells refresh each frame, then share that frame's layout across measurement and paint.
//! Stable cells also invalidate when animation ticks, syntax themes, or terminal colors change.

use crate::history_cell::ActivityDisclosure;
use crate::key_hint::ShortcutHint;
use crate::keymap::KeymapContext;
use std::sync::Weak;

use super::*;

const MIN_ENTRY_LIMIT: usize = 64;
// Bound the work of the linear lookup even for exceptionally tall viewports.
const MAX_ENTRY_LIMIT: usize = 512;
const MAX_CACHED_LAYOUT_BYTES: usize = 8 * 1024 * 1024;

/// The selected activity presentation and any live content that follows it.
pub(crate) struct ActivityTranscriptLines {
    pub(crate) activity: Vec<HyperlinkLine>,
    pub(crate) auxiliary: Vec<HyperlinkLine>,
    pub(crate) disclosure: Option<ActivityDisclosure>,
}

impl ActivityTranscriptLines {
    pub(crate) fn from_cell(
        active: Option<&dyn HistoryCell>,
        mode: HistoryRenderMode,
        width: u16,
        expanded: bool,
        mut auxiliary: Vec<HyperlinkLine>,
    ) -> Option<Self> {
        let has_activity = mode == HistoryRenderMode::Rich
            && active.is_some_and(|cell| !cell.activity_ids().is_empty());
        let activity = active.map_or_else(Vec::new, |cell| {
            if expanded && has_activity {
                cell.expanded_hyperlink_lines(width)
            } else {
                crate::history_cell::fullscreen_session_lines(
                    cell, width, /*detailed*/ false, mode,
                )
            }
        });
        let disclosure = active
            .filter(|_| has_activity)
            .and_then(|cell| cell.activity_disclosure(width));
        if activity.is_empty() && auxiliary.is_empty() {
            return None;
        }
        if !activity.is_empty() && !auxiliary.is_empty() {
            auxiliary.insert(/*index*/ 0, HyperlinkLine::from(""));
        }
        Some(Self {
            activity,
            auxiliary,
            disclosure,
        })
    }
}

/// Keep disclosure controls outside selectable source without rendering hidden details.
pub(super) fn activity_layout(
    mut lines: ActivityTranscriptLines,
    width: u16,
    expanded: bool,
    bidi_layout: bool,
    shortcut: Option<ShortcutHint>,
) -> TextLayout {
    let has_details = !lines.activity.is_empty() && (expanded || lines.disclosure.is_some());
    let source_offset = (!lines.auxiliary.is_empty())
        .then(|| TextLayout::new(lines.activity.clone(), width).text().len());
    lines.activity.extend(lines.auxiliary);
    let layout = TextLayout::new(bidi::session_lines(lines.activity, bidi_layout), width);
    if !has_details {
        return layout;
    }
    let label = match (expanded, lines.disclosure) {
        (true, Some(ActivityDisclosure::OutputLines(_))) => "− Show less".to_owned(),
        (true, Some(ActivityDisclosure::Generic) | None) => "− Hide details".to_owned(),
        (false, Some(ActivityDisclosure::OutputLines(count))) => {
            let noun = if count == 1 { "line" } else { "lines" };
            let mut label = format!("+ {count} {noun}");
            if let Some(shortcut) = shortcut {
                let hint = format!(" ({} to expand)", shortcut.display_label());
                let indent = usize::from(width / 4).min(/*other*/ 4);
                if Line::from(format!("{label}{hint}")).width() + indent <= usize::from(width) {
                    label.push_str(&hint);
                }
            }
            label
        }
        (false, Some(ActivityDisclosure::Generic) | None) => "+ Show details".to_owned(),
    };
    match source_offset {
        Some(offset) => layout.with_disclosure_control_at(label, offset),
        None => layout.with_disclosure_control(label),
    }
}

fn cell_content_layout(
    cell: &Arc<dyn HistoryCell>,
    width: u16,
    mode: HistoryRenderMode,
    presentation: CellPresentation,
    shortcut: Option<ShortcutHint>,
    dot_cell_size: Option<(u32, u32)>,
) -> TextLayout {
    if (presentation.detailed || mode == HistoryRenderMode::Rich)
        && let Some(layout) =
            TextLayout::from_dot_source(cell, width, presentation.image_protocol, dot_cell_size)
    {
        return layout;
    }
    if presentation.disclosure {
        activity_layout(
            ActivityTranscriptLines {
                activity: if presentation.expanded {
                    cell.expanded_hyperlink_lines(width)
                } else {
                    cell.compact_hyperlink_lines(width)
                },
                auxiliary: Vec::new(),
                disclosure: cell.activity_disclosure(width),
            },
            width,
            presentation.expanded,
            presentation.bidi_layout,
            shortcut,
        )
    } else {
        let lines = crate::history_cell::fullscreen_session_lines(
            cell.as_ref(),
            width,
            presentation.detailed,
            mode,
        );
        TextLayout::new(bidi::session_lines(lines, presentation.bidi_layout), width)
    }
}

fn is_rich_user_prompt(cell: &dyn HistoryCell, mode: HistoryRenderMode) -> bool {
    mode == HistoryRenderMode::Rich && cell.as_any().is::<crate::history_cell::UserHistoryCell>()
}

#[derive(Default)]
pub(super) struct LayoutCache {
    pub(super) images: image_requests::TranscriptImages,
    entries: Vec<CachedLayout>,
    viewport_height: u16,
    document_resize_preview: bool,
    frame: u64,
    render_state: Option<RenderState>,
    #[cfg(test)]
    dot_test_size: Option<Option<(u32, u32)>>,
}

#[derive(PartialEq, Eq)]
struct RenderState {
    theme: u64,
    document_links: crate::markdown_render::preferences::DocumentLinks,
    foreground: Option<(u8, u8, u8)>,
    background: Option<(u8, u8, u8)>,
    color_level: crate::terminal_palette::StdoutColorLevel,
    cell_size: Option<(u32, u32)>,
}

struct CachedLayout {
    source: Weak<dyn HistoryCell>,
    width: u16,
    presentation: CellPresentation,
    layout: Arc<TextLayout>,
    rendered_frame: u64,
    animation_tick: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CellPresentation {
    summarized: bool,
    separated: bool,
    shares_prompt_background: bool,
    turn_tip_space: bool,
    expanded: bool,
    bidi_layout: bool,
    disclosure: bool,
    detailed: bool,
    image_protocol: Option<crate::pets::ImageProtocol>,
}

impl TranscriptView {
    fn rich_image_protocol(&self, mode: HistoryRenderMode) -> Option<crate::pets::ImageProtocol> {
        self.image_protocol
            .filter(|_| mode == HistoryRenderMode::Rich)
    }

    fn content_presentation(
        &mut self,
        cell: &dyn HistoryCell,
        full_content: bool,
        mode: HistoryRenderMode,
    ) -> CellPresentation {
        let ids = cell.activity_ids();
        let disclosure = !self.detailed && mode == HistoryRenderMode::Rich && !ids.is_empty();
        let manually_expanded = self.disclosure.is_expanded(&ids);
        let reveal_image = ids.is_empty() || manually_expanded || self.detailed;
        if manually_expanded {
            self.disclosure.expanded.extend(ids);
        }
        CellPresentation {
            bidi_layout: self.bidi_layout,
            summarized: false,
            separated: false,
            shares_prompt_background: false,
            turn_tip_space: false,
            expanded: disclosure && (full_content || manually_expanded),
            disclosure,
            detailed: full_content,
            image_protocol: self.rich_image_protocol(mode).filter(|_| reveal_image),
        }
    }

    pub(super) fn layout(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        index: usize,
    ) -> Option<Arc<TextLayout>> {
        let snapshot = self.snapshot_cells();
        let cells = snapshot.as_deref().unwrap_or(cells);
        if index > cells.len() {
            return None;
        }
        let key = self.entry_key(cells, index);
        if let Some(layout) = self.search.match_layout(key) {
            if layout.tool_image.is_some() {
                return Some(self.refit_tool_image(&layout));
            }
            if self.stale_dot_size(&layout) {
                return self.entry_layout(cells, index, /*full_content*/ true);
            }
            return Some(layout);
        }
        self.base_layout(cells, index)
    }

    // Keep the held text revision, disclosure and selection offsets while
    // refreshing raster geometry and file contents through the image cache.
    fn refit_tool_image(&mut self, held: &Arc<TextLayout>) -> Arc<TextLayout> {
        let Some(mut request) = held.tool_image.clone() else {
            return Arc::clone(held);
        };
        request.cell_size = self.cache.cell_size();
        let image = if held.width > 2 {
            self.cache.images.fitted(&request, held.width - 2)
        } else {
            None
        };
        let unchanged_image = match (&held.image, &image) {
            (Some(previous), Some(current)) => Arc::ptr_eq(previous, current),
            (None, None) => true,
            _ => false,
        };
        if held.tool_image.as_ref() == Some(&request) && unchanged_image {
            return Arc::clone(held);
        }
        let mut layout = held.rewrap(held.width);
        layout.tool_image = Some(request);
        layout.image = image;
        Arc::new(layout)
    }

    /// Resolve manual disclosure and retained revisions, without Find's temporary expansion.
    /// Call with the snapshot's cells, if present.
    pub(super) fn base_layout(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        index: usize,
    ) -> Option<Arc<TextLayout>> {
        let key = self.entry_key(cells, index);
        if let Some(layout) = self
            .snapshot()
            // Use the same frozen Dot source with the current frame's file rows.
            .filter(|_| {
                cells
                    .get(index)
                    .and_then(|cell| crate::dot::irc::DotMessageCell::from_cell(cell.as_ref()))
                    .is_none_or(|dot| !dot.has_files())
            })
            .and_then(|snapshot| snapshot.pinned.get(&key))
            // Inline markdown images still refresh after selection releases.
            .filter(|layout| self.selection.is_some() || !layout.has_markdown_images)
            .cloned()
        {
            if layout.tool_image.is_some() {
                return Some(self.refit_tool_image(&layout));
            }
            return Some(layout);
        }
        if index == cells.len() && self.snapshot().is_some() {
            return None;
        }
        self.current_layout(cells, index)
    }

    /// Find can retain rows after the frame cache has refit its images.
    fn stale_dot_size(&self, layout: &TextLayout) -> bool {
        layout.dot_frame.as_ref().is_some_and(|frame| {
            !frame.files.is_empty()
                && (frame.cell_size != self.cache.cell_size()
                    || frame.protocol != self.rich_image_protocol(self.mode))
        })
    }

    /// Resolve the current revision without a reader's retained snapshot.
    pub(super) fn current_layout(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        index: usize,
    ) -> Option<Arc<TextLayout>> {
        self.entry_layout(cells, index, self.detailed)
    }

    pub(super) fn entry_layout(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        index: usize,
        full_content: bool,
    ) -> Option<Arc<TextLayout>> {
        let Some(cell) = cells.get(index) else {
            if index != cells.len() {
                return None;
            }
            let live = self.live.as_ref()?;
            if cells.is_empty()
                || self.live_continuation
                || matches!(
                    self.turn_row(cells, index),
                    Some(turn_details::TurnRow::Member { .. })
                )
            {
                return Some(Arc::clone(live));
            }
            let width = self.area.width.max(/*other*/ 1);
            return Some(Arc::clone(self.live_separated.get_or_insert_with(|| {
                Arc::new(live.rewrap(width).with_leading_separator())
            })));
        };
        let width = self.area.width.max(/*other*/ 1);
        // Session information belongs before all history, including pages not loaded yet.
        // Pinned displayed revisions above remain visible; hidden headers never enter the cache.
        // Find scans the fork notice only once, before it starts paging.
        if self.history.has_unloaded_history()
            && crate::history_cell::is_session_history_prefix_cell(cell.as_ref())
            && (!self.search.is_active()
                || cell.as_any().is::<crate::history_cell::SessionInfoCell>())
        {
            return Some(Arc::new(TextLayout::new(Vec::new(), width)));
        }
        let mode = self.mode;
        let mut presentation = self.content_presentation(cell.as_ref(), full_content, mode);
        let mut turn_header = None;
        if !full_content && let Some(row) = self.turn_row(cells, index) {
            let ids = row.ids();
            presentation.expanded = self.disclosure.is_expanded(ids);
            presentation.summarized = true;
            match &row {
                turn_details::TurnRow::Prompt { label, .. } => {
                    let arrow = if presentation.expanded { "▾" } else { "▸" };
                    turn_header = Some(format!("{arrow} {label}"));
                }
                turn_details::TurnRow::Tools(_) | turn_details::TurnRow::Member { .. } => {
                    if presentation.expanded && self.snapshot().is_none() {
                        self.disclosure.expanded.extend(ids.iter().cloned());
                    }
                    return Some(self.cache.get(cell, width, presentation, || {
                        let first_open = row
                            .first_command()
                            .is_some_and(|id| self.disclosure.expanded.contains(id));
                        row.layout(
                            width,
                            presentation.expanded,
                            Some(cell.as_ref()),
                            Vec::new(),
                            presentation.bidi_layout,
                            first_open,
                        )
                    }));
                }
                _ => return Some(Arc::new(TextLayout::new(Vec::new(), width))),
            }
        }
        let shortcut = self
            .disclosure
            .keymap
            .primary_hint(KeymapContext::Global, "open_transcript");
        let dot_cell_size = self.cache.cell_size();
        let shares_prompt_background = is_rich_user_prompt(cell.as_ref(), mode)
            && (0..index)
                .rev()
                .find(|&previous_index| {
                    let previous = &cells[previous_index];
                    let key = EntryKey::cell(previous);
                    if let Some(layout) = self.search.match_layout(key).or_else(|| {
                        self.snapshot()
                            .and_then(|snapshot| snapshot.pinned.get(&key))
                            .cloned()
                    }) {
                        return layout.row_count() > 0;
                    }
                    if !full_content && let Some(row) = self.turn_row(cells, previous_index) {
                        return !row.ids().is_empty();
                    }
                    let previous_presentation =
                        self.content_presentation(previous.as_ref(), self.detailed, mode);
                    self.cache
                        .has_visible_content(previous, width, previous_presentation, || {
                            cell_content_layout(
                                previous,
                                width,
                                mode,
                                previous_presentation,
                                shortcut,
                                dot_cell_size,
                            )
                        })
                })
                .is_some_and(|previous| is_rich_user_prompt(cells[previous].as_ref(), mode));
        presentation.separated =
            index > 0 && !cell.is_stream_continuation() && !shares_prompt_background;
        presentation.shares_prompt_background = shares_prompt_background;
        presentation.turn_tip_space = self.turn_tip_key == Some(EntryKey::cell(cell));
        Some(self.cache.get(cell, width, presentation, || {
            let mut layout =
                cell_content_layout(cell, width, mode, presentation, shortcut, dot_cell_size);
            if shares_prompt_background {
                layout = layout.without_leading_blank_row();
            }
            if let Some(label) = turn_header {
                layout = layout.with_turn_disclosure(label);
            }
            layout
        }))
    }
}

impl LayoutCache {
    pub(super) fn cell_size(&self) -> Option<(u32, u32)> {
        self.render_state.as_ref().and_then(|state| state.cell_size)
    }

    pub(super) fn set_document_resize_preview(&mut self, active: bool) {
        if self.document_resize_preview && !active {
            // Markdown tables and other width-dependent content need an exact final layout.
            self.clear();
        }
        self.document_resize_preview = active;
    }

    pub(super) fn has_mutable_source(&self) -> bool {
        self.entries.iter().any(|entry| {
            entry
                .source
                .upgrade()
                .is_some_and(|cell| !cell.has_stable_transcript_height())
        })
    }

    pub(super) fn begin_frame(&mut self, viewport_height: u16, cell_size: Option<(u32, u32)>) {
        self.viewport_height = viewport_height;
        self.trim_to_viewport();
        self.frame = self.frame.wrapping_add(/*rhs*/ 1);
        let state = RenderState {
            theme: crate::render::highlight::syntax_theme_revision(),
            document_links: crate::markdown_render::preferences::document_links(),
            foreground: crate::terminal_palette::default_fg(),
            background: crate::terminal_palette::default_bg(),
            color_level: crate::terminal_palette::stdout_color_level(),
            cell_size,
        };
        #[cfg(test)]
        let state = RenderState {
            cell_size: self.dot_test_size.unwrap_or(state.cell_size),
            ..state
        };
        if self.render_state.as_ref() != Some(&state) {
            self.entries.clear();
            self.render_state = Some(state);
        }
        if let Some(source) = self.images.poll() {
            self.entries.retain(|entry| !entry.source.ptr_eq(&source));
        }
    }

    pub(super) fn get(
        &mut self,
        cell: &Arc<dyn HistoryCell>,
        width: u16,
        presentation: CellPresentation,
        render: impl FnOnce() -> TextLayout,
    ) -> Arc<TextLayout> {
        // Transcript-only reasoning takes no rows in compact mode. A run of
        // these entries should not displace layouts for the surrounding text.
        if !presentation.detailed && crate::thread_transcript::is_hidden_activity_detail(cell) {
            return Arc::new(TextLayout::new(Vec::new(), width));
        }
        let source = Arc::downgrade(cell);
        let animation_tick = cell.transcript_animation_tick();
        if let Some(index) = self.entries.iter().position(|entry| {
            (entry.width == width || self.document_resize_preview)
                && entry.presentation == presentation
                && entry.source.ptr_eq(&source)
                && (entry.rendered_frame == self.frame
                    || (cell.has_stable_transcript_height()
                        && entry.animation_tick == animation_tick))
        }) {
            let entry = &mut self.entries[index];
            if entry.width != width {
                // Keep the document's styled source and links while the divider moves.
                entry.layout = Arc::new(entry.layout.rewrap(width));
                entry.width = width;
            }
            let layout = Arc::clone(&entry.layout);
            if index + 1 != self.entries.len() {
                let entry = self.entries.remove(index);
                self.entries.push(entry);
            }
            return layout;
        }
        let mut layout = render();
        if !presentation.summarized
            && let Some(protocol) = presentation.image_protocol
            && width > 2
            && let Some(path) = cell.image_path()
        {
            use crate::transcript_image::PreviewKind;
            let kind = if cell
                .as_any()
                .is::<crate::history_cell::ImageGenerationHistoryCell>()
            {
                PreviewKind::Generated
            } else {
                PreviewKind::Inspected
            };
            let request = image_requests::Request {
                reply: source.clone(),
                path: path.as_path().into(),
                // Refit the widest useful tool preview across viewport changes.
                columns: u16::MAX,
                kind,
                protocol,
                cell_size: self.cell_size(),
            };
            layout.image = self.images.fitted(&request, width - 2);
            layout.tool_image = Some(Box::new(request));
            layout.image_left_aligned = kind == PreviewKind::Generated;
        }
        if let Some(protocol) = presentation.image_protocol
            && cell.as_any().is::<crate::history_cell::AgentMarkdownCell>()
        {
            let size = self.cell_size();
            images::attach(&mut layout, cell, protocol, size, &mut self.images);
        }
        let layout = if presentation.separated {
            layout.with_leading_separator()
        } else {
            layout
        };
        let layout = Arc::new(if presentation.turn_tip_space {
            layout.with_leading_spacer()
        } else {
            layout
        });
        self.entries.retain(|entry| !entry.source.ptr_eq(&source));
        self.entries.push(CachedLayout {
            source,
            width,
            presentation,
            layout: Arc::clone(&layout),
            rendered_frame: self.frame,
            animation_tick,
        });
        self.evict();
        layout
    }

    fn has_visible_content(
        &mut self,
        cell: &Arc<dyn HistoryCell>,
        width: u16,
        presentation: CellPresentation,
        render: impl FnOnce() -> TextLayout,
    ) -> bool {
        let source = Arc::downgrade(cell);
        let animation_tick = cell.transcript_animation_tick();
        if let Some(index) = self.entries.iter().position(|entry| {
            entry.width == width
                && entry.presentation.expanded == presentation.expanded
                && entry.presentation.disclosure == presentation.disclosure
                && entry.presentation.detailed == presentation.detailed
                && entry.presentation.image_protocol == presentation.image_protocol
                && entry.source.ptr_eq(&source)
                && (entry.rendered_frame == self.frame
                    || (cell.has_stable_transcript_height()
                        && entry.animation_tick == animation_tick))
        }) {
            let visible = self.entries[index].layout.row_count() > 0;
            if index + 1 != self.entries.len() {
                let entry = self.entries.remove(index);
                self.entries.push(entry);
            }
            return visible;
        }
        self.get(cell, width, presentation, render).row_count() > 0
    }

    pub(super) fn clear_summaries(&mut self) {
        self.entries.retain(|entry| !entry.presentation.summarized);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    fn trim_to_viewport(&mut self) {
        // Painting and pagination each visit a screenful. The paging check reads
        // one entry past its threshold, and painting also checks the latest entry.
        let limit =
            (2 * usize::from(self.viewport_height) + 2).clamp(MIN_ENTRY_LIMIT, MAX_ENTRY_LIMIT);
        if self.entries.len() > limit {
            self.entries.drain(..self.entries.len() - limit);
        }
    }

    fn evict(&mut self) {
        self.trim_to_viewport();
        let retained_bytes = |entry: &CachedLayout| {
            entry.layout.text().len()
                + entry.layout.mapping_bytes
                + images::retained_bytes(&entry.layout)
                + entry
                    .layout
                    .embedded_images
                    .iter()
                    .map(|(_, _, image)| image.pixels.len())
                    .sum::<usize>()
                + entry
                    .layout
                    .image
                    .as_ref()
                    .map_or(0, |image| image.pixels.len())
        };
        let mut bytes = self.entries.iter().map(retained_bytes).sum::<usize>();
        // Retain a single oversized entry rather than repeatedly laying it out while visible.
        while self.entries.len() > 1 && bytes > MAX_CACHED_LAYOUT_BYTES {
            bytes -= retained_bytes(&self.entries.remove(/*index*/ 0));
        }
    }
}

#[cfg(test)]
#[path = "layout_tests.rs"]
mod tests;
