//! Event stream plumbing for the TUI.
//!
//! - [`EventBroker`] holds the shared crossterm stream so multiple callers reuse the same
//!   input source and can drop/recreate it on pause/resume without rebuilding consumers.
//! - [`TuiEventStream`] wraps a draw event subscription plus the shared [`EventBroker`] and maps crossterm
//!   events into [`TuiEvent`]. The broker also owns the tmux size monitor; its samples
//!   wake the draw subscription and become resize events before rendering.
//! - [`EventSource`] abstracts the underlying event producer; the real implementation is
//!   [`CrosstermEventSource`] and tests can swap in [`FakeEventSource`].
//!
//! The motivation for dropping/recreating the crossterm event stream is to enable the TUI to fully relinquish stdin.
//! If the stream is not dropped, it will continue to read from stdin even if it is not actively being polled
//! (due to how crossterm's EventStream is implemented), potentially stealing input from other processes reading stdin,
//! like terminal text editors. This race can cause missed input or capturing terminal query responses (for example, OSC palette/size queries)
//! that the other process expects to read. Stopping polling, instead of dropping the stream, is only sufficient when the
//! pause happens before the stream enters a pending state; otherwise the crossterm reader thread may keep reading
//! from stdin, so the safer approach is to drop and recreate the event stream when we need to hand off the terminal.
//!
//! See https://ratatui.rs/recipes/apps/spawn-vim/ and https://www.reddit.com/r/rust/comments/1f3o33u/myterious_crossterm_input_after_running_vim for more details.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;

use crossterm::event::Event;
use crossterm::event::MouseEventKind;
use tokio::sync::broadcast;
use tokio::sync::watch;
use tokio_stream::Stream;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::WatchStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use super::TuiEvent;
#[cfg(unix)]
use super::palette_source::PaletteSource;
use super::size_monitor::SizeMonitor;
#[cfg(unix)]
use crate::terminal_capabilities::LivePalette;

/// Result type produced by an event source.
pub type EventResult = std::io::Result<Event>;

/// Abstraction over a source of terminal events. Allows swapping in a fake for tests.
/// Value in production is [`CrosstermEventSource`].
pub trait EventSource: Send + 'static {
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<EventResult>>;
}

/// Shared crossterm input state for all [`TuiEventStream`] instances. A single crossterm EventStream
/// is reused so all streams still see the same input source.
///
/// This intermediate layer enables dropping/recreating the underlying EventStream (pause/resume) without rebuilding consumers.
pub struct EventBroker<S: EventSource = CrosstermEventSource> {
    state: Mutex<BrokerInput<S>>,
    resume_events_tx: watch::Sender<()>,
    #[cfg(unix)]
    suspend_handoff_timed_out: AtomicBool,
    pub(super) size_monitor: Option<SizeMonitor>,
}

struct BrokerInput<S: EventSource> {
    source: EventBrokerState<S>,
    #[cfg(unix)]
    palette: Option<PaletteSource>,
    // The first non-drag report (or end of input) belongs to the next poll, even
    // if a different stream takes over the shared terminal.
    lookahead: Lookahead,
    // Replay deferred input in order. Only focus changes survive a handoff.
    pending_input: VecDeque<TerminalInput<Event>>,
    drain_failed: bool,
}

/// Buffered accept keys may complete a mention but must never reach submission.
#[derive(Debug)]
pub(crate) enum TerminalInput<E = TuiEvent> {
    Event(E),
    SelectMention,
}

type Lookahead = Poll<Option<EventResult>>;

impl<S: EventSource> BrokerInput<S> {
    fn discard_lookahead(&mut self) {
        self.pending_input.retain(|e| {
            matches!(
                e,
                TerminalInput::Event(Event::FocusGained | Event::FocusLost)
            )
        });
        if let Poll::Ready(Some(Ok(event @ (Event::FocusGained | Event::FocusLost)))) =
            std::mem::replace(&mut self.lookahead, Poll::Pending)
        {
            self.pending_input.push_back(TerminalInput::Event(event));
        }
    }
}

impl<S: EventSource + Default + Unpin> BrokerInput<S> {
    fn active(&mut self) -> Option<(&mut (dyn EventSource + Unpin), &mut Lookahead)> {
        #[cfg(unix)]
        if !matches!(self.source, EventBrokerState::Paused)
            && let Some(palette) = &mut self.palette
        {
            return Some((palette, &mut self.lookahead));
        }
        Some((self.source.active_event_source_mut()?, &mut self.lookahead))
    }
}

/// Tracks state of underlying [`EventSource`].
enum EventBrokerState<S: EventSource> {
    Paused,     // Underlying event source (i.e., crossterm EventStream) dropped
    Start,      // A new event source will be created on next poll
    Running(S), // Event source is currently running
}

impl<S: EventSource + Default> EventBrokerState<S> {
    /// Return the running event source, starting it if needed; None when paused.
    fn active_event_source_mut(&mut self) -> Option<&mut S> {
        match self {
            EventBrokerState::Paused => None,
            EventBrokerState::Start => {
                *self = EventBrokerState::Running(S::default());
                match self {
                    EventBrokerState::Running(events) => Some(events),
                    EventBrokerState::Paused | EventBrokerState::Start => unreachable!(),
                }
            }
            EventBrokerState::Running(events) => Some(events),
        }
    }
}

impl<S: EventSource + Default> EventBroker<S> {
    pub fn new() -> Self {
        let (resume_events_tx, _resume_events_rx) = watch::channel(());
        Self {
            state: Mutex::new(BrokerInput {
                source: EventBrokerState::Start,
                #[cfg(unix)]
                palette: None,
                pending_input: VecDeque::new(),
                lookahead: Poll::Pending,
                drain_failed: false,
            }),
            resume_events_tx,
            #[cfg(unix)]
            suspend_handoff_timed_out: AtomicBool::new(false),
            size_monitor: None,
        }
    }

    /// Drop the underlying event source
    pub fn pause_events(&self) {
        self.pause().discard_lookahead();
    }

    pub(super) fn pause_for_input_drain(&self) {
        let mut state = self.pause();
        state.discard_lookahead();
        #[cfg(unix)]
        if let Some(palette) = &mut state.palette {
            palette.before_input_drain();
        }
    }

    fn pause(&self) -> std::sync::MutexGuard<'_, BrokerInput<S>> {
        if let Some(monitor) = &self.size_monitor {
            monitor.set_active(/*active*/ false);
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.source = EventBrokerState::Paused;
        #[cfg(unix)]
        if let Some(palette) = &mut state.palette {
            palette.pause();
        }
        state
    }

    pub(super) fn pause_for_handoff(
        &self,
        #[cfg(windows)] handoff: super::TerminalHandoff,
    ) -> std::io::Result<()> {
        let mut state = self.pause();
        #[cfg(windows)]
        super::windows_console::prepare_input_handoff(handoff)?;
        #[cfg(unix)]
        if let Some(palette) = &mut state.palette {
            if palette.needs_handoff() {
                palette.handoff(crate::terminal_probe::DEFAULT_TIMEOUT)?;
                // Keys decoded while waiting belong to the old screen. On timeout
                // the caller resumes with those keys still available.
                crossterm::event::discard_buffered_input()?;
            } else {
                palette.request_refresh();
            }
        }
        state.discard_lookahead();
        Ok(())
    }

    /// Called with the event source paused. A terminal error must not expose stale keys.
    pub(super) fn drain_transition_input(&self) -> std::io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut focus = VecDeque::new();
        let result = super::input_boundary::drain_pending_input(Some(&mut focus));
        state
            .pending_input
            .extend(focus.into_iter().map(TerminalInput::Event));
        state.drain_failed = result
            .as_ref()
            .is_err_and(|err| err.kind() != std::io::ErrorKind::TimedOut);
        result
    }

    /// Create a new instance of the underlying event source
    pub fn resume_events(&self) {
        if let Some(monitor) = &self.size_monitor {
            monitor.set_active(/*active*/ true);
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.source = EventBrokerState::Start;
        let _ = self.resume_events_tx.send(());
    }

    /// Subscribe to a notification that fires whenever [`Self::resume_events`] is called.
    ///
    /// This is used to wake `poll_crossterm_event` when it is paused and waiting for the
    /// underlying crossterm stream to be recreated.
    pub fn resume_events_rx(&self) -> watch::Receiver<()> {
        self.resume_events_tx.subscribe()
    }
}

#[cfg(windows)]
impl EventBroker {
    /// Dropping the source would lose keys held by the TUI decoder or in lookahead.
    pub(super) fn has_pending_windows_input(&self) -> bool {
        let input = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        input.lookahead.is_ready()
            || !input.pending_input.is_empty()
            || matches!(&input.source, EventBrokerState::Running(source) if source.events.has_buffered_input())
    }
}

#[cfg(unix)]
impl EventBroker {
    pub(crate) const SUSPEND_TIMEOUT_MESSAGE: &'static str =
        "Press Ctrl+Z to retry. Timed out waiting for terminal color reports.";

    pub(crate) fn take_suspend_timeout_message(&self) -> Option<&'static str> {
        self.suspend_handoff_timed_out
            .swap(false, Ordering::Relaxed)
            .then_some(Self::SUSPEND_TIMEOUT_MESSAGE)
    }

    pub(super) fn wait_for_exit_reports(&self, mouse_was_active: bool) -> std::io::Result<()> {
        let palette = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .palette
            .take();
        match palette {
            // Reuse the numbered marker after an earlier handoff timed out.
            Some(mut palette) => palette.handoff(std::time::Duration::from_secs(/*secs*/ 2)),
            None => crate::terminal_probe::wait_for_exit_reports(mouse_was_active),
        }
    }

    pub(super) fn enable_palette_source(&self, frames: super::FrameRequester, mode: LivePalette) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.palette.is_none() {
            if matches!(state.source, EventBrokerState::Running(_)) {
                state.source = EventBrokerState::Start;
            }
            state.palette = Some(PaletteSource::new(frames, mode));
        }
    }
}

/// Real crossterm-backed event source.
pub struct CrosstermEventSource {
    #[cfg(not(windows))]
    events: crossterm::event::EventStream,
    #[cfg(windows)]
    events: super::windows_key_sequence::WindowsKeySequence<crossterm::event::EventStream>,
}

impl Default for CrosstermEventSource {
    fn default() -> Self {
        let events = crossterm::event::EventStream::new();
        Self {
            #[cfg(not(windows))]
            events,
            #[cfg(windows)]
            events: super::windows_key_sequence::WindowsKeySequence::new(events),
        }
    }
}

impl EventSource for CrosstermEventSource {
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<EventResult>> {
        // Other console clients can change the input mode. Keep the console
        // aligned with the mode negotiated for this reader.
        #[cfg(windows)]
        let _ = super::windows_console::ensure_input_mode();

        let result = Pin::new(&mut self.get_mut().events).poll_next(cx);

        // EventStream starts its blocking reader before returning Pending, so reassert the mode
        // after that transition as well.
        #[cfg(windows)]
        if result.is_pending() {
            let _ = super::windows_console::ensure_input_mode();
        }

        result
    }
}

// Bound the amount of input consumed before the event loop can service a draw or backend event.
const MAX_DRAG_REPORTS_PER_POLL: usize = 64;

// A pane can report wheel input independently of capture. Keep scrolling, but
// discard queued button events that could resume a cancelled pointer gesture.
fn should_forward_mouse(kind: MouseEventKind, capture_disabled: bool) -> bool {
    !capture_disabled || matches!(kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
}

fn is_left_drag(event: &Event) -> bool {
    matches!(event, Event::Mouse(mouse) if mouse.kind == crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left))
}

/// TuiEventStream is a struct for reading TUI events (draws and user input).
/// Each instance has its own draw subscription (the draw channel is broadcast, so
/// multiple receivers are fine), while crossterm input is funneled through a
/// single shared [`EventBroker`] because crossterm uses a global stdin reader and
/// does not support fan-out. Multiple TuiEventStream instances can exist during the app lifetime
/// (for nested or sequential screens), but only one should be polled at a time,
/// otherwise one instance can consume ("steal") input events and the other will miss them.
pub struct TuiEventStream<S: EventSource + Default + Unpin = CrosstermEventSource> {
    broker: Arc<EventBroker<S>>,
    draw_stream: BroadcastStream<()>,
    resume_stream: WatchStream<()>,
    terminal_focused: Arc<AtomicBool>,
    poll_draw_first: bool,
    pub(crate) dialog_status: crate::terminal_program_status::DialogStatus,
    pub(crate) coalesce_divider_drags: bool,
    #[cfg(unix)]
    suspend_context: crate::tui::job_control::SuspendContext,
    #[cfg(unix)]
    alt_screen_active: Arc<AtomicBool>,
}

impl<S: EventSource + Default + Unpin> TuiEventStream<S> {
    pub fn new(
        broker: Arc<EventBroker<S>>,
        draw_rx: broadcast::Receiver<()>,
        terminal_focused: Arc<AtomicBool>,
        #[cfg(unix)] suspend_context: crate::tui::job_control::SuspendContext,
        #[cfg(unix)] alt_screen_active: Arc<AtomicBool>,
    ) -> Self {
        let resume_stream = WatchStream::from_changes(broker.resume_events_rx());
        Self {
            broker,
            draw_stream: BroadcastStream::new(draw_rx),
            resume_stream,
            terminal_focused,
            poll_draw_first: false,
            dialog_status: Default::default(),
            coalesce_divider_drags: false,
            #[cfg(unix)]
            suspend_context,
            #[cfg(unix)]
            alt_screen_active,
        }
    }

    /// Consume only a key that successfully withdraws the submission. Keep
    /// other events for the normal input loop, even if this future is dropped.
    pub(crate) async fn wait_for_cancel(
        &mut self,
        cancel: impl Fn(crossterm::event::KeyEvent) -> bool,
        sends: impl Fn(crossterm::event::KeyEvent) -> bool,
    ) {
        self.wait_for_cancel_key(|key, _| cancel(key), sends).await;
    }

    /// Never let Escape overtake an earlier Enter or paste and replay it into the old editor.
    pub(crate) async fn wait_for_selection_escape(&mut self) {
        use crossterm::event::KeyCode;
        use crossterm::event::KeyEventKind;

        self.wait_for_cancel_key(
            |key, pending| {
                key.kind == KeyEventKind::Press
                    && crate::key_hint::plain(KeyCode::Esc).is_press(key)
                    && pending.iter().all(|input| match input {
                        TerminalInput::Event(Event::Key(key)) => key.kind == KeyEventKind::Release,
                        TerminalInput::Event(Event::Mouse(mouse)) => {
                            mouse.kind == MouseEventKind::Moved
                        }
                        TerminalInput::Event(
                            Event::FocusGained
                            | Event::FocusLost
                            | Event::Resize(..)
                            | Event::CellSize(..),
                        ) => true,
                        TerminalInput::Event(Event::Paste(_)) | TerminalInput::SelectMention => {
                            false
                        }
                    })
            },
            |_| false,
        )
        .await;
    }

    async fn wait_for_cancel_key(
        &mut self,
        cancel: impl Fn(crossterm::event::KeyEvent, &VecDeque<TerminalInput<Event>>) -> bool,
        sends: impl Fn(crossterm::event::KeyEvent) -> bool,
    ) {
        std::future::poll_fn(|cx| {
            let mut state = self
                .broker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Limit work per poll, never how far away the interrupt key may be.
            for _ in 0..128 {
                if state.drain_failed {
                    return Poll::Pending;
                }
                let Some((events, next)) = state.active() else {
                    return Poll::Pending;
                };
                if next.is_pending() {
                    *next = Pin::new(events).poll_next(cx);
                }
                if !matches!(next, Poll::Ready(Some(Ok(_)))) {
                    return Poll::Pending;
                }
                if let Poll::Ready(Some(Ok(event))) = std::mem::replace(next, Poll::Pending) {
                    if matches!(event, Event::Key(key) if cancel(key, &state.pending_input)) {
                        // A previous Enter must not submit the restored draft.
                        state.pending_input.retain_mut(|e| {
                            let TerminalInput::Event(Event::Key(key)) = e else {
                                return true;
                            };
                            if !sends(*key) {
                                return true;
                            }
                            if key.modifiers.is_empty()
                                && matches!(
                                    key.code,
                                    crossterm::event::KeyCode::Enter
                                        | crossterm::event::KeyCode::Tab
                                )
                            {
                                *e = TerminalInput::SelectMention;
                                return true;
                            }
                            false
                        });
                        return Poll::Ready(());
                    }
                    // Collapse repeated motion and resize reports without losing keystrokes.
                    let redundant = match (state.pending_input.back(), &event) {
                        (Some(TerminalInput::Event(Event::Resize(..))), Event::Resize(..)) => true,
                        (Some(TerminalInput::Event(Event::Mouse(prev))), Event::Mouse(next)) => {
                            prev.kind == next.kind
                                && prev.modifiers == next.modifiers
                                && next.kind == crossterm::event::MouseEventKind::Moved
                        }
                        _ => false,
                    };
                    if redundant {
                        state.pending_input.pop_back();
                    }
                    state.pending_input.push_back(TerminalInput::Event(event));
                }
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await
    }

    /// Poll the shared crossterm stream for the next mapped `TuiEvent`.
    ///
    /// This skips events we don't use and keeps polling until it yields
    /// a mapped event, hits `Pending`, or sees EOF/error. When the broker is paused, it drops
    /// the underlying stream and returns `Pending` to fully release stdin.
    fn poll_crossterm_event(&mut self, cx: &mut Context<'_>) -> Poll<Option<TerminalInput>> {
        // Some crossterm events map to None (e.g. mouse); loop so we keep polling
        // until we return a mapped event, hit Pending, or see EOF/error.
        loop {
            let poll_result = {
                let mut state = self
                    .broker
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !matches!(state.source, EventBrokerState::Paused) {
                    if state.drain_failed {
                        return Poll::Ready(None);
                    }
                    if let Some(event) = state.pending_input.pop_front() {
                        drop(state);
                        let TerminalInput::Event(event) = event else {
                            return Poll::Ready(Some(TerminalInput::SelectMention));
                        };
                        if let Some(event) = self.map_crossterm_event(event) {
                            return Poll::Ready(Some(TerminalInput::Event(event)));
                        }
                        continue;
                    }
                }
                let (events, lookahead) = match state.active() {
                    Some(events) => events,
                    None => {
                        drop(state);
                        // Poll resume_stream so resume_events wakes a stream paused here
                        match Pin::new(&mut self.resume_stream).poll_next(cx) {
                            Poll::Ready(Some(())) => continue,
                            Poll::Ready(None) => return Poll::Ready(None),
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                };
                let next = match std::mem::replace(lookahead, Poll::Pending) {
                    Poll::Ready(next) => Poll::Ready(next),
                    Poll::Pending => Pin::new(&mut *events).poll_next(cx),
                };
                match next {
                    Poll::Ready(Some(Ok(mut event))) => {
                        if self.coalesce_divider_drags && is_left_drag(&event) {
                            // Only a captured divider uses absolute positions. Selection and
                            // scrolling need their full path. Bound work per poll for fairness.
                            for _ in 1..MAX_DRAG_REPORTS_PER_POLL {
                                match Pin::new(&mut *events).poll_next(cx) {
                                    Poll::Ready(Some(Ok(next))) if is_left_drag(&next) => {
                                        event = next
                                    }
                                    boundary => {
                                        *lookahead = boundary;
                                        break;
                                    }
                                }
                            }
                        }
                        Some(event)
                    }
                    Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                        state.source = EventBrokerState::Start;
                        return Poll::Ready(None);
                    }
                    Poll::Pending => {
                        drop(state);
                        // Poll resume_stream so resume_events can wake us even while waiting on stdin
                        match Pin::new(&mut self.resume_stream).poll_next(cx) {
                            Poll::Ready(Some(())) => continue,
                            Poll::Ready(None) => return Poll::Ready(None),
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                }
            };

            if let Some(mapped) = poll_result.and_then(|event| self.map_crossterm_event(event)) {
                return Poll::Ready(Some(TerminalInput::Event(mapped)));
            }
        }
    }

    /// Await a frame without consuming input during a pending terminal handoff.
    pub(crate) async fn next_event(&mut self, draw_only: bool) -> Option<TerminalInput> {
        if draw_only {
            std::future::poll_fn(|cx| self.poll_draw_event(cx))
                .await
                .map(TerminalInput::Event)
        } else {
            std::future::poll_fn(|cx| self.poll_input(cx)).await
        }
    }

    /// Poll the draw broadcast stream for the next draw event. Draw events are used to trigger a redraw of the TUI.
    pub fn poll_draw_event(&mut self, cx: &mut Context<'_>) -> Poll<Option<TuiEvent>> {
        match Pin::new(&mut self.draw_stream).poll_next(cx) {
            Poll::Ready(Some(Ok(())))
            | Poll::Ready(Some(Err(BroadcastStreamRecvError::Lagged(_)))) => {
                let event = self
                    .broker
                    .size_monitor
                    .as_ref()
                    .and_then(SizeMonitor::take_resize)
                    .map_or(TuiEvent::Draw, TuiEvent::Resize);
                Poll::Ready(Some(event))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    /// Map a crossterm event to a [`TuiEvent`], preserving mouse coordinates and modifiers.
    fn map_crossterm_event(&mut self, event: Event) -> Option<TuiEvent> {
        match event {
            Event::Key(key_event) => {
                #[cfg(unix)]
                if crate::tui::job_control::SUSPEND_KEY.is_press(key_event) {
                    let handoff = self.broker.pause_for_handoff();
                    self.broker.suspend_handoff_timed_out.store(
                        handoff
                            .as_ref()
                            .is_err_and(|err| err.kind() == std::io::ErrorKind::TimedOut),
                        Ordering::Relaxed,
                    );
                    let suspend_result = handoff.and_then(|()| {
                        self.suspend_context
                            .suspend(&self.alt_screen_active, &mut self.dialog_status)
                    });
                    self.broker.resume_events();
                    if let Err(err) = suspend_result {
                        tracing::warn!(
                            event = "tui_suspend_failed",
                            error = %err,
                            "failed to suspend TUI process"
                        );
                    }
                    return Some(TuiEvent::Resume);
                }
                Some(TuiEvent::Key(key_event))
            }
            Event::Resize(width, height) => {
                let size = ratatui::layout::Size { width, height };
                if let Some(monitor) = &self.broker.size_monitor {
                    monitor.observe(size);
                }
                Some(TuiEvent::Resize(size))
            }
            Event::CellSize(_, _) => None,
            Event::Paste(pasted) => Some(TuiEvent::Paste(pasted)),
            Event::FocusGained => {
                #[cfg(unix)]
                if !self.terminal_focused.load(Ordering::Relaxed)
                    && let Some(palette) = &mut self
                        .broker
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .palette
                {
                    palette.request_refresh();
                }
                self.terminal_focused.store(true, Ordering::Relaxed);
                Some(TuiEvent::FocusGained)
            }
            Event::FocusLost => {
                self.terminal_focused.store(false, Ordering::Relaxed);
                Some(TuiEvent::FocusLost)
            }
            Event::Mouse(mouse) => {
                should_forward_mouse(mouse.kind, super::mouse_capture_disabled())
                    .then_some(TuiEvent::Mouse(mouse))
            }
        }
    }

    fn poll_input(&mut self, cx: &mut Context<'_>) -> Poll<Option<TerminalInput>> {
        // approximate fairness + no starvation via round-robin.
        let draw_first = self.poll_draw_first;
        self.poll_draw_first = !self.poll_draw_first;

        if draw_first {
            if let Poll::Ready(event) = self.poll_draw_event(cx) {
                return Poll::Ready(event.map(TerminalInput::Event));
            }
            if let Poll::Ready(event) = self.poll_crossterm_event(cx) {
                return Poll::Ready(event);
            }
        } else {
            if let Poll::Ready(event) = self.poll_crossterm_event(cx) {
                return Poll::Ready(event);
            }
            if let Poll::Ready(event) = self.poll_draw_event(cx) {
                return Poll::Ready(event.map(TerminalInput::Event));
            }
        }

        Poll::Pending
    }
}

impl<S: EventSource + Default + Unpin> Unpin for TuiEventStream<S> {}

impl<S: EventSource + Default + Unpin> Stream for TuiEventStream<S> {
    type Item = TuiEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.poll_input(cx).map(|input| {
            input.map(|input| match input {
                TerminalInput::Event(event) => event,
                // Nested views cannot complete a composer mention.
                TerminalInput::SelectMention => TuiEvent::Draw,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::Event;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use crossterm::event::MouseEvent;
    use pretty_assertions::assert_eq;
    use std::task::Context;
    use std::task::Poll;
    use std::time::Duration;
    use tokio::sync::broadcast;
    use tokio::sync::mpsc;
    use tokio::time::timeout;
    use tokio_stream::StreamExt;

    /// Simple fake event source for tests; feed events via the handle.
    struct FakeEventSource {
        rx: mpsc::UnboundedReceiver<EventResult>,
        tx: mpsc::UnboundedSender<EventResult>,
    }

    struct FakeEventSourceHandle {
        broker: Arc<EventBroker<FakeEventSource>>,
    }

    impl FakeEventSource {
        fn new() -> Self {
            let (tx, rx) = mpsc::unbounded_channel();
            Self { rx, tx }
        }
    }

    impl Default for FakeEventSource {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FakeEventSourceHandle {
        fn new(broker: Arc<EventBroker<FakeEventSource>>) -> Self {
            Self { broker }
        }

        fn send(&self, event: EventResult) {
            let mut state = self
                .broker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(source) = state.source.active_event_source_mut() else {
                return;
            };
            let _ = source.tx.send(event);
        }
    }

    impl EventSource for FakeEventSource {
        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<EventResult>> {
            Pin::new(&mut self.get_mut().rx).poll_recv(cx)
        }
    }

    fn make_stream(
        broker: Arc<EventBroker<FakeEventSource>>,
        draw_rx: broadcast::Receiver<()>,
        terminal_focused: Arc<AtomicBool>,
    ) -> TuiEventStream<FakeEventSource> {
        TuiEventStream::new(
            broker,
            draw_rx,
            terminal_focused,
            #[cfg(unix)]
            crate::tui::job_control::SuspendContext::new(),
            #[cfg(unix)]
            Arc::new(AtomicBool::new(false)),
        )
    }

    type SetupState = (
        Arc<EventBroker<FakeEventSource>>,
        FakeEventSourceHandle,
        broadcast::Sender<()>,
        broadcast::Receiver<()>,
        Arc<AtomicBool>,
    );

    fn setup() -> SetupState {
        let source = FakeEventSource::new();
        let broker = Arc::new(EventBroker::new());
        broker.state.lock().unwrap().source = EventBrokerState::Running(source);
        let handle = FakeEventSourceHandle::new(broker.clone());

        let (draw_tx, draw_rx) = broadcast::channel(1);
        let terminal_focused = Arc::new(AtomicBool::new(true));
        (broker, handle, draw_tx, draw_rx, terminal_focused)
    }

    #[test]
    fn wheel_scrolls_without_capture_but_queued_gestures_are_ignored() {
        use MouseEventKind as Kind;
        use crossterm::event::MouseButton::Left;

        let mut reports = vec![
            Kind::Down(Left),
            Kind::ScrollUp,
            Kind::Drag(Left),
            Kind::ScrollDown,
            Kind::Up(Left),
        ];
        reports.retain(|kind| should_forward_mouse(*kind, /*capture_disabled*/ true));
        assert_eq!(reports, [Kind::ScrollUp, Kind::ScrollDown]);
    }

    #[tokio::test]
    async fn selection_escape_does_not_overtake_input() {
        use crossterm::event::KeyEventKind;
        use futures::FutureExt;

        let (broker, handle, _draw_tx, draw_rx, focused) = setup();
        let mut stream = make_stream(broker, draw_rx, focused);
        let mut release = KeyEvent::from(KeyCode::Enter);
        release.kind = KeyEventKind::Release;
        let escape = KeyEvent::from(KeyCode::Esc);
        handle.send(Ok(Event::Key(release)));
        handle.send(Ok(Event::Key(escape)));
        assert_eq!(stream.wait_for_selection_escape().now_or_never(), Some(()));
        assert!(matches!(stream.next().await, Some(TuiEvent::Key(k)) if k == release));

        for event in [
            Event::Key(KeyCode::Enter.into()),
            Event::Paste("draft".into()),
        ] {
            handle.send(Ok(event.clone()));
            handle.send(Ok(Event::Key(escape)));
            assert_eq!(stream.wait_for_selection_escape().now_or_never(), None);
            match (event, stream.next().await) {
                (Event::Key(expected), Some(TuiEvent::Key(actual))) => assert_eq!(expected, actual),
                (Event::Paste(expected), Some(TuiEvent::Paste(actual))) => {
                    assert_eq!(expected, actual)
                }
                _ => panic!("lost input before Escape"),
            }
            assert!(matches!(stream.next().await, Some(TuiEvent::Key(k)) if k == escape));
        }
    }

    #[tokio::test]
    async fn canceling_a_download_preserves_other_input() {
        let (broker, handle, _draw_tx, draw_rx, focused) = setup();
        let mut stream = make_stream(broker, draw_rx, focused);
        let key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        handle.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))));
        handle.send(Ok(Event::Key(KeyCode::Tab.into())));
        for _ in 0..1100 {
            handle.send(Ok(Event::Key(key)));
        }
        handle.send(Ok(Event::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        ))));
        stream
            .wait_for_cancel(
                |key| key.code == KeyCode::Esc,
                |key| matches!(key.code, KeyCode::Enter | KeyCode::Tab),
            )
            .await;
        for _ in 0..2 {
            assert!(matches!(
                stream.next_event(/*draw_only*/ false).await,
                Some(TerminalInput::SelectMention)
            ));
        }
        for _ in 0..1100 {
            assert!(matches!(stream.next().await, Some(TuiEvent::Key(k)) if k == key));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mouse_events_preserve_coordinates_and_do_not_consume_the_next_key() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker, draw_rx, terminal_focused);
        let expected = MouseEvent {
            kind: MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: 123,
            row: 42,
            modifiers: KeyModifiers::SHIFT,
        };
        handle.send(Ok(Event::Mouse(expected)));
        match stream.next().await {
            Some(TuiEvent::Mouse(actual)) => assert_eq!(actual, expected),
            other => panic!("expected mouse event, got {other:?}"),
        }
        let expected = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        handle.send(Ok(Event::Key(expected)));
        match stream.next().await {
            Some(TuiEvent::Key(actual)) => assert_eq!(actual, expected),
            other => panic!("expected key event, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_captured_divider_motion_is_coalesced_and_stops_at_input_boundaries() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker, draw_rx, terminal_focused);
        let left = crossterm::event::MouseButton::Left;
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: 4,
            modifiers: KeyModifiers::NONE,
        };
        let drag = |column| mouse(MouseEventKind::Drag(left), column);
        // Replay a selection made while a skill prompt was waiting to send.
        for column in [8, 9] {
            handle.send(Ok(Event::Mouse(drag(column))));
        }
        handle.send(Ok(Event::FocusLost));
        handle.send(Ok(Event::FocusGained));
        handle.send(Ok(Event::Key(KeyCode::Esc.into())));
        stream
            .wait_for_cancel(|key| key.code == KeyCode::Esc, |_| false)
            .await;
        for column in [8, 9] {
            assert!(matches!(stream.next().await, Some(TuiEvent::Mouse(m)) if m == drag(column)));
        }
        assert!(matches!(stream.next().await, Some(TuiEvent::FocusLost)));
        assert!(matches!(stream.next().await, Some(TuiEvent::FocusGained)));

        for column in [10, 11, 12, 13] {
            handle.send(Ok(Event::Mouse(drag(column))));
        }
        handle.send(Ok(Event::FocusLost));
        handle.send(Ok(Event::Mouse(drag(14))));
        let release = mouse(MouseEventKind::Up(left), 15);
        handle.send(Ok(Event::Mouse(release)));
        handle.send(Ok(Event::Key(KeyCode::Enter.into())));

        // Outside divider capture, even adjacent selection motions stay distinct.
        assert!(matches!(stream.next().await, Some(TuiEvent::Mouse(m)) if m == drag(10)));
        assert!(matches!(stream.next().await, Some(TuiEvent::Mouse(m)) if m == drag(11)));
        stream.coalesce_divider_drags = true;
        assert!(matches!(stream.next().await, Some(TuiEvent::Mouse(m)) if m == drag(13)));
        assert!(matches!(stream.next().await, Some(TuiEvent::FocusLost)));
        assert!(matches!(stream.next().await, Some(TuiEvent::Mouse(m)) if m == drag(14)));
        assert!(matches!(stream.next().await, Some(TuiEvent::Mouse(m)) if m == release));
        assert!(matches!(stream.next().await, Some(TuiEvent::Key(k)) if k.code == KeyCode::Enter));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn focus_lost_is_forwarded_and_updates_terminal_state() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker, draw_rx, terminal_focused.clone());

        handle.send(Ok(Event::FocusLost));

        assert!(matches!(stream.next().await, Some(TuiEvent::FocusLost)));
        assert!(!terminal_focused.load(Ordering::Relaxed));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn focus_lost_consumed_by_startup_remains_visible_to_the_tui() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        let mut tui = crate::tui::test_support::make_test_tui().expect("test tui");
        tui.terminal_focused = terminal_focused.clone();
        let mut startup_events = make_stream(broker, draw_rx, terminal_focused);

        assert!(tui.is_terminal_focused());
        handle.send(Ok(Event::FocusLost));

        assert!(matches!(
            startup_events.next().await,
            Some(TuiEvent::FocusLost)
        ));
        assert!(!tui.is_terminal_focused());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn focus_gained_preserves_already_queued_key() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        terminal_focused.store(false, Ordering::Relaxed);
        let mut stream = make_stream(broker.clone(), draw_rx, terminal_focused.clone());
        let expected_key = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE);

        handle.send(Ok(Event::FocusGained));
        handle.send(Ok(Event::Key(expected_key)));

        assert!(matches!(stream.next().await, Some(TuiEvent::FocusGained)));
        assert!(terminal_focused.load(Ordering::Relaxed));
        assert!(matches!(
            &broker
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .source,
            EventBrokerState::Running(_)
        ));

        let next = timeout(Duration::from_millis(/*millis*/ 100), stream.next())
            .await
            .expect("focus handling discarded an already queued key");

        match next {
            Some(TuiEvent::Key(key)) => assert_eq!(key, expected_key),
            other => panic!("expected queued key event, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn draw_and_key_events_yield_both() {
        let (broker, handle, draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker, draw_rx, terminal_focused);

        let expected_key = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        let _ = draw_tx.send(());
        handle.send(Ok(Event::Key(expected_key)));

        let first = stream.next().await.unwrap();
        let second = stream.next().await.unwrap();

        let mut saw_draw = false;
        let mut saw_key = false;
        for event in [first, second] {
            match event {
                TuiEvent::Draw => {
                    saw_draw = true;
                }
                TuiEvent::Key(key) => {
                    assert_eq!(key, expected_key);
                    saw_key = true;
                }
                other => panic!("expected draw or key event, got {other:?}"),
            }
        }

        assert!(saw_draw && saw_key, "expected both draw and key events");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lagged_draw_maps_to_draw() {
        let (broker, _handle, draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker, draw_rx.resubscribe(), terminal_focused);

        // Fill channel to force Lagged on the receiver.
        let _ = draw_tx.send(());
        let _ = draw_tx.send(());

        let first = stream.next().await;
        assert!(matches!(first, Some(TuiEvent::Draw)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resize_event_maps_to_resize() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker, draw_rx, terminal_focused);

        handle.send(Ok(Event::Resize(80, 24)));

        let next = stream.next().await;
        assert!(matches!(
            next,
            Some(TuiEvent::Resize(ratatui::layout::Size {
                width: 80,
                height: 24
            }))
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn error_or_eof_ends_stream() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker, draw_rx, terminal_focused);

        handle.send(Err(std::io::Error::other("boom")));

        let next = stream.next().await;
        assert!(next.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resume_wakes_paused_stream() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker.clone(), draw_rx, terminal_focused);

        broker.pause_events();

        let task = tokio::spawn(async move { stream.next().await });
        tokio::task::yield_now().await;

        broker.resume_events();
        let expected_key = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        handle.send(Ok(Event::Key(expected_key)));

        let event = timeout(Duration::from_millis(100), task)
            .await
            .expect("timed out waiting for resumed event")
            .expect("join failed");
        match event {
            Some(TuiEvent::Key(key)) => assert_eq!(key, expected_key),
            other => panic!("expected key event, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resume_wakes_pending_stream() {
        let (broker, handle, _draw_tx, draw_rx, terminal_focused) = setup();
        let mut stream = make_stream(broker.clone(), draw_rx, terminal_focused);

        let task = tokio::spawn(async move { stream.next().await });
        tokio::task::yield_now().await;

        broker.pause_events();
        broker.resume_events();
        let expected_key = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE);
        handle.send(Ok(Event::Key(expected_key)));

        let event = timeout(Duration::from_millis(100), task)
            .await
            .expect("timed out waiting for resumed event")
            .expect("join failed");
        match event {
            Some(TuiEvent::Key(key)) => assert_eq!(key, expected_key),
            other => panic!("expected key event, got {other:?}"),
        }
    }
}
