//! Refresh colors on theme changes and focus regain through the broker's sole reader. On supported
//! terminals, a mode status reply ends the preceding batch of OSC color replies.
//! The subscription belongs to the broker across internal screen transitions.
//! Focus-only terminals use any mode status reply solely as a batch boundary.

use super::FrameRequester;
use super::event_stream::EventSource;
use crate::terminal_capabilities::LivePalette;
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
    handoff: Option<ColorReportHandoff>,
}

#[derive(Clone, Copy)]
enum Phase {
    Probe,
    AwaitReset,
    Enable,
    Listening,
    Refresh,
    // Each outstanding query has its own end marker. A delayed marker must
    // not close a newer batch or release the terminal to an editor.
    FocusOnly { pending: usize, refresh: bool },
    Idle,
}

impl PaletteSource {
    pub(super) fn new(frames: FrameRequester, mode: LivePalette) -> Self {
        Self {
            events: None,
            frames,
            phase: match mode {
                LivePalette::Notifications => Phase::Probe,
                LivePalette::FocusOnly => Phase::FocusOnly {
                    pending: 0,
                    refresh: false,
                },
            },
            replies: ColorReplies::default(),
            handoff: None,
        }
    }

    pub(super) fn pause(&mut self) {
        self.events = None;
        // A screen transition can discard a reply. Query again when input resumes.
        if !matches!(self.phase, Phase::FocusOnly { pending: 0, .. }) {
            self.request_refresh();
        }
    }

    fn disable(&mut self) -> io::Result<()> {
        if matches!(self.phase, Phase::FocusOnly { .. }) {
            return Ok(());
        }
        if matches!(self.phase, Phase::Refresh | Phase::Listening) {
            send(&[DISABLE])?;
        }
        self.phase = Phase::Idle;
        Ok(())
    }

    /// A screen drain can discard a status reply. Establish an ordered boundary
    /// before replacing the query, so a late reply cannot retire its replacement.
    pub(super) fn before_input_drain(&mut self) {
        if matches!(self.phase, Phase::FocusOnly { pending: 1.., .. })
            && self.handoff.is_none()
            && let Err(err) = self.handoff(crate::terminal_probe::DEFAULT_TIMEOUT)
        {
            // Keep the marker for retry before giving another reader the terminal.
            tracing::debug!(%err, "could not drain focus color replies");
        }
    }

    /// A quiet focus-only reader has no subscription or replies to drain.
    /// Always retry a timed-out marker, even if the colors arrived meanwhile.
    pub(super) fn needs_handoff(&self) -> bool {
        self.handoff.is_some() || !matches!(self.phase, Phase::FocusOnly { pending: 0, .. })
    }

    pub(super) fn handoff(&mut self, timeout: Duration) -> io::Result<()> {
        self.disable()?;
        // Recheck ownership when the broker resumes, including after a cancelled handoff.
        if matches!(self.phase, Phase::FocusOnly { .. }) {
            self.request_refresh();
        } else {
            self.phase = Phase::Probe;
        }
        let handoff = self.handoff.get_or_insert_default();
        if !handoff.drain(timeout)? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Timed out waiting for terminal color reports. Please try again.",
            ));
        }
        self.handoff = None;
        if let Phase::FocusOnly { pending, .. } = &mut self.phase {
            *pending = 0;
        }
        Ok(())
    }

    pub(super) fn request_refresh(&mut self) {
        // On focus regain, retry a missing ownership reply before enabling
        // reporting. Focus-only refreshes never take ownership.
        self.phase = match self.phase {
            Phase::AwaitReset => Phase::Probe,
            Phase::Listening => Phase::Refresh,
            Phase::FocusOnly { pending, .. } => Phase::FocusOnly {
                pending,
                refresh: true,
            },
            phase => phase,
        };
    }

    // Coalesce refreshes while the reader holds a partial paste or queued reports.
    fn query(&mut self) {
        let (parts, next): (&[&[u8]], _) = match self.phase {
            Phase::Probe => (&[STATUS], Phase::AwaitReset),
            Phase::Enable => (&[ENABLE, DEFAULT_COLOR_QUERY, STATUS], Phase::Listening),
            Phase::Refresh => (&[DEFAULT_COLOR_QUERY, STATUS], Phase::Listening),
            Phase::FocusOnly {
                pending,
                refresh: true,
            } => (
                &[DEFAULT_COLOR_QUERY, STATUS],
                Phase::FocusOnly {
                    pending: pending.saturating_add(1),
                    refresh: false,
                },
            ),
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
                Phase::Listening | Phase::FocusOnly { pending: 1.., .. },
                TerminalEvent::Color {
                    slot,
                    color: Some(Color::Rgb { r, g, b }),
                },
            ) => {
                self.replies.record(slot, (r, g, b));
            }
            (Phase::Listening, TerminalEvent::ColorSchemeReporting(1))
            | (Phase::FocusOnly { pending: 1.., .. }, TerminalEvent::ColorSchemeReporting(_)) => {
                if let Phase::FocusOnly { pending, .. } = &mut self.phase {
                    *pending -= 1;
                }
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
