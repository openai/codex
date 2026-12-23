//! Reveal a newly prepended page only for a reader who scrolled into its loading boundary.
//! The loading label is presentation only. Movement uses the same wrapped rows as manual scrolls.

use super::*;
use crate::motion::MotionMode;
use ratatui::layout::Constraint::Length;
use ratatui::widgets::Block;
use ratatui::widgets::Paragraph;
use std::ops::Range;
use std::time::Duration;
use tokio::time::Instant;

const REVEAL_DURATION: Duration = Duration::from_millis(240);
pub(super) const LOADING_MESSAGE: &str = "Loading earlier messages…";

#[derive(PartialEq, Eq)]
pub(super) enum HistoryScroll {
    Idle,
    /// Scrolling up can request a page before reaching the loading boundary.
    Prefetch,
    Waiting,
    Revealing {
        started: Instant,
        first: usize,
        distance: usize,
        moved: usize,
    },
}

impl TranscriptView {
    /// Shared by the initial thread load and the top of a paginated transcript.
    pub(crate) fn loading_label(area: Rect, message: Line<'_>) -> (Rect, Paragraph<'_>) {
        let width = message.width() as u16;
        let mut region = area.centered(Length(width + 10), Length(3));
        let mut label = Paragraph::new(message).centered().dim();
        if region.height == 3 && region.width >= width + 4 {
            label = label.block(Block::bordered());
        } else {
            region.height = region.height.min(1);
        }
        (region, label)
    }

    pub(crate) fn waiting_for_older_page(&self) -> bool {
        self.history_scroll == HistoryScroll::Waiting
    }

    pub(super) fn reveal_pending(&self) -> bool {
        matches!(
            self.history_scroll,
            HistoryScroll::Revealing { moved: 0, .. }
        )
    }

    /// Called after the old anchor has been remapped and the new page state is known.
    pub(crate) fn reveal_older_page(
        &mut self,
        cells: &[Arc<dyn HistoryCell>],
        mut inserted: Range<usize>,
        motion: MotionMode,
        active: Option<&dyn HistoryCell>,
    ) {
        if !self.waiting_for_older_page() {
            return;
        }
        // Use the same compact tool groups as the first paint of this page.
        if self.turn_details.is_some() {
            self.sync_turn_details(cells, /*enabled*/ true, active);
        }
        // A notice can stay above a fork. Land on the page itself so another
        // prepend keeps this message in view. Only the final page includes the header.
        let first = if self.history == TranscriptHistoryState::Partial {
            let Some(first) =
                inserted.find(|&i| self.layout(cells, i).is_some_and(|l| l.row_count() > 0))
            else {
                return;
            };
            first
        } else {
            0
        };
        let start = self.start(cells);
        let distance = (first..start.0)
            .filter_map(|index| self.layout(cells, index))
            .map(|layout| layout.row_count())
            .fold(start.1, usize::saturating_add);
        self.history_scroll = HistoryScroll::Revealing {
            started: Instant::now(),
            first,
            // A reduced-motion jump still waits for a draw so input sees the painted rows.
            distance: match motion {
                MotionMode::Animated => distance,
                MotionMode::Reduced => 0,
            },
            moved: 0,
        };
    }

    pub(crate) fn advance_history_scroll(&mut self, cells: &[Arc<dyn HistoryCell>]) -> bool {
        let HistoryScroll::Revealing {
            started,
            first,
            distance,
            ref mut moved,
        } = self.history_scroll
        else {
            // Retire a canceled loading label on a draw, never during a press's layout refresh.
            if !self.loading_area.is_empty() && !self.is_loading_history() {
                self.last_click = self
                    .last_click
                    .filter(|(at, ..)| at.elapsed() < crate::text_selection::MULTI_CLICK_INTERVAL);
                return self.last_click.is_some();
            }
            return false;
        };
        let t = (started.elapsed().as_secs_f64() / REVEAL_DURATION.as_secs_f64()).min(1.0);
        let eased = t * t * (3.0 - 2.0 * t);
        // Fill the label's space with real rows so the old first message stays in place.
        let target =
            ((distance as f64 * eased).round() as usize).max(usize::from(self.loading_area.height));
        if target >= distance {
            // Use the actual top even if a resize rewrapped the page during the animation.
            let first = self.next_nonempty(cells, first).unwrap_or_default();
            self.jump_to_entry(cells, first);
            return false;
        }
        if target > *moved {
            let rows = target - *moved;
            *moved = target;
            self.scroll_rows(cells, -(rows as isize));
        }
        true
    }
}
