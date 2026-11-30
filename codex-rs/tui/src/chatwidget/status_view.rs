//! The status panel occupies the composer while its shared report receives asynchronous updates.

mod navigation;

use super::StatusCopyFeedback;
use super::clipboard::CopyNotice;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::CancellationEvent;
use crate::bottom_pane::RenderedRows;
use crate::bottom_pane::menu_surface_padding_height;
use crate::bottom_pane::popup_content_width;
use crate::bottom_pane::render_filled_tab_bar;
use crate::bottom_pane::render_menu_surface;
use crate::bottom_pane::render_scroll_indicators;
use crate::clipboard_copy::CopyFormat;
use crate::key_hint;
use crate::keymap::KeymapContext;
use crate::keymap::KeymapContextSet;
use crate::keymap::ListAction;
use crate::keymap::ListKeymap;
use crate::render::renderable::Renderable;
use crate::status::StatusReport;
use crate::status::StatusTab;
use crate::style::accent_color;
use crate::style::selection_style;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::mark_buffer_hyperlinks;
use crate::version::CODEX_CLI_VERSION;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use navigation::Viewport;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Widget;
use std::cell::Cell;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::watch;

// Title, spacer, tabs.
const HEADING_ROWS: u16 = 3;
const REPORT_GAPS: u16 = 2;

fn content_height(tabs: &[StatusTab]) -> u16 {
    let report_rows = tabs
        .iter()
        .map(|tab| tab.lines.len())
        .max()
        .unwrap_or_default();
    let footer_rows = 1;
    u16::try_from(report_rows.max(1) + usize::from(HEADING_ROWS) + footer_rows).unwrap_or(u16::MAX)
}

pub(super) struct StatusView {
    report: Arc<StatusReport>,
    tx: AppEventSender,
    keys: ListKeymap,
    feedback: StatusCopyFeedback,
    tab: usize,
    notice: watch::Receiver<CopyNotice>,
    width: Cell<u16>,
    viewport: RefCell<Viewport>,
    done: bool,
}

impl StatusView {
    pub(super) fn new(report: Arc<StatusReport>, tx: AppEventSender, keys: ListKeymap) -> Self {
        let (feedback, notice) = watch::channel(None);
        Self {
            report,
            tx,
            keys,
            feedback,
            tab: 0,
            notice,
            width: Cell::new(u16::MAX),
            viewport: RefCell::default(),
            done: false,
        }
    }

    fn tab_reports(&self, width: u16) -> [StatusTab; StatusReport::TAB_TITLES.len()] {
        let inner = popup_content_width(width);
        let width = if inner == 0 { width } else { inner };
        self.report.tabs(width)
    }

    fn shortcut(&self, key: char) -> Option<key_hint::KeyBinding> {
        let code = KeyCode::Char(key);
        (self.keys.action_for(code.into()).is_none() && !self.keys.has_chord_prefix(code.into()))
            .then(|| key_hint::plain(code))
    }

    fn copy_all_key(&self) -> Option<key_hint::KeyBinding> {
        self.shortcut('c').or_else(|| self.shortcut('a'))
    }

    fn copy(&self, label: String, text: String) {
        self.tx.send(AppEvent::CopySelection {
            text: text.into(),
            label,
            format: CopyFormat::PlainText,
            feedback: Some(self.feedback.clone()),
        });
    }

    fn hints(&self, width: u16, selected: bool) -> HyperlinkLine {
        let key = |action| {
            self.keys
                .primary_hint(action)
                .map(key_hint::ShortcutHint::display_label)
        };
        let pair = |a, b| [key(a), key(b)].into_iter().flatten().collect::<Vec<_>>();
        let tabs = pair(ListAction::MoveLeft, ListAction::MoveRight).join("/");
        let mut move_keys = pair(ListAction::MoveUp, ListAction::MoveDown);
        for (code, action) in [
            (KeyCode::Up, ListAction::MoveUp),
            (KeyCode::Down, ListAction::MoveDown),
            (KeyCode::Char('j'), ListAction::MoveDown),
            (KeyCode::Char('k'), ListAction::MoveUp),
        ] {
            let label = key_hint::plain(code).display_label();
            if self.keys.action_for(code.into()) == Some(action) && !move_keys.contains(&label) {
                move_keys.push(label);
            }
        }
        let select = move_keys.join("/");
        let copy = key(ListAction::Accept).filter(|_| selected);
        let copy_all = self.copy_all_key().map(|binding| binding.display_label());
        let close = key(ListAction::Cancel);
        let render = |compact, separator: &'static str, usage_label: &'static str| {
            let mut line = HyperlinkLine::default();
            let mut hint = |key: &str, label: &'static str, url: Option<&str>| {
                if key.is_empty() && label.is_empty() {
                    return;
                }
                if !line.line.spans.is_empty() {
                    line.line.push_span(separator.dim());
                }
                for span in key_hint::key_label_spans(key) {
                    line.push_span(span, url);
                }
                if !key.is_empty() && !label.is_empty() {
                    line.push_span(" ".dim(), url);
                }
                line.push_span(label.dim(), url);
            };
            if !tabs.is_empty() {
                let label = if compact && tabs == "←/→" {
                    "←→"
                } else {
                    &tabs
                };
                hint(label, if compact { "" } else { "tabs" }, None);
            }
            if !select.is_empty() {
                hint(&select, if compact { "" } else { "select" }, None);
            }
            if let Some(key) = &copy {
                hint(key, if usage_label.is_empty() { "" } else { "copy" }, None);
            }
            if let Some(key) = &copy_all {
                hint(key, if compact { "all" } else { "copy all" }, None);
            }
            if let Some(url) = self.report.usage_url() {
                if self.shortcut('u').is_some() {
                    hint("u", usage_label, Some(url));
                } else {
                    hint("", if compact { "usage" } else { usage_label }, Some(url));
                }
            }
            if let Some(key) = &close {
                hint(key, if compact { "" } else { "close" }, None);
            }
            line
        };
        for (compact, separator, usage_label) in [
            (false, " · ", "usage settings"),
            (false, " · ", "usage"),
            (false, "  ", "usage"),
            (true, "  ", "usage"),
            (true, " ", "usage"),
        ] {
            let line = render(compact, separator, usage_label);
            if line.width() <= usize::from(width) {
                return line;
            }
        }
        render(/*compact*/ true, " ", "")
    }

    fn render_header(&self, area: Rect, buf: &mut Buffer) {
        let message = self
            .notice
            .borrow()
            .as_ref()
            .filter(|(expiry, _)| *expiry > Instant::now())
            .map(|(_, line)| line.clone());
        if area.is_empty() {
            return;
        }
        let title = Line::from(vec![">_ ".fg(accent_color()), "Session status".bold()]);
        let row = Rect { height: 1, ..area };
        let has_message = message.is_some();
        let info = message.unwrap_or_else(|| Line::from(format!("v{CODEX_CLI_VERSION}").dim()));
        if title.width() + 2 + info.width() <= usize::from(area.width) {
            title.render(row, buf);
            info.right_aligned().render(row, buf);
        } else if has_message {
            info.render(row, buf);
        } else {
            title.render(row, buf);
        }
        if area.height > 1 {
            render_filled_tab_bar(
                &StatusReport::TAB_TITLES,
                self.tab,
                Rect {
                    y: row.y + area.height.min(HEADING_ROWS) - 1,
                    ..row
                },
                buf,
            );
        }
    }
}

impl BottomPaneView for StatusView {
    fn next_frame_delay(&self) -> Option<Duration> {
        self.notice
            .borrow()
            .as_ref()?
            .0
            .checked_duration_since(Instant::now())
    }

    fn view_id(&self) -> Option<&'static str> {
        Some(crate::bottom_pane::STATUS_VIEW_ID)
    }

    fn keymap_contexts(&self) -> KeymapContextSet {
        KeymapContextSet::new(KeymapContext::List)
    }

    fn accepts_input_when_disconnected(&self) -> bool {
        true
    }

    fn handle_key_event(&mut self, key: KeyEvent) {
        let count = StatusReport::TAB_TITLES.len();
        match self.keys.action_for(key) {
            Some(ListAction::MoveLeft) => {
                self.tab = (self.tab + count - 1) % count;
                self.viewport.get_mut().reset();
            }
            Some(ListAction::MoveRight) => {
                self.tab = (self.tab + 1) % count;
                self.viewport.get_mut().reset();
            }
            Some(ListAction::Cancel) => self.done = true,
            Some(ListAction::Accept) => {
                let tab = &self.tab_reports(self.width.get())[self.tab];
                if key.kind == KeyEventKind::Press
                    && let Some(index) = self.viewport.get_mut().reconcile(tab)
                {
                    let field = &tab.fields[index].1;
                    self.copy(field.label.clone(), field.value.clone());
                }
            }
            Some(action) => {
                let tab = &self.tab_reports(self.width.get())[self.tab];
                self.viewport.get_mut().navigate(tab, action);
            }
            None => {
                if key.kind != KeyEventKind::Press {
                    return;
                }
                if self
                    .copy_all_key()
                    .is_some_and(|binding| binding.is_press(key))
                {
                    self.copy("Whole status".into(), self.report.copy_text());
                } else if let Some(url) = self.report.usage_url()
                    && self
                        .shortcut('u')
                        .is_some_and(|binding| binding.is_press(key))
                {
                    self.tx.send(AppEvent::OpenUrlInBrowser { url: url.into() });
                }
            }
        }
    }

    fn prefer_esc_to_handle_key_event(&self) -> bool {
        true
    }

    fn on_ctrl_c(&mut self) -> CancellationEvent {
        self.done = true;
        CancellationEvent::Handled
    }

    fn is_complete(&self) -> bool {
        self.done
    }
}

impl Renderable for StatusView {
    fn desired_height(&self, width: u16) -> u16 {
        content_height(&self.tab_reports(width))
            .saturating_add(REPORT_GAPS + menu_surface_padding_height())
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let tabs = self.tab_reports(area.width);
        let tab = &tabs[self.tab];
        self.width.set(area.width);
        let padded = render_menu_surface(area, buf);
        // The first spare row separates the report from the footer, the second from the tabs.
        let spare = area.height.saturating_sub(content_height(&tabs));
        let tab_gap = u16::from(spare >= REPORT_GAPS);
        let padding = spare
            .saturating_sub(REPORT_GAPS)
            .min(menu_surface_padding_height());
        let inner = Rect {
            y: area.y + padding.div_ceil(2),
            height: area.height - padding,
            ..if padded.width > 0 { padded } else { area }
        };
        let header_height = inner.height.saturating_sub(2).min(HEADING_ROWS + tab_gap);
        self.render_header(
            Rect {
                height: header_height,
                ..inner
            },
            buf,
        );
        let show_footer = inner.height >= 2;
        let body_y = inner.y + header_height;
        let height = inner.height - header_height - u16::from(show_footer);
        let mut viewport = self.viewport.borrow_mut();
        viewport.height = usize::from(height);
        let selected = viewport.reconcile(tab).map(|index| &tab.fields[index].0);
        let offset = viewport.offset;
        for (y, line) in (body_y..body_y + height).zip(tab.lines.iter().skip(offset)) {
            let row = Rect::new(inner.x, y, inner.width, 1);
            Widget::render(line, row, buf);
            if selected.is_some_and(|range| range.contains(&(offset + usize::from(y - body_y)))) {
                buf.set_style(row, selection_style());
            }
        }
        // Selection and overflow can share a screen line, so use opposite gutters.
        let gutter_width = area.right() - inner.right();
        let gutter = if height >= 3 {
            Rect::new(inner.right(), body_y, gutter_width, height)
        } else {
            Rect::new(inner.right(), inner.y, gutter_width, inner.height)
        };
        render_scroll_indicators(
            gutter,
            buf,
            RenderedRows {
                has_above: offset > 0,
                has_below: offset + viewport.height < tab.lines.len(),
                ..Default::default()
            },
        );
        if let Some(range) = selected
            && inner.x > area.x
        {
            let y = body_y + range.start.saturating_sub(offset) as u16;
            buf[(area.x, y)]
                .set_symbol("›")
                .set_style(selection_style());
        }
        if show_footer {
            let footer = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
            let hints = self.hints(inner.width, selected.is_some());
            Widget::render(&hints.line, footer, buf);
            mark_buffer_hyperlinks(buf, footer, &[hints], /*scroll_rows*/ 0);
        }
    }
}
