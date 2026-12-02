//! Refresh colors on theme changes and focus regain through the broker's sole reader. On supported
//! terminals, a mode status reply ends the preceding batch of OSC color replies.
//! The subscription belongs to the broker across internal screen transitions.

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

const STATUS: &[u8] = b"\x1b[?2031$p";
const ENABLE: &[u8] = b"\x1b[?2031h";
const DISABLE: &[u8] = b"\x1b[?2031l";

fn send(parts: &[&[u8]]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    for bytes in parts {
        out.write_all(bytes)?;
    }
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
    Probe,
    AwaitReset,
    Enable,
    Listening,
    Refresh,
    Idle,
}

impl PaletteSource {
    pub(super) fn new(frames: FrameRequester) -> Self {
        Self {
            events: None,
            frames,
            phase: Phase::Probe,
            replies: ColorReplies::default(),
            handoff: ColorReportHandoff::default(),
        }
    }

    pub(super) fn pause(&mut self) {
        self.events = None;
        // A screen transition can discard a reply. Query again when input resumes.
        self.request_refresh();
    }

    fn disable(&mut self) -> io::Result<()> {
        if matches!(self.phase, Phase::Refresh | Phase::Listening) {
            send(&[DISABLE])?;
        }
        self.phase = Phase::Idle;
        Ok(())
    }

    pub(super) fn handoff(&mut self, timeout: Duration) -> io::Result<()> {
        self.disable()?;
        // Recheck ownership when the broker resumes, including after a cancelled handoff.
        self.phase = Phase::Probe;
        if !self.handoff.drain(timeout)? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Timed out waiting for terminal color reports. Please try again.",
            ));
        }
        Ok(())
    }

    pub(super) fn request_refresh(&mut self) {
        // On focus regain, retry a missing ownership reply before enabling
        // reporting. Only an owned subscription can query colors directly.
        self.phase = match self.phase {
            Phase::AwaitReset => Phase::Probe,
            Phase::Listening => Phase::Refresh,
            phase => phase,
        };
    }

    // Coalesce refreshes while the reader holds a partial paste or queued reports.
    fn query(&mut self) {
        let (parts, next): (&[&[u8]], _) = match self.phase {
            Phase::Probe => (&[STATUS], Phase::AwaitReset),
            Phase::Enable => (&[ENABLE, DEFAULT_COLOR_QUERY, STATUS], Phase::Listening),
            Phase::Refresh => (&[DEFAULT_COLOR_QUERY, STATUS], Phase::Listening),
            _ => return,
        };
        let stream = self.events.get_or_insert_with(TerminalEventStream::default);
        // A late probe reply must count against its own request, even across a pause.
        if stream.prepare_color_query() {
            self.replies = ColorReplies::default();
            self.phase = next;
            if let Err(err) = send(parts) {
                tracing::debug!(%err, "failed to query terminal colors");
                let _ = self.disable();
            }
        }
    }

    fn report(&mut self, event: TerminalEvent) {
        match (self.phase, event) {
            // An earlier batch can still report "set" after we disabled reporting.
            (Phase::AwaitReset, TerminalEvent::ColorSchemeReporting(2)) => {
                self.phase = Phase::Enable;
            }
            (Phase::Listening, TerminalEvent::ColorSchemeChanged) => self.request_refresh(),
            (
                Phase::Listening,
                TerminalEvent::Color {
                    slot,
                    color: Some(Color::Rgb { r, g, b }),
                },
            ) => {
                self.replies.record(slot, (r, g, b));
            }
            (Phase::Listening, TerminalEvent::ColorSchemeReporting(1)) => {
                if let Some(colors) = std::mem::take(&mut self.replies).colors()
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

impl Drop for PaletteSource {
    fn drop(&mut self) {
        let _ = self.disable();
    }
}
