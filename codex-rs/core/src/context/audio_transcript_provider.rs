//! Host-provided file-audio transcripts for one Core thread.

use std::sync::Arc;

type FileAudioTranscriptLookup = dyn Fn(&str) -> Option<Arc<str>> + Send + Sync;

/// Reads host-owned file-audio transcripts for capture in Core history.
///
/// The host owns fetching, caching, authorization, and storage policy. It
/// preloads typed user input before submission and file-backed tool audio
/// before the attachment store returns its file ID. Core reads that cache
/// synchronously while recording history. An empty transcript is a completed
/// result. The host must bound transcript size before caching it.
pub struct AudioTranscriptProvider {
    get: Box<FileAudioTranscriptLookup>,
}

impl AudioTranscriptProvider {
    pub fn new<G>(get: G) -> Self
    where
        G: Fn(&str) -> Option<Arc<str>> + Send + Sync + 'static,
    {
        Self { get: Box::new(get) }
    }

    pub fn get_transcript_for_file_id(&self, file_id: &str) -> Option<Arc<str>> {
        (self.get)(file_id)
    }
}
