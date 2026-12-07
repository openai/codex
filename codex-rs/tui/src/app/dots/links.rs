//! Resolve visible task labels and own the lifetime of each room's lookup.
use super::*;
use crate::dot::session::Link;
use std::collections::HashSet;

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct TaskLinks {
    pub(super) resolved: HashMap<ThreadId, Link>,
    pub(super) job: Option<(Uuid, AbortOnDropHandle<()>)>,
    pub(super) last_refresh: Option<Instant>,
}

impl TaskLinks {
    pub(super) fn cancel_refresh(&mut self) {
        self.job = None;
        self.last_refresh = None;
    }
}

impl App {
    pub(super) fn resolve_dot_links(&mut self, server: &AppServerSession) {
        let Some(room) = self.threads.dots.room.as_mut().filter(|room| {
            self.thread_views.current().chat_widget.dot_room.as_ref()
                == Some(&room.profile.messaging_room_id)
                && room.links.job.is_none()
        }) else {
            return;
        };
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
