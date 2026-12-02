//! Captures single keys, literal chords, and leader suffixes inside `/keymap`.
//!
//! Content is measured at the inset width, including wrapped action identifiers.
//! Raw key capture remains independent of list navigation bindings.

use super::key_event_to_config_key_spec;
use crate::app_event::AppEvent;
use crate::app_event::KeymapCaptureMode;
use crate::app_event::KeymapEditIntent;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::CancellationEvent;
use crate::bottom_pane::menu_surface_padding_height;
use crate::bottom_pane::popup_content_width;
use crate::bottom_pane::render_menu_surface;
use crate::render::renderable::Renderable;
use crate::style::accent_color;
use crate::wrapping::word_wrap_lines;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;

/// Bottom-pane view that captures one key or a two-stroke `/keymap` chord.
///
/// The view is deliberately transient: it renders instructions, captures the
/// requested number of strokes, and emits their canonical config representation
/// to the app layer. It does not mutate config itself, because mutation needs
/// the latest runtime keymap to detect conflicts and stale selections.
pub(crate) struct KeymapCaptureView {
    context: String,
    action: String,
    intent: KeymapEditIntent,
    capture_mode: KeymapCaptureMode,
    first_stroke: Option<String>,
    label: String,
    current_binding: String,
    app_event_tx: AppEventSender,
    complete: bool,
    error_message: Option<String>,
}

impl KeymapCaptureView {
    pub(super) fn new(
        context: String,
        action: String,
        intent: KeymapEditIntent,
        capture_mode: KeymapCaptureMode,
        label: String,
        current_binding: String,
        app_event_tx: AppEventSender,
    ) -> Self {
        Self {
            context,
            action,
            intent,
            capture_mode,
            first_stroke: None,
            label,
            current_binding,
            app_event_tx,
            complete: false,
            error_message: None,
        }
    }

    fn lines(&self, width: u16) -> Vec<Line<'static>> {
        let wrap_width = usize::from(width.max(1));
        let header = vec![
            Line::from("Remap Shortcut".bold()),
            Line::from(vec![
                "Action: ".dim(),
                self.label.clone().into(),
                "  ".into(),
                format!("{}.{}", self.context, self.action).dim(),
            ]),
            Line::from(vec![
                "Current: ".dim(),
                self.current_binding.clone().fg(accent_color()),
            ]),
        ];
        let mut lines = word_wrap_lines(&header, wrap_width);

        let instructions = match (self.capture_mode, self.first_stroke.as_deref()) {
            (KeymapCaptureMode::SingleKey, _) => "Press the new key now. Esc cancels.".to_string(),
            (KeymapCaptureMode::Chord, None) => {
                "Press the first key, then the second. Esc cancels.".to_string()
            }
            (KeymapCaptureMode::Chord, Some(first)) => {
                format!("First key: {first}. Press the second key. Esc cancels.")
            }
            (KeymapCaptureMode::LeaderChord, _) => {
                "Press the key that follows the configured leader. Esc cancels.".to_string()
            }
        };
        lines.extend(
            textwrap::wrap(&instructions, wrap_width)
                .into_iter()
                .map(|line| Line::from(line.into_owned().dim())),
        );

        if let Some(error) = &self.error_message {
            lines.push(Line::from(""));
            let options = textwrap::Options::new(wrap_width)
                .initial_indent("Error: ")
                .subsequent_indent("       ");
            lines.extend(
                textwrap::wrap(error, options)
                    .into_iter()
                    .map(|line| Line::from(line.into_owned().red())),
            );
        }

        lines
    }
}

impl Renderable for KeymapCaptureView {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        let content_area = render_menu_surface(area, buf);
        Paragraph::new(self.lines(content_area.width)).render(content_area, buf);
    }

    fn desired_height(&self, width: u16) -> u16 {
        (self.lines(popup_content_width(width)).len() as u16)
            .saturating_add(menu_surface_padding_height())
    }
}

impl BottomPaneView for KeymapCaptureView {
    fn keymap_contexts(&self) -> crate::keymap::KeymapContextSet {
        crate::keymap::KeymapContextSet::raw_key_capture()
    }

    fn accepts_input_when_disconnected(&self) -> bool {
        true
    }

    fn handle_key_event(&mut self, key_event: KeyEvent) {
        if key_event.kind == KeyEventKind::Release
            || (self.capture_mode == KeymapCaptureMode::Chord
                && key_event.kind != KeyEventKind::Press)
        {
            return;
        }

        if crate::key_hint::plain(KeyCode::Esc).is_press(key_event) {
            self.complete = true;
            return;
        }

        // Serializing the active character loses Kitty's physical-key metadata.
        // Lists reserve physical Ctrl+C before matching configured shortcuts.
        if self.context == "list"
            && crate::key_hint::base_layout_shortcut(key_event)
                .is_some_and(|fallback| fallback.code == KeyCode::Char('c'))
        {
            self.error_message = Some(
                "Your terminal reports this as Ctrl+C, which exits list pickers. Choose another key."
                    .to_string(),
            );
            return;
        }

        match key_event_to_config_key_spec(key_event) {
            Ok(key) => {
                self.error_message = None;
                let key = match self.capture_mode {
                    KeymapCaptureMode::SingleKey => key,
                    KeymapCaptureMode::LeaderChord => format!("leader {key}"),
                    KeymapCaptureMode::Chord => {
                        let Some(first_stroke) = self.first_stroke.take() else {
                            self.first_stroke = Some(key);
                            return;
                        };
                        format!("{first_stroke} {key}")
                    }
                };
                self.app_event_tx.send(AppEvent::KeymapCaptured {
                    context: self.context.clone(),
                    action: self.action.clone(),
                    key,
                    intent: self.intent.clone(),
                });
                self.complete = true;
            }
            Err(error) => {
                self.error_message = Some(error);
            }
        }
    }

    fn is_complete(&self) -> bool {
        self.complete
    }

    fn on_ctrl_c(&mut self) -> CancellationEvent {
        self.complete = true;
        CancellationEvent::Handled
    }

    fn prefer_esc_to_handle_key_event(&self) -> bool {
        true
    }
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
