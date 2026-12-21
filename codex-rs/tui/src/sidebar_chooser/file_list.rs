//! Shared file rows for sidebar lists.

use super::*;
use crate::sidebar_image::DirectoryEntry;

pub(super) fn row_style(selected: Option<Style>, hovered: bool) -> (char, Style, Style) {
    if let Some(style) = selected {
        ('›', style, style.not_bold())
    } else if hovered {
        let hover = crate::style::hover_style(crate::style::quiet_workspace_style());
        (' ', hover, hover.not_bold())
    } else {
        (' ', Style::default(), crate::style::secondary_text_style())
    }
}

pub(super) fn row(style: (char, Style), symbol: &str, name: &str, width: usize) -> Line<'static> {
    let (marker, fill) = style;
    Line::from(format!("{marker} {symbol} {}", filename_label(name, width))).style(fill)
}

#[derive(Default)]
pub(crate) struct Directory {
    pub(crate) identity: (u64, u64),
    entries: Vec<DirectoryEntry>,
    rows: ChoiceRows,
    pub(crate) choice: usize,
    pub(crate) scroll: ChooserScroll,
    restore_name: Option<String>,
    pub(crate) loading: bool,
}

impl Directory {
    pub(crate) fn returning(
        name: Option<String>,
        choice: usize,
        mut scroll: ChooserScroll,
    ) -> Self {
        // Keep the opened child visible even after insertions above it.
        scroll.wheel_scrolled = false;
        Self {
            restore_name: name,
            choice,
            scroll,
            ..Self::default()
        }
    }

    pub(crate) fn hints<A>(&mut self, keymap: &RuntimeKeymap, height: u16) -> Vec<Hint<A>> {
        self.rows.height = usize::from(height.saturating_sub(1));
        let hint = |action, label: &'static str| {
            list_hint(keymap, action).map(|key| Hint::Key(key, label.into()))
        };
        let can_move = !self.loading && self.entries.len() > 1;
        let hints = [
            hint(ListAction::Accept, "open").filter(|_| self.visible_entry(self.choice).is_some()),
            hint(ListAction::Cancel, "close"),
            hint(ListAction::MoveUp, "up").filter(|_| can_move),
            hint(ListAction::MoveDown, "down").filter(|_| can_move),
        ];
        hints.into_iter().flatten().collect()
    }

    pub(crate) fn replace(&mut self, entries: Vec<DirectoryEntry>) {
        self.loading = false;
        self.rows.height = 0;
        let restore = self.restore_name.take();
        let selected = restore
            .as_ref()
            .or_else(|| self.entries.get(self.choice).map(|(_, name)| name));
        self.choice = entries
            .iter()
            .position(|(_, name)| Some(name) == selected)
            .unwrap_or_else(|| self.choice.min(entries.len().saturating_sub(1)));
        self.entries = entries;
        self.rows.choices = (1..=self.entries.len()).map(|i| i..i + 1).collect();
    }

    pub(crate) fn navigate(&mut self, action: ListAction) {
        if !self.loading && !self.entries.is_empty() {
            (self.choice, self.scroll) =
                navigate_rows(&self.rows, self.scroll, self.choice, action, |_| true);
        }
    }

    pub(crate) fn wheel(&mut self, delta: isize) {
        if !self.loading && !self.entries.is_empty() {
            self.scroll = scroll_by(&self.rows, self.scroll, self.choice, delta);
        }
    }

    pub(crate) fn visible_entry(&self, index: usize) -> Option<&DirectoryEntry> {
        let entry = self.entries.get(index)?;
        let mut visible = self.rows.visible_choices(self.scroll, self.choice);
        (!self.loading && visible.any(|(row, _)| row == index)).then_some(entry)
    }

    pub(crate) fn paint(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        path: &PathUri,
        focused: bool,
        mut target: impl FnMut(usize, Rect),
    ) {
        self.rows.height = usize::from(area.height.saturating_sub(1));
        let mut rows = area.rows();
        let Some(header) = rows.next() else { return };
        let width = usize::from(area.width.saturating_sub(2));
        let title = middle_label(&path.inferred_native_path_string(), width);
        Line::from(title).bold().render(header, buf);
        if self.loading || self.entries.is_empty() {
            let Some(row) = rows.next() else { return };
            let label = if self.loading {
                "Opening…"
            } else {
                "No entries to show"
            };
            Line::styled(label, crate::style::secondary_text_style()).render(row, buf);
            return;
        }
        let selected = focused
            .then(crate::style::selection_style)
            .unwrap_or_else(crate::style::quiet_workspace_style);
        let visible = self.rows.visible_choices(self.scroll, self.choice);
        for ((index, _), rect) in visible.zip(rows) {
            target(index, rect);
            let (marker, fill, _) = row_style(
                (index == self.choice).then_some(selected),
                /*hovered*/ false,
            );
            let (is_file, name) = &self.entries[index];
            let symbol = if *is_file { "·" } else { "▸" };
            row((marker, fill), symbol, name, width.saturating_sub(4)).render(rect, buf);
        }
    }
}
