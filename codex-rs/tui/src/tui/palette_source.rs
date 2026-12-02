//! Refresh default colors on editor return through the broker's sole input reader.
//! On supported terminals, a mode status reply ends the preceding batch of OSC replies.

use super::FrameRequester;
use super::event_stream::EventSource;
use crate::terminal_palette::ColorReplies;
use crate::terminal_palette::DEFAULT_COLOR_QUERY;
use crate::terminal_palette::set_default_colors;
use crossterm::event::ColorReportHandoff;
use crossterm::event::Event;
use crossterm::event::TerminalEvent;
use crossterm::event::TerminalEventStream;
use crossterm::style::Color;
use std::io;
use std::io::Write;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use tokio_stream::Stream;

fn send_query() -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(DEFAULT_COLOR_QUERY)?;
    out.write_all(b"\x1b[?2031$p")?;
    out.flush()
}

pub(super) struct PaletteSource {
    events: Option<TerminalEventStream>,
    frames: FrameRequester,
    phase: Phase,
    replies: ColorReplies,
    handoff: ColorReportHandoff,
}

#[derive(Clone, Copy)]
enum Phase {
    Refresh,
    Listening,
    Idle,
}

impl PaletteSource {
    pub(super) fn new(frames: FrameRequester) -> Self {
        Self {
            events: None,
            frames,
            phase: Phase::Refresh,
            replies: ColorReplies::default(),
            handoff: ColorReportHandoff::default(),
        }
    }

    pub(super) fn pause(&mut self) {
        self.events = None;
        // A screen transition can discard a reply. Query again when input resumes.
        self.phase = match self.phase {
            Phase::Listening => Phase::Refresh,
            phase => phase,
        };
    }

    pub(super) fn handoff(&mut self, timeout: Duration) -> io::Result<()> {
        self.phase = Phase::Idle;
        // Even a paused reader may have a reply in flight from the previous screen.
        if !self.handoff.drain(timeout)? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Timed out waiting for terminal color reports. Please try again.",
            ));
        }
        self.phase = Phase::Refresh;
        Ok(())
    }

    // Wait until the input reader has finished any partial paste or queued reports.
    fn query(&mut self) {
        if matches!(self.phase, Phase::Refresh)
            && self
                .events
                .get_or_insert_with(TerminalEventStream::default)
                .prepare_color_query()
        {
            self.replies = ColorReplies::default();
            self.phase = Phase::Listening;
            if let Err(err) = send_query() {
                tracing::debug!(%err, "failed to query terminal colors");
                self.phase = Phase::Idle;
            }
        }
    }

    fn report(&mut self, event: TerminalEvent) {
        match (self.phase, event) {
            (
                Phase::Listening,
                TerminalEvent::Color {
                    slot,
                    color: Some(Color::Rgb { r, g, b }),
                },
            ) => {
                self.replies.record(slot, (r, g, b));
            }
            (Phase::Listening, TerminalEvent::ColorSchemeReporting(status)) => {
                self.phase = Phase::Idle;
                if status == 2
                    && let Some(colors) = std::mem::take(&mut self.replies).colors()
                    && set_default_colors(Some(colors))
                {
                    self.frames.schedule_frame();
                }
            }
            _ => {}
        }
    }
}

impl EventSource for PaletteSource {
    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Event>>> {
        for _ in 0..32 {
            self.query();
            let events = self.events.get_or_insert_with(TerminalEventStream::default);
            match std::task::ready!(Pin::new(events).poll_next(cx)) {
                Some(Ok(TerminalEvent::Input(event))) => return Poll::Ready(Some(Ok(event))),
                Some(Ok(report)) => self.report(report),
                Some(Err(err)) => return Poll::Ready(Some(Err(err))),
                None => return Poll::Ready(None),
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}
