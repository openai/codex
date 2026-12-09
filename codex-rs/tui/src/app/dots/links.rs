//! Resolve visible task labels and own the lifetime of each room's lookup.
use super::*;
use crate::dot::session::Link;
use crate::dot::transport::Attachment;
use crate::dot::transport::Content;
use crate::dot::transport::ReplyTo;
use crate::dot::transport::ResponseError;
use crate::dot::transport::automation::Labels;
use crate::dot::transport::automation::Lookup;
use std::collections::HashSet;

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct TaskLinks {
    pub(super) resolved: HashMap<ThreadId, Link>,
    pub(super) job: Option<(Uuid, AbortOnDropHandle<()>)>,
    pub(super) last_refresh: Option<Instant>,
    pub(super) automations: Automations,
}

#[derive(Default)]
pub(super) struct Automations {
    pub(super) labels: Labels,
    pub(super) job: Option<(Uuid, AbortOnDropHandle<()>)>,
    pub(super) last_refresh: Option<Instant>,
}

impl TaskLinks {
    pub(super) fn cancel_refresh(&mut self) {
        self.job = None;
        self.last_refresh = None;
        self.automations = Automations::default();
    }
}

impl Room {
    pub(super) fn embedded_task<'a>(&self, reply: &'a ReplyTo) -> Option<&'a Content> {
        let parent = reply.message.as_ref()?;
        let content = parent.content.as_ref()?;
        (parent.deleted_at.is_none()
            && parent.account_user_id.as_deref() == Some(&self.member)
            && content.automation_ids().next().is_some()
            && !self
                .reply_histories
                .iter()
                .any(|h| h.verifying(&reply.message_id)))
        .then_some(content)
    }

    pub(super) fn has_automation(&self, message: &Message) -> bool {
        let labels = &self.links.automations.labels;
        message.account_user_id.as_deref() == Some(&self.member)
            && message
                .content
                .automation_ids()
                .any(|id| labels.get(id).is_some_and(Option::is_some))
    }

    pub(super) fn decorate_automations(&self, content: &mut Content) {
        for attachment in &mut content.attachments {
            if let Attachment::Automation { id, label } = attachment {
                *label = self.links.automations.labels.get(id).cloned().flatten();
            }
        }
    }

    // A Dot's authorized automation list is independent of managed thread reads.
    fn resolve_automations(&mut self, tx: &AppEventSender) {
        let cache = &self.links.automations;
        if cache.job.is_some() {
            return;
        }
        let ids = || {
            self.linked_messages()
                .chain(
                    self.reply_draft_source
                        .iter()
                        .map(|source| source.message.as_ref()),
                )
                .flat_map(|message| {
                    let own = (message.account_user_id.as_deref() == Some(&self.member)
                        && message.is_confirmed_participant_message(&self.viewer, &self.member))
                    .then_some(&message.content);
                    let embedded = message.reply_to.as_ref().and_then(|reply| {
                        self.embedded_task(reply)
                            .filter(|_| self.find_message(&reply.message_id).is_none())
                    });
                    own.into_iter()
                        .chain(embedded)
                        .flat_map(Content::automation_ids)
                })
        };
        if cache
            .last_refresh
            .is_some_and(|last| last.elapsed() < REFRESH_INTERVAL)
            && ids().all(|id| cache.labels.contains_key(id))
        {
            return;
        }
        let mut labels: Labels = ids().map(|id| (id.clone(), None)).collect();
        if labels.is_empty() {
            return;
        }
        let job = Uuid::new_v4();
        let generation = self.generation;
        let client = self.client.clone();
        let profile = self.profile.clone();
        let tx = tx.clone();
        let task = tokio::spawn(async move {
            let result = match client.automation_labels(&profile, &mut labels).await {
                Ok(()) => Lookup::Complete(labels),
                Err(error) => {
                    // Never display a partial list. Keep a saved reply only on transient errors.
                    labels.values_mut().for_each(|label| *label = None);
                    if error.is::<RoomUnavailable>()
                        || error.is::<LoginChanged>()
                        || error.downcast_ref::<ResponseError>().is_some_and(|e| {
                            e.0.is_client_error() && !matches!(e.0.as_u16(), 408 | 429)
                        })
                    {
                        Lookup::Complete(labels)
                    } else {
                        Lookup::Transient(labels)
                    }
                }
            };
            tx.send(AppEvent::Dot(Event::Automations(generation, job, result)));
        });
        self.links.automations.job = Some((job, AbortOnDropHandle::new(task)));
    }
}

impl App {
    pub(super) fn resolve_dot_links(&mut self, server: &AppServerSession) {
        let Some(room) = self.threads.dots.room.as_mut().filter(|room| {
            self.thread_views.current().chat_widget.dot_room.as_ref()
                == Some(&room.profile.messaging_room_id)
        }) else {
            return;
        };
        room.resolve_automations(&self.app_event_tx);
        if room.links.job.is_some() {
            return;
        }
        let now = Instant::now();
        let full_refresh = room
            .links
            .last_refresh
            .is_none_or(|last| now.duration_since(last) >= REFRESH_INTERVAL);
        let ids = room
            .linked_messages()
            .flat_map(|m| m.content.thread_ids())
            .filter(|id| full_refresh || !room.links.resolved.contains_key(id))
            .collect::<HashSet<_>>();
        if ids.is_empty() {
            return;
        }
        // A lookup for a new task must not postpone the refresh of existing labels.
        if full_refresh {
            room.links.last_refresh = Some(now);
        }
        let handle = server.request_handle();
        let tx = self.app_event_tx.clone();
        let generation = room.generation;
        let job = Uuid::new_v4();
        let task = tokio::spawn(async move {
            use futures::StreamExt as _;
            let links = futures::stream::iter(ids)
                .map(|id| crate::dot::session::resolve(&handle, id))
                .buffer_unordered(/*n*/ 4)
                .collect()
                .await;
            tx.send(AppEvent::Dot(Event::Links(generation, job, links)));
        });
        room.links.job = Some((job, AbortOnDropHandle::new(task)));
    }
}
