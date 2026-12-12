//! Grouped live tasks with shared identity colors and stable title, status and age columns.
//! Narrow lists put status and branch on a second row.
//! The final cell stays blank inside the full-width selection highlight.

use super::navigation::STATUS_COLUMNS_MIN_WIDTH;
use super::navigation::TaskListRow;
use super::navigation::visible_page;
use super::render::line;
use super::render::row;
use super::*;
use crate::bottom_pane::selection_style;
use crate::resume_picker::format_relative_time;
use crate::status::format_directory_display;
use std::ops::Range;

fn columns(area: Rect, widths: Option<(u16, u16)>) -> (Rect, Rect, Rect) {
    let gutter = area.width.min(/*other*/ 4);
    let (status_width, updated_width, gap) = match widths {
        Some((status, updated)) => (status, updated, 2),
        None => (0, 0, 0),
    };
    let updated = Rect::new(
        area.right() - updated_width,
        area.y,
        updated_width,
        area.height,
    );
    let status = Rect::new(
        updated.x - gap - status_width,
        area.y,
        status_width,
        area.height,
    );
    let title_x = area.x + gutter;
    let title = Rect::new(title_x, area.y, status.x - gap - title_x, area.height);
    (title, status, updated)
}

pub(super) struct TaskListLayout {
    area: Rect,
    padding: u16,
    heading: &'static str,
    indices: Vec<usize>,
    entries: Vec<TaskListRow>,
    selected: usize,
    page: Range<usize>,
}

impl AgentsOverviewView {
    pub(super) fn layout_task_viewport(&self, area: Rect) -> TaskListLayout {
        let area = Rect {
            width: area.width.saturating_sub(/*rhs*/ 1),
            ..area
        };
        // Start an empty query on first paint. Typing before paint replaces it
        // without scheduling a redundant search of the entire history.
        if self.state().search.is_empty() {
            self.load_search_matches(/*additional*/ 0);
        }
        let indices = self.selectable_indices();
        let mut state = self.state();
        let padding = u16::from(area.height >= 3);
        state.list_width = area.width;
        let top_padding = padding;
        let heading = "Tasks";
        let has_dots = (state.status_filter == 0
            && state.connection_notice.is_none()
            && self.dot_notice.is_some())
            || indices
                .first()
                .is_some_and(|&index| self.dot_row(index).is_some());
        let top_padding =
            top_padding + u16::from(area.height >= 4 && self.dock_focused.is_none() && has_dots);
        let heading = if has_dots { "Name" } else { heading };
        let viewport = row(area, top_padding, area.height - top_padding - padding);
        state.scroll_area = viewport;
        let entries = self.center_rows(&indices, &state);
        let limit = entries.len().saturating_sub(usize::from(viewport.height));
        state.scroll_limit = limit;
        // At two or three lines high, the wheel pages by whole items. Each
        // heading, task or notice can start a page, with its details below.
        state.short_page_starts.clear();
        if (2..=3).contains(&viewport.height) && state.list_width < STATUS_COLUMNS_MIN_WIDTH {
            state
                .short_page_starts
                .extend((0..limit).filter(|&i| {
                    !matches!(entries[i], TaskListRow::Context(_) | TaskListRow::Gap)
                }));
            state.short_page_starts.push(limit);
        }
        let (selected, page) = visible_page(&entries, self.selected, &mut state);
        TaskListLayout {
            area,
            padding,
            heading,
            indices,
            entries,
            selected,
            page,
        }
    }

    fn render_task_spinner(
        &self,
        started_at: Instant,
        x: u16,
        y: u16,
        style: Style,
        buf: &mut Buffer,
    ) {
        let glyph = self.dock_loading_glyph(started_at);
        // In reverse video the foreground supplies the selection fill.
        let style = if style
            .add_modifier
            .contains(ratatui::style::Modifier::REVERSED)
        {
            style
        } else {
            style.fg(crate::style::accent_color_on(style.bg))
        };
        buf.set_string(x, y, glyph, style);
    }

    /// Returns whether the task in progress has a status slot, even before the spinner appears.
    pub(super) fn render_center_rows(
        &self,
        area: Rect,
        buf: &mut Buffer,
        starting_row: Option<&StartingTask>,
        progress_in_footer: bool,
    ) -> bool {
        let row_width = area.width;
        let TaskListLayout {
            area,
            padding,
            heading,
            indices,
            mut entries,
            selected,
            mut page,
        } = self.layout_task_viewport(area);
        let mut state = self.state();
        let viewport = state.scroll_area;
        if area.is_empty() {
            return false;
        }
        state.selection_offscreen = !entries.is_empty() && !page.contains(&selected);
        if entries.is_empty() && starting_row.is_none() {
            line(
                if state.connection_notice.is_some() {
                    "Reconnecting…"
                } else if state.history.is_some() {
                    "No matching tasks"
                } else if state.loading && self.rows.is_empty() {
                    if progress_in_footer {
                        ""
                    } else {
                        "Loading tasks…"
                    }
                } else if state.refresh_failed {
                    "Could not load tasks"
                } else if self.rows.is_empty() {
                    "No tasks yet"
                } else {
                    "No matching tasks"
                }
                .dim(),
                area,
                buf,
            );
            return false;
        }
        let selected_style = if self.dock_focused == Some(false) {
            crate::style::quiet_workspace_style()
        } else {
            selection_style()
        };
        let opening = state.opening_task;
        let mut status_visible = false;
        let status_for = |task: &AgentsOverviewRow| {
            let (status, dot) = Self::status(task);
            let opening = opening.filter(|opening| opening.thread_id == task.thread_id);
            let label = if opening.is_some() {
                "Opening…"
            } else {
                status
            };
            (label, dot, opening)
        };
        let reference = chrono::Utc::now();
        let sort = if state.searching && state.search_sort == HistorySort::Created {
            HistorySort::Created
        } else {
            HistorySort::Updated
        };
        let age = |timestamp| {
            format_relative_time(
                reference,
                chrono::DateTime::from_timestamp(timestamp, /*nsecs*/ 0),
            )
        };
        let task_age = |task: &AgentsOverviewRow| age(sort.timestamp(&task.thread));
        const STARTING_STATUS: &str = "Starting…";
        let wide = state.list_width >= STATUS_COLUMNS_MIN_WIDTH;
        let widths = wide.then(|| {
            let mut status_width = if starting_row.is_some() {
                STARTING_STATUS.width()
            } else {
                "Status".width()
            };
            let mut updated_width = sort.label().width();
            for task in indices.iter().filter_map(|&index| self.rows.get(index)) {
                status_width = status_width.max(status_for(task).0.width());
                updated_width = updated_width.max(task_age(task).width());
            }
            for dot in indices.iter().filter_map(|&index| self.dot_row(index)) {
                status_width = status_width.max(dot.status.width());
                if let Some(timestamp) = dot.timestamp(sort) {
                    updated_width = updated_width.max(age(timestamp).width());
                }
            }
            (status_width.min(11) as u16, updated_width.min(9) as u16)
        });
        let is_selected = |index| starting_row.is_none() && self.selected == index;
        if let Some(task) = starting_row {
            self.insert_starting_task(task, &state, &mut entries, &mut page);
        }
        if padding > 0 && self.dock_focused.is_none() {
            let (title, status, updated) = columns(row(area, /*offset*/ 0, /*height*/ 1), widths);
            line(heading.dim(), title, buf);
            line("Status".dim(), status, buf);
            Line::from(sort.label().dim())
                .right_aligned()
                .render(updated, buf);
        }
        let has_previous = page.start > 0;
        let has_next = page.end < entries.len();
        for (offset, entry) in entries[page.clone()].iter().enumerate() {
            let rect = row(viewport, offset as u16, /*height*/ 1);
            let background = Rect {
                width: row_width,
                ..rect
            };
            let index = match entry {
                TaskListRow::StartingGroup => {
                    let Some(task) = starting_row else {
                        continue;
                    };
                    let group = format_directory_display(&task.cwd, /*max_width*/ None);
                    let group = crate::text_formatting::center_truncate_path(
                        &group,
                        usize::from(rect.width).saturating_sub(3).min(64),
                    );
                    line(format!("{group}  1").dim(), rect, buf);
                    continue;
                }
                TaskListRow::Starting | TaskListRow::StartingContext => {
                    let Some(task) = starting_row else {
                        continue;
                    };
                    buf.set_style(background, selected_style);
                    let (mut title, status, _) = columns(rect, widths);
                    let status = if matches!(entry, TaskListRow::Starting) {
                        line(
                            vec![
                                "› ".into(),
                                crate::style::task_marker(/*unread*/ false, selected_style),
                            ],
                            rect,
                            buf,
                        );
                        if wide {
                            title.width -= 2;
                        }
                        line(task_title(&task.name).to_owned(), title, buf);
                        status
                    } else {
                        title
                    };
                    if !status.is_empty() {
                        self.render_task_spinner(
                            task.started_at,
                            status.x - 2,
                            status.y,
                            selected_style,
                            buf,
                        );
                        line(STARTING_STATUS, status, buf);
                        status_visible = true;
                    }
                    continue;
                }
                TaskListRow::Group(index) if self.dot_row(*index).is_some() => {
                    let count = indices
                        .iter()
                        .filter(|&&index| self.dot_row(index).is_some_and(|row| row.shared))
                        .count();
                    line(format!("Shared with me  {count}").dim(), rect, buf);
                    continue;
                }
                TaskListRow::Group(index) | TaskListRow::Task(index) => *index,
                TaskListRow::Context(index) => {
                    let task = &self.rows[*index];
                    state
                        .row_hits
                        .push((RowTarget::Thread(task.thread_id), background));
                    let style = if is_selected(*index) {
                        selected_style
                    } else {
                        Style::default().dim()
                    };
                    buf.set_style(background, style);
                    let (status, _, opening) = status_for(task);
                    let branch = task
                        .thread
                        .git_info
                        .as_ref()
                        .and_then(|git| git.branch.as_deref());
                    let detail = match branch {
                        Some(branch) => format!("    {status} · {branch}"),
                        None => format!("    {status}"),
                    };
                    line(Line::from(detail).style(style), rect, buf);
                    if let Some(opening) = opening
                        && rect.width > 4
                    {
                        status_visible = true;
                        self.render_task_spinner(
                            opening.started_at,
                            rect.x + 2,
                            rect.y,
                            style,
                            buf,
                        );
                    }
                    continue;
                }
                TaskListRow::DotNotice(notice) => {
                    line(notice.dim(), rect, buf);
                    continue;
                }
                TaskListRow::Dot(index) => {
                    state.row_hits.push((RowTarget::Dot(*index), background));
                    let selected = is_selected(*index);
                    let style = if selected {
                        selected_style
                    } else {
                        Style::default()
                    };
                    buf.set_style(background, style);
                    if let Some(dot) = self.dot_row(*index) {
                        let marker = if selected { "›" } else { " " };
                        let icon = Line::from(vec![marker.into(), " ◈".fg(dot.color)]).style(style);
                        line(icon, rect, buf);
                        let (title, status, updated) = columns(rect, widths);
                        let mut name = Line::from(dot.name.clone()).style(style);
                        let suffix = "  /dot";
                        if dot.primary && name.width() + suffix.width() <= usize::from(title.width)
                        {
                            name.push_span(suffix.dim());
                        }
                        line(name, title, buf);
                        line(Line::from(dot.status).style(style), status, buf);
                        if !updated.is_empty() {
                            let age = dot.timestamp(sort).map_or_else(|| "—".to_owned(), age);
                            Line::from(age)
                                .style(if selected { style } else { style.dim() })
                                .right_aligned()
                                .render(updated, buf);
                        }
                    }
                    continue;
                }
                TaskListRow::Archived => {
                    line("Archived".bold(), rect, buf);
                    continue;
                }
                TaskListRow::Gap => continue,
                TaskListRow::ShowMore => {
                    state.row_hits.push((RowTarget::ShowMore, background));
                    let selected = is_selected(usize::MAX);
                    let style = if selected {
                        selected_style
                    } else {
                        Style::default()
                    };
                    buf.set_style(background, style);
                    let label = if let Some(search) = &state.history {
                        if search.loading {
                            "Searching history…"
                        } else if search.failed {
                            "Show more (retry)"
                        } else {
                            "Show more matches"
                        }
                    } else if state.loading {
                        "Loading more…"
                    } else if state.refresh_failed {
                        "Show more (retry)"
                    } else {
                        "Show more"
                    };
                    let marker = if selected { "›" } else { " " };
                    line(
                        Line::from(format!("{marker}   {label}")).style(style),
                        rect,
                        buf,
                    );
                    continue;
                }
            };
            let task = &self.rows[index];
            if matches!(entry, TaskListRow::Group(_)) {
                let group = match state.grouping {
                    AgentsOverviewGrouping::Status => task.group.label().to_owned(),
                    _ if self.is_pinned(index) => "Pinned".to_owned(),
                    AgentsOverviewGrouping::Project => format_directory_display(
                        &self.project_groups[index].heading,
                        /*max_width*/ None,
                    ),
                    AgentsOverviewGrouping::Directory => format_directory_display(
                        self.rows[index].thread.cwd.as_path(),
                        /*max_width*/ None,
                    ),
                    AgentsOverviewGrouping::Model => model_name(&task.thread).to_owned(),
                };
                let pending = usize::from(matches!(
                    entries.get(page.start + offset + 1),
                    Some(TaskListRow::Starting)
                ));
                let count = pending
                    + indices
                        .iter()
                        .filter(|&&candidate| {
                            candidate < self.rows.len()
                                && self.same_group(state.grouping, candidate, index)
                        })
                        .count();
                let total = pending
                    + (0..self.rows.len())
                        .filter(|&i| state.includes_row(&self.rows[i]))
                        .filter(|&candidate| self.same_group(state.grouping, candidate, index))
                        .count();
                let count = if count == total {
                    count.to_string()
                } else {
                    format!("{count} of {total}")
                };
                let group = if matches!(
                    state.grouping,
                    AgentsOverviewGrouping::Project | AgentsOverviewGrouping::Directory
                ) && !self.is_pinned(index)
                {
                    crate::text_formatting::center_truncate_path(
                        &group,
                        usize::from(rect.width)
                            .saturating_sub(count.width() + 2)
                            .min(/*other*/ 64),
                    )
                } else {
                    group
                };
                line(format!("{group}  {count}").dim(), rect, buf);
                continue;
            }
            // A task's title row needs room for at least its status icon. A heading
            // or continuation line alone does not expose the task.
            if state.connection_notice.is_none()
                && !task.archived
                && rect.width > 2
                && !rect.is_empty()
                && let Some(backend_id) = task.backend_id
            {
                let key = backend_id.thread(task.thread_id);
                if index == self.selected {
                    state.rendered_threads.retain(|&earlier| earlier != key);
                    state.rendered_threads.insert(0, key);
                } else if !state.rendered_threads.contains(&key) {
                    state.rendered_threads.push(key);
                }
            }
            state
                .row_hits
                .push((RowTarget::Thread(task.thread_id), background));
            let selected = is_selected(index);
            let style = if selected {
                selected_style
            } else {
                Style::default()
            };
            buf.set_style(background, style);
            let (status, mut dot, opening) = status_for(task);
            let idle = matches!(
                task.group,
                AgentsOverviewGroup::Ready | AgentsOverviewGroup::Finished
            );
            if task.unread || idle {
                dot = crate::style::task_marker(task.unread, style);
            } else if selected {
                dot.style = style;
            }
            line(
                Line::from(if selected { "›" } else { " " }).style(style),
                rect,
                buf,
            );
            line(
                Line::from(dot),
                Rect::new(
                    rect.x + rect.width.min(/*other*/ 2),
                    rect.y,
                    rect.width.saturating_sub(/*rhs*/ 2).min(/*other*/ 1),
                    /*height*/ 1,
                ),
                buf,
            );
            let (mut title, status_area, updated) = columns(rect, widths);
            if let Some(opening) = opening
                && !status_area.is_empty()
            {
                // Leave the status text aligned and preserve the gap after a long title.
                status_visible = true;
                self.render_task_spinner(opening.started_at, title.right(), rect.y, style, buf);
                title.width -= 2;
            }
            if task.has_voice && title.width >= 8 {
                let badge = Rect::new(
                    title.right() - 8,
                    title.y,
                    /*width*/ 8,
                    /*height*/ 1,
                );
                title.width -= 8;
                line(Line::from("  voice").style(style), badge, buf);
            }
            let title_style = if selected {
                style
            } else {
                self.title_style(task.thread_id)
            };
            let mut prefix = String::new();
            if state.grouping == AgentsOverviewGrouping::Status && self.is_pinned(index) {
                prefix.push_str("📌 ");
            }
            // On narrow rows the result dot shares the only slot for the working or alert icon.
            if task.unread && !idle && status_area.is_empty() {
                prefix.push_str(Self::status(task).0);
                prefix.push_str(": ");
            }
            let prefix = Span::from(prefix);
            let task_title = Line::from(display_title(&task.thread).to_owned()).style(title_style);
            let mut task_title = task.label_style.render(
                task_title,
                usize::from(title.width).saturating_sub(prefix.width()),
            );
            if !prefix.content.is_empty() {
                task_title.spans.insert(0, prefix);
            }
            line(task_title, title, buf);
            line(Line::from(status).style(style), status_area, buf);
            if !updated.is_empty() {
                Line::from(task_age(task))
                    .style(if selected { style } else { style.dim() })
                    .right_aligned()
                    .render(updated, buf);
            }
        }
        if padding > 0 && has_previous {
            line("↑".dim(), row(area, /*offset*/ 0, /*height*/ 1), buf);
        }
        if padding > 0 && has_next {
            line(
                "↓".dim(),
                row(
                    area,
                    area.height.saturating_sub(/*rhs*/ 1),
                    /*height*/ 1,
                ),
                buf,
            );
        }
        status_visible
    }
}
