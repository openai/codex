//! Play the title while gathering stats, then reuse the prepared highlights on replay.
use codex_app_server_client::AppServerRequestHandle;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::execute;
use crossterm::style::ResetColor;
use crossterm::terminal::EnableLineWrap;
use crossterm::terminal::EndSynchronizedUpdate;
use crossterm::terminal::{self};
use std::io::Write;
use std::io::{self};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio_stream::StreamExt;
use tokio_util::task::AbortOnDropHandle;

use super::audio::Audio;
use super::audio::{self};
use super::display::Overlay;
use super::display::{self};
use super::film::Card;
use super::film::Film;
use super::film::Scene;
use super::history::{self};
use super::ocean;
use crate::terminal_capabilities::images::FullscreenGraphics;
use crate::terminal_capabilities::images::fullscreen_graphics;
use crate::tui::Tui;
use crate::tui::TuiEvent;

const TITLE_SECONDS: f64 = 4.;
const FADE_SECONDS: f64 = 0.72;
const BUSY_SECONDS: f64 = 10.;
const NO_HISTORY: &str = "Your recap needs 5 prompts in 3 conversations on 2 days on this device.";
const ACCOUNT: &str = "Sign in to the same ChatGPT account to watch your recap.";

pub(super) enum Outcome {
    Finished,
    Cancelled,
    Unavailable(&'static str),
}

#[derive(Clone, Copy)]
pub(super) enum Loading {
    Finding,
    Reading { completed: usize, total: usize },
    Music,
}

impl Loading {
    pub(super) fn draw(
        self,
        out: &mut Overlay,
        view: display::Viewport,
        time: f64,
    ) -> io::Result<()> {
        let gap = usize::from(view.height >= 7);
        let margin = (view.width / 16).max(2);
        let x = view.left + 1 + margin;
        let top = view.top + 1 + view.height.saturating_sub(3 + gap * 2) / 2;
        if time < TITLE_SECONDS {
            out.line(x, top, "1;38;2;234;176;109", &super::YEAR.to_string())?;
            out.line(x, top + 1 + gap, "1;38;2;250;239;211", "Codex Recap")?;
            let subtitle = "Based on sessions saved on this device.";
            let lines = textwrap::wrap(subtitle, view.width.saturating_sub(2 * margin).max(1));
            let row = top + 2 + 2 * gap;
            if row + lines.len() <= view.top + view.height + 1 {
                for (y, line) in (row..).zip(lines) {
                    out.line(x, y, "38;2;155;187;187", &line)?;
                }
            }
            return Ok(());
        }
        let title = match self {
            Self::Finding | Self::Reading { .. } => format!("Collecting stats for {}", super::YEAR),
            Self::Music => "Preparing music".to_string(),
        };
        out.line(x, top, "1;38;2;234;176;109", &title)?;
        let mut row = top + 1 + gap;
        if let Self::Reading { completed, total } = self {
            // Round down so the bar stays incomplete until the last file finishes.
            let width = (view.width / 2).clamp(14, 40);
            let filled = width * completed / total;
            let percent = 100 * completed / total;
            let done = "█".repeat(filled);
            let remaining = "█".repeat(width - filled);
            out.line(
                x,
                row,
                "38;2;64;175;173",
                &format!(
                    "{done}\x1b[38;2;199;228;226m{remaining}\x1b[38;2;143;218;211m {percent}%"
                ),
            )?;
            row += 1 + gap;
        }
        let message = "You’ve been busy! Still counting…";
        if time >= BUSY_SECONDS
            && !matches!(self, Self::Music)
            && view.height >= 8
            && x + out.ambiguous_width.measure(message) <= view.left + view.width + 1
        {
            out.line(x, row, "38;2;199;228;226", message)?;
        }
        Ok(())
    }
}

pub(super) async fn run(
    tui: &mut Tui,
    chat: &mut super::ChatWidget,
    server: &AppServerRequestHandle,
) -> io::Result<Outcome> {
    let animations = chat.local_settings.tui.animations;
    let events = tui.prompt_event_stream();
    tokio::pin!(events);
    let mut terminal = Terminal::enter(tui)?;
    let mut enabled = true;
    let (updates, mut loading) = tokio::sync::watch::channel(Loading::Finding);
    let home = chat.config.codex_home.clone();
    let preparation_server = server.clone();
    let prepare = async move {
        let Some(account) = history::account(&preparation_server).await else {
            return Ok(Err(ACCOUNT));
        };
        let mut next_update = Instant::now();
        let progress = |completed, total| {
            if Instant::now() >= next_update {
                updates.send_replace(Loading::Reading { completed, total });
                next_update = Instant::now() + Duration::from_secs(1);
            }
        };
        let stats = history::collect(home.as_ref(), &account, progress).await?;
        if !stats.eligible() {
            return Ok(Err(NO_HISTORY));
        }
        let film = Film::new(stats);
        let score = audio::prepare(film.cues);
        tokio::pin!(score);
        let samples = match tokio::time::timeout(Duration::from_millis(350), &mut score).await {
            Ok(samples) => samples?,
            Err(_) => {
                updates.send_replace(Loading::Music);
                score.await?
            }
        };
        Ok::<_, io::Error>(Ok((film, Arc::new(samples), account)))
    };
    // A single frame can block on stdout longer than the frame interval. Keep scheduling
    // history reads independently, and cancel preparation when the player exits.
    let mut prepare = AbortOnDropHandle::new(tokio::spawn(prepare));
    let mut cached = None;
    let mut outcome = Outcome::Cancelled;
    loop {
        let (film, samples, account) = {
            let can_mute = cfg!(any(target_os = "macos", all(windows, target_env = "msvc")));
            let mut start = Instant::now();
            let mut frames = tokio::time::interval(Duration::from_millis(100));
            frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut redraw = true;
            let mut drawn_at = 0.;
            loop {
                let elapsed = start.elapsed().as_secs_f64();
                if let Some(ready) = &cached
                    && elapsed >= TITLE_SECONDS
                {
                    break ready;
                }
                if redraw {
                    drawn_at = elapsed;
                    let hint = Hint::playback(can_mute.then_some(enabled));
                    let status = *loading.borrow_and_update();
                    terminal.draw(Frame::Opening(status), drawn_at, animations, hint)?;
                    redraw = false;
                }
                let waiting = Instant::now();
                tokio::select! {
                    prepared = &mut prepare, if cached.is_none() => {
                        match prepared.map_err(io::Error::other)?? {
                            Ok(result) => cached = Some(result),
                            Err(message) => return Ok(Outcome::Unavailable(message)),
                        }
                    }
                    Ok(()) = loading.changed(), if cached.is_none() => redraw = true,
                    _ = frames.tick(), if animations || drawn_at < BUSY_SECONDS => {
                        let elapsed = start.elapsed().as_secs_f64();
                        redraw = animations || (drawn_at < TITLE_SECONDS && elapsed >= TITLE_SECONDS)
                            || elapsed >= BUSY_SECONDS;
                    }
                    event = events.next() => match terminal.input(event)? {
                        Control::Exit => return Ok(outcome),
                        Control::Mute => {
                            enabled = !enabled;
                            redraw = true;
                        }
                        Control::Resume => {
                            start += waiting.elapsed();
                            redraw = true;
                        }
                        Control::Resize => redraw = true,
                        Control::Idle | Control::Play => {}
                    }
                }
            }
        };
        // The user may have switched accounts during collection or before replay.
        let recheck = history::account(server);
        tokio::pin!(recheck);
        loop {
            tokio::select! {
                current = &mut recheck => {
                    if current.as_ref() != Some(account) {
                        return Ok(Outcome::Unavailable(ACCOUNT));
                    }
                    break;
                }
                event = events.next() => match terminal.input(event)? {
                    Control::Exit => return Ok(outcome),
                    Control::Mute => enabled = !enabled,
                    Control::Idle | Control::Play | Control::Resize | Control::Resume => {}
                }
            }
        }
        let mut visible = true;
        {
            let audio = Audio::open(Arc::clone(samples), enabled);
            let mut start = Instant::now();
            let mut last = None;
            loop {
                let time = start.elapsed().as_secs_f64();
                if time >= film.seconds {
                    break;
                }
                let index = film.cards.partition_point(|c| c.start <= time) - 1;
                let tick = if animations {
                    (time * 15.) as usize
                } else {
                    index
                };
                let hint = Hint::playback(audio.is_some().then_some(enabled));
                if last != Some((tick, hint)) {
                    visible &= terminal.draw(Frame::Card(film, index), time, animations, hint)?;
                    last = Some((tick, hint));
                }
                let waiting = Instant::now();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(15)) => {}
                    event = events.next() => match terminal.input(event)? {
                        Control::Exit => return Ok(outcome),
                        Control::Mute => {
                            if let Some(audio) = &audio {
                                enabled = !enabled;
                                audio.set_enabled(enabled);
                            }
                        }
                        Control::Resume => {
                            // Ctrl+Z suspends inside events.next(). The audio cursor also stops.
                            start += waiting.elapsed();
                            last = None;
                        }
                        Control::Resize => last = None,
                        Control::Idle | Control::Play => {}
                    }
                }
            }
        }
        let finished = Instant::now();
        if visible && matches!(outcome, Outcome::Cancelled) {
            chat.record_year_recap_seen().await;
            outcome = Outcome::Finished;
        }
        // Keep replay and exit live while the water coasts to a stop.
        const SETTLE_SECONDS: f64 = 6.;
        let end = Frame::Card(film, film.cards.len() - 1);
        let mut frames = tokio::time::interval(Duration::from_millis(67));
        frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut settling = true;
        loop {
            tokio::select! {
                _ = frames.tick(), if settling => {}
                event = events.next() => match terminal.input(event)? {
                    Control::Exit => return Ok(outcome),
                    Control::Play => break,
                    Control::Resize | Control::Resume => {}
                    Control::Idle | Control::Mute => continue,
                }
            }
            let elapsed = finished.elapsed().as_secs_f64().min(SETTLE_SECONDS);
            settling = animations && elapsed < SETTLE_SECONDS;
            // Integrate a linear fall from playback speed to zero.
            let drift = elapsed * (1. - 0.5 * elapsed / SETTLE_SECONDS);
            terminal.draw(end, film.seconds + drift, animations, Hint::Replay)?;
        }
    }
}

enum Control {
    Play,
    Exit,
    Mute,
    Resize,
    Resume,
    Idle,
}

impl Terminal<'_> {
    fn input(&mut self, event: Option<TuiEvent>) -> io::Result<Control> {
        Ok(match event {
            None => Control::Exit,
            Some(TuiEvent::Key(key)) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Esc => Control::Exit,
                KeyCode::Enter if key.modifiers.is_empty() => Control::Play,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    Control::Exit
                }
                KeyCode::Char('m' | 'M') => Control::Mute,
                _ => Control::Idle,
            },
            Some(TuiEvent::Resume) => {
                // The shared draw restores the alternate screen after Unix job control.
                let size = self.tui.screen_size_for_event(&TuiEvent::Resume)?;
                self.tui.draw(size.height, |_| {})?;
                self.tui.terminal.hide_cursor()?;
                self.last_grid = None;
                Control::Resume
            }
            Some(TuiEvent::Resize(_)) => {
                self.last_grid = None;
                Control::Resize
            }
            Some(_) => Control::Idle,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Hint {
    Replay,
    Mute,
    Unmute,
    Cancel,
}

impl Hint {
    fn playback(audio_enabled: Option<bool>) -> Self {
        match audio_enabled {
            None => Self::Cancel,
            Some(true) => Self::Mute,
            Some(false) => Self::Unmute,
        }
    }

    pub(super) fn draw(self, out: &mut Vec<u8>, cols: u16, rows: u16) -> io::Result<()> {
        const LATER: &str = "Replay later with ";
        const COMMAND: &str = "/usage";
        const UNMUTE: &str = "Esc to cancel · M to unmute";
        let hint = match self {
            Self::Replay if cols < 30 => "Enter replay · Esc exit",
            Self::Replay => "Enter to replay · Esc to exit",
            Self::Mute => "Esc to cancel · M to mute",
            Self::Unmute => UNMUTE,
            Self::Cancel => "Esc to cancel",
        };
        // Reserve the longer mute label so both shortcuts stay put when toggled.
        let width = if self == Self::Mute { UNMUTE } else { hint }
            .chars()
            .count();
        let x = usize::from(cols).saturating_sub(width).max(1);
        write!(
            out,
            "\x1b[0;38;2;155;187;187;48;2;3;10;24m\x1b[{rows};1H\x1b[2K"
        )?;
        write!(out, "\x1b[{rows};{x}H{hint}")?;
        if self == Self::Replay && x >= LATER.len() + COMMAND.len() + 4 {
            write!(out, "\x1b[{rows};2H{LATER}\x1b[38;2;255;255;255m{COMMAND}")?;
        }
        Ok(())
    }
}

fn fade(rgb: &mut [u8], previous: &[u8], elapsed: f64) {
    let mix = (elapsed / FADE_SECONDS) as f32;
    for (pixel, &old) in rgb.iter_mut().zip(previous) {
        *pixel = (f32::from(*pixel) * mix + f32::from(old) * (1. - mix)) as u8;
    }
}

#[derive(Clone, Copy)]
enum Frame<'a> {
    Opening(Loading),
    Card(&'a Film, usize),
}

impl Terminal<'_> {
    fn draw(
        &mut self,
        content: Frame<'_>,
        time: f64,
        animations: bool,
        hint: Hint,
    ) -> io::Result<bool> {
        let (cols, rows) = terminal::size()?;
        let view = display::viewport(
            usize::from(cols),
            usize::from(rows.saturating_sub(1)),
            self.display.cell_ratio(),
        );
        let mut frame = Vec::new();
        // Disable wrapping only inside this frame so Ctrl+Z yields a normal shell.
        frame.extend_from_slice(b"\x1b[?2026h\x1b[?7l\x1b[48;2;3;10;24m");
        let mut fits = view.width >= 28 && view.height >= 9;
        // Cell frames cover the entire viewport. On terminals without synchronized
        // updates, erasing first exposes a blank screen below the rows painted so far.
        let grid = (fits && self.display.uses_cells()).then_some((cols, rows, view));
        if grid.is_none() || grid != self.last_grid {
            frame.extend_from_slice(b"\x1b[2J");
        }
        self.last_grid = grid;
        let mut overlay = Overlay::default();
        overlay.ambiguous_width = self.tui.terminal.ambiguous_width;
        match content {
            Frame::Opening(loading) => {
                let area = if fits {
                    view
                } else {
                    display::Viewport {
                        top: 0,
                        left: 0,
                        width: usize::from(cols),
                        height: usize::from(rows.saturating_sub(1)),
                    }
                };
                loading.draw(&mut overlay, area, time)?;
                if fits {
                    let t = if animations { time as f32 } else { 0. };
                    self.opening = ocean::render(Scene::Opening, t, /*progress*/ 0.);
                    self.display.draw(
                        &mut frame,
                        view,
                        &self.opening,
                        /*blossom*/ None,
                        &overlay,
                    )?;
                }
            }
            Frame::Card(film, index) if fits => {
                let card = &film.cards[index];
                let local = if animations {
                    time - card.start
                } else {
                    card.seconds / 2.
                };
                let mut rgb =
                    ocean::render(card.scene, local as f32, (local / card.seconds) as f32);
                if animations && local < FADE_SECONDS {
                    if index == 0 {
                        fade(&mut rgb, &self.opening, local);
                    } else {
                        let prev = &film.cards[index - 1];
                        let previous = ocean::render(
                            prev.scene,
                            (prev.seconds + local) as f32,
                            /*progress*/ 1.,
                        );
                        fade(&mut rgb, &previous, local);
                    }
                }
                let mark = if card.scene == Scene::Farewell {
                    self.blossom.prepare(self.display, view, local as f32)
                } else {
                    None
                };
                fits = caption(&mut overlay, card, view)?;
                self.display.draw(&mut frame, view, &rgb, mark, &overlay)?;
            }
            Frame::Card(..) => {
                frame.extend_from_slice(b"\x1b[HEnlarge window");
            }
        }
        frame.extend_from_slice(&overlay.bytes);
        hint.draw(&mut frame, cols, rows)?;
        frame.extend_from_slice(b"\x1b[0m\x1b[?7h\x1b[?2026l");
        self.output.write_all(&frame)?;
        self.output.flush()?;
        Ok(fits)
    }
}

pub(super) fn caption(out: &mut Overlay, card: &Card, view: display::Viewport) -> io::Result<bool> {
    let width = view.width * 48 / 100;
    let width = match card.scene {
        Scene::Opening | Scene::Farewell => width,
        Scene::Model => width.max(19),
        Scene::Rays | Scene::Bells | Scene::Colony | Scene::Curl => width.max(18),
    };
    let x = view.left + view.width / 16 + 1;
    let labels = || std::iter::once(card.title).chain(card.lines.iter().map(String::as_str));
    let wrap = |width: usize| {
        labels()
            .enumerate()
            .flat_map(|(i, text)| {
                textwrap::wrap(text, width)
                    .into_iter()
                    .map(move |line| (i, line))
            })
            .collect::<Vec<_>>()
    };
    let mut lines = wrap(width);
    // Each model has a heading, name, and prompt count. Leave space between
    // the two groups and keep both counts visible even with long custom IDs.
    let pair = card.scene == Scene::Model && card.lines.len() > 2;
    if lines.len() > view.height {
        lines = if pair {
            labels()
                .enumerate()
                .map(|(i, text)| (i, crate::text_formatting::truncate_text(text, width).into()))
                .collect()
        } else {
            wrap(view.width - 2 * (view.width / 16))
        };
    }
    if lines.len() > view.height {
        out.bytes.extend_from_slice(b"\x1b[HEnlarge window");
        return Ok(false);
    }
    let mut y = view.top + view.height.saturating_sub(lines.len() + 1) / 2 + 1;
    let mut gap = lines.len() < view.height;
    let gap_before = if pair { 3 } else { 1 };
    for (i, line) in lines {
        if i == gap_before && gap {
            y += 1;
            gap = false;
        }
        let color = match if pair { i % 3 } else { i } {
            0 => "1;38;2;234;176;109",
            1 => "1;38;2;250;239;211",
            _ => "38;2;202;225;218",
        };
        out.line(x, y, color, &line)?;
        y += 1;
    }
    Ok(true)
}

struct Terminal<'a> {
    tui: &'a mut Tui,
    display: FullscreenGraphics,
    blossom: display::Blossom,
    opening: Vec<u8>,
    last_grid: Option<(u16, u16, display::Viewport)>,
    output: io::Stdout,
}

impl<'a> Terminal<'a> {
    fn enter(tui: &'a mut Tui) -> io::Result<Self> {
        let terminal = Self {
            tui,
            display: fullscreen_graphics(),
            blossom: display::Blossom::default(),
            opening: Vec::new(),
            last_grid: None,
            output: io::stdout(),
        };
        terminal.tui.enter_alt_screen()?;
        terminal.tui.terminal.hide_cursor()?;
        Ok(terminal)
    }
}

impl Drop for Terminal<'_> {
    fn drop(&mut self) {
        let _ = self.display.clear(&mut self.output);
        let _ = execute!(
            self.output,
            EndSynchronizedUpdate,
            ResetColor,
            EnableLineWrap
        );
        self.tui.terminal.invalidate_cursor_state();
        let _ = self.tui.leave_alt_screen();
        self.tui.schedule_screen_size_recheck(Duration::ZERO);
    }
}
