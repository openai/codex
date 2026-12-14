use ratatui::layout::Rect;

use super::DESIRED_SPACERS_BETWEEN_SECTIONS;
use super::RequestUserInputOverlay;

pub(super) struct LayoutSections {
    pub(super) progress_area: Rect,
    pub(super) question_area: Rect,
    // Wrapped question text lines to render in the question area.
    pub(super) question: super::WrappedQuestion,
    pub(super) options_area: Rect,
    pub(super) options_hidden: bool,
    pub(super) notes_area: Rect,
    // Number of footer rows (status + hints).
    pub(super) footer_lines: u16,
    pub(super) paging_hint_in_footer: bool,
}

impl RequestUserInputOverlay {
    // The notes editor already separates choices from the footer.
    pub(super) fn spacer_rows(&self) -> u16 {
        if !self.has_options() {
            0
        } else if self.notes_ui_visible() {
            1
        } else {
            DESIRED_SPACERS_BETWEEN_SECTIONS
        }
    }

    /// Compute layout sections, collapsing notes and hints as space shrinks.
    pub(super) fn layout_sections(&self, area: Rect) -> LayoutSections {
        let has_options = self.has_options();
        let notes_visible = self.notes_ui_visible();
        let footer_pref = self.footer_required_height(area.width);
        let notes_pref_height = self.notes_input_height(area.width);
        let question = self.wrapped_question(area.width);
        let options = self.options_required_height(area.width);
        let reserved = footer_pref
            .saturating_add(1) // progress
            .saturating_add(self.spacer_rows())
            .saturating_add(if notes_visible { notes_pref_height } else { 0 });
        // Keep the reply controls visible and at least one prompt row when both fit.
        let prompt_budget = area
            .height
            .saturating_sub(reserved)
            .saturating_sub(options.min(area.height / 2))
            .max(1)
            .min(area.height.saturating_sub(1));
        // Only charge for the paging hint once the question actually overflows.
        let paging_hint_in_footer = self.paging_hint_in_footer(
            area.width,
            question.lines.len(),
            usize::from(prompt_budget),
        );
        let extra_row = u16::from(paging_hint_in_footer);
        let footer_pref = footer_pref.saturating_add(extra_row);
        let rows = if prompt_budget > 1 {
            prompt_budget - extra_row
        } else {
            prompt_budget
        };
        let question_height = usize::from(rows).min(question.lines.len()) as u16;

        let layout = if has_options {
            self.layout_with_options(OptionsLayoutArgs {
                available_height: area.height,
                question_height,
                options_height: options,
                required_extra: reserved.saturating_add(extra_row),
                footer_pref,
                notes_visible,
            })
        } else {
            self.layout_without_options(
                area.height,
                question_height,
                notes_pref_height,
                footer_pref,
            )
        };

        let (progress_area, question_area, options_area, notes_area) =
            self.build_layout_areas(area, layout);

        LayoutSections {
            progress_area,
            question_area,
            question,
            options_area,
            options_hidden: options_area.height > 0 && options_area.height < options,
            notes_area,
            footer_lines: layout.footer_lines,
            paging_hint_in_footer,
        }
    }

    /// Normal layout for options case: allocate footer + progress first, and
    /// only allocate notes (and its label) when explicitly visible.
    fn layout_with_options(&self, args: OptionsLayoutArgs) -> LayoutPlan {
        let OptionsLayoutArgs {
            available_height,
            question_height,
            options_height,
            required_extra,
            footer_pref,
            notes_visible,
        } = args;
        let max_options_height = available_height.saturating_sub(question_height);
        let min_options_height = max_options_height.min(1);
        let mut options_height = options_height
            .min(max_options_height)
            .max(min_options_height);
        let used = question_height.saturating_add(options_height);
        let mut remaining = available_height.saturating_sub(used);

        if remaining < required_extra {
            let deficit = required_extra.saturating_sub(remaining);
            let reducible = options_height.saturating_sub(min_options_height);
            let reduce_by = deficit.min(reducible);
            options_height = options_height.saturating_sub(reduce_by);
            remaining = remaining.saturating_add(reduce_by);
        }

        let mut progress_height = 0;
        if remaining > 0 {
            progress_height = 1;
            remaining = remaining.saturating_sub(1);
        }

        if !notes_visible {
            let mut spacer_after_options = 0;
            if remaining > footer_pref {
                spacer_after_options = 1;
                remaining = remaining.saturating_sub(1);
            }
            let footer_lines = footer_pref.min(remaining);
            remaining = remaining.saturating_sub(footer_lines);
            let mut spacer_after_question = 0;
            if remaining > 0 {
                spacer_after_question = 1;
            }
            return LayoutPlan {
                question_height,
                progress_height,
                spacer_after_question,
                options_height,
                spacer_after_options,
                notes_height: 0,
                footer_lines,
            };
        }

        let footer_lines = footer_pref.min(remaining);
        remaining = remaining.saturating_sub(footer_lines);

        // The editor needs a text row between its two padding rows.
        let mut spacer_after_question = 0;
        if remaining > super::MIN_COMPOSER_HEIGHT {
            spacer_after_question = 1;
            remaining = remaining.saturating_sub(1);
        }
        let spacer_after_options = 0;
        let notes_height = remaining;

        LayoutPlan {
            question_height,
            progress_height,
            spacer_after_question,
            options_height,
            spacer_after_options,
            notes_height,
            footer_lines,
        }
    }

    /// Normal layout for no-options case: allocate space for notes, footer, and progress.
    fn layout_without_options(
        &self,
        available_height: u16,
        question_height: u16,
        notes_pref_height: u16,
        footer_pref: u16,
    ) -> LayoutPlan {
        let required = question_height;
        let mut remaining = available_height.saturating_sub(required);
        let mut notes_height = notes_pref_height.min(remaining);
        remaining = remaining.saturating_sub(notes_height);

        let footer_lines = footer_pref.min(remaining);
        remaining = remaining.saturating_sub(footer_lines);

        let mut progress_height = 0;
        if remaining > 0 {
            progress_height = 1;
            remaining = remaining.saturating_sub(1);
        }

        notes_height = notes_height.saturating_add(remaining);

        LayoutPlan {
            question_height,
            progress_height,
            spacer_after_question: 0,
            options_height: 0,
            spacer_after_options: 0,
            notes_height,
            footer_lines,
        }
    }

    /// Build the final layout areas from computed heights.
    fn build_layout_areas(
        &self,
        area: Rect,
        heights: LayoutPlan,
    ) -> (
        Rect, // progress_area
        Rect, // question_area
        Rect, // options_area
        Rect, // notes_area
    ) {
        let mut cursor_y = area.y;
        let progress_area = Rect {
            x: area.x,
            y: cursor_y,
            width: area.width,
            height: heights.progress_height,
        };
        cursor_y = cursor_y.saturating_add(heights.progress_height);
        let question_area = Rect {
            x: area.x,
            y: cursor_y,
            width: area.width,
            height: heights.question_height,
        };
        cursor_y = cursor_y.saturating_add(heights.question_height);
        cursor_y = cursor_y.saturating_add(heights.spacer_after_question);

        let options_area = Rect {
            x: area.x,
            y: cursor_y,
            width: area.width,
            height: heights.options_height,
        };
        cursor_y = cursor_y.saturating_add(heights.options_height);
        cursor_y = cursor_y.saturating_add(heights.spacer_after_options);

        let notes_area = Rect {
            x: area.x,
            y: cursor_y,
            width: area.width,
            height: heights.notes_height,
        };

        (progress_area, question_area, options_area, notes_area)
    }
}

#[derive(Clone, Copy, Debug)]
struct LayoutPlan {
    progress_height: u16,
    question_height: u16,
    spacer_after_question: u16,
    options_height: u16,
    spacer_after_options: u16,
    notes_height: u16,
    footer_lines: u16,
}

#[derive(Clone, Copy, Debug)]
struct OptionsLayoutArgs {
    available_height: u16,
    question_height: u16,
    options_height: u16,
    required_extra: u16,
    footer_pref: u16,
    notes_visible: bool,
}
