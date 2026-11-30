//! Per-TUI clipboard storage. Requests take effect inline, while the UI still
//! observes their completion through the worker's normal polling path.

use super::Backend;
use super::ClipboardWorker;
use super::CopyDestination;
use super::CopyStatus;
use super::FrameRequester;
use super::PasteSource;
use super::Request;
use super::Response;
use std::sync::Arc;
use std::sync::mpsc;

pub(super) struct MemoryClipboard {
    clipboard: Arc<str>,
    primary: Arc<str>,
    responses: mpsc::Sender<Response>,
    pub(super) frames: FrameRequester,
}

impl ClipboardWorker {
    pub(crate) fn in_memory(frames: FrameRequester) -> Self {
        let (sender, responses) = mpsc::channel();
        let mut worker = Self::default();
        worker.backend = Backend::InMemory(MemoryClipboard {
            clipboard: Arc::default(),
            primary: Arc::default(),
            responses: sender,
            frames,
        });
        worker.responses = Some(responses);
        worker
    }

    pub(crate) fn copied_text(&self, source: PasteSource) -> &str {
        let Backend::InMemory(clipboard) = &self.backend else {
            panic!("expected an in-memory clipboard");
        };
        clipboard.text(source)
    }
}

impl MemoryClipboard {
    fn text(&self, source: PasteSource) -> &str {
        match source {
            PasteSource::Clipboard => &self.clipboard,
            PasteSource::Primary => &self.primary,
        }
    }

    pub(super) fn handle(&mut self, request: Request) {
        match request {
            Request::WarmTextReader => return,
            Request::Copy {
                text,
                destination,
                setup,
                ..
            } => {
                let result = setup.begin_delivery().map(|()| {
                    if let Some(primary) = destination.primary_text(&text) {
                        self.primary = Arc::clone(primary);
                    }
                    if destination == CopyDestination::Primary {
                        CopyStatus::Unconfirmed
                    } else {
                        self.clipboard = text;
                        CopyStatus::Confirmed
                    }
                });
                self.responses
                    .send(Response {
                        result,
                        terminal_sequence: None,
                    })
                    .unwrap();
            }
            Request::Read {
                source, response, ..
            } => response.send(Ok(self.text(source).to_owned())).unwrap(),
        }
        self.frames.schedule_frame();
    }
}
