//! Prepare saved-thread attachment before replacing the active conversation UI.
//!
//! Stored-backend preparation leaves active settings unchanged; active-backend resume retains its
//! eager preference refresh. Neither detaches the active thread or replaces its composer. The
//! prepared result retains the connection identity and any provider error for read-only history.

use super::*;
use crate::app_server_session::HistoryHydrationScope;
use crate::app_server_session::thread_blocks_direct_input;
use crate::backend_id::BackendId;
use codex_app_server_client::CloudRecoveryRelease;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ThreadItem;
use codex_config::config_toml::is_reserved_model_provider_id;
use std::io;
use tokio_util::task::AbortOnDropHandle;

/// Settings retained for a backend that is not currently displayed.
#[derive(Clone)]
pub(super) struct BackendSettings {
    pub(super) config: Config,
    pub(super) local_settings: crate::local_settings::LocalSettings,
    pub(super) target: AppServerTarget,
    pub(super) runtime: RuntimeOverrides,
}

/// Interactive overrides belong to the backend where they were selected. Launch flags
/// remain on App. Stage a snapshot so a failed switch leaves the current choices intact.
#[derive(Clone, Default)]
pub(super) struct RuntimeOverrides {
    pub(super) working_directory: Option<PathBuf>,
    pub(super) approval_policy: Option<RuntimeApprovalPolicyOverride>,
    pub(super) approvals_reviewer: Option<ApprovalsReviewer>,
    pub(super) permission_profile: Option<RuntimePermissionProfileOverride>,
}

pub(super) fn needs_remote_provider_config(mode: crate::ThreadParamsMode, provider: &str) -> bool {
    mode == crate::ThreadParamsMode::Remote && !is_reserved_model_provider_id(provider)
}

/// The settings source for a resume attempt.
///
/// The active source may refresh the displayed conversation's settings eagerly. A stored backend
/// is refreshed without adopting its settings until attachment succeeds.
#[derive(Clone, Copy)]
pub(super) enum ResumeSource<'a> {
    Active,
    /// A direct switch may proceed only if it does not take over the terminal.
    DuringTurn,
    Backend(&'a BackendSettings),
}

impl ResumeSource<'_> {
    pub(super) fn runtime_overrides(self, app: &App) -> RuntimeOverrides {
        match self {
            Self::Active | Self::DuringTurn => app.runtime_overrides(),
            Self::Backend(settings) => settings.runtime.clone(),
        }
    }
}

pub(super) struct PreparedResume {
    pub(super) backend_id: crate::backend_id::BackendId,
    pub(super) config: Config,
    pub(super) local_settings: crate::local_settings::LocalSettings,
    pub(super) thread: AppServerStartedThread,
    pub(super) restored_blank_session: bool,
    pub(super) view: ThreadOpenState,
}

const CLOUD_REQUEST_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 15);

/// Check saved headers for this restored turn even if newer turns are live.
/// Attachment loss or replacing the widget cancels this read.
pub(super) async fn confirm_cloud_idle(
    owner: BackendId,
    handle: codex_app_server_client::CloudRequestHandle,
    id: ThreadId,
    turn_id: String,
) -> crate::chatwidget::CloudIdleCheck {
    tokio::time::sleep(Duration::from_millis(/*millis*/ 500)).await;
    let mut delay = Duration::from_secs(/*secs*/ 5);
    let result = loop {
        let probe = handle.probe_restored_turn(id.to_string(), &turn_id, CLOUD_REQUEST_TIMEOUT);
        match tokio::time::timeout(CLOUD_REQUEST_TIMEOUT, probe).await {
            Ok(Ok(Some(refresh))) => break Ok(refresh),
            Ok(Ok(None)) | Err(_) => {}
            Ok(Err(error)) => {
                let error = cloud_history_error(error);
                if !matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted | io::ErrorKind::TimedOut
                ) {
                    break Err(error);
                }
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(/*secs*/ 30));
    };
    (owner, id, turn_id, result)
}

fn cloud_history_error(error: TypedRequestError) -> io::Error {
    match error {
        TypedRequestError::Transport { source, .. } => source,
        TypedRequestError::Server { source, .. } => io::Error::other(source.message),
        TypedRequestError::Deserialize { .. } => io::Error::other(REOPEN_CLOUD_THREAD),
    }
}

const REOPEN_CLOUD_THREAD: &str = "Cloud stream ended. Reopen the conversation to reconnect.";

#[derive(Debug, thiserror::Error)]
enum CloudHistoryCheck {
    #[error("Cloud history is still catching up to a live reply.")]
    PendingReply,
    #[error("Cloud could not restore the reply stream in time. Your draft is still here.")]
    LockTimedOut,
    #[error(
        "Cloud conversation history is unavailable. Sending is paused and your draft is saved here."
    )]
    Unavailable,
}

#[derive(PartialEq)]
enum ResumePhase {
    Preparing,
    Installing,
    InstallInterruptedByNavigation,
}

pub(super) struct CloudResume {
    pub(super) backend_id: BackendId,
    pub(super) thread_id: ThreadId,
    store: Arc<Mutex<super::thread_events::ThreadEventStore>>,
    _input_hold: Arc<()>,
    phase: ResumePhase,
    pub(super) task: AbortOnDropHandle<CloudResumeOutcome>,
}

impl CloudResume {
    pub(super) fn installing(&self) -> bool {
        self.phase != ResumePhase::Preparing
    }
}

pub(super) type CloudResumeOutcome = Result<(
    Box<(
        AppServerStartedThread,
        crate::app_server_session::AttachmentMetadata,
        std::collections::HashSet<String>,
        crate::chatwidget::CloudReplayCorrections,
    )>,
    Option<CloudRecoveryRelease>,
)>;

/// The header and items are separate projections. An earlier message (even a final
/// before a stop-hook retry) can look complete while the last reply is still missing.
fn confirmed_turn_ready(turn: &Turn, last_sample: bool) -> bool {
    if turn.status != TurnStatus::Completed {
        return turn.status != TurnStatus::InProgress;
    }
    if !last_sample {
        return false;
    }
    // Empty and untimed replies are valid history. Reject a positively unfinished item.
    let Some((reply, _)) =
        crate::chatwidget::final_agent_message(turn, /*realtime_delegated*/ true)
    else {
        return true;
    };
    turn.items.iter().any(|item| {
        item.id() == reply.id() && (item.completed_at_ms.is_some() || item.started_at_ms.is_none())
    })
}

struct VisibleReply<'a> {
    turn_id: &'a str,
    id: &'a str,
    text: &'a str,
    started: Option<&'a ThreadItem>,
    streaming: bool,
    neighbors: Option<&'a HashMap<String, usize>>,
}

/// Refresh a provisional reply from Cloud, or retain its position while it may still be streaming.
fn restore_visible_reply(
    turns: &mut [Turn],
    reply: VisibleReply<'_>,
    exhausted: bool,
    allow_local: bool,
    order: &HashMap<String, (usize, String, bool, bool)>,
    corrected: &mut crate::chatwidget::CloudReplayCorrections,
) -> bool {
    let VisibleReply {
        turn_id,
        id,
        text: visible,
        started,
        streaming,
        neighbors,
    } = reply;
    let has_older_items = turns
        .iter()
        .take_while(|t| t.id != turn_id)
        .any(|t| !t.items.is_empty());
    let Some(turn) = turns.iter_mut().find(|t| t.id == turn_id) else {
        return !streaming && neighbors.is_none();
    };
    let running = turn.status == TurnStatus::InProgress;
    let interrupted = turn.status == TurnStatus::Interrupted;
    let local_fragments = &mut corrected.local_fragments;
    let existing = turn.items.iter().position(|row| row.id() == id);
    let index = if let Some(index) = existing {
        let row = &turn.items[index];
        // A prefix without a completion may still lag behind a local fragment.
        if interrupted
            && (neighbors.is_some() || row.started_at_ms.is_none())
            && row.completed_at_ms.is_none()
            && let ThreadItemPayload::AgentMessage { text, .. } = &row.payload
            && visible.starts_with(text.as_str())
        {
            local_fragments.insert(id.to_owned(), Some(row.clone()));
        } else if !streaming {
            return true;
        }
        index
    } else {
        let mut row = started.cloned().unwrap_or_else(|| {
            ThreadItem::untimed(ThreadItemPayload::AgentMessage {
                file_environment: None,
                id: id.to_owned(),
                text: String::new(),
                moderation: None,
                phase: None,
                delivery: None,
                memory_citation: None,
                questions: None,
                intelligent_ui: None,
            })
        });
        if !running && let ThreadItemPayload::AgentMessage { questions, .. } = &mut row.payload {
            *questions = None;
        }
        let rank = |other: &str| match neighbors {
            Some(ranks) => ranks.get(other).copied(),
            None => order.get(other).map(|row| row.0),
        };
        let position = rank(id);
        let earlier = |other: &ThreadItem| {
            if let Some((a, b)) = rank(other.id()).zip(position) {
                return Some(a < b);
            }
            let (a, b) = (other.started_at_ms?, row.started_at_ms?);
            (a != b).then_some(a < b)
        };
        // A later saved steer or final can supersede the fragment. Only a complete
        // read of this turn can disprove an unfinished reply, never a completed one.
        let prompt =
            |row: &ThreadItem| matches!(row.payload, ThreadItemPayload::UserMessage { .. });
        let steered = turn
            .items
            .iter()
            .any(|row| prompt(row) && earlier(row) == Some(false));
        let superseded = if turn.status == TurnStatus::Completed {
            let answer =
                crate::chatwidget::final_agent_message(turn, /*realtime_delegated*/ true)
                    .map(|(item, _)| item.id());
            let mut replies = turn.items.iter().rev().take_while(|row| !prompt(row));
            replies.any(|item| {
                Some(item.id()) == answer
                    && earlier(item) != Some(true)
                    && match (row.started_at_ms, item.completed_at_ms) {
                        (Some(start), Some(end)) => start <= end,
                        (None, Some(_)) => steered || earlier(item) == Some(false),
                        // Legacy finals have neither timestamp.
                        (_, None) => steered && item.started_at_ms.is_none(),
                    }
            })
        } else {
            running && steered
        };
        if superseded {
            if !allow_local || order.get(id).is_none_or(|row| row.1 != turn_id) {
                return false;
            }
            // A reply can arrive live even when the steer receipts are missing.
            let next = turn
                .items
                .iter()
                .filter(|row| earlier(row) == Some(false))
                .find_map(|row| match &row.payload {
                    ThreadItemPayload::UserMessage { id, client_id, .. } => {
                        Some(client_id.as_ref().unwrap_or(id).clone())
                    }
                    ThreadItemPayload::AgentMessage { id, .. } => Some(id.clone()),
                    _ => None,
                });
            corrected
                .discarded_fragments
                .insert(id.to_owned(), (turn_id.to_owned(), next));
            return true;
        }
        if interrupted && allow_local {
            local_fragments.insert(id.to_owned(), None);
        } else if !streaming && !interrupted {
            return neighbors.is_none();
        } else if !running {
            return false;
        }
        // Only a retained fragment needs an exact position between known neighbors.
        let items = &turn.items;
        let last = items.iter().rposition(|i| earlier(i) == Some(true));
        let next = items.iter().position(|i| earlier(i) == Some(false));
        let index = last.map_or(0, |i| i + 1);
        // Before the oldest loaded item, the saved completion may still be behind
        // the cursor. A provisional row there would hide it from later pagination.
        if (!exhausted && !has_older_items && index == 0) || index != next.unwrap_or(items.len()) {
            return false;
        }
        turn.items.insert(index, row);
        index
    };
    let row = &mut turn.items[index];
    let ThreadItemPayload::AgentMessage { text, .. } = &mut row.payload else {
        return false;
    };
    if turn.status == TurnStatus::Completed
        && row.started_at_ms.is_some()
        && row.completed_at_ms.is_none()
    {
        return false;
    }
    if row.completed_at_ms.is_some() || text.as_str() == visible {
        return true;
    }
    if existing.is_none() || visible.starts_with(text.as_str()) {
        visible.clone_into(text);
        return running || turn.status == TurnStatus::Interrupted;
    }
    text.starts_with(visible) || (!running && row.started_at_ms.is_none())
}

impl App {
    pub(super) fn runtime_overrides(&self) -> RuntimeOverrides {
        RuntimeOverrides {
            working_directory: self.runtime_working_directory_override.clone(),
            approval_policy: self.runtime_approval_policy_override,
            approvals_reviewer: self.runtime_approvals_reviewer_override,
            permission_profile: self.runtime_permission_profile_override.clone(),
        }
    }

    pub(super) fn adopt_runtime_overrides(&mut self, runtime: RuntimeOverrides) {
        self.runtime_working_directory_override = runtime.working_directory;
        self.runtime_approval_policy_override = runtime.approval_policy;
        self.runtime_approvals_reviewer_override = runtime.approvals_reviewer;
        self.runtime_permission_profile_override = runtime.permission_profile;
    }

    fn interrupted_replies(&self) -> impl Iterator<Item = ((&str, &str), &str)> {
        self.transcript_cells.iter().filter_map(|cell| {
            let agent = cell
                .as_any()
                .downcast_ref::<history_cell::AgentMarkdownCell>()
                .filter(|cell| cell.completed_item_id.is_none())?;
            let (turn, id) = agent.interrupted_item.as_ref()?;
            Some(((turn.as_str(), id.as_str()), cell.copy_source()?))
        })
    }

    pub(super) fn start_cloud_resume(&mut self, app_server: &AppServerSession) {
        let backend_id = app_server.backend_id();
        let Some(thread_id) = self.current_displayed_thread_id() else {
            return;
        };
        if self.reconnect.offline || self.reconnect.cloud_resume.is_some() {
            return;
        }
        let (AppServerRequestHandle::Cloud(handle), Some(channel)) = (
            app_server.request_handle(),
            self.threads.thread_event_channels.get(&thread_id),
        ) else {
            return;
        };
        let partials = self
            .interrupted_replies()
            .map(|((_, id), _)| (id.to_owned(), None))
            .collect::<HashMap<_, _>>();
        let require_history = self.chat_widget.needs_question_answer_history();
        let steer_turns: std::collections::HashSet<_> = self
            .chat_widget
            .cloud_steer_turns()
            .map(str::to_owned)
            .collect();
        let scan_for_receipt = self.chat_widget.needs_cloud_receipt_scan();
        let admitted = self.chat_widget.admitted_turn_id().map(str::to_owned);
        let confirmed = channel.confirmed_cloud_turn.clone();
        let prior_gap = channel.history_may_be_incomplete;
        let streaming = self.chat_widget.streamed_answers();
        let local_order = self.chat_widget.interrupted_cloud_order().clone();
        let flushed: HashMap<_, _> = self
            .chat_widget
            .flushed_cloud_replies()
            .filter(|(_, id, _)| !streaming.contains_key(*id))
            .map(|(turn, id, text)| (id.to_owned(), (turn.to_owned(), text.to_owned())))
            .collect();
        let mut view = app_server.attachment_view(thread_id);
        let config = self.config.clone();
        let local_settings = self.local_settings.clone();
        let store = Arc::clone(&channel.store);
        self.reconnect.cloud_resume = Some(CloudResume {
            backend_id,
            thread_id,
            store: Arc::clone(&store),
            _input_hold: self.chat_widget.pause_input_for_resume_handoff(),
            phase: ResumePhase::Preparing,
            task: AbortOnDropHandle::new(tokio::spawn(async move {
                let mut started = HashMap::new();
                let (session, latest, active, ended, order, seen, anchor, evidence, buffered) = {
                    let store = tokio::time::timeout(CLOUD_REQUEST_TIMEOUT, store.lock())
                        .await
                        .map_err(|_| CloudHistoryCheck::LockTimedOut)?;
                    let saved = store.turns.iter().flat_map(|turn| {
                        turn.items.iter().map(move |item| {
                            (
                                item.id(),
                                turn.id.as_str(),
                                Some(item),
                                true,
                                item.completed_at_ms.is_some()
                                    || (item.started_at_ms.is_none()
                                        && turn.status == TurnStatus::Completed),
                            )
                        })
                    });
                    // Only completed items with a terminal header can survive a buffer rebase
                    // outside the recovered page. Keep unfinished updates mandatory.
                    let mut buffered = HashMap::new();
                    for event in &store.buffer {
                        if let ThreadBufferedEvent::Notification(n) = event
                            && let ServerNotification::TurnCompleted(n) = n.as_ref()
                            && n.turn.status != TurnStatus::InProgress
                        {
                            buffered.insert(
                                n.turn.id.clone(),
                                (n.turn.clone(), std::collections::BTreeMap::new()),
                            );
                        }
                    }
                    let live = store.buffer.iter().filter_map(|event| {
                        let ThreadBufferedEvent::Notification(event) = event else {
                            return None;
                        };
                        match event.as_ref() {
                            ServerNotification::ItemStarted(n) => Some((
                                n.item.id(),
                                n.turn_id.as_str(),
                                Some(&n.item),
                                !matches!(&n.item.payload, ThreadItemPayload::UserMessage { .. }),
                                false,
                            )),
                            ServerNotification::ItemCompleted(n) => {
                                Some((n.item.id(), n.turn_id.as_str(), Some(&n.item), true, true))
                            }
                            ServerNotification::AgentMessageDelta(n) => {
                                Some((n.item_id.as_str(), n.turn_id.as_str(), None, true, false))
                            }
                            _ => None,
                        }
                    });
                    let mut order = HashMap::new();
                    let mut seen = std::collections::HashSet::new();
                    let mut evidence = partials;
                    let mut anchor = None;
                    for (saved, (id, turn_id, item, rendered, finished)) in saved
                        .map(|row| (true, row))
                        .chain(live.map(|row| (false, row)))
                    {
                        if rendered {
                            seen.insert(id.to_owned());
                        }
                        let next = order.len();
                        let (rank, _, retained, originally_saved) =
                            order.entry(id.to_owned()).or_insert_with(|| {
                                (next, turn_id.to_owned(), !evidence.contains_key(id), saved)
                            });
                        *retained &= saved;
                        let rank = *rank;
                        let Some(item) = item else {
                            // The cell insertion may still be queued behind the disconnect.
                            if store.active_turn_id.is_none() {
                                evidence.entry(id.to_owned()).or_insert(None);
                            }
                            continue;
                        };
                        // Updates to existing saved rows still require confirmation in the page.
                        if !*originally_saved
                            && finished
                            && let Some((_, items)) = buffered.get_mut(turn_id)
                        {
                            items.insert(rank, item.clone());
                            *retained = true;
                        }
                        let reply = matches!(&item.payload, ThreadItemPayload::AgentMessage { .. });
                        if reply || rank == next {
                            anchor = anchor.max(Some((reply, rank, id)));
                        }
                        if reply && finished {
                            evidence.insert(id.to_owned(), Some(item.clone()));
                        } else if reply && (streaming.contains_key(id) || flushed.contains_key(id))
                        {
                            started.insert(id.to_owned(), item.clone());
                        } else if rank == next
                            && matches!(&item.payload, ThreadItemPayload::UserMessage { .. })
                        {
                            evidence.insert(id.to_owned(), None);
                        }
                    }
                    (
                        store
                            .session
                            .clone()
                            .ok_or_else(|| color_eyre::eyre::eyre!(REOPEN_CLOUD_THREAD))?,
                        store.latest_turn_id.clone(),
                        store.active_turn_id.clone(),
                        // Live completion clears the active ID but can leave the saved header
                        // in progress. Recover its terminal status before merging the prefix.
                        store
                            .turns
                            .iter()
                            .filter(|turn| {
                                turn.status == TurnStatus::InProgress
                                    && store.active_turn_id.as_ref() != Some(&turn.id)
                            })
                            .map(|turn| turn.id.clone())
                            .collect::<Vec<_>>(),
                        order,
                        seen,
                        anchor.map(|(_, _, id)| id.to_owned()),
                        evidence,
                        buffered,
                    )
                };
                let live_replies = evidence
                    .values()
                    .flatten()
                    .filter_map(|reply| {
                        let (rank, owner, retained, _) = order.get(reply.id())?;
                        (!retained && active.as_ref() == Some(owner)).then_some((reply, *rank))
                    })
                    .collect::<Vec<_>>();
                let can_retry =
                    !scan_for_receipt && active != confirmed && !live_replies.is_empty();
                let (response, release) = handle
                    .resume_disconnected_thread(
                        thread_id.to_string(),
                        require_history,
                        CLOUD_REQUEST_TIMEOUT,
                    )
                    .await?;
                let Some(response) =
                    response.filter(|r| r.thread.id == session.thread_id.to_string())
                else {
                    color_eyre::eyre::bail!(REOPEN_CLOUD_THREAD);
                };
                // A second loss can interrupt the status check after a newer
                // turn started. Keep the earlier missing completion in this read.
                let superseded = ended.iter().find(|id| !buffered.contains_key(*id));
                let streamed_turns = streaming
                    .values()
                    .chain(flushed.values())
                    .map(|(turn, _)| turn.as_str())
                    .chain(active.as_deref().or(admitted.as_deref()))
                    .chain(confirmed.as_deref())
                    .chain(superseded.map(String::as_str))
                    .collect::<Vec<_>>();
                let known_items = anchor
                    .as_ref()
                    .map(|_| order.keys().map(String::as_str).collect());
                const LAST_SAMPLE_MS: u64 = 1000;
                // Only eager terminal scrollback requires complete history.
                let require_complete = !local_settings.transcript_mode.is_owned()
                    && !view.pages_on_demand(Some(thread_id));
                let mut scan_beyond_viewport = scan_for_receipt;
                let mut samples = [0, 500, LAST_SAMPLE_MS].iter();
                let mut settling = Some([500, LAST_SAMPLE_MS].iter());
                while let Some(&delay_ms) = samples.next() {
                    if delay_ms != 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    // Each check starts at the newest saved turn; the client bounds each page.
                    let mut thread = response.thread.clone();
                    thread.turns.clear();
                    view.hydrate_initial_thread_history(
                        &mut thread,
                        /*turn_cursor*/ None,
                        /*item_cursor*/ None,
                        Some(&config),
                        Some(&local_settings),
                        HistoryHydrationScope::CloudRecovery {
                            anchor: ended
                                .first()
                                .or(confirmed.as_ref())
                                .or(latest.as_ref())
                                .or(admitted.as_ref())
                                .map(String::as_str),
                            streamed_turns: &streamed_turns,
                            known_items: known_items.as_ref(),
                            require_complete,
                            scan_beyond_viewport: require_complete
                                || (scan_beyond_viewport && delay_ms == LAST_SAMPLE_MS),
                        },
                    )
                    .await?;
                    // A final answer sent between attachments can trail its completed header.
                    if delay_ms == LAST_SAMPLE_MS
                        && thread.turns.iter().any(|t| {
                            active.as_ref() == Some(&t.id) && t.status == TurnStatus::Completed
                        })
                        && let Some(tail) = settling.take()
                    {
                        samples = tail;
                        if prior_gap && can_retry {
                            continue;
                        }
                    }
                    // An exhausted page can still predate the interrupted steer receipt.
                    if scan_for_receipt && delay_ms != LAST_SAMPLE_MS {
                        continue;
                    }
                    let exhausted = view.recovery_history_complete(thread_id);
                    let mismatch = |reason: &'static str| {
                        tracing::debug!(%thread_id, delay_ms, exhausted, reason, "Cloud history mismatch");
                    };
                    // A full viewport can hide a fragment boundary or a steer receipt.
                    // Spend the final sample's scan budget looking beyond that viewport.
                    if !exhausted && delay_ms != LAST_SAMPLE_MS {
                        scan_beyond_viewport |=
                            streaming.iter().chain(&flushed).any(|(id, (turn, _))| {
                                match thread.turns.iter().find(|t| t.id == *turn) {
                                    Some(t) => {
                                        t.status == TurnStatus::Interrupted
                                            && !t.items.iter().any(|row| row.id() == id)
                                    }
                                    None => local_order.contains_key(id),
                                }
                            });
                        if scan_beyond_viewport {
                            continue;
                        }
                    }
                    if !exhausted && (require_complete || !view.has_older_history(thread_id)) {
                        mismatch("incomplete history");
                        // A remaining item cursor means we spent the scan budget.
                        // Starting again at the newest item would repeat the same work.
                        if view.has_older_history(thread_id) {
                            break;
                        }
                        continue;
                    }
                    let turns = &mut thread.turns;
                    let mut required = latest
                        .iter()
                        .chain(admitted.iter())
                        .chain(ended.iter().filter(|_| !exhausted));
                    if turns
                        .iter()
                        .any(|t| t.status == TurnStatus::InProgress && ended.contains(&t.id))
                    {
                        mismatch("finished turn still running");
                        continue;
                    }
                    if required.any(|id| {
                        !turns.iter().any(|t| {
                            &t.id == id
                                && (active.is_some()
                                    || admitted.as_ref() == Some(id)
                                    || t.status != TurnStatus::InProgress)
                        })
                    }) {
                        mismatch("required turn missing or stale");
                        continue;
                    }
                    let mut corrected = crate::chatwidget::CloudReplayCorrections::default();
                    let mut complete_turns = std::collections::HashSet::new();
                    for turn in turns.iter().filter(|turn| {
                        let interrupted = turn.status == TurnStatus::Interrupted;
                        let check_steer = interrupted
                            && (exhausted
                                || steer_turns.contains(&turn.id)
                                || (scan_for_receipt && active.as_ref() == Some(&turn.id)));
                        // Leave one sample to recheck a running turn that advanced between reads.
                        (delay_ms == LAST_SAMPLE_MS
                            || (delay_ms > 0 && turn.status == TurnStatus::InProgress))
                            && (interrupted
                                || (turn.status != TurnStatus::Failed && !turn.items.is_empty()))
                            && (check_steer
                                || streaming.iter().chain(&flushed).any(|(id, (owner, _))| {
                                    *owner == turn.id
                                        && !turn.items.iter().any(|row| row.id() == id)
                                }))
                    }) {
                        let mut ignored = Default::default();
                        if view
                            .check_cloud_interrupted_turn(
                                thread_id,
                                turn,
                                exhausted,
                                // Only interrupted turns can confirm whether to retry a steer.
                                match turn.status {
                                    TurnStatus::Interrupted => &mut corrected.steer_receipts,
                                    _ => &mut ignored,
                                },
                            )
                            .await?
                            && (exhausted || !turn.items.is_empty())
                        {
                            complete_turns.insert(turn.id.clone());
                        }
                    }
                    // A missing completion can also make a later delta impossible to place.
                    if delay_ms == LAST_SAMPLE_MS
                        && can_retry
                        && let Some(turn) = turns.last()
                        && turn.status == TurnStatus::InProgress
                        && active.as_ref() == Some(&turn.id)
                        && live_replies.iter().any(|&(reply, rank)| {
                            let Some(item) = turn.items.iter().find(|row| row.id() == reply.id())
                            else {
                                // Older turns can interleave. Require overlap within this turn.
                                return exhausted
                                    || complete_turns.contains(&turn.id)
                                    || turn.items.iter().any(|row| {
                                        order.get(row.id()).is_some_and(|r| r.0 < rank)
                                    });
                            };
                            (item.started_at_ms.is_none() || item.completed_at_ms.is_some())
                                && matches!((&reply.payload, &item.payload),
                                    (ThreadItemPayload::AgentMessage { text: prior, .. },
                                     ThreadItemPayload::AgentMessage { text, .. })
                                    if prior != text && prior.starts_with(text.as_str()))
                        })
                    {
                        return Err(CloudHistoryCheck::PendingReply.into());
                    }
                    if streaming.iter().chain(&flushed).any(|(id, (turn, text))| {
                        let reply = VisibleReply {
                            turn_id: turn,
                            id,
                            text,
                            started: started.get(id),
                            streaming: streaming.contains_key(id),
                            neighbors: local_order.get(id).map(Arc::as_ref),
                        };
                        let allow_local = complete_turns.contains(turn)
                            && !evidence.get(id).is_some_and(Option::is_some);
                        !restore_visible_reply(
                            turns,
                            reply,
                            exhausted,
                            allow_local,
                            &order,
                            &mut corrected,
                        )
                    }) {
                        mismatch("cannot place visible reply");
                        continue;
                    }
                    // A positively unfinished row cannot supersede a completion already shown.
                    for item in turns.iter_mut().flat_map(|turn| &mut turn.items) {
                        if item.started_at_ms.is_some()
                            && item.completed_at_ms.is_none()
                            && matches!(&item.payload, ThreadItemPayload::AgentMessage { .. })
                            && let Some(Some(known)) = evidence.get(item.id())
                        {
                            item.clone_from(known);
                        }
                    }
                    // A running turn may finish before the first restored header,
                    // without a terminal event reaching either attachment.
                    let finishing = active.as_ref().or(admitted.as_ref()).filter(|id| {
                        turns
                            .iter()
                            .any(|turn| &turn.id == *id && turn.status != TurnStatus::InProgress)
                    });
                    if confirmed
                        .iter()
                        .chain(finishing)
                        .chain(superseded)
                        .any(|id| {
                            !turns.iter().any(|turn| {
                                &turn.id == id
                                    && confirmed_turn_ready(turn, delay_ms == LAST_SAMPLE_MS)
                            })
                        })
                    {
                        mismatch("terminal turn not ready");
                        continue;
                    }
                    let loaded: HashMap<_, _> = turns
                        .iter()
                        .flat_map(Turn::item_payloads)
                        .map(|item| (item.id(), item))
                        .collect();
                    // All turns after the first item-bearing turn fall inside the item window.
                    let covered: std::collections::HashSet<_> = turns
                        .iter()
                        .skip_while(|turn| turn.items.is_empty())
                        .skip(1)
                        .map(|turn| turn.id.as_str())
                        .collect();
                    let first = loaded
                        .keys()
                        .filter_map(|id| order.get(*id))
                        .map(|v| v.0)
                        .min();
                    let inside = |id: &str| {
                        let Some((rank, turn_id, retained, _)) = order.get(id) else {
                            // A flushed reply may have outlived its buffered events.
                            return true;
                        };
                        exhausted
                            || !retained
                            || complete_turns.contains(turn_id)
                            || covered.contains(turn_id.as_str())
                            || first.is_some_and(|first| *rank >= first)
                    };
                    if anchor.as_ref().is_some_and(|id| {
                        !corrected.discarded_fragments.contains_key(id)
                            && !loaded.contains_key(id.as_str()) && (first.is_none() || inside(id))
                    }) || evidence.iter().any(|(id, known)| match (known, loaded.get(id.as_str())) {
                            (None, Some(_)) => false,
                            (None, None) if corrected.discarded_fragments.contains_key(id) => false,
                            (Some(known), Some(ThreadItemPayload::AgentMessage { text, .. })) => {
                                matches!(&known.payload, ThreadItemPayload::AgentMessage {text: prior,..}
                                    if prior != text && prior.starts_with(text.as_str()))
                            }
                            _ => inside(id),
                        })
                    {
                        mismatch("missing or shortened item");
                        continue;
                    }
                    // Attach cannot replay a competing answer committed before subscription.
                    // Give partial question history one more sample before restoring local drafts.
                    if !exhausted && require_history && delay_ms == 0 {
                        continue;
                    }
                    if !exhausted {
                        let mut prefix = Vec::new();
                        for (mut turn, items) in buffered.into_values() {
                            turn.items = items
                                .into_values()
                                .filter(|item| !inside(item.id()))
                                .collect();
                            if !turn.items.is_empty() {
                                turn.items_view = codex_app_server_protocol::TurnItemsView::Summary;
                                prefix.push(turn);
                            }
                        }
                        prefix.sort_by_key(|turn| order[turn.items[0].id()].0);
                        super::history_pagination::merge_older_turns(turns, prefix);
                    }
                    let started = AppServerStartedThread {
                        session,
                        blocks_direct_input: thread_blocks_direct_input(&thread),
                        turns: thread.turns,
                        task_tools_available: view.task_tools_available(thread_id),
                    };
                    let resume = (
                        started,
                        view.take_attachment_metadata(thread_id),
                        seen,
                        corrected,
                    );
                    return Ok((Box::new(resume), Some(release)));
                }
                Err(CloudHistoryCheck::Unavailable.into())
            })),
        });
    }

    // Selecting a different attachment can close an in-progress install ACK.
    // Keep its result until the selection succeeds in case the worker already committed it.
    pub(super) fn interrupt_cloud_resume_for_navigation(&mut self) -> bool {
        if let Some(attempt) = self.reconnect.cloud_resume.as_mut()
            && attempt.installing()
        {
            attempt.phase = ResumePhase::InstallInterruptedByNavigation;
            return false;
        }
        self.reconnect.cloud_resume.take().is_some()
    }

    pub(super) async fn finish_cloud_resume(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        mut attempt: CloudResume,
        outcome: CloudResumeOutcome,
    ) -> Result<AppRunControl> {
        let backend_id = attempt.backend_id;
        let thread_id = attempt.thread_id;
        if app_server.backend_id() != backend_id
            || self.current_displayed_thread_id() != Some(thread_id)
            || self.chat_widget.thread_id() != Some(thread_id)
            || !self.chat_widget.thread_stream_disconnected
            || self.reconnect.offline
            || self
                .threads
                .thread_event_channels
                .get(&thread_id)
                .is_none_or(|channel| {
                    !Arc::ptr_eq(&attempt.store, &channel.store)
                        || channel.backend_id.is_some_and(|owner| owner != backend_id)
                })
            || self
                .backend_registry
                .owner(thread_id)
                .is_some_and(|owner| owner != backend_id)
        {
            return Ok(AppRunControl::Continue);
        }

        let result = match outcome {
            Ok((resumed, Some(release))) => {
                attempt.phase = ResumePhase::Installing;
                attempt.task = AbortOnDropHandle::new(tokio::spawn(async move {
                    let restored_turn_id = resumed
                        .0
                        .turns
                        .iter()
                        .rev()
                        .find(|turn| turn.status == TurnStatus::InProgress)
                        .map(|turn| turn.id.clone());
                    release.install(restored_turn_id).await?;
                    Ok((resumed, None))
                }));
                self.reconnect.cloud_resume = Some(attempt);
                return Ok(AppRunControl::Continue);
            }
            Ok((resumed, None)) => Ok(*resumed),
            Err(error) if attempt.installing() => Err(error
                .downcast::<io::Error>()
                .unwrap_or_else(|_| io::Error::other(REOPEN_CLOUD_THREAD))),
            Err(error) => Err(match error.downcast::<TypedRequestError>() {
                Ok(error) => cloud_history_error(error),
                Err(error) => match error.downcast::<CloudHistoryCheck>() {
                    Ok(reason) => io::Error::other(reason),
                    Err(_) => io::Error::other(REOPEN_CLOUD_THREAD),
                },
            }),
        };
        let channel = self.ensure_thread_channel(thread_id);
        channel.mark_history_gap();
        if let Err(error) = result {
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionAborted | io::ErrorKind::TimedOut
            ) || matches!(
                error.get_ref().and_then(|reason| reason.downcast_ref()),
                Some(CloudHistoryCheck::PendingReply)
            ) || (attempt.phase == ResumePhase::InstallInterruptedByNavigation
                && error.kind() == io::ErrorKind::BrokenPipe)
            {
                // The worker backs off before the next Attach. Keep the draft and queue paused.
                self.start_cloud_resume(app_server);
            } else {
                channel.mark_replay_only();
                self.chat_widget.pause_unavailable_thread();
                self.chat_widget.pending_cloud_status =
                    Some(crate::chatwidget::PendingCloudStatus::RecoveryFailed);
                self.chat_widget.add_error_message(error.to_string());
            }
            return Ok(AppRunControl::Continue);
        }
        let (mut thread, mut metadata, mut seen, mut corrected) = result?;
        self.chat_widget.pending_cloud_status = None;
        let mut trimmed_complete = false;
        if app_server.has_older_history(thread_id) {
            let store = attempt.store.lock().await;
            trimmed_complete = app_server.preserve_rendered_history_boundary(
                thread_id,
                &store.turns,
                &seen,
                &mut thread.turns,
                &mut metadata,
            );
        }
        app_server
            .install_attachment_metadata(thread_id, metadata, /*observed_receipt*/ false);
        let (latest, active, turns, corrected) = {
            // A flushed reply can outlive its deltas. Preserve a longer visible
            // prefix in the store, or replay a longer final to correct its cell.
            let partials: HashMap<_, _> = self.interrupted_replies().collect();
            for turn in &mut thread.turns {
                for item in &mut turn.items {
                    if let ThreadItemPayload::AgentMessage { id, text, .. } = &mut item.payload
                        && let Some(&prior) = partials.get(&(turn.id.as_str(), id.as_str()))
                    {
                        if item.completed_at_ms.is_none() && prior.starts_with(text.as_str()) {
                            *text = prior.to_owned();
                        } else if text.as_str() != prior
                            && (item.completed_at_ms.is_some()
                                || (item.started_at_ms.is_none()
                                    && turn.status != TurnStatus::InProgress))
                        {
                            corrected.items.insert(id.clone());
                        }
                    }
                }
            }
            let partial = app_server.has_older_history(thread_id);
            self.scrollback_has_older_history = partial;
            self.transcript_view.history = if partial {
                crate::pager_overlay::TranscriptHistoryState::Partial
            } else {
                crate::pager_overlay::TranscriptHistoryState::Complete
            };
            let channel = self.ensure_thread_channel(thread_id);
            channel.mark_live();
            channel.recovered_cloud_history = true;
            channel.history_may_be_incomplete = false;
            let (latest, active, turns, confirmed) = {
                let mut store = channel.store.lock().await;
                let latest = store.latest_turn_id.clone();
                let active = store.active_turn_id.clone();
                let discarded = &corrected.discarded_fragments;
                for turn in &mut store.turns {
                    if !discarded.is_empty() {
                        turn.items.retain(|row| !discarded.contains_key(row.id()));
                    }
                    if turn.status == TurnStatus::InProgress {
                        corrected.previously_running = Some(turn.id.clone());
                        // A page can finish loading while the replacement is prepared.
                        seen.extend(turn.item_payloads().map(|item| item.id().to_owned()));
                    }
                }
                // The existing cells stay visible. Keep the saved prefix so paging across
                // the new cursor cannot render them a second time.
                if partial && !trimmed_complete {
                    super::history_pagination::merge_older_turns(
                        &mut thread.turns,
                        std::mem::take(&mut store.turns),
                    );
                }
                let mut confirmed = super::thread_events::confirmed_user_message_ids(
                    &thread.turns,
                    store.buffer.iter(),
                );
                confirmed.append(&mut corrected.steer_receipts.confirmed);
                store.set_turns(thread.turns);
                store.discarded_fragments.extend(
                    discarded
                        .iter()
                        .map(|(id, (turn, _))| (id.clone(), turn.clone())),
                );
                store.rebase_buffer_after_session_refresh();
                let turns = store.snapshot().turns;
                // Synthetic rows establish replay order in this view only.
                if !corrected.local_fragments.is_empty() {
                    for turn in &mut store.turns {
                        turn.items.retain_mut(|row| {
                            match corrected.local_fragments.get(row.id()) {
                                Some(None) => false,
                                Some(Some(original)) => {
                                    row.clone_from(original);
                                    true
                                }
                                None => true,
                            }
                        });
                    }
                }
                (latest, active, turns, confirmed)
            };
            self.chat_widget
                .set_task_mentions_enabled(thread.task_tools_available);
            if thread.blocks_direct_input {
                self.chat_widget.set_parent_owned_thread();
            }
            self.chat_widget.reconcile_cloud_input(&confirmed);
            (latest, active, turns, corrected)
        };
        self.chat_widget.replay_cloud_recovery(
            turns,
            latest.as_deref(),
            &seen,
            &corrected,
            active.as_deref(),
        );
        // Pin the restored turn before held events can start a newer one.
        self.ensure_cloud_idle_check(app_server, thread_id);
        // ThreadStreamReconnected follows the held events and opens the input gate.
        tui.frame_requester().schedule_frame();
        Ok(AppRunControl::Continue)
    }

    pub(super) fn backend_settings(&self) -> BackendSettings {
        BackendSettings {
            config: self.config.clone(),
            local_settings: self.local_settings.clone(),
            target: self.app_server_target.clone(),
            runtime: self.runtime_overrides(),
        }
    }

    pub(super) async fn live_blank_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        thread: &codex_app_server_protocol::Thread,
    ) -> Option<AppServerStartedThread> {
        // Admission can precede the first turn notification and history page.
        // A parked turn or an in-flight unsubscribe needs a live resume. A queued
        // release still has its subscription and may have no rollout to resume.
        let key = app_server.backend_id().thread(thread_id);
        if !matches!(thread.status, codex_app_server_protocol::ThreadStatus::Idle)
            || matches!(
                self.threads.overview.pending_blank_releases.get(&key),
                Some(agents_overview::BlankRelease::Unsubscribing(_))
            )
        {
            return None;
        }
        if let Some(parked) = self.threads.parked_stores.get(&key)
            && parked.store.lock().await.has_parked_turn()
        {
            return None;
        }
        let mut blank = self
            .threads
            .overview
            .blank_sessions
            .get(&thread_id)?
            .clone();

        // A turn can start while this backend is parked, without the TUI seeing it.
        let paginated = matches!(
            thread.history_mode,
            codex_app_server_protocol::ThreadHistoryMode::Paginated
        ) && app_server.supports_paginated_history();
        let untouched = if paginated {
            let page =
                app_server.thread_turns_page(thread_id, /*cursor*/ None, /*limit*/ 1);
            match self.wait_for_opening_task(tui, page).await {
                Ok(page) => Some(page.data.is_empty() && page.next_cursor.is_none()),
                Err(error) if Self::can_fallback_from_include_turns_error(&error) => Some(true),
                Err(error) if error.chain().any(|cause| matches!(
                    cause.downcast_ref::<TypedRequestError>(),
                    Some(TypedRequestError::Server { source, .. })
                        if crate::app_server_session::is_history_pagination_unsupported(source)
                )) => None,
                Err(_) => Some(false),
            }
        } else {
            None
        };
        let untouched = match untouched {
            Some(untouched) => untouched,
            None => match self
                .wait_for_opening_task(
                    tui,
                    app_server.thread_read(thread_id, /*include_turns*/ true),
                )
                .await
            {
                Ok(thread) => {
                    thread.turns.is_empty()
                        && matches!(thread.status, codex_app_server_protocol::ThreadStatus::Idle)
                }
                Err(error) => Self::can_fallback_from_include_turns_error(&error),
            },
        };
        if !untouched {
            return None;
        }
        // An untouched task may have no rollout to resume yet.
        blank.session.thread_name.clone_from(&thread.name);
        self.revalidate_cloud_account_skills(app_server).await;
        Some(blank)
    }

    pub(super) async fn open_thread_for_navigation(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        (config, local_settings): (&Config, &crate::local_settings::LocalSettings),
        thread_id: ThreadId,
        model: crate::app_server_session::ResumeModelSettings,
    ) -> Result<(AppServerStartedThread, ThreadOpenState)> {
        let key = app_server.backend_id().thread(thread_id);
        let parked_pagination = self
            .threads
            .parked_stores
            .contains_key(&key)
            .then(|| app_server.history_pagination(thread_id));
        let resume = crate::boxed_future!(app_server.prepare_thread_for_navigation(
            local_settings,
            config.clone(),
            thread_id,
            model,
            crate::app_server_session::HistoryHydrationScope::PreparedCloud,
            /*fork_parent*/ None,
        ));
        let prepared = self.wait_for_opening_task(tui, resume).await;
        let resumed = match prepared {
            Ok(crate::app_server_session::PreparedNavigation::Attached(resumed)) => Ok(*resumed),
            Ok(crate::app_server_session::PreparedNavigation::Cloud(candidate)) => {
                // After posting the commit we must finish adopting its stream, even on Back.
                if let Some(opening) = &mut self.agents_overview.cloud_open {
                    opening.set_phase(super::cloud_open::Phase::Committing);
                    tui.frame_requester().schedule_frame();
                }
                self.wait_for_opening_task(tui, app_server.commit_cloud_navigation(*candidate))
                    .await
            }
            Err(error) if error.is::<super::cloud_open::Canceled>() => return Err(error),
            Err(error) => Err(error),
        };
        self.revalidate_cloud_account_skills(app_server).await;
        let resumed = match resumed {
            Ok(resumed) => resumed,
            Err(error) => {
                let Some(mut view) = ThreadOpenState::from_error(&error, thread_id) else {
                    return Err(error);
                };
                let history = crate::boxed_future!(view.read_history(
                    app_server,
                    config,
                    local_settings,
                    thread_id
                ));
                let thread = self.wait_for_opening_task(tui, history).await?;
                return Ok((thread, view));
            }
        };
        if self.threads.overview.archived_threads.contains(&thread_id) {
            self.unarchive_agents_overview_thread(thread_id);
        }
        if !resumed.replaced_stream
            && let Some(page) = parked_pagination
            && let Some(parked) = self.threads.parked_stores.get(&key)
            && parked
                .store
                .lock()
                .await
                .can_resume_parked_turn(&resumed.thread.session)
        {
            app_server.restore_history_pagination(thread_id, page);
        } else {
            self.forget_parked_root(key);
        }
        Ok((resumed.thread, ThreadOpenState::default()))
    }

    pub(super) async fn prepare_target_session(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        target_session: &SessionTarget,
        source: ResumeSource<'_>,
    ) -> std::result::Result<PreparedResume, AppRunControl> {
        if self.threads.overview.blocks_open(&target_session.thread_id) {
            self.add_session_picker_error("This task is still being archived.".into());
            return Err(AppRunControl::Continue);
        }
        let key = target_session.backend_id.thread(target_session.thread_id);
        if let Err(error) = self.check_thread_owner(key) {
            self.add_session_picker_error(error.to_string());
            return Err(AppRunControl::Continue);
        }
        let (mut resume_config, local_settings) = self
            .resume_config_for_target(tui, app_server, target_session, source)
            .await?;
        if let Some(history_mode) = target_session.history_mode {
            app_server.remember_thread_history_mode(target_session.thread_id, history_mode);
        }
        let thread_id = target_session.thread_id;
        let live_blank = if matches!(source, ResumeSource::Backend(_))
            && app_server.remote_cwd_override().is_none()
            && self.backend_registry.owner(thread_id) == Some(app_server.backend_id())
            && self
                .threads
                .overview
                .blank_sessions
                .contains_key(&thread_id)
            && let Ok(thread) = self
                .wait_for_opening_task(
                    tui,
                    app_server.thread_read(thread_id, /*include_turns*/ false),
                )
                .await
        {
            self.live_blank_session(tui, app_server, thread_id, &thread)
                .await
        } else {
            None
        };
        let restored_blank_session = live_blank.is_some();
        let resumed = match live_blank {
            Some(thread) => Ok((thread, ThreadOpenState::default())),
            None => {
                crate::boxed_future!(self.open_thread_for_navigation(
                    tui,
                    app_server,
                    (&resume_config, &local_settings),
                    thread_id,
                    crate::app_server_session::ResumeModelSettings::Navigate,
                ))
                .await
            }
        };
        let (resumed, view) = match resumed {
            Ok(opened) => opened,
            Err(err) if err.is::<super::cloud_open::Canceled>() => {
                return Err(AppRunControl::Continue);
            }
            Err(err) if err.is::<thread_open::HistoryReadError>() => {
                self.add_session_picker_error(err.to_string());
                return Err(AppRunControl::Continue);
            }
            Err(err) => {
                let path_display = target_session.display_label();
                self.add_session_picker_error(format!(
                    "Failed to resume session from {path_display}: {err}"
                ));
                return Err(AppRunControl::Continue);
            }
        };
        let provider = &resumed.session.model_provider_id;
        if !restored_blank_session
            && needs_remote_provider_config(app_server.thread_params_mode(), provider)
        {
            // The server may have changed credentials under the same ID since the last chat.
            // A live thread can still override the provider returned by config/read.
            resume_config.model_providers.remove(provider);
            if let Ok(defaults) = crate::config_update::read_effective_config_with_optional_layers(
                &app_server.request_handle(),
                resumed.session.cwd.inferred_native_path_string(),
                /*include_layers*/ false,
            )
            .await
            {
                super::new_session::overlay_model_providers(&mut resume_config, &defaults.config);
            }
        }
        Ok(PreparedResume {
            backend_id: app_server.backend_id(),
            config: resume_config,
            local_settings,
            thread: resumed,
            restored_blank_session,
            view,
        })
    }
}
