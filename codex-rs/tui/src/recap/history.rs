//! Stream local, account-visible interactive rollouts. Only aggregate counts reach playback.
use super::YEAR;
use super::tools::Tools;
use super::tools::image_succeeded;
use chrono::DateTime;
use chrono::Datelike;
use chrono::Local;
use chrono::NaiveDate;
use chrono::Utc;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::Account;
use codex_app_server_protocol::AccountSessionsListParams;
use codex_app_server_protocol::AccountSessionsResponse;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::GetAccountParams;
use codex_app_server_protocol::GetAccountResponse;
use codex_app_server_protocol::RequestId;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SubAgentActivityKind;
use codex_protocol::protocol::ThreadGoalStatus;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::user_input::UserInput;
use codex_rollout::ARCHIVED_SESSIONS_SUBDIR;
use codex_rollout::RolloutItem;
use codex_rollout::SESSIONS_SUBDIR;
use codex_rollout::parse_rollout_line;
use codex_rollout::plain_rollout_path;
use codex_rollout::read_rollout_lines;
use codex_rollout::rollout_id_from_path;
use codex_rollout::thread_id_from_rollout_path;
use codex_thread_store::LocalHistoryAccount;
use futures::StreamExt;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use tokio_util::sync::CancellationToken;

mod compact;

#[derive(Default, Debug)]
pub(super) struct Stats {
    pub prompts: usize,
    pub conversations: usize,
    pub days: BTreeSet<NaiveDate>,
    pub longest_thread: (usize, usize),
    pub models: HashMap<String, (DateTime<Utc>, usize)>,
    pub weekdays: [usize; 7],
    pub goals: usize,
    pub longest_goal: i64,
    pub images: usize,
    pub tools: usize,
    pub agents: usize,
    pub tokens: i64,
}

impl Stats {
    pub fn eligible(&self) -> bool {
        self.prompts >= 5 && self.conversations >= 3 && self.days.len() >= 2
    }

    pub fn streak(&self) -> usize {
        let mut previous = None;
        let mut current = 0;
        let mut best = 0;
        for day in &self.days {
            current = if previous == day.pred_opt() {
                current + 1
            } else {
                1
            };
            best = best.max(current);
            previous = Some(*day);
        }
        best
    }

    fn add(&mut self, thread: Thread, activity: &mut (BTreeSet<NaiveDate>, usize)) {
        let (days, prompts) = activity;
        self.conversations += usize::from(*prompts == 0 && !thread.prompts.is_empty());
        *prompts += thread.prompts.len();
        self.prompts += thread.prompts.len();
        for (timestamp, turn) in thread.prompts.into_values() {
            let day = timestamp.with_timezone(&Local).date_naive();
            days.insert(day);
            self.days.insert(day);
            self.weekdays[day.weekday().num_days_from_monday() as usize] += 1;
            if let Some(model) = thread.models.get(&turn) {
                let (first, count) = self.models.entry(model.clone()).or_insert((timestamp, 0));
                *first = (*first).min(timestamp);
                *count += 1;
            }
        }
        self.longest_thread = self.longest_thread.max((days.len(), *prompts));
        self.goals += thread.completed.len();
        self.longest_goal = self.longest_goal.max(thread.longest_goal);
        self.images += thread.tools.images.len();
        self.agents += thread.tools.agents.len();
        // Hosted image generations may have no separate function call. Standalone ones
        // reuse the function call ID, so count each ID once.
        self.tools +=
            thread.tools.calls.union(&thread.tools.images).count() + thread.tools.unkeyed_searches;
        self.tokens = self.tokens.saturating_add(thread.tokens);
    }
}

#[derive(Default)]
struct Thread {
    prompts: HashMap<Submission, (DateTime<Utc>, String)>,
    models: HashMap<String, String>,
    turn: String,
    completed: HashSet<i64>,
    longest_goal: i64,
    tools: Tools,
    previous_tokens: i64,
    tokens: i64,
}

#[derive(Hash, PartialEq, Eq)]
enum Submission {
    Item(String),
    Legacy(usize),
}

// The local daemon may be using a different login from the one saved on disk.
pub(super) async fn account(server: &AppServerRequestHandle) -> Option<LocalHistoryAccount> {
    let request_id = || RequestId::String(format!("year-recap-{}", uuid::Uuid::new_v4()));
    // The daemon verifies the active managed login without fetching workspace metadata.
    let sessions = server
        .request_typed::<AccountSessionsResponse>(ClientRequest::AccountSessionsList {
            request_id: request_id(),
            params: AccountSessionsListParams {
                refresh_workspace_metadata: false,
            },
        })
        .await;
    let (user_id, account_id) = if let Ok(list) = sessions
        && let Some(active) = list.active_session_id
        && let Some(session) = list
            .sessions
            .into_iter()
            .find(|s| s.is_active && s.session_id == active)
        && let (Some(user), Some(workspace)) =
            (session.user_id, session.selected_workspace_account_id)
    {
        (user, workspace)
    } else {
        // External logins and older daemons may not expose a managed session.
        let response: GetAccountResponse = server
            .request_typed(ClientRequest::GetAccount {
                request_id: request_id(),
                params: GetAccountParams {
                    refresh_token: false,
                },
            })
            .await
            .ok()?;
        let Some(Account::Chatgpt { .. }) = response.account else {
            return None;
        };
        (
            response.user_id?,
            response.workspace_routing?.chatgpt_account_id,
        )
    };
    if user_id.trim().is_empty() || account_id.trim().is_empty() {
        return None;
    }
    Some(LocalHistoryAccount {
        user_id: Some(user_id),
        account_id: Some(account_id),
    })
}

// This is only an invitation heuristic. Account and source filtering happen on playback.
pub(super) fn should_invite(home: &Path, cancel: &CancellationToken) -> bool {
    let mut threads = HashSet::new();
    let mut days = HashSet::new();
    let year = YEAR.to_string();
    visit_rollouts(home, cancel, |path, id| {
        // A revert creates a new rollout for an existing conversation.
        if let Some((y, month, day)) = path.file_name().and_then(codex_rollout::rollout_date_parts)
            && y == year
            && rollout_id_from_path(path) == Some(id)
            && threads.insert(id)
        {
            days.insert((month, day));
            if threads.len() >= 10 && days.len() >= 5 {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    })
}

pub(super) async fn collect(
    home: &Path,
    account: &LocalHistoryAccount,
    mut progress: impl FnMut(usize, usize) + Send,
) -> io::Result<Stats> {
    let root = home.to_owned();
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let files = tokio::task::spawn_blocking(move || {
        let mut paths = HashSet::new();
        visit_rollouts(&root, &cancel, |path, id| {
            paths.insert((id, plain_rollout_path(path)));
            ControlFlow::Continue(())
        });
        let mut files: Vec<_> = paths.into_iter().collect();
        files.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        files
    })
    .await
    .map_err(io::Error::other)?;
    let ids: Vec<_> = files.iter().map(|(id, _)| *id).collect();
    // Preserve path precedence if a rollout exists in both active and archived history.
    let mut seen = HashSet::new();
    let duplicates = files
        .iter()
        .filter_map(|(_, path)| rollout_id_from_path(path))
        .any(|id| !seen.insert(id));
    seen.clear();
    let mut stats = Stats::default();
    let mut activity = HashMap::new();
    if !files.is_empty() {
        progress(/*completed*/ 0, ids.len());
    }
    let ids = &ids;
    let originals = &tokio::sync::OnceCell::new();
    let reads = futures::stream::iter(files).map(|(id, path)| async move {
        let header = codex_rollout::read_session_meta_line(&path)
            .await
            .ok()?
            .meta;
        if header.id != id || !interactive(&header) {
            return None;
        }
        let rollout = rollout_id_from_path(&path)?;
        // Resolve legacy reverts together, then give each visibility check only its
        // own original path. No worker holds the shared cache across a file read.
        let mut original = if rollout != id && !header.account_scoped {
            let paths = originals
                .get_or_init(|| codex_rollout::find_rollout_paths_by_rollout_ids(home, ids))
                .await;
            Some(HashMap::from([(id, paths.get(&id)?.clone())]))
        } else {
            None
        };
        if !account
            .includes(home, id, Some(&path), &[id], &mut original)
            .await
        {
            return None;
        }
        let thread = read_rollout_lines(&path, move |lines| read_thread(lines, &header))
            .await
            .ok()??;
        Some((id, rollout, thread))
    });
    // A large rollout should not block new reads when other workers finish.
    let concurrency = std::thread::available_parallelism().map_or(4, |cpus| cpus.get().min(8));
    let readers = if duplicates {
        reads.buffered(concurrency).left_stream()
    } else {
        reads.buffer_unordered(concurrency).right_stream()
    };
    let readers = readers.enumerate();
    futures::pin_mut!(readers);
    while let Some((index, entry)) = readers.next().await {
        progress(index + 1, ids.len());
        // Reverts keep the original thread ID but start a new immutable rollout.
        if let Some((id, rollout, thread)) = entry
            && seen.insert(rollout)
        {
            stats.add(thread, activity.entry(id).or_default());
        }
    }
    Ok(stats)
}

fn visit_rollouts(
    home: &Path,
    cancel: &CancellationToken,
    mut visit: impl FnMut(&Path, ThreadId) -> ControlFlow<()>,
) -> bool {
    let mut pending = vec![
        home.join(ARCHIVED_SESSIONS_SUBDIR),
        home.join(SESSIONS_SUBDIR),
    ];
    while let Some(directory) = pending.pop() {
        if cancel.is_cancelled() {
            return false;
        }
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.is_cancelled() {
                return false;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && let Some(id) = thread_id_from_rollout_path(&path)
                && visit(&path, id).is_break()
            {
                return true;
            }
        }
    }
    false
}

fn interactive(meta: &SessionMeta) -> bool {
    codex_rollout::INTERACTIVE_SESSION_SOURCES.contains(&meta.source)
        && meta.parent_thread_id.is_none()
        && meta.agent_nickname.is_none()
        && !meta.attached_thread
        && matches!(meta.thread_source, None | Some(ThreadSource::User))
}

fn read_thread(
    lines: &mut dyn Iterator<Item = io::Result<String>>,
    header: &SessionMeta,
) -> io::Result<Option<Thread>> {
    let mut thread = Thread::default();
    let mut local_tokens = 0_i64;
    let mut verified = false;
    let now = Utc::now();
    for line in lines {
        let line = line?;
        if verified
            && compact::record(&mut thread, &line, now, header.history_base.is_some()).is_some()
        {
            continue;
        }
        let Ok(record) = parse_rollout_line(&line) else {
            continue;
        };
        if let RolloutItem::SessionMeta(meta) = record.item {
            // Older forks can embed the parent's header after their own.
            if verified {
                continue;
            }
            if !interactive(&meta.meta)
                || meta.meta.id != header.id
                || meta.meta.account_scoped != header.account_scoped
                || meta.meta.creator_user_id != header.creator_user_id
                || meta.meta.creator_account_id != header.creator_account_id
            {
                return Ok(None);
            }
            verified = true;
            continue;
        }
        if !verified {
            // Like read_session_meta_line, ignore events before the session header.
            continue;
        }
        let Ok(time) = record.timestamp.parse::<DateTime<Utc>>() else {
            continue;
        };
        if time > now {
            continue;
        }
        let year = time.with_timezone(&Local).year();
        if year > YEAR {
            continue;
        }
        if let RolloutItem::TokenUsageRecord(usage) = record.item {
            if year == YEAR {
                local_tokens = local_tokens.saturating_add(usage.usage.total_tokens.max(0));
            }
        } else {
            thread.record(record.item, time, year == YEAR);
        }
    }
    // Cumulative usage after a revert includes the retained prefix. Count
    // only the new responses written to this immutable segment.
    if header.history_base.is_some() {
        thread.tokens = local_tokens;
    }
    Ok(verified.then_some(thread))
}

impl Thread {
    fn record(&mut self, item: RolloutItem, time: DateTime<Utc>, in_year: bool) {
        let event = match item {
            RolloutItem::TurnContext(context) => {
                if let Some(id) = context.turn_id {
                    self.turn = id;
                }
                self.models
                    .entry(self.turn.clone())
                    .or_insert(context.model);
                return;
            }
            RolloutItem::ResponseItem(response) if in_year => {
                self.tools.response(response.item);
                return;
            }
            RolloutItem::EventMsg { event, .. } => event,
            _ => return,
        };
        match event {
            EventMsg::TurnStarted(start) => self.turn = start.turn_id,
            EventMsg::TokenCount(count) => {
                if let Some(info) = count.info {
                    let usage = info.total_token_usage;
                    let total = usage.total_tokens.max(0);
                    // Context-window errors fill the counter without consuming a response.
                    let estimate = info.model_context_window == Some(total)
                        && usage.input_tokens == 0
                        && usage.output_tokens == 0;
                    if in_year && !estimate && total > self.previous_tokens {
                        self.tokens = self.tokens.saturating_add(total - self.previous_tokens);
                    }
                    self.previous_tokens = total;
                }
            }
            _ if !in_year => {}
            EventMsg::ThreadGoalUpdated(update)
                if update.goal.status == ThreadGoalStatus::Complete =>
            {
                self.completed.insert(update.goal.created_at);
                self.longest_goal = self.longest_goal.max(update.goal.time_used_seconds);
            }
            EventMsg::SubAgentActivity(a) if a.kind == SubAgentActivityKind::Started => {
                self.tools.agents.insert(a.agent_thread_id);
            }
            EventMsg::ImageGenerationEnd(img) => self.tools.image(
                img.call_id,
                img.failure.is_none()
                    && image_succeeded(&img.status, &img.image, img.saved_path.as_ref()),
            ),
            EventMsg::McpToolCallEnd(call) => {
                self.tools.calls.insert(call.call_id);
            }
            EventMsg::PatchApplyEnd(patch) => {
                self.tools.calls.insert(patch.call_id);
            }
            EventMsg::WebSearchEnd(search) => {
                self.tools.calls.insert(search.call_id);
            }
            EventMsg::UserMessage(event)
                if !event.message.trim().is_empty()
                    || event.images.as_ref().is_some_and(|refs| !refs.is_empty())
                    || event.file_ids.as_ref().is_some_and(|refs| !refs.is_empty())
                    || !event.local_images.is_empty()
                    || event.audio.as_ref().is_some_and(|refs| !refs.is_empty())
                    || event
                        .audio_references
                        .as_ref()
                        .is_some_and(|refs| !refs.is_empty())
                    || !event.local_audio.is_empty() =>
            {
                // Legacy rollouts persist one event per prompt, even when clients reuse IDs.
                let id = Submission::Legacy(self.prompts.len());
                self.prompts.entry(id).or_insert((time, self.turn.clone()));
            }
            EventMsg::ItemCompleted(done) => match done.item {
                TurnItem::UserMessage(item) => {
                    if item.content.iter().all(|input| {
                            matches!(input, UserInput::Text { text, .. } if text.trim().is_empty())
                        }) {
                            return;
                        }
                    let id = Submission::Item(item.id);
                    self.prompts.entry(id).or_insert((time, done.turn_id));
                }
                TurnItem::SubAgentActivity(a) if a.kind == SubAgentActivityKind::Started => {
                    self.tools.agents.insert(a.agent_thread_id);
                }
                item => self.tools.completed(item),
            },
            _ => {}
        }
    }
}
