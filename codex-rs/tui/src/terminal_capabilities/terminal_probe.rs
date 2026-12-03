//! Short, best-effort terminal response probes for TUI startup, resume, and exit.
//!
//! Crossterm's public helpers wait up to two seconds for terminal responses. That is too long for
//! TUI startup and resume, where unsupported terminals should simply fall back to conservative
//! defaults.
//! This module sends the same kinds of optional terminal queries with a caller-provided deadline,
//! prefers duplicated stdio handles, falls back to the controlling terminal path when stdio is
//! unavailable, and reports `None` when a response is unavailable.
//!
//! Probes run only while the crossterm event stream is absent or paused. Startup replays consumed
//! terminal bytes through crossterm's parser so interleaved user input remains available after the
//! probe completes.

use std::time::Duration;

#[cfg(unix)]
mod startup_replay;

#[cfg(all(test, unix))]
#[path = "terminal_probe/exit_report_tests.rs"]
mod exit_report_tests;

#[cfg(any(windows, test))]
#[path = "terminal_probe/windows_replay.rs"]
mod windows_replay;

/// Default wall-clock budget for each terminal probe or startup probe group.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_millis(/*millis*/ 250);

/// Query bracketed paste and Win32 reporting with the shared event reader paused.
#[cfg(windows)]
pub(crate) fn prepare_framed_paste() -> std::io::Result<Option<crossterm::event::Win32InputMode>> {
    crossterm::event::prepare_windows_framed_paste(DEFAULT_TIMEOUT)
}

/// A complete foreground/background pair from the Windows probe or a test fixture.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct DefaultColors {
    /// Default foreground color as an 8-bit RGB tuple.
    pub(crate) fg: (u8, u8, u8),
    /// Default background color as an 8-bit RGB tuple.
    pub(crate) bg: (u8, u8, u8),
}

#[cfg(unix)]
fn alternate_scroll_report(input: &[u8]) -> Option<bool> {
    match input {
        b"\x1b[?1007;1$y" | b"\x1b[?1007;3$y" => Some(true),
        b"\x1b[?1007;0$y" | b"\x1b[?1007;2$y" | b"\x1b[?1007;4$y" => Some(false),
        _ => None,
    }
}

#[cfg(unix)]
fn find_device_status(buffer: &[u8]) -> Option<()> {
    buffer
        .windows(4)
        .any(|bytes| matches!(bytes, b"\x1b[0n" | b"\x1b[3n"))
        .then_some(())
}

#[cfg(unix)]
#[cfg_attr(test, allow(dead_code))]
mod imp {
    use super::parse_default_colors;
    use super::startup_replay::parse_startup_input;

    use crate::terminal_palette::DefaultColors;
    use std::fs::File;
    use std::fs::OpenOptions;
    use std::io;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use std::time::Instant;

    use crossterm::event::KeyboardEnhancementFlags;
    use ratatui::layout::Position;

    /// Leave larger pastes in the terminal queue for the normal event reader.
    const MAX_TERMINAL_PROBE_BYTES: usize = 1024;
    const MAX_STARTUP_PROBE_BYTES: usize = 64 * 1024;
    const MAX_TERMINAL_CSI_BYTES: usize = 64;

    static DA1_SUPPORTED: AtomicBool = AtomicBool::new(false);

    pub(crate) fn da1_supported() -> bool {
        DA1_SUPPORTED.load(Ordering::Relaxed)
    }

    /// Results from the TUI's one-shot startup terminal probe.
    #[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
    pub(crate) struct StartupProbe {
        pub(crate) implicit_bidi: Option<bool>,
        pub(crate) alternate_scroll_enabled: Option<bool>,
        pub(crate) cursor_position: Option<Position>,
        pub(crate) default_colors: Option<DefaultColors>,
        pub(crate) keyboard_enhancement_supported: Option<bool>,
        pub(crate) prefer_inline_screen: Option<bool>,
        pub(crate) kitty_graphics: bool,
    }

    /// Whether the startup probe should query keyboard enhancement support.
    #[derive(Clone, Copy, Eq, PartialEq)]
    pub(crate) enum StartupKeyboardEnhancementProbe {
        Query,
        Skip,
    }

    /// Temporary terminal handle used while a probe owns terminal input.
    ///
    /// The preferred path is duplicated stdin/stdout, because terminal replies are delivered to the
    /// same input stream crossterm reads from. Some embedded or redirected environments expose a
    /// controlling terminal without terminal stdio; in that case the handle falls back to
    /// `/dev/tty`. Only the reader is switched to nonblocking mode, and its original file status
    /// flags are restored when the handle is dropped.
    struct Tty {
        reader: File,
        writer: File,
        original_flags: libc::c_int,
    }

    impl Tty {
        /// Opens an isolated reader and writer for terminal probes.
        ///
        /// The reader and writer must be separate file descriptions so switching the reader into
        /// nonblocking mode does not also make writes fail with `WouldBlock` under terminal
        /// backpressure. Falling back to `/dev/tty` keeps embedded or redirected environments
        /// usable when they still expose a controlling terminal.
        fn open() -> io::Result<Self> {
            let stdio_reader = dup_file(libc::STDIN_FILENO);
            let stdio_writer = dup_file(libc::STDOUT_FILENO);
            match (stdio_reader, stdio_writer) {
                (Ok(reader), Ok(writer)) => Self::new(reader, writer),
                (reader, writer) => {
                    let stdio_err = match (reader.err(), writer.err()) {
                        (Some(reader_err), Some(writer_err)) => {
                            format!("reader: {reader_err}; writer: {writer_err}")
                        }
                        (Some(reader_err), None) => format!("reader: {reader_err}"),
                        (None, Some(writer_err)) => format!("writer: {writer_err}"),
                        (None, None) => "unknown stdio duplicate error".to_string(),
                    };
                    let reader =
                        OpenOptions::new()
                            .read(true)
                            .open("/dev/tty")
                            .map_err(|fallback_err| {
                                io::Error::new(
                                    fallback_err.kind(),
                                    format!(
                                        "failed to duplicate stdio ({stdio_err}) or open /dev/tty reader ({fallback_err})"
                                    ),
                                )
                            })?;
                    let writer = OpenOptions::new().write(true).open("/dev/tty").map_err(
                        |fallback_err| {
                            io::Error::new(
                                fallback_err.kind(),
                                format!(
                                    "failed to duplicate stdio ({stdio_err}) or open /dev/tty writer ({fallback_err})"
                                ),
                            )
                        },
                    )?;
                    Self::new(reader, writer)
                }
            }
        }

        fn new(reader: File, writer: File) -> io::Result<Self> {
            let fd = reader.as_raw_fd();
            let original_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if original_flags == -1 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { libc::fcntl(fd, libc::F_SETFL, original_flags | libc::O_NONBLOCK) } == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                reader,
                writer,
                original_flags,
            })
        }

        fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.writer.write_all(bytes)?;
            self.writer.flush()
        }

        fn read_available(
            &mut self,
            buffer: &mut Vec<u8>,
            deadline: Instant,
            max_bytes: usize,
        ) -> io::Result<()> {
            let mut chunk = [0_u8; 256];
            loop {
                if buffer.len() >= max_bytes || Instant::now() >= deadline {
                    return Ok(());
                }
                // A launcher sharing stdin can clear O_NONBLOCK on our duplicate.
                // Check readiness before every read, including after a partial reply.
                if !self.poll_readable(Duration::ZERO)? {
                    return Ok(());
                }

                let bytes_to_read = chunk.len().min(max_bytes.saturating_sub(buffer.len()));
                let count = unsafe {
                    libc::read(
                        self.reader.as_raw_fd(),
                        chunk.as_mut_ptr().cast::<libc::c_void>(),
                        bytes_to_read,
                    )
                };
                if count > 0 {
                    buffer.extend_from_slice(&chunk[..count as usize]);
                    continue;
                }
                if count == 0 {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    return Ok(());
                }
                return Err(err);
            }
        }

        fn poll_readable(&self, timeout: Duration) -> io::Result<bool> {
            let mut fd = libc::pollfd {
                fd: self.reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let deadline = Instant::now() + timeout;
            loop {
                let timeout_ms = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(libc::c_int::MAX as u128) as libc::c_int;
                let result = unsafe {
                    libc::poll(&mut fd, /*nfds*/ 1, timeout_ms)
                };
                if result > 0 {
                    return Ok((fd.revents & libc::POLLIN) != 0);
                }
                if result == 0 {
                    return Ok(false);
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
                if Instant::now() >= deadline {
                    return Ok(false);
                }
            }
        }
    }

    impl Drop for Tty {
        fn drop(&mut self) {
            let _ =
                unsafe { libc::fcntl(self.reader.as_raw_fd(), libc::F_SETFL, self.original_flags) };
        }
    }

    /// Duplicates a process stdio descriptor so probe cleanup owns only the duplicate.
    fn dup_file(fd: libc::c_int) -> io::Result<File> {
        let duplicated = unsafe { libc::dup(fd) };
        if duplicated == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(duplicated) })
    }

    /// Queries OSC 10 and OSC 11 default colors under one shared deadline.
    ///
    /// Wait for both replies, retaining a lone background when the probe ends.
    pub(crate) fn default_colors(timeout: Duration) -> io::Result<Option<DefaultColors>> {
        let mut tty = Tty::open()?;
        tty.write_all(crate::terminal_palette::DEFAULT_COLOR_QUERY)?;
        let mut colors = None;
        read_until(&mut tty, timeout, |buffer| {
            colors = parse_default_colors(buffer);
            colors?.fg
        })?;
        Ok(colors)
    }

    /// Queries the terminal cursor position while normal input polling is paused.
    ///
    /// Resume can emit a focus report immediately before the cursor-position response. Reusing
    /// the startup parser lets the probe find the response without leaking either sequence into
    /// the composer.
    pub(crate) fn cursor_position(timeout: Duration) -> io::Result<Option<Position>> {
        let mut tty = Tty::open()?;
        tty.write_all(b"\x1B[6n")?;
        read_until(&mut tty, timeout, |buffer| parse_cursor_position(buffer))
    }

    /// Wait for a reply ordered after the reports generated before we disabled input modes.
    pub(crate) fn wait_for_exit_reports(mouse_was_active: bool) -> io::Result<()> {
        let use_da1 = da1_supported();
        if !use_da1 && !mouse_was_active {
            return Ok(());
        }
        let mut tty = Tty::open()?;
        // Mouse reports can still be in flight when startup missed its DA1 deadline.
        // Use DSR 5 so a delayed startup DA1 cannot acknowledge the exit instead.
        tty.write_all(if use_da1 { b"\x1b[c" } else { b"\x1b[5n" })?;
        read_until(&mut tty, Duration::from_secs(/*secs*/ 2), |buffer| {
            let reply = if use_da1 {
                find_primary_device_attributes(buffer)
            } else {
                super::find_device_status(buffer)
            };
            // Keep a possible split reply and discard older input so bursts cannot fill the probe.
            let keep = b"\x1b[?".len() + MAX_TERMINAL_CSI_BYTES;
            buffer.drain(..buffer.len().saturating_sub(keep));
            reply
        })?
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "no terminal exit reply"))
    }

    /// Runs the optional terminal queries needed during TUI startup under one shared deadline.
    ///
    /// Bytes read while waiting for terminal responses are replayed through crossterm's event
    /// parser so keys, bracketed paste, and incomplete sequences survive the startup probe.
    pub(crate) fn startup(
        timeout: Duration,
        keyboard_probe: StartupKeyboardEnhancementProbe,
        probe_kitty_graphics: bool,
    ) -> io::Result<StartupProbe> {
        DA1_SUPPORTED.store(false, Ordering::Relaxed);
        let mut tty = Tty::open()?;
        let query_identity = crate::terminal_capabilities::should_probe_inline_screen();
        let mut query = Vec::new();
        if keyboard_probe == StartupKeyboardEnhancementProbe::Query {
            query.extend_from_slice(b"\x1B[?u");
        }
        // ECMA-48 mode 8 distinguishes terminal-managed (set) from application-managed
        // (reset) ordering. A multiplexer cannot speak for its attached clients.
        let probe_bidi = crate::terminal_capabilities::direct_terminal_name().is_some();
        if probe_bidi {
            query.extend_from_slice(b"\x1B[8$p");
        }
        // Query before DA1 so its reply acts as a barrier even if mode 1007 is unsupported.
        query.extend_from_slice(b"\x1B[?1007$p");
        if probe_kitty_graphics {
            // Query a single inline RGB pixel without storing or displaying an image.
            query.extend_from_slice(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
        }
        // DA1 finishes keyboard detection and establishes whether we can use it at exit.
        query.extend_from_slice(b"\x1B[c\x1B[6n");
        query.extend_from_slice(crate::terminal_palette::DEFAULT_COLOR_QUERY);
        if query_identity {
            query.extend_from_slice(b"\x1B[>c");
        }
        let color_reply_deadline = Instant::now() + Duration::from_secs(/*secs*/ 2);
        tty.write_all(&query)?;

        let mut buffer = Vec::new();
        let result = read_startup_probe(
            &mut tty,
            timeout,
            keyboard_probe,
            query_identity,
            probe_kitty_graphics,
            &mut buffer,
        );
        let super::startup_replay::StartupInput {
            replay,
            kitty_graphics,
            implicit_bidi,
            pending_color_replies,
        } = parse_startup_input(&buffer, probe_kitty_graphics, probe_bidi);
        crossterm::event::buffer_input_with_pending_color_replies(
            &replay,
            pending_color_replies,
            color_reply_deadline.saturating_duration_since(Instant::now()),
        )?;
        let saw_da1 = find_primary_device_attributes(&buffer).is_some();
        DA1_SUPPORTED.store(saw_da1, Ordering::Relaxed);
        result.map(|probe| StartupProbe {
            implicit_bidi,
            kitty_graphics,
            ..probe
        })
    }

    /// Reads available terminal bytes until `parse` recognizes a probe response or time expires.
    ///
    /// A parser can discard bytes it has ruled out to continue past the byte budget at exit.
    /// The accumulated buffer may include unrelated terminal input. This helper intentionally does
    /// not try to replay those bytes, so callers must use it only during short, exclusive probe
    /// windows before normal crossterm input polling begins or while that polling is paused.
    fn read_until<T>(
        tty: &mut Tty,
        timeout: Duration,
        mut parse: impl FnMut(&mut Vec<u8>) -> Option<T>,
    ) -> io::Result<Option<T>> {
        let deadline = Instant::now() + timeout;
        let mut buffer = Vec::new();
        loop {
            tty.read_available(&mut buffer, deadline, MAX_TERMINAL_PROBE_BYTES)?;
            if let Some(value) = parse(&mut buffer) {
                return Ok(Some(value));
            }
            let now = Instant::now();
            if now >= deadline || buffer.len() >= MAX_TERMINAL_PROBE_BYTES {
                return Ok(None);
            }
            if !tty.poll_readable(deadline.saturating_duration_since(now))? {
                return Ok(None);
            }
        }
    }

    fn read_startup_probe(
        tty: &mut Tty,
        timeout: Duration,
        keyboard_probe: StartupKeyboardEnhancementProbe,
        query_identity: bool,
        probe_kitty_graphics: bool,
        buffer: &mut Vec<u8>,
    ) -> io::Result<StartupProbe> {
        let deadline = Instant::now() + timeout;
        let mut probe = StartupProbe {
            prefer_inline_screen: (!query_identity).then_some(/*t*/ false),
            ..Default::default()
        };
        let mut saw_supported_keyboard = false;
        loop {
            tty.read_available(buffer, deadline, MAX_STARTUP_PROBE_BYTES)?;
            update_startup_probe(
                &mut probe,
                &mut saw_supported_keyboard,
                buffer,
                keyboard_probe,
            );
            if startup_probe_complete(&probe, keyboard_probe)
                && (!probe_kitty_graphics || find_primary_device_attributes(buffer).is_some())
            {
                return Ok(probe);
            }
            let now = Instant::now();
            if now >= deadline || buffer.len() >= MAX_STARTUP_PROBE_BYTES {
                finish_startup_probe(&mut probe, keyboard_probe, saw_supported_keyboard);
                return Ok(probe);
            }
            if !tty.poll_readable(deadline.saturating_duration_since(now))? {
                finish_startup_probe(&mut probe, keyboard_probe, saw_supported_keyboard);
                return Ok(probe);
            }
        }
    }

    fn update_startup_probe(
        probe: &mut StartupProbe,
        saw_supported_keyboard: &mut bool,
        buffer: &[u8],
        keyboard_probe: StartupKeyboardEnhancementProbe,
    ) {
        if probe.alternate_scroll_enabled.is_none() {
            probe.alternate_scroll_enabled =
                buffer.windows(11).find_map(super::alternate_scroll_report);
        }
        if probe.cursor_position.is_none() {
            probe.cursor_position = parse_cursor_position(buffer);
        }
        if probe
            .default_colors
            .is_none_or(|colors| colors.fg.is_none())
        {
            probe.default_colors = parse_default_colors(buffer);
        }
        if probe.prefer_inline_screen.is_none() {
            probe.prefer_inline_screen =
                crate::terminal_capabilities::requires_inline_screen(buffer);
        }
        if keyboard_probe == StartupKeyboardEnhancementProbe::Skip
            || probe.keyboard_enhancement_supported.is_some()
        {
            return;
        }
        match parse_keyboard_enhancement_support(buffer) {
            KeyboardProbeState::SupportedAndFallback => {
                probe.keyboard_enhancement_supported = Some(true);
            }
            KeyboardProbeState::Supported => {
                *saw_supported_keyboard = true;
            }
            KeyboardProbeState::UnsupportedFallback => {
                probe.keyboard_enhancement_supported = Some(false);
            }
            KeyboardProbeState::Pending => {}
        }
    }

    fn startup_probe_complete(
        probe: &StartupProbe,
        keyboard_probe: StartupKeyboardEnhancementProbe,
    ) -> bool {
        probe.cursor_position.is_some()
            && probe
                .default_colors
                .is_some_and(|colors| colors.fg.is_some())
            && probe.prefer_inline_screen.is_some()
            && (keyboard_probe == StartupKeyboardEnhancementProbe::Skip
                || probe.keyboard_enhancement_supported.is_some())
    }

    fn finish_startup_probe(
        probe: &mut StartupProbe,
        keyboard_probe: StartupKeyboardEnhancementProbe,
        saw_supported_keyboard: bool,
    ) {
        if keyboard_probe == StartupKeyboardEnhancementProbe::Query
            && probe.keyboard_enhancement_supported.is_none()
        {
            probe.keyboard_enhancement_supported = saw_supported_keyboard.then_some(true);
        }
    }

    fn parse_cursor_position(buffer: &[u8]) -> Option<Position> {
        for start in find_all_subslices(buffer, b"\x1B[") {
            let rest = &buffer[start + 2..];
            let Some(end) = rest
                .iter()
                .take(MAX_TERMINAL_CSI_BYTES)
                .position(|b| *b == b'R')
            else {
                continue;
            };
            let Ok(payload) = std::str::from_utf8(&rest[..end]) else {
                continue;
            };
            let Some((row, col)) = payload.split_once(';') else {
                continue;
            };
            let Ok(row) = row.parse::<u16>() else {
                continue;
            };
            let Ok(col) = col.parse::<u16>() else {
                continue;
            };
            let row = row.saturating_sub(1);
            let col = col.saturating_sub(1);
            return Some(Position { x: col, y: row });
        }
        None
    }

    /// Parser state for the keyboard enhancement probe.
    ///
    /// `UnsupportedFallback` records that a primary-device-attributes response arrived without
    /// keyboard flags. Startup treats that as unsupported immediately, matching crossterm's
    /// previous behavior and avoiding a fixed delay in terminals without the keyboard protocol.
    /// `Supported` records that keyboard flags arrived, but the caller should still drain the PDA
    /// fallback response if it arrives before the deadline so those bytes do not leak into the
    /// normal event stream.
    #[derive(Debug, Clone, Copy, Eq, PartialEq)]
    enum KeyboardProbeState {
        Pending,
        UnsupportedFallback,
        Supported,
        SupportedAndFallback,
    }

    fn parse_keyboard_enhancement_support(buffer: &[u8]) -> KeyboardProbeState {
        match (
            find_keyboard_flags(buffer).is_some(),
            find_primary_device_attributes(buffer).is_some(),
        ) {
            (true, true) => KeyboardProbeState::SupportedAndFallback,
            (true, false) => KeyboardProbeState::Supported,
            (false, true) => KeyboardProbeState::UnsupportedFallback,
            (false, false) => KeyboardProbeState::Pending,
        }
    }

    fn find_keyboard_flags(buffer: &[u8]) -> Option<KeyboardEnhancementFlags> {
        for start in find_all_subslices(buffer, b"\x1B[?") {
            let rest = &buffer[start + 3..];
            let Some(end) = rest
                .iter()
                .take(MAX_TERMINAL_CSI_BYTES)
                .position(|b| *b == b'u')
            else {
                continue;
            };
            if end == 0 {
                continue;
            }
            let Ok(bits_text) = std::str::from_utf8(&rest[..end]) else {
                continue;
            };
            let Ok(bits) = bits_text.parse::<u8>() else {
                continue;
            };
            let mut flags = KeyboardEnhancementFlags::empty();
            if bits & 1 != 0 {
                flags |= KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
            }
            if bits & 2 != 0 {
                flags |= KeyboardEnhancementFlags::REPORT_EVENT_TYPES;
            }
            if bits & 4 != 0 {
                flags |= KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
            }
            if bits & 8 != 0 {
                flags |= KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
            }
            return Some(flags);
        }
        None
    }

    fn find_primary_device_attributes(buffer: &[u8]) -> Option<()> {
        for start in find_all_subslices(buffer, b"\x1B[?") {
            let rest = &buffer[start + 3..];
            let Some(end) = rest
                .iter()
                .take(MAX_TERMINAL_CSI_BYTES)
                .position(|b| *b == b'c')
            else {
                continue;
            };
            if end > 0 && rest[..end].iter().all(|b| b.is_ascii_digit() || *b == b';') {
                return Some(());
            }
        }
        None
    }

    fn find_all_subslices<'a>(
        haystack: &'a [u8],
        needle: &'a [u8],
    ) -> impl Iterator<Item = usize> + 'a {
        haystack
            .windows(needle.len())
            .enumerate()
            .filter_map(move |(idx, window)| (window == needle).then_some(idx))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use pretty_assertions::assert_eq;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        fn tty_with_buffered_input(input: &[u8]) -> Tty {
            let (reader, mut writer) = UnixStream::pair().expect("create terminal input pair");
            writer.write_all(input).expect("buffer terminal input");

            let reader: OwnedFd = reader.into();
            let writer: OwnedFd = writer.into();
            Tty::new(reader.into(), writer.into()).expect("create terminal probe")
        }

        #[test]
        fn terminal_probe_stops_reading_when_its_deadline_expires() {
            let mut tty = tty_with_buffered_input(b"still queued");
            let mut buffer = Vec::new();

            tty.read_available(&mut buffer, Instant::now(), MAX_TERMINAL_PROBE_BYTES)
                .expect("respect terminal probe deadline");

            assert_eq!(buffer, Vec::<u8>::new());
            let mut queued = [0; 12];
            let count = unsafe {
                libc::read(
                    tty.reader.as_raw_fd(),
                    queued.as_mut_ptr().cast::<libc::c_void>(),
                    queued.len(),
                )
            };
            assert_eq!(count, queued.len() as isize);
            assert_eq!(&queued, b"still queued");
        }

        #[test]
        fn terminal_probe_leaves_input_queued_after_reaching_its_byte_budget() {
            for max_bytes in [MAX_TERMINAL_PROBE_BYTES, MAX_STARTUP_PROBE_BYTES] {
                let input = [b'x'; 256];
                let mut tty = tty_with_buffered_input(&input);
                let mut buffer = vec![b'x'; max_bytes - 32];

                tty.read_available(
                    &mut buffer,
                    Instant::now() + Duration::from_secs(/*secs*/ 1),
                    max_bytes,
                )
                .expect("respect terminal probe byte budget");

                assert_eq!(buffer.len(), max_bytes);
                let mut queued = [0; 224];
                let count = unsafe {
                    libc::read(
                        tty.reader.as_raw_fd(),
                        queued.as_mut_ptr().cast::<libc::c_void>(),
                        queued.len(),
                    )
                };
                assert_eq!(count, queued.len() as isize);
                assert_eq!(queued, [b'x'; 224]);
            }
        }

        #[test]
        fn parses_cursor_position_as_zero_based() {
            assert_eq!(
                parse_cursor_position(b"\x1B[20;10R"),
                Some(Position { x: 9, y: 19 })
            );
            assert_eq!(
                parse_cursor_position(b"\x1B[I\x1B[20;10R"),
                Some(Position { x: 9, y: 19 })
            );
        }

        #[test]
        fn parses_keyboard_enhancement_flags_and_pda_fallback() {
            assert_eq!(
                parse_keyboard_enhancement_support(b"\x1B[?7u"),
                KeyboardProbeState::Supported
            );
            assert_eq!(
                parse_keyboard_enhancement_support(b"\x1B[?64;1;2c"),
                KeyboardProbeState::UnsupportedFallback
            );
            assert_eq!(
                parse_keyboard_enhancement_support(b"\x1B[?64;1;2c\x1B[?7u"),
                KeyboardProbeState::SupportedAndFallback
            );
            assert_eq!(
                parse_keyboard_enhancement_support(b"\x1B[?7u\x1B[?64;1;2c"),
                KeyboardProbeState::SupportedAndFallback
            );
            assert_eq!(
                parse_keyboard_enhancement_support(b""),
                KeyboardProbeState::Pending
            );
        }

        #[test]
        fn startup_probe_parses_batched_terminal_responses() {
            let mut probe = StartupProbe {
                alternate_scroll_enabled: None,
                cursor_position: None,
                default_colors: None,
                keyboard_enhancement_supported: None,
                prefer_inline_screen: Some(false),
                implicit_bidi: None,
                kitty_graphics: false,
            };
            let mut saw_supported_keyboard = false;
            let mut input =
                b"\x1B[?1007;1$y\x1B[20;10R\x1B]11;rgb:1111/1111/1111\x07\x1B[?64;1;2c\x1B[?7u"
                    .to_vec();
            update_startup_probe(
                &mut probe,
                &mut saw_supported_keyboard,
                &input,
                StartupKeyboardEnhancementProbe::Query,
            );
            assert!(!startup_probe_complete(
                &probe,
                StartupKeyboardEnhancementProbe::Query
            ));
            input.extend_from_slice(b"\x1B]10;rgb:eeee/eeee/eeee\x1B\\");
            update_startup_probe(
                &mut probe,
                &mut saw_supported_keyboard,
                &input,
                StartupKeyboardEnhancementProbe::Query,
            );

            assert_eq!(
                probe,
                StartupProbe {
                    alternate_scroll_enabled: Some(true),
                    cursor_position: Some(Position { x: 9, y: 19 }),
                    default_colors: Some(DefaultColors {
                        fg: Some((238, 238, 238)),
                        bg: (17, 17, 17),
                    }),
                    keyboard_enhancement_supported: Some(true),
                    prefer_inline_screen: Some(false),
                    implicit_bidi: None,
                    kitty_graphics: false,
                }
            );
            assert!(startup_probe_complete(
                &probe,
                StartupKeyboardEnhancementProbe::Query
            ));
        }

        #[test]
        fn startup_probe_waits_for_identity_even_when_keyboard_probe_is_skipped() {
            let mut probe = StartupProbe {
                alternate_scroll_enabled: None,
                cursor_position: None,
                default_colors: None,
                keyboard_enhancement_supported: None,
                prefer_inline_screen: None,
                implicit_bidi: None,
                kitty_graphics: false,
            };
            let mut supported_keyboard = false;
            let input =
                b"\x1b[1;1R\x1b]10;rgb:eeee/eeee/eeee\x07\x1b]11;rgb:1111/1111/1111\x07\x1b[?1;2c";
            update_startup_probe(
                &mut probe,
                &mut supported_keyboard,
                input,
                StartupKeyboardEnhancementProbe::Skip,
            );
            assert!(!startup_probe_complete(
                &probe,
                StartupKeyboardEnhancementProbe::Skip
            ));
            let mut input = input.to_vec();
            input.extend_from_slice(b"\x1b[>1;95;0c");
            update_startup_probe(
                &mut probe,
                &mut supported_keyboard,
                &input,
                StartupKeyboardEnhancementProbe::Skip,
            );
            assert_eq!(probe.prefer_inline_screen, Some(true));
            assert!(startup_probe_complete(
                &probe,
                StartupKeyboardEnhancementProbe::Skip
            ));
        }

        #[test]
        fn startup_deadline_preserves_background_without_foreground_or_identity() {
            let mut tty = tty_with_buffered_input(b"");
            let mut buffer = b"\x1b[?1;2c\x1b]11;rgb:1b1b/1b1b/1b1b\x07".to_vec();
            let probe = read_startup_probe(
                &mut tty,
                Duration::ZERO,
                StartupKeyboardEnhancementProbe::Skip,
                /*query_identity*/ true,
                /*probe_kitty_graphics*/ false,
                &mut buffer,
            )
            .expect("finish within probe deadline");
            assert_eq!(probe.prefer_inline_screen, None);
            let colors = probe.default_colors.expect("OSC 11 background");
            assert_eq!(colors.fg, None);
            let fill = crate::style::user_message_bg_rgb(colors.bg);
            insta::assert_snapshot!(format!("{fill:?}"), @"(54, 54, 54)");
        }

        #[test]
        fn startup_probe_finds_responses_after_large_typeahead() {
            let mut input = vec![b'x'; 2_048];
            input.extend_from_slice(
                b"\x1B[?1007;2$y\x1B[20;10R\x1B]11;rgb:1111/1111/1111\x07\x1B[?64;1;2c\x1B]10;rgb:eeee/eeee/eeee\x1B\\\x1B[?7u",
            );
            let mut tty = tty_with_buffered_input(&input);
            let mut buffer = Vec::new();

            let probe = read_startup_probe(
                &mut tty,
                Duration::from_secs(/*secs*/ 1),
                StartupKeyboardEnhancementProbe::Query,
                /*query_identity*/ false,
                /*probe_kitty_graphics*/ false,
                &mut buffer,
            )
            .expect("read terminal responses after buffered typeahead");

            assert_eq!(
                probe,
                StartupProbe {
                    alternate_scroll_enabled: Some(false),
                    cursor_position: Some(Position { x: 9, y: 19 }),
                    default_colors: Some(DefaultColors {
                        fg: Some((238, 238, 238)),
                        bg: (17, 17, 17),
                    }),
                    keyboard_enhancement_supported: Some(true),
                    prefer_inline_screen: Some(false),
                    implicit_bidi: None,
                    kitty_graphics: false,
                }
            );
            let mut expected_replay = vec![b'x'; 2_048];
            expected_replay.extend_from_slice(b"\x1B[20;10R\x1B[?64;1;2c\x1B[?7u");
            let parsed = parse_startup_input(
                &buffer, /*probe_kitty_graphics*/ false, /*probe_bidi*/ false,
            );
            assert_eq!(
                (parsed.replay, parsed.kitty_graphics, parsed.implicit_bidi),
                (expected_replay, false, None)
            );
            assert!(!parsed.pending_color_replies.foreground);
            assert!(!parsed.pending_color_replies.background);
        }

        #[test]
        fn startup_probe_finds_valid_responses_after_many_incomplete_sequences() {
            let mut input = Vec::new();
            for _ in 0..2_048 {
                input.extend_from_slice(b"\x1b[?");
            }
            input.extend_from_slice(b"\x1b[20;10R\x1b[?64;1;2c\x1b[?7u");

            assert_eq!(
                parse_cursor_position(&input),
                Some(Position { x: 9, y: 19 })
            );
            assert_eq!(
                parse_keyboard_enhancement_support(&input),
                KeyboardProbeState::SupportedAndFallback
            );
        }
    }
}

#[cfg(windows)]
#[path = "terminal_probe/windows.rs"]
mod imp;

#[cfg(any(unix, windows, test))]
fn parse_osc_color(buffer: &[u8], slot: u8) -> Option<(u8, u8, u8)> {
    let prefix = format!("\x1B]{slot};");
    let start = find_subslice(buffer, prefix.as_bytes())?;
    let payload_start = start + prefix.len();
    let rest = &buffer[payload_start..];
    let (payload_end, _terminator_len) = osc_payload_end(rest)?;
    let payload = std::str::from_utf8(&rest[..payload_end]).ok()?;
    parse_osc_rgb(payload)
}

#[cfg(any(unix, test))]
fn parse_default_colors(buffer: &[u8]) -> Option<crate::terminal_palette::DefaultColors> {
    let mut replies = crate::terminal_palette::ColorReplies::default();
    for slot in [10, 11] {
        if let Some(rgb) = parse_osc_color(buffer, slot) {
            replies.record(slot, rgb);
        }
    }
    replies.colors()
}

#[cfg(any(unix, windows, test))]
fn osc_payload_end(buffer: &[u8]) -> Option<(usize, usize)> {
    let mut idx = 0;
    while idx < buffer.len() {
        match buffer[idx] {
            0x07 => return Some((idx, 1)),
            0x1B if buffer.get(idx + 1) == Some(&b'\\') => return Some((idx, 2)),
            _ => idx += 1,
        }
    }
    None
}

#[cfg(any(unix, windows, test))]
fn parse_osc_rgb(payload: &str) -> Option<(u8, u8, u8)> {
    match crossterm::style::Color::from_osc_rgb(payload)? {
        crossterm::style::Color::Rgb { r, g, b } => Some((r, g, b)),
        _ => None,
    }
}

#[cfg(any(unix, windows, test))]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(any(unix, windows))]
pub(crate) use imp::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_palette::DefaultColors;
    use pretty_assertions::assert_eq;

    #[test]
    fn parses_osc_colors_with_bel_and_st() {
        assert_eq!(
            parse_osc_color(b"\x1B]10;rgb:ffff/8000/0000\x07", /*slot*/ 10),
            Some((255, 127, 0))
        );
        assert_eq!(
            parse_osc_color(b"\x1B]11;rgba:00/80/ff/ff\x1B\\", /*slot*/ 11),
            Some((0, 128, 255))
        );
    }

    #[test]
    fn parses_one_to_four_digit_color_components() {
        assert_eq!(parse_osc_rgb("rgb:f/e/d"), Some((255, 238, 221)));
        assert_eq!(parse_osc_rgb("rgb:00/80/ff"), Some((0, 128, 255)));
        assert_eq!(parse_osc_rgb("rgb:fff/800/000"), Some((255, 127, 0)));
        assert_eq!(
            parse_osc_rgb("rgba:ffff/8000/0000/ffff"),
            Some((255, 127, 0))
        );
        assert_eq!(parse_osc_rgb("rgb:fffff/0/0"), None);
    }

    #[test]
    fn parses_default_colors_from_one_buffer() {
        assert_eq!(
            parse_default_colors(b"\x1B]10;rgb:eeee/eeee/eeee\x1B\\\x1B]11;rgb:1111/1111/1111\x07"),
            Some(DefaultColors {
                fg: Some((238, 238, 238)),
                bg: (17, 17, 17)
            })
        );
        assert_eq!(
            parse_default_colors(b"\x1B]11;rgb:1111/1111/1111\x07\x1B]10;rgb:eeee/eeee/eeee\x1B\\"),
            Some(DefaultColors {
                fg: Some((238, 238, 238)),
                bg: (17, 17, 17)
            })
        );
        assert_eq!(
            parse_default_colors(b"\x1B]10;rgb:eeee/eeee/eeee\x1B\\"),
            None
        );
    }

    #[test]
    fn ignores_malformed_or_partial_default_color_responses() {
        assert_eq!(
            parse_default_colors(b"\x1B]10;rgb:eeee/eeee/eeee\x1B\\\x1B]11;rgb:nope\x07"),
            None
        );
        assert_eq!(
            parse_default_colors(b"\x1B]10;rgb:eeee/eeee/eeee\x1B\\\x1B]11;rgb:11/11/11/11\x07"),
            None
        );
        assert_eq!(
            parse_default_colors(b"\x1B]10;rgb:eeee/eeee/eeee\x1B\\\x1B]11;rgb:1111/1111/1111"),
            None
        );
    }

    #[test]
    fn parses_default_colors_with_unrelated_bytes() {
        assert_eq!(
            parse_default_colors(
                b"typed\x1B]10;rgb:eeee/eeee/eeee\x1B\\noise\x1B]11;rgb:1111/1111/1111\x07"
            ),
            Some(DefaultColors {
                fg: Some((238, 238, 238)),
                bg: (17, 17, 17),
            })
        );
    }
}
