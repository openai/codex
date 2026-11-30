use std::io;
use std::io::stdout;

use ratatui::backend::CrosstermBackend;
use ratatui::layout::Position;
use ratatui::layout::Size;

use super::Tui;
use super::terminal_stderr::TerminalStderrGuard;
use crate::clipboard_copy::worker::ClipboardWorker;
use crate::custom_terminal::Terminal;

pub(crate) fn record_frame_requests(
    tui: &mut Tui,
) -> tokio::sync::mpsc::UnboundedReceiver<std::time::Instant> {
    let (requester, requests) = super::FrameRequester::test_channel();
    tui.frame_requester = requester;
    requests
}

pub(crate) fn make_test_tui() -> io::Result<Tui> {
    make_test_tui_with_size(Size::new(/*width*/ 80, /*height*/ 24))
}

pub(crate) fn make_test_tui_with_size(size: Size) -> io::Result<Tui> {
    let backend = CrosstermBackend::new(stdout());
    let terminal = Terminal::with_screen_size_and_cursor_position_for_test(
        backend,
        size,
        Position { x: 0, y: 0 },
    );
    let stderr_guard = TerminalStderrGuard::install()?;
    let mut tui = Tui::new(
        terminal,
        /*enhanced_keys_supported*/ false,
        stderr_guard,
    );
    tui.clipboard = ClipboardWorker::in_memory(tui.frame_requester());
    Ok(tui)
}
