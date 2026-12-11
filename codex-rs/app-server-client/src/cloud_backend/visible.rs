//! Only explicit selection grants command admission to a subscribed Cloud task.

use super::*;
use crate::cloud::IdleReconnect;
use color_eyre::eyre::ensure;
use std::collections::HashMap;
use std::collections::HashSet;
use tokio::task::AbortHandle;
use tokio::task::JoinSet;
use tokio::time::Instant;

type Response = oneshot::Sender<io::Result<crate::RequestResult>>;
type Preparation = Result<Commit, (Response, color_eyre::Report)>;

fn stream_error(err: Option<cloud::Error>) -> color_eyre::Report {
    err.map_or_else(|| activation_stream_error(None), Into::into)
}

pub(super) fn rejected(error: color_eyre::Report) -> io::Result<crate::RequestResult> {
    let rpc = error.root_cause().downcast_ref();
    let blocked = rpc.and_then(idle::blocked_recovery);
    if blocked == Some(idle::SIGN_IN_AGAIN) || error.is::<CloudRecoverySignInChanged>() {
        return Err(io::Error::other(CloudRecoverySignInChanged));
    }
    let activation = error.downcast_ref();
    if !idle::transient(rpc) || matches!(activation, Some(cloud::MutationError::OutcomeUnknown(_)))
    {
        // A denied, missing or ambiguously activated task needs an explicit reopen.
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(request_result(Err(error)))
}

impl Replies {
    pub(super) async fn authorize(
        &mut self,
        requests: &requests::Requests,
        mut response: Response,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> Option<Response> {
        let idle = self.idle.as_ref().filter(|r| r.login.supports_recovery());
        let login = idle.map(|r| Arc::clone(&r.login));
        let check = check_login(login.as_deref(), &requests.client);
        tokio::select! {
            biased;
            _ = output.closed() => None,
            _ = response.closed() => None,
            result = self.while_listening(check, output) => match result {
                Ok(()) => Some(response),
                Err(error) => { let _ = response.send(rejected(error)); None }
            }
        }
    }
}

pub(super) async fn check_login(login: Option<&idle::Login>, client: &cloud::Client) -> Result<()> {
    let blocked = CLOUD_RECOVERY_NETWORK_BLOCKED;
    if let Some(login) = login {
        let timeout = std::time::Duration::from_secs(/*secs*/ 8);
        let current = tokio::time::timeout(timeout, login.current()).await?;
        ensure!(current, CloudRecoverySignInChanged);
        ensure!(login.permit.check().is_ok(), blocked);
    }
    ensure!(client.model_catalog_is_current(), blocked);
    Ok(())
}

#[derive(Default)]
pub(super) struct Preloads {
    tasks: JoinSet<Option<Preparation>>,
    pending: HashMap<String, AbortHandle>,
}

impl Preloads {
    pub(super) fn contains(&self, id: &str) -> bool {
        self.pending.contains_key(id)
    }

    pub(super) fn cancel(&mut self, id: &str) {
        if let Some(task) = self.pending.remove(id) {
            task.abort();
        }
    }

    pub(super) fn retain(&mut self, visible: &HashSet<String>) {
        for (_, task) in self.pending.extract_if(|id, _| !visible.contains(id)) {
            task.abort();
        }
    }

    pub(super) async fn next(&mut self) -> Option<Commit> {
        let Some(result) = self.tasks.join_next_with_id().await else {
            return std::future::pending().await;
        };
        let (id, commit) = result.unwrap_or_else(|error| (error.id(), None));
        // A completed task can still be superseded before the worker processes it.
        self.pending.extract_if(|_, task| task.id() == id).next()?;
        let (ready, error) = match commit? {
            Ok(commit) => return Some(commit),
            Err(failure) => failure,
        };
        let _ = ready.send(rejected(error));
        None
    }

    pub(super) fn start(
        &mut self,
        requests: &requests::Requests,
        replies: &mut Replies,
        prepared: Option<&PreparedResume>,
        command: crate::CloudCommand,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        let CloudOperation::PrepareVisibleThread {
            request_id,
            params,
            history,
        } = command.operation
        else {
            unreachable!();
        };
        let id = &params.thread_id;
        if command.response.is_closed() {
            return;
        }
        // A hidden conversation can have an unaccepted offer waiting forever.
        // Claim it only if the foreground has not already started reconnecting.
        if replies.visible.borrow().contains(id)
            && let Some(recovery) = &mut replies.idle
            && recovery.state.send_if_modified(|state| {
                if matches!(state, IdleReconnect::Offered(root) if root.as_ref() == id) {
                    *state = IdleReconnect::Inactive;
                    return true;
                }
                false
            })
        {
            recovery.pending = None;
        }
        let selecting = prepared.is_some_and(|candidate| candidate.settings.thread.id == *id);
        if selecting || !can_preload(replies, id) || self.contains(id) {
            let failure = rejected(eyre!("Cloud preload superseded."));
            let _ = command.response.send(failure);
            return;
        }
        let reservation = Arc::new(());
        let reuse = if replies.active.as_ref().is_some_and(|a| a.thread_id == *id) {
            replies.active_reservation = Arc::downgrade(&reservation);
            true
        } else if let Some((index, _)) = replies.connected_parked(id, output) {
            replies.parked[index].reservation = Arc::downgrade(&reservation);
            true
        } else {
            false
        };
        let key = id.clone();
        let mut ready = command.response;
        let output = output.clone();
        let mut requests = requests::Requests {
            client: Arc::clone(&requests.client),
            account: requests.account.clone(),
            user_config_files: requests.user_config_files.clone(),
            loaded: None,
            warned_partial_history: None,
        };
        let login = replies.idle.as_ref().map(|r| Arc::clone(&r.login));
        let task = self.tasks.spawn(async move {
            let client = Arc::clone(&requests.client);
            let check_login = || check_login(login.as_deref(), &client);
            let prepared = tokio::select! {
                biased;
                _ = ready.closed() => return None,
                result = async {
                    // Observe even a cold conversation before reading settings.
                    let opened = if !reuse {
                        check_login().await?;
                        let mut stream = client.attach(&params.thread_id).await?;
                        let first = check_reply_stream(&mut stream).map_err(stream_error)?;
                        Some((stream, first))
                    } else {
                        None
                    };
                    check_login().await?;
                    let read_at = Instant::now();
                    let request = protocol::ClientRequest::ThreadResume { request_id, params: *params };
                    let response = requests.handle(request, cloud::SubmissionMode::StartIfIdle, /*environment*/ None, Vec::new(), &output).await?;
                    let requests::Response::Attach(settings) = response else {
                        bail!("Cloud resume did not return attachment settings.");
                    };
                    check_login().await?;
                    let value = serde_json::to_value(&settings)?;
                    Ok((settings, value, opened, read_at))
                } => result,
            };
            let (settings, value, opened, read_at) = match prepared {
                Ok(result) => result,
                Err(error) => return Some(Err((ready, error))),
            };
            ready.send(Ok(Ok(value))).ok()?;
            let mut candidate = PreparedResume {
                settings,
                opened,
                history,
                generation: 0,
                reservation,
                canceled_recovery: None,
                warning: None,
            };
            loop {
                let command = candidate.history.recv().await?;
                if matches!(command.operation, CloudOperation::CommitPreparedResume) {
                    return Some(Ok(Commit { candidate, read_at, response: command.response }));
                }
                if let Err(error) = check_login().await {
                    return Some(Err((command.response, error)));
                }
                candidate = advance_prepared_resume(candidate, Some(command), &mut requests, /*replies*/ None, &output).await?;
            }
        });
        self.pending.insert(key, task);
    }
}

pub(super) struct Commit {
    candidate: PreparedResume,
    read_at: Instant,
    response: Response,
}

impl Commit {
    pub(super) async fn install(
        self,
        requests: &mut requests::Requests,
        replies: &mut Replies,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        let candidate = self.candidate;
        let Some(response) = replies.authorize(requests, self.response, output).await else {
            return;
        };
        let id = &candidate.settings.thread.id;
        if !can_preload(replies, id) {
            return;
        }
        let reuse = candidate.opened.is_none();
        let reservation = Arc::downgrade(&candidate.reservation);
        // The foreground probe must process a known disconnect before another write.
        let foreground = replies.active_reservation.ptr_eq(&reservation);
        if foreground {
            replies.poll_ready_turn_events(output);
        }
        let accept = |ready| match ready {
            Ok(()) => response.send(Ok(Ok(Value::Bool(reuse)))).is_ok(),
            Err(error) => {
                let _ = response.send(rejected(stream_error(error)));
                false
            }
        };
        // A reserved stream may have moved between foreground and parked replies.
        let loaded = &mut requests.loaded;
        let recovering =
            replies.active.is_none() && loaded.as_ref().is_some_and(|old| old.thread.id == *id);
        let active = replies.active.as_mut().filter(|a| a.thread_id == *id);
        let existing = match active {
            Some(a) => Some((
                a,
                &replies.active_reservation,
                &mut *loaded,
                &mut replies.latest_status,
            )),
            None => replies
                .parked
                .iter_mut()
                .find(|r| r.attachment.thread_id == *id)
                .map(|r| {
                    (
                        &mut r.attachment,
                        &r.reservation,
                        &mut r.settings,
                        &mut r.status,
                    )
                }),
        };
        if let Some((reply, reserved, settings, status)) = existing {
            // Parked replies resume polling after commit and must pass a fresh
            // connected_parked probe before selection. Leave their stream intact.
            if !reserved.ptr_eq(&reservation) || !accept(Ok(())) {
                return;
            }
            if matches!(
                candidate.settings.thread.status,
                protocol::ThreadStatus::Active { .. }
            ) {
                *status = None;
                reply.turn.get_or_insert(RunningTurn { turn_id: None });
                if foreground && let Some(recovery) = &mut replies.idle {
                    recovery.observe_busy();
                }
            }
            reply.settings_changed_at.take_if(|at| *at < self.read_at);
            if !recovering {
                replies.stream_losses.supersede(id);
            }
            *settings = Some(candidate.settings);
        } else if let Some((mut stream, first)) = candidate.opened {
            if !accept(check_prepared_stream(&mut stream, first.as_ref())) {
                return;
            }
            // Parking does not grant admission. The foreground still needs its
            // disconnect and settings to recover until this stream is selected.
            if !recovering {
                replies.stream_losses.supersede(id);
            }
            let status = &candidate.settings.thread.status;
            let active = matches!(status, protocol::ThreadStatus::Active { .. });
            replies.parked.push_back(parked::Reply {
                restored_turn: None,
                attachment: Attachment {
                    turn: active.then_some(RunningTurn { turn_id: None }),
                    settings_changed_at: None,
                    identified: Vec::new(),
                    thread_id: id.clone(),
                    stream: futures::stream::iter(first.map(Ok)).chain(stream).boxed(),
                },
                reservation: Default::default(),
                checking: true,
                settings: Some(candidate.settings),
                status: None,
            });
        } else {
            return;
        }
        if let Some(warning) = candidate.warning {
            let _ = output.send(warning);
        }
    }
}

fn can_preload(replies: &Replies, id: &str) -> bool {
    replies.visible.borrow().contains(id)
        && replies.idle.as_ref().is_none_or(|recovery| {
            let held = recovery.held.as_ref().map(|(root, _, _)| root.as_str());
            let pending = recovery.pending.as_ref().map(|(root, _)| root.as_ref());
            held != Some(id) && pending != Some(id)
        })
}
