//! Cloud requires the saved history of this thread and related threads.
//! Page the disclosure before showing the standard choices if the dialog is short.

use super::BottomPaneView;
use super::CancellationEvent;
use super::ListSelectionView;
use super::SelectionViewParams;
use super::ViewPresentation;
use super::popup_consts::picker_hint_line_for_keymap;
use crate::app_event::AppEvent;
use crate::app_event::FeedbackCategory;
use crate::app_event::FeedbackConsent;
use crate::app_event_sender::AppEventSender;
use crate::key_hint;
use crate::keymap::KeymapContextSet;
use crate::keymap::ListKeymap;
use crate::render::renderable::Renderable;
use codex_protocol::ThreadId;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;
use std::cell::Cell;

pub(crate) struct CloudFeedbackConsentView {
    choices: ListSelectionView,
    width: Cell<u16>,
    offset: Cell<u16>,
    // Only a render that shows the choices after the last line can unlock them.
    next_page: Cell<Option<u16>>,
}

impl CloudFeedbackConsentView {
    pub(crate) fn new(
        category: FeedbackCategory,
        thread_id: ThreadId,
        tx: AppEventSender,
        keymap: ListKeymap,
    ) -> Self {
        let params = SelectionViewParams {
            footer_hint: Some(picker_hint_line_for_keymap(&keymap)),
            items: vec![
                super::SelectionItem {
                    name: "Share this and related threads".into(),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::OpenFeedbackNote {
                            share: None,
                            category,
                            consent: FeedbackConsent::CloudHistory(thread_id),
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                super::SelectionItem {
                    name: "Cancel".into(),
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        };
        Self {
            choices: ListSelectionView::new(params, tx, keymap),
            width: Cell::default(),
            offset: Cell::default(),
            next_page: Cell::new(Some(0)),
        }
    }
}

impl BottomPaneView for CloudFeedbackConsentView {
    fn presentation(&self) -> ViewPresentation {
        ViewPresentation::Centered
    }

    fn keymap_contexts(&self) -> KeymapContextSet {
        self.choices.keymap_contexts()
    }

    fn handle_key_event(&mut self, key: KeyEvent) {
        match (self.next_page.get(), key.code) {
            (_, KeyCode::PageUp) if self.offset.get() > 0 => {
                self.offset.set(0);
                self.next_page.set(Some(0));
            }
            (Some(next), KeyCode::PageDown | KeyCode::Down) => self.offset.set(next),
            (None, _) => self.choices.handle_key_event(key),
            _ => {}
        }
    }

    fn on_ctrl_c(&mut self) -> CancellationEvent {
        self.choices.on_ctrl_c()
    }

    fn is_complete(&self) -> bool {
        self.choices.is_complete()
    }
}

fn disclosure() -> Paragraph<'static> {
    Paragraph::new(vec![
        Line::from("Share Cloud history with OpenAI?".bold()),
        Line::from(
            "Cloud feedback includes saved history from this thread and related threads. \
             It may contain prompts, commands, and tool output. \
             OpenAI may use it for safety and model training."
                .dim(),
        ),
    ])
    .wrap(Wrap { trim: false })
}

impl Renderable for CloudFeedbackConsentView {
    fn desired_height(&self, width: u16) -> u16 {
        1 + disclosure().desired_height(super::popup_content_width(width))
            + self.choices.desired_height(width)
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        let width = super::popup_content_width(area.width);
        if self.width.replace(width) != width {
            self.offset.set(0);
        }
        let start = self.offset.get();
        self.next_page.set(Some(start));
        if width < 8 || area.height < 2 {
            Line::from("Resize to review Cloud history sharing").render(area, buf);
            return;
        }
        let text = disclosure();
        let remaining = text.desired_height(width).saturating_sub(start);
        let show_choices = area.height >= remaining + 2;
        let padding = u16::from(area.height > remaining + 2 && start == 0);
        let rows = remaining.min(area.height - 1);
        let body = Rect::new(area.x + 2, area.y + padding, width, rows);
        buf.set_style(area, crate::style::user_message_style());
        text.scroll((start, 0)).render(body, buf);
        if show_choices {
            let top = body.bottom();
            let choices = Rect::new(area.x, top, area.width, area.bottom() - top);
            self.choices.render(choices, buf);
            self.next_page.set(None);
        } else {
            self.next_page.set(Some(start + rows));
            Line::from(vec![
                key_hint::plain(KeyCode::PageDown).into(),
                " continue · ".dim(),
                key_hint::plain(KeyCode::Esc).into(),
                " cancel".dim(),
            ])
            .render(Rect::new(body.x, area.bottom() - 1, width, 1), buf);
        }
    }
}
