//! Retained state for TUI conversations.
use super::*;

#[derive(Default)]
pub(super) struct BackendThreads {
    pub(super) overview: agents_overview::OverviewThreads,
    pub(super) thread_event_channels: HashMap<ThreadId, ThreadEventChannel>,
    pub(super) thread_event_listener_tasks: HashMap<ThreadId, JoinHandle<()>>,
    pub(super) agent_navigation: AgentNavigationState,
    /// In-flight remote selections; confirmed settings live in each task's server snapshot.
    pub(super) pending_server_profiles: HashMap<ThreadId, PermissionProfileSelection>,
    pub(super) side_threads: HashMap<ThreadId, SideThreadState>,
    pub(super) sidebars: HashMap<Option<ThreadId>, sidebar::SidebarPane>,
    /// A parked parent view survives child cleanup until its own replay finishes.
    pub(super) side_companions: HashMap<ThreadId, SideCompanion>,
    pub(super) abandoned_side_threads: HashSet<ThreadId>,
    pub(super) pending_realtime_speech_replay: HashMap<ThreadId, Vec<(String, ThreadItemPayload)>>,
    pub(super) pending_realtime_transcript_replay:
        HashMap<ThreadId, VecDeque<crate::chatwidget::RealtimeTranscriptRecord>>,
    pub(super) realtime_replay_order: VecDeque<ThreadId>,
    pub(super) background_voice_error: Option<(ThreadId, String)>,
    pub(super) temporary_structured_requests: HashMap<
        ThreadId,
        (
            crate::temporary_structured_request::TemporaryThreadKind,
            mpsc::UnboundedSender<ServerNotification>,
        ),
    >,
    pub(super) pending_thread_titles:
        HashMap<(ThreadId, ThreadTitleDestination), CancellationToken>,
    pub(super) pending_app_server_requests: PendingAppServerRequests,
    pub(super) dynamic_tool_tasks: HashMap<
        (
            crate::backend_id::BackendId,
            codex_app_server_protocol::RequestId,
        ),
        dynamic_tool_tasks::DynamicToolTask,
    >,
    pub(super) turn_tips: turn_tips::TurnTips,
}
