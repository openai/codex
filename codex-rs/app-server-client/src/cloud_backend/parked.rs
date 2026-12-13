//! Keeps visible conversations and running native replies subscribed while another thread is displayed.
//! The worker finishes checking an outgoing burst of ready events one frame per poll.
//! Only the foreground attachment participates in command admission and idle recovery.

use super::*;
use cloud::InventoryChange;
use std::task::Context;
use std::task::Poll;

fn observed_turn_id(update: &cloud::TranscriptUpdate) -> Option<&String> {
    use cloud::TranscriptUpdate as Update;
    match update {
        Update::TurnStarted(turn) => Some(&turn.id),
        Update::AgentMessageDelta(delta)
        | Update::CommandOutputDelta(delta)
        | Update::FileChangeOutputDelta(delta) => Some(&delta.turn_id),
        Update::FileChangePatchUpdated(patch) => Some(&patch.turn_id),
        Update::ItemStarted(item) | Update::ItemCompleted(item) => Some(&item.turn_id),
        Update::TurnCompleted(_) | Update::Voice(_) => None,
    }
}

impl Attachment {
    fn known_turn(&self) -> Option<&String> {
        self.turn.as_ref()?.turn_id.as_ref()
    }

    pub(super) fn identify(&mut self, id: String) {
        for sender in self.identified.drain(..) {
            let _ = sender.send(id.clone());
        }
        self.turn = Some(RunningTurn { turn_id: Some(id) });
    }

    // A terminal frame in a ready burst can be followed by a new turn.
    // After parking a known turn, only that turn's terminal frame releases it.
    fn observe_turn(
        &mut self,
        event: &cloud::Event,
        follow_starts: bool,
    ) -> Option<cloud::ThreadStatus> {
        if let Some(InventoryChange::SettingsUpdated(id) | InventoryChange::Archived(id)) =
            event.inventory_change()
            && id == self.thread_id
        {
            self.settings_changed_at = Some(tokio::time::Instant::now());
        }
        let status = event.thread_status_for(&self.thread_id);
        match &status {
            Some(cloud::ThreadStatus::Active { .. }) => {
                self.turn.get_or_insert(RunningTurn { turn_id: None });
            }
            Some(cloud::ThreadStatus::Idle) => {
                self.turn.take_if(|turn| turn.turn_id.is_none());
            }
            _ => {}
        }
        if let cloud::Event::Transcript(transcript) = event
            && transcript.thread_id == self.thread_id
        {
            if let cloud::TranscriptUpdate::TurnCompleted(turn) = &transcript.update {
                self.turn.take_if(|current| current.matches(&turn.id));
            }
            if let Some(id) = observed_turn_id(&transcript.update)
                && self
                    .known_turn()
                    .is_none_or(|known| follow_starts && known != id)
            {
                self.identify(id.clone());
            }
        }
        status
    }
}

pub(super) struct Reply {
    pub(super) restored_turn: Option<super::RestoredTurn>,
    pub(super) attachment: Attachment,
    pub(super) reservation: std::sync::Weak<()>,
    pub(super) checking: bool,
    pub(super) settings: Option<Box<protocol::ThreadResumeResponse>>,
    pub(super) status: Option<(String, cloud::ThreadStatus)>,
}

impl Reply {
    pub(super) fn check_connected(&mut self) -> Result<()> {
        check_prepared_stream(&mut self.attachment.stream, /*first*/ None)
            .map_err(activation_stream_error)
    }
}

impl Replies {
    // Report local stream retirement after the final frames, leaving the conversation open.
    pub(super) fn notify_released(
        &self,
        thread_id: String,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        self.stream_losses.record(&thread_id);
        let closed = protocol::ThreadClosedNotification { thread_id };
        let notice = Box::new(protocol::ServerNotification::ThreadClosed(closed));
        let _ = output.send(AppServerEvent::CloudInventoryChanged(Some(notice)));
    }

    pub(super) fn retain_for_navigation(
        &mut self,
        id: &str,
        output: &mpsc::UnboundedSender<AppServerEvent>,
        identified: oneshot::Sender<String>,
    ) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.thread_id == id)
            && (self.poll_outgoing_turn(output) || self.visible.borrow().contains(id))
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.known_turn().is_none())
        {
            self.park_outgoing(/*checking*/ true);
            self.set_active(/*active*/ None);
            if let Some(idle) = &mut self.idle {
                idle.reset();
            }
        }
        let Some(attachment) = self
            .active
            .iter_mut()
            .filter(|active| active.turn.is_some())
            .chain(self.parked.iter_mut().map(|reply| &mut reply.attachment))
            .find(|attachment| attachment.thread_id == id)
        else {
            self.detach(id);
            return false;
        };
        if let Some(id) = attachment.known_turn() {
            let _ = identified.send(id.clone());
        } else {
            attachment.identified.retain(|sender| !sender.is_closed());
            attachment.identified.push(identified);
        }
        true
    }

    /// Reports budget exhaustion so navigation can defer an idle decision.
    pub(super) fn poll_outgoing_turn(
        &mut self,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> bool {
        // The stream can stay active on a hidden backend. Keep delivering
        // its ordinary events until selection commits new settings.
        self.probe_suspended = true;
        self.refresh = None;
        // Let navigation observe the whole prefix before deciding whether to close.
        self.active_reservation = Default::default();
        self.poll_ready_turn_events(output)
    }

    pub(super) fn poll_ready_turn_events(
        &mut self,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> bool {
        for _ in 0..PREPARED_EVENT_LIMIT {
            if self.active.is_none()
                || tokio::task::unconstrained(self.forward_next(output))
                    .now_or_never()
                    .is_none()
            {
                return false;
            }
        }
        self.active.is_some()
    }

    pub(super) fn thread_name_saved(
        &mut self,
        requests: &mut requests::Requests,
        params: protocol::ThreadSetNameParams,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        if let Some(thread) = self
            .parked
            .iter_mut()
            .filter_map(|reply| reply.settings.as_mut().map(|settings| &mut settings.thread))
            .find(|thread| thread.id == params.thread_id)
        {
            thread.name = Some(params.name.clone());
        }
        requests.thread_name_saved(params, output);
    }

    pub(super) fn park_outgoing(&mut self, checking: bool) {
        let checking = checking
            || self
                .active
                .as_ref()
                .is_some_and(|a| self.visible.borrow().contains(&a.thread_id));
        if let Some(attachment) = self
            .active
            .take_if(|active| checking || active.turn.is_some())
        {
            self.unload_voice(&attachment.thread_id);
            self.parked.push_back(Reply {
                restored_turn: self.restored_turn.take(),
                attachment,
                reservation: std::mem::take(&mut self.active_reservation),
                checking,
                settings: None,
                status: self.latest_status.take(),
            });
        }
    }

    pub(super) fn select_loaded_thread(
        &mut self,
        id: &str,
        requests: &mut requests::Requests,
        output: &mpsc::UnboundedSender<AppServerEvent>,
        response: oneshot::Sender<std::io::Result<crate::RequestResult>>,
    ) {
        if response.is_closed() {
            return;
        }
        let selected = matches!(&requests.loaded, Some(saved) if saved.thread.id == id);
        let visible = self.visible.borrow().contains(id);
        if selected && self.active_reservation.strong_count() == 0 {
            let busy = self.poll_ready_turn_events(output);
            let active = self.active.as_ref();
            if active.is_some_and(|a| a.thread_id == id && a.settings_changed_at.is_none()) {
                if busy && visible {
                    let _ = response.send(Ok(Ok(Value::Null)));
                } else if response.send(Ok(Ok(Value::Bool(!busy)))).is_ok() && !busy {
                    self.probe_suspended = false;
                }
                return;
            }
        }
        let parked = self.connected_parked(id, output).filter(|&(index, quiet)| {
            let reply = &self.parked[index];
            reply.attachment.settings_changed_at.is_none()
                && reply.settings.is_some()
                && (visible || (quiet && reply.attachment.turn.is_some()))
        });
        if let Some((_, false)) = parked {
            let _ = response.send(Ok(Ok(Value::Null)));
            return;
        }
        // Transfer write admission and settings only if the caller accepts.
        if response.send(Ok(Ok(Value::Bool(parked.is_some())))).is_ok()
            && let Some((index, _)) = parked
            && let Some(settings) = self.parked[index].settings.take()
        {
            self.promote_parked(id, output);
            self.park_loaded(requests.loaded.replace(settings));
        }
    }

    pub(super) fn connected_parked(
        &mut self,
        id: &str,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> Option<(usize, bool)> {
        let mut index = self
            .parked
            .iter()
            .position(|reply| reply.attachment.thread_id == id)?;
        // Cold preparation can reuse a live stream. Cached settings also need a quiet probe.
        for _ in 0..PREPARED_EVENT_LIMIT {
            let reply = &mut self.parked[index];
            match check_reply_stream(&mut reply.attachment.stream) {
                Ok(None) => return Some((index, true)),
                Ok(Some(event)) => {
                    reply.checking = true;
                    self.forward_parked(index, Some(Ok(event)), output);
                    index = self.parked.len() - 1;
                }
                Err(error) => {
                    self.forward_parked(index, error.map(Err), output);
                    return None;
                }
            }
        }
        Some((index, false))
    }

    pub(super) fn promote_parked(
        &mut self,
        id: &str,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        let Some(index) = self
            .parked
            .iter()
            .position(|reply| reply.attachment.thread_id == id)
        else {
            return;
        };
        let Some(reply) = self.parked.remove(index) else {
            return;
        };
        self.prepare_replacement(id, output);
        let quiet = reply.attachment.turn.is_none();
        self.set_active(Some(reply.attachment));
        self.restored_turn = reply.restored_turn;
        self.latest_status = reply.status;
        if let Some(recovery) = &mut self.idle {
            recovery.observed_idle = Some(
                self.latest_status
                    .as_ref()
                    .map_or(quiet, |(_, status)| *status == cloud::ThreadStatus::Idle),
            );
        }
    }

    // An archive can arrive on another stream before the parked task sees it.
    fn observe_inventory(&mut self, event: &cloud::Event) -> Option<InventoryChange> {
        let change = event.inventory_change()?;
        if let InventoryChange::Archived(id) = &change
            && let Some(reply) = self
                .parked
                .iter_mut()
                .find(|r| r.attachment.thread_id == *id)
        {
            reply.attachment.settings_changed_at = Some(tokio::time::Instant::now());
            reply.settings = None;
        }
        Some(change)
    }

    pub(super) fn forward_active(
        &mut self,
        event: cloud::Event,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        let change = self.observe_inventory(&event);
        let Some(active) = &mut self.active else {
            return;
        };
        let was_running = active.turn.is_some();
        let status = active.observe_turn(&event, /*follow_starts*/ true);
        if was_running && active.turn.is_none() {
            active.identified.clear();
        }
        let id = active.thread_id.as_str();
        if status == Some(cloud::ThreadStatus::Idle) {
            self.turn_revision = self.turn_revision.wrapping_add(1);
        }
        if let cloud::Event::Transcript(transcript) = &event
            && transcript.thread_id == id
            && !matches!(transcript.update, cloud::TranscriptUpdate::Voice(_))
        {
            self.turn_revision = self.turn_revision.wrapping_add(1);
            if let cloud::TranscriptUpdate::TurnCompleted(turn) = &transcript.update {
                if let Some(completed) = &mut self.admission_completions {
                    completed.insert(turn.id.clone());
                }
                if !self.probe_suspended
                    && matches!(&self.restored_turn, Some(super::RestoredTurn::Running(id) | super::RestoredTurn::Completed(id)) if *id == turn.id)
                {
                    // Preserve the ready tail for newer turns before reconciling this final item.
                    self.restored_turn = Some(super::RestoredTurn::Completed(turn.id.clone()));
                    return;
                }
            }
        }
        if self.visible.borrow().contains(id)
            && matches!(change, Some(InventoryChange::SettingsUpdated(root)) if root == id)
        {
            let id = id.to_owned();
            return self.notify_released(id, output);
        }
        forward(
            id,
            event,
            output,
            &mut self.latest_status,
            self.idle.as_mut(),
            &self.voice_closes,
        );
    }

    pub(super) fn set_loaded(
        &mut self,
        requests: &mut requests::Requests,
        settings: Box<protocol::ThreadResumeResponse>,
    ) {
        self.probe_suspended = false;
        // A settings change received during activation can be newer than the snapshot.
        if let Some(active) = &mut self.active {
            active
                .settings_changed_at
                .take_if(|at| Some(*at) < self.settings_read_at);
        }
        if self.turn_revision == 0
            && let Some(active) = &mut self.active
            && matches!(
                settings.thread.status,
                protocol::ThreadStatus::Active { .. }
            )
        {
            active.turn.get_or_insert(RunningTurn { turn_id: None });
            if self.latest_status.is_none()
                && let Some(recovery) = &mut self.idle
            {
                recovery.observe_busy();
            }
        }
        self.park_loaded(requests.loaded.replace(settings));
    }

    pub(super) fn park_loaded(&mut self, previous: Option<Box<protocol::ThreadResumeResponse>>) {
        if let Some(previous) = previous
            && let Some(parked) = self
                .parked
                .iter_mut()
                .find(|reply| reply.attachment.thread_id == previous.thread.id)
        {
            // A replacement can already have newer settings than its disconnected owner.
            parked.settings.get_or_insert(previous);
        }
    }

    pub(super) fn poll_parked(
        &mut self,
        cx: &mut Context<'_>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) -> Poll<()> {
        for index in 0..self.parked.len() {
            let reply = &mut self.parked[index];
            if reply.reservation.strong_count() != 0 {
                continue;
            }
            // Charge the worker budget per frame. Only a pending transport poll
            // can establish that the outgoing burst has been fully inspected.
            let budget = std::task::ready!(tokio::task::coop::poll_proceed(cx));
            let next =
                std::pin::pin!(tokio::task::unconstrained(reply.attachment.stream.next())).poll(cx);
            let Poll::Ready(next) = next else {
                reply.checking = self.visible.borrow().contains(&reply.attachment.thread_id);
                if !reply.checking && reply.attachment.turn.is_none() {
                    budget.made_progress();
                    if let Some(retired) = self.parked.remove(index) {
                        self.notify_released(retired.attachment.thread_id, output);
                    }
                    return Poll::Ready(());
                }
                continue;
            };
            budget.made_progress();
            self.forward_parked(index, next, output);
            return Poll::Ready(());
        }
        Poll::Pending
    }

    fn forward_parked(
        &mut self,
        index: usize,
        next: Option<Result<cloud::Event, cloud::Error>>,
        output: &mpsc::UnboundedSender<AppServerEvent>,
    ) {
        let change = match &next {
            Some(Ok(event)) => self.observe_inventory(event),
            _ => None,
        };
        let Some(mut reply) = self.parked.remove(index) else {
            return;
        };
        if let Some(Ok(event)) = next {
            let visible = self.visible.borrow().contains(&reply.attachment.thread_id);
            reply.checking |= visible;
            let status = reply.attachment.observe_turn(&event, reply.checking);
            let id = &reply.attachment.thread_id;
            let lifecycle = match change {
                Some(InventoryChange::Archived(root) | InventoryChange::Unarchived(root)) => {
                    root == *id
                }
                Some(InventoryChange::SettingsUpdated(root)) if visible && root == *id => {
                    self.notify_released(id.clone(), output);
                    false
                }
                _ => false,
            };
            // Normally the active stream carries account-wide lifecycle events.
            if (lifecycle && self.active.is_none())
                || matches!(&event, cloud::Event::Transcript(t) if t.thread_id == *id)
                || matches!(&event, cloud::Event::ServerRequest(_))
                || status.is_some()
            {
                forward(
                    id,
                    event,
                    output,
                    &mut reply.status,
                    /*recovery*/ None,
                    &self.voice_closes,
                );
            }
            if reply.checking || reply.attachment.turn.is_some() {
                self.parked.push_back(reply);
            } else {
                self.notify_released(reply.attachment.thread_id, output);
            }
        } else if reply.attachment.turn.is_some() {
            self.report_loss(
                &reply.attachment.thread_id,
                Some(REOPEN_CLOUD_THREAD),
                output,
            );
        } else {
            self.notify_released(reply.attachment.thread_id, output);
        }
    }
}
