//! Converts completed audio transcripts into ordinary, source-attributed conversation evidence.
//! Transcripts participate in the same delta selection and budgets as other messages and tool results.

use crate::ConversationTranscriptEntry;
use crate::ConversationTranscriptEntryKind;
use crate::ConversationTranscriptOptions;
use crate::TranscriptContent;

/// Transcript evidence paired with its original recording source by the host.
/// For tool results, a missing excerpt signals that completed speech exceeded the budget.
#[derive(Clone, Copy)]
pub enum AudioTranscript<'a> {
    /// Speech from audio submitted on a user turn.
    UserInput { turn_id: &'a str, text: &'a str },
    /// A mixed prompt includes a recording outside the host's transcription scope.
    UnavailableUserInput { turn_id: &'a str },
    /// Speech from audio returned by a tool call.
    ToolOutput {
        call_id: &'a str,
        text: Option<&'a str>,
    },
    /// Speech supplied by a named tool result without a preceding call.
    StandaloneToolOutput {
        namespace: Option<&'a str>,
        tool_name: &'a str,
        text: Option<&'a str>,
    },
}

pub(crate) fn collect_audio_transcript(
    transcript: AudioTranscript<'_>,
    options: &ConversationTranscriptOptions,
) -> Option<ConversationTranscriptEntry> {
    let (kind, text) = match transcript {
        AudioTranscript::UserInput { turn_id, text } => (
            ConversationTranscriptEntryKind::UserAudioTranscript(format!(
                "audio transcript (recording submitted on user turn {turn_id:?})"
            )),
            Some(text),
        ),
        AudioTranscript::UnavailableUserInput { turn_id } => (
            ConversationTranscriptEntryKind::UserAudioTranscript(format!(
                "audio unavailable (recording submitted on user turn {turn_id:?})"
            )),
            Some("At least one recording on this turn has no transcript."),
        ),
        AudioTranscript::ToolOutput { call_id, text } if options.include_tool_outputs => (
            ConversationTranscriptEntryKind::ToolAudioTranscript(format!(
                "tool audio transcript (call {call_id:?})"
            )),
            text,
        ),
        AudioTranscript::StandaloneToolOutput {
            namespace,
            tool_name,
            text,
        } if options.include_tool_outputs => {
            let qualified_name = match namespace {
                Some(namespace) => format!("{namespace}.{tool_name}"),
                None => tool_name.to_owned(),
            };
            (
                ConversationTranscriptEntryKind::ToolAudioTranscript(format!(
                    "tool audio transcript (tool {qualified_name:?})"
                )),
                text,
            )
        }
        AudioTranscript::ToolOutput { .. } | AudioTranscript::StandaloneToolOutput { .. } => {
            return None;
        }
    };
    let text = text.unwrap_or(
        "[Transcript omitted for additional tool audio because the result reached its transcript budget.]",
    );
    if text.trim().is_empty() {
        return None;
    }

    Some(ConversationTranscriptEntry {
        kind,
        original_bytes: text.len(),
        content: TranscriptContent::Text(text.to_owned()),
        // A transcription is distinct evidence from the original user message.
        retained_source: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn tool_audio_budget_omissions_are_visible_and_silence_is_ignored() {
        let options = ConversationTranscriptOptions::default();
        let call_id = "recordings";
        let omitted = collect_audio_transcript(
            AudioTranscript::ToolOutput {
                call_id,
                text: None,
            },
            &options,
        )
        .expect("Guardian evidence for the omitted transcript");
        assert_eq!(
            omitted.kind,
            ConversationTranscriptEntryKind::ToolAudioTranscript(
                "tool audio transcript (call \"recordings\")".to_owned()
            ),
        );
        assert!(
            matches!(omitted.content, TranscriptContent::Text(text) if text.contains("reached its transcript budget"))
        );
        assert!(
            collect_audio_transcript(
                AudioTranscript::ToolOutput {
                    call_id,
                    text: Some("")
                },
                &options,
            )
            .is_none()
        );
    }
}
