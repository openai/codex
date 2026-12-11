//! Discover account profiles separately from opening and subscribing to one room.
use super::*;

use crate::dot::transport::catalog::Catalog;

#[derive(Default)]
pub(in crate::app) struct Directory {
    pub(in crate::app) discovery: Discovery,
    catalog: Catalog,
    pub(super) updated_at: Option<i64>,
    // Includes pagination and the latest-message lookup after the catalog is installed.
    pub(super) worker: Option<AbortOnDropHandle<()>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::app) enum Discovery {
    #[default]
    Idle,
    Loading(Uuid),
    Loaded(Uuid),
    Failed,
}

impl Directory {
    pub(super) fn remove(&mut self, id: &str) {
        self.worker = None;
        self.catalog.entries.retain(|entry| entry.id != id);
        self.discovery = Discovery::Idle;
        if self.catalog.primary_id.as_deref() == Some(id) {
            self.catalog.primary_id = None;
            self.updated_at = None;
        }
    }

    pub(super) fn name(&self, target: Option<&str>) -> Option<String> {
        let id = target.or(self.catalog.primary_id.as_deref())?;
        self.catalog
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.display_name.clone())
    }
}

impl State {
    pub(in crate::app) fn rows(
        &self,
    ) -> Vec<crate::app::agents_overview_view::command_center::DotRow> {
        use crate::app::agents_overview_view::command_center::DotRow;
        use crate::dot::live::Activity;
        use ratatui::style::Color;
        self.directory
            .catalog
            .entries
            .iter()
            .map(|entry| {
                let primary = self.directory.catalog.primary_id.as_ref() == Some(&entry.id);
                let room = self.room_by_id(&entry.id);
                let updated_at = room.and_then(|room| {
                    room.messages
                        .iter()
                        .rev()
                        .find(|message| message.deleted_at.is_none())
                        .map(|message| message.created_at.timestamp())
                });
                let activity = room.and_then(|room| room.sync.activity);
                let status = match (activity, entry.is_paused, entry.status.as_deref()) {
                    (Some(Activity::Idle), _, _) => "Idle",
                    (Some(Activity::Working), _, _) => "Working",
                    (Some(Activity::Waiting), _, _) => "Needs you",
                    (Some(Activity::Failed), _, _) => "Failed",
                    (None, _, Some("disabled")) => "Disabled",
                    (None, Some(true), _) => "Paused",
                    (None, _, Some("active")) => "Available",
                    (None, _, _) => "Unknown",
                };
                DotRow {
                    id: entry.id.clone(),
                    name: entry.display_name.clone(),
                    primary,
                    shared: entry.shared(),
                    status,
                    color: activity.map_or(Color::DarkGray, Activity::color),
                    created_at: entry.created_at.map(|at| at.timestamp()),
                    updated_at: updated_at.max(self.directory.updated_at.filter(|_| primary)),
                }
            })
            .collect()
    }
}

impl App {
    pub(in crate::app) fn discover_dot_for_agents(&mut self, server: &AppServerSession) {
        if !self.config.features.enabled(Feature::TuiDots)
            || self.reconnect.offline
            || !matches!(
                self.app_server_target,
                AppServerTarget::Embedded | AppServerTarget::LocalDaemon { .. }
            )
        {
            return;
        }
        let id = Uuid::new_v4();
        self.threads.dots.directory.discovery = Discovery::Loading(id);
        self.repaint_agents_overview();
        let handle = server.request_handle();
        let config = self.config.clone();
        let tx = self.app_event_tx.clone();
        let task = tokio::spawn(async move {
            let result = async {
                let client = Client::connect(&config, &handle).await?;
                let catalog = client.catalog().await?;
                Ok::<_, anyhow::Error>((client, catalog))
            }
            .await;
            let Ok((client, catalog)) = result else {
                tx.send(AppEvent::Dot(Event::Discovered(id, None)));
                return;
            };
            let primary_room = catalog
                .entries
                .iter()
                .find(|entry| Some(&entry.id) == catalog.primary_id.as_ref())
                .and_then(|entry| entry.personal_room())
                .map(str::to_owned);
            tx.send(AppEvent::Dot(Event::Discovered(
                id,
                Some(Box::new((client.clone(), catalog))),
            )));
            if let Some(room) = primary_room
                && let Some(at) = client.latest_message_time(&room).await
            {
                tx.send(AppEvent::Dot(Event::LatestMessage(id, at)));
            }
        });
        self.threads.dots.directory.worker = Some(AbortOnDropHandle::new(task));
    }

    pub(super) async fn install_dot_directory(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        id: Uuid,
        result: Option<Box<(Client, Catalog)>>,
    ) -> Result<()> {
        if self.threads.dots.directory.discovery != Discovery::Loading(id) {
            return Ok(());
        }
        let Some(result) = result else {
            self.threads.dots.directory.discovery = Discovery::Failed;
            self.repaint_agents_overview();
            return Ok(());
        };
        let (mut client, catalog) = *result;
        if let Err(error) = self.threads.dots.check_queued_login(&mut client).await {
            self.threads.dots.directory = Default::default();
            // A newer room open can belong to the current login. It verifies its own result.
            if let Some(opening) = &mut self.chat_widget.opening_dot {
                opening.display_name = None;
            }
            if error.is::<LoginChanged>() {
                let stale = self
                    .threads
                    .dots
                    .rooms_mut()
                    .find(|room| client.same_login(&room.client))
                    .map(|room| room.generation);
                if let Some(id) = stale {
                    self.forget_dot_login(tui, server, id).await?;
                }
                if self.overview_selected_index().is_some() {
                    self.discover_dot_for_agents(server);
                }
            } else {
                self.threads.dots.directory.discovery = Discovery::Failed;
            }
            self.repaint_agents_overview();
            return Ok(());
        }
        let worker = self.threads.dots.directory.worker.take();
        let previous = self
            .threads
            .dots
            .rooms_mut()
            .find(|room| !client.same_login(&room.client))
            .map(|room| room.generation);
        if let Some(generation) = previous {
            self.forget_dot_login(tui, server, generation).await?;
        }
        let revoked: Vec<_> = self
            .threads
            .dots
            .rooms_mut()
            .filter(|room| {
                !room.viewer.is_empty()
                    && !catalog.entries.iter().any(|entry| {
                        entry.id == room.profile.id
                            && (entry.shared()
                                || entry.personal_room() == Some(&room.profile.messaging_room_id))
                    })
            })
            .map(|room| room.profile.id.clone())
            .collect();
        for dot_id in revoked {
            self.revoke_dot_access(tui, server, &dot_id).await?;
        }
        self.threads.dots.primary_id = catalog.primary_id.clone();
        self.threads.dots.directory = Directory {
            discovery: Discovery::Loaded(id),
            catalog,
            updated_at: None,
            worker,
        };
        self.repaint_agents_overview();
        Ok(())
    }
}
