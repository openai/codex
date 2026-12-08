//! Render Dot room headers and typing indicators.
use crate::history_cell::HistoryCell;
use crate::render::renderable::Renderable;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Stylize;
use ratatui::text::Line;
use std::time::Duration;
use tokio::time::Instant;

pub(crate) struct Header {
    name: String,
    activity: Option<super::live::Activity>,
}

impl Header {
    pub(crate) fn new(name: &str, activity: Option<super::live::Activity>) -> Self {
        // Keep this single-line header safe for both scrollback and the owned screen.
        let name = crate::history_cell::sanitize_user_text(name.into());
        Self {
            activity,
            name: name.replace(['\n', '\t'], " "),
        }
    }
}
impl std::fmt::Debug for Header {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DotHeader")
    }
}
impl HistoryCell for Header {
    fn raw_lines(&self) -> Vec<Line<'static>> {
        vec![Line::from(self.name.clone())]
    }
    fn display_lines(&self, _width: u16) -> Vec<Line<'static>> {
        use super::live::Activity;
        let color = self.activity.map_or(Color::DarkGray, Activity::color);
        let mut spans = vec!["● ".fg(color), self.name.clone().bold()];
        if let Some(activity) = self.activity {
            spans.push(format!(" · {}", activity.label()).dim());
        }
        vec![spans.into()]
    }
}
#[derive(Debug)]
pub(crate) struct TypingIndicator {
    pub label: super::typing::Label,
    pub started_at: Instant,
    pub motion: crate::motion::MotionMode,
    pub frames: crate::tui::FrameRequester,
}

impl Renderable for TypingIndicator {
    fn desired_height(&self, _width: u16) -> u16 {
        1
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        // Start under the speaker, including on compact layouts without a clock.
        let mut line = Line::from(" ".repeat(super::irc::clock_width(area.width)));
        if let Some(emoji) = self.label.emoji {
            line.push_span(format!(" {emoji}"));
        }
        // Keep the pulse independent of whether the terminal can display the icon.
        let tick = (self.motion != crate::motion::MotionMode::Reduced).then(|| {
            // Fourteen 50 ms frames give the ripple a 700 ms loop and a short rest.
            let ms = self.started_at.elapsed().as_millis();
            self.frames
                .schedule_frame_in(Duration::from_millis(50 - (ms % 50) as u64));
            ((ms / 50) % 14) as u64
        });
        line.extend((0..3).map(|index| {
            let Some(tick) = tick else {
                return " ●".dim();
            };
            // Offset each swell by 100 ms so neighboring dots overlap.
            match (tick + 14 - index * 2) % 14 {
                1 | 6 => " •".dim(),
                2 | 5 => " •".into(),
                3 => " ●".bold(),
                4 => " ●".into(),
                _ => " ·".dim(),
            }
        }));
        if let Some(text) = &self.label.text {
            line.push_span(format!(" {text}").dim());
        }
        line.render(area, buf);
    }
}
