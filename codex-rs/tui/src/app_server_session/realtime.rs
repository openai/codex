//! App-server signaling for TUI-owned realtime WebRTC sessions.

use super::AppServerSession;
use super::ThreadParamsMode;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadRealtimeAppendSpeechParams;
use codex_app_server_protocol::ThreadRealtimeAppendSpeechResponse;
use codex_app_server_protocol::ThreadRealtimeStartParams;
use codex_app_server_protocol::ThreadRealtimeStartResponse;
use codex_app_server_protocol::ThreadRealtimeStartTransport;
use codex_app_server_protocol::ThreadRealtimeStopParams;
use codex_app_server_protocol::ThreadRealtimeStopResponse;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RealtimeConversationVersion;
use codex_protocol::protocol::RealtimeOutputModality;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use uuid::Uuid;

impl AppServerSession {
    pub(crate) async fn thread_realtime_start(
        &mut self,
        thread_id: ThreadId,
        call_id: String,
        voice_session_id: Uuid,
        is_live_ga: bool,
    ) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ThreadRealtimeStartResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadRealtimeStart {
                request_id,
                params: ThreadRealtimeStartParams {
                    thread_id: thread_id.to_string(),
                    // With a local or remote app server, the TUI sends the final answer via
                    // appendSpeech. Cloud skips this thread-scoped request because it cannot
                    // target a specific call. Let Core forward both progress and the final
                    // answer over the Cloud call's sideband.
                    client_managed_handoffs: Some(
                        self.thread_params_mode() != ThreadParamsMode::Cloud,
                    ),
                    delegation_ack_filler: None,
                    flush_transcript_tail_on_session_end: is_live_ga.then_some(true),
                    codex_responses_as_items: None,
                    codex_response_item_prefix: None,
                    codex_response_handoff_mode: None,
                    backend_reasoning_status: false,
                    codex_response_handoff_channel_prefixes: None,
                    model: None,
                    output_modality: RealtimeOutputModality::Audio,
                    include_startup_context: Some(false),
                    initial_items: None,
                    realtime_start_instructions: None,
                    realtime_end_instructions: None,
                    prompt: None,
                    realtime_session_id: Some(call_id.clone()),
                    voice_session_id: Some(voice_session_id.to_string()),
                    transport: Some(ThreadRealtimeStartTransport::ExistingCall {
                        // The TUI owns the peer connection and has already negotiated this call.
                        call_id,
                        use_voice_backend_observer: is_live_ga,
                    }),
                    version: Some(RealtimeConversationVersion::V3),
                },
            })
            .await
            .wrap_err("thread/realtime/start failed in TUI")?;
        Ok(())
    }

    pub(crate) async fn thread_realtime_stop(&mut self, thread_id: ThreadId) -> Result<()> {
        let request_id = self.next_request_id();
        Self::stop_realtime_on(&self.request_handle, request_id, thread_id).await
    }

    pub(crate) async fn stop_realtime_on(
        handle: &AppServerRequestHandle,
        request_id: RequestId,
        thread_id: ThreadId,
    ) -> Result<()> {
        let _: ThreadRealtimeStopResponse = handle
            .request_typed(ClientRequest::ThreadRealtimeStop {
                request_id,
                params: ThreadRealtimeStopParams {
                    thread_id: thread_id.to_string(),
                },
            })
            .await
            .wrap_err("thread/realtime/stop failed in TUI")?;
        Ok(())
    }

    pub(crate) async fn thread_realtime_append_speech(
        &mut self,
        thread_id: ThreadId,
        text: String,
    ) -> Result<()> {
        let request_id = self.next_request_id();
        let _: ThreadRealtimeAppendSpeechResponse = self
            .request_handle
            .request_typed(ClientRequest::ThreadRealtimeAppendSpeech {
                request_id,
                params: ThreadRealtimeAppendSpeechParams {
                    thread_id: thread_id.to_string(),
                    text,
                },
            })
            .await
            .wrap_err("thread/realtime/appendSpeech failed in TUI")?;
        Ok(())
    }
}
