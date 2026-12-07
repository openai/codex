//! Page one reply thread independently of room scrollback. Keep a changed row in
//! place for keyboard focus, but revalidate it before using it as a send target.
use super::*;
use crate::dot::live::Update;
use crate::dot::transport::Page;
use crate::dot::transport::ResponseError;
use crate::pager_overlay::TranscriptHistoryState;
use axum::http::StatusCode;
use chrono::DateTime;
use chrono::Utc;
use std::collections::HashSet;

#[cfg(test)]
#[path = "replies_tests.rs"]
mod tests;

#[derive(Default)]
pub(super) struct ReplyThreadHistory {
    pub(super) generation: Uuid,
    pub(super) root: String,
    pub(super) replies: HashMap<String, Arc<Message>>,
    pub(super) around: Option<String>,
    pub(super) placeholder: Option<(String, Arc<dyn HistoryCell>)>,
    before: Option<String>,
    refresh: VecDeque<Read>,
    requested: Option<Read>,
    changed_during_read: HashSet<String>,
    task: Option<AbortOnDropHandle<()>>,
    failure: Option<Failure>,
    recovering_cursor: bool,
}

#[derive(Default)]
struct Read {
    before: Option<String>,
    /// Continue through this timestamp even if new messages displace the old page.
    through: Option<DateTime<Utc>>,
    /// Drop these cached rows if the read passes them without finding them.
    targets: HashSet<String>,
}

enum Failure {
    Transient,
    Unavailable,
}

impl ReplyThreadHistory {
    pub(super) fn new(root: String) -> Self {
        Self {
            generation: Uuid::new_v4(),
            root,
            ..Default::default()
        }
    }

    fn queue(&mut self, read: Read) {
        if let Some(queued) = self.refresh.iter_mut().find(|r| r.before == read.before) {
            queued.through = queued.through.into_iter().chain(read.through).min();
            queued.targets.extend(read.targets);
        } else {
            self.refresh.push_back(read);
        }
    }

    pub(super) fn verifying(&self, id: &str) -> bool {
        self.requested
            .iter()
            .chain(&self.refresh)
            .any(|r| r.targets.contains(id))
    }

    pub(super) fn refresh_message(&mut self, id: &str) {
        if self.requested.is_some() {
            self.changed_during_read.insert(id.into());
        }
        // If only a nested quote is loaded, its child carries the hydrated parent.
        let mut read = Read::default();
        let mut newest = None;
        let unloaded = !self.replies.contains_key(id);
        for m in self.replies.values().filter(|m| {
            m.id == id || (unloaded && m.reply_to.as_ref().is_some_and(|r| r.message_id == id))
        }) {
            read.targets.insert(m.id.clone());
            read.through = read.through.into_iter().chain([m.created_at]).min();
            newest = newest.max(Some(m.created_at));
        }
        if let Some(newest) = newest {
            read.targets.insert(id.into());
            read.before = self
                .replies
                .values()
                .filter(|m| m.created_at > newest)
                .min_by_key(|m| m.created_at)
                .map(|m| m.id.clone());
            self.queue(read);
        }
    }

    fn restart_from_latest(&mut self) {
        let mut read = Read {
            through: self.replies.values().map(|m| m.created_at).min(),
            targets: self.replies.keys().cloned().collect(),
            ..Read::default()
        };
        for old in self.refresh.drain(..).chain(self.requested.take()) {
            read.through = read.through.into_iter().chain(old.through).min();
            read.targets.extend(old.targets);
        }
        self.before = None;
        self.queue(read);
    }

    pub(super) fn observe(&mut self, update: &Update) {
        match update {
            Update::Changed(id) => self.refresh_message(id),
            Update::Subscribed { gap: true } => {
                self.generation = Uuid::new_v4();
                self.task = None;
                self.changed_during_read.clear();
                self.failure = None;
                self.recovering_cursor = false;
                self.restart_from_latest();
                self.replies.clear();
            }
            Update::Refresh | Update::Added(_) => {
                self.queue(Read {
                    through: self.replies.values().map(|m| m.created_at).max(),
                    ..Read::default()
                });
            }
            _ => {}
        }
    }

    pub(super) fn open(&mut self, around: Option<String>) {
        self.around = around;
        self.failure = None;
        self.observe(&Update::Refresh);
    }

    pub(super) fn retry(&mut self) {
        if matches!(self.failure, Some(Failure::Transient)) {
            self.failure = None;
        }
    }

    pub(super) fn request_older(&mut self) {
        self.failure = None;
        if self.requested.is_none() && self.refresh.is_empty() && self.before.is_some() {
            self.queue(Read {
                before: self.before.clone(),
                ..Read::default()
            });
        }
    }

    fn take_next_read(&mut self) -> Option<&Read> {
        if self.failure.is_some() || self.requested.is_some() {
            return None;
        }
        self.requested = self.refresh.pop_front();
        self.requested.as_ref()
    }

    pub(super) fn start_read(&mut self, client: &Client, key: &str, tx: &AppEventSender) {
        let Some(read) = self.take_next_read() else {
            return;
        };
        let before = read.before.clone();
        let client = client.clone();
        let key = key.to_owned();
        let root = self.root.clone();
        let id = self.generation;
        let tx = tx.clone();
        self.task = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            let page = client.reply_page(&key, &root, before.as_deref()).await;
            tx.send(AppEvent::Dot(Event::Replies(id, page)));
        })));
    }

    pub(super) fn state(&self) -> TranscriptHistoryState {
        if self.failure.is_some() {
            TranscriptHistoryState::Failed
        } else if self.requested.is_some() {
            TranscriptHistoryState::LoadingOlder
        } else if self.before.is_some() {
            TranscriptHistoryState::Partial
        } else {
            TranscriptHistoryState::Complete
        }
    }

    /// Return confirmed messages for the room to reconcile with its other windows.
    pub(super) fn receive(&mut self, page: anyhow::Result<Page>) -> Vec<Message> {
        self.task = None;
        let changed = std::mem::take(&mut self.changed_during_read);
        let mut read = self.requested.take().unwrap_or_default();
        let mut page = match page {
            Ok(page) => page,
            Err(error) => {
                let status = error.downcast_ref::<ResponseError>().map(|e| e.0);
                let rejected = read.before.is_some() && status == Some(StatusCode::BAD_REQUEST);
                self.refresh.push_front(read);
                if rejected {
                    self.restart_from_latest();
                    // A repeatedly rejected cursor must wait for the retry tick.
                    self.failure = self.recovering_cursor.then_some(Failure::Transient);
                    self.recovering_cursor = true;
                } else if error.is::<RoomUnavailable>()
                    || status.is_some_and(|s| {
                        s.is_client_error()
                            && !matches!(
                                s,
                                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                            )
                    })
                {
                    self.failure = Some(Failure::Unavailable);
                } else {
                    self.failure = Some(Failure::Transient);
                }
                return Vec::new();
            }
        };
        let older = page.older().filter(|c| Some(c) != read.before.as_ref());
        if older.is_none() || read.before == self.before {
            self.before.clone_from(&older);
        }
        let next = older.filter(|_| {
            read.through
                .is_some_and(|through| page.items.iter().all(|m| m.created_at >= through))
        });
        page.items.retain(|m| {
            read.targets.remove(&m.id);
            if changed.contains(&m.id)
                || m.reply_to
                    .as_ref()
                    .is_some_and(|r| changed.contains(&r.message_id))
            {
                self.queue(Read {
                    before: read.before.clone(),
                    through: Some(m.created_at),
                    targets: HashSet::from([m.id.clone()]),
                });
                false
            } else {
                true
            }
        });
        if let Some(next) = next {
            read.before = Some(next);
            self.queue(read);
        } else {
            for id in read.targets {
                if !self.verifying(&id) && self.replies.remove(&id).is_some() {
                    // Children may still have a quote for a parent removed by retention.
                    self.refresh_message(&id);
                }
            }
        }
        if self.refresh.is_empty() {
            self.recovering_cursor = false;
        }
        page.items
    }
}
