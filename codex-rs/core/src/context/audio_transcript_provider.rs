//! Host-provided transcripts for newly admitted recordings. The host owns
//! authorization, network requests and time limits. Replay only reads history.

use std::sync::Arc;

use codex_model_provider::ModelProvider;
use codex_utils_audio::PreparedAudio;
use futures::future::BoxFuture;

use crate::config::Config;

type FileAudioTranscriptLookup = dyn Fn(&str) -> Option<Arc<str>> + Send + Sync;
type PrepareTranscriber = dyn for<'a> Fn(AudioTranscriptContext<'a>) -> BoxFuture<'a, Option<AudioTranscriber>>
    + Send
    + Sync;

pub struct AudioTranscriptContext<'a> {
    pub config: &'a Config,
    pub provider: &'a dyn ModelProvider,
}

/// Resolve the admitted clips in a single batch. Fill each matching slot as it
/// completes so an interruption preserves earlier results. Silence is Some("").
pub type AudioTranscriber = Box<
    dyn for<'a> FnOnce(Vec<PreparedAudio>, &'a mut [Option<Arc<str>>]) -> BoxFuture<'a, ()> + Send,
>;

pub struct AudioTranscriptProvider {
    get: Option<Box<FileAudioTranscriptLookup>>,
    pub(crate) prepare: Option<Box<PrepareTranscriber>>,
}

impl AudioTranscriptProvider {
    /// File hosts preload transcripts before submission or attachment upload.
    pub fn new<G>(get: G) -> Self
    where
        G: Fn(&str) -> Option<Arc<str>> + Send + Sync + 'static,
    {
        Self {
            get: Some(Box::new(get)),
            prepare: None,
        }
    }

    /// Return None for ineligible threads before Core budgets any tool output.
    pub fn with_transcriber<F>(prepare: F) -> Self
    where
        F: for<'a> Fn(AudioTranscriptContext<'a>) -> BoxFuture<'a, Option<AudioTranscriber>>
            + Send
            + Sync
            + 'static,
    {
        Self {
            get: None,
            prepare: Some(Box::new(prepare)),
        }
    }

    pub(crate) fn has_file_lookup(&self) -> bool {
        self.get.is_some()
    }

    pub fn get_transcript_for_file_id(&self, file_id: &str) -> Option<Arc<str>> {
        self.get.as_ref()?(file_id)
    }
}
