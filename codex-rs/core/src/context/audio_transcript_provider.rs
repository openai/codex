//! Host-provided file-audio transcripts for one Core thread.

use std::sync::Arc;

type FileAudioTranscriptLookup = dyn Fn(&str) -> Option<Arc<str>> + Send + Sync;

/// Reads host-owned user-audio transcripts for capture in Core history.
///
/// The host preloads required typed-user-input transcripts before submitting
/// them and owns fetching, caching, authorization, and storage policy. Core
/// only reads that cache synchronously while admitting the user input and
/// persists the returned text without applying another size limit, so the
/// host must bound transcript size before caching it.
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
