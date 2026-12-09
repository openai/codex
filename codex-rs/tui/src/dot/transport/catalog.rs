//! Account-scoped Dot discovery. Only an explicit open can resolve a shared viewer DM.
use super::*;
use std::collections::HashSet;

#[derive(Clone, Deserialize)]
pub(crate) struct Entry {
    pub id: String,
    pub display_name: String,
    pub(crate) created_at: Option<DateTime<Utc>>,
    is_primary: Option<bool>,
    pub(super) messaging_room_id: Option<String>,
    scope: Option<String>,
    created_by_me: Option<bool>,
    service_account_account_user_id: Option<String>,
    active_root_thread_id: Option<String>,
    permissions: Option<Vec<String>>,
    pub(crate) status: Option<String>,
    pub(crate) is_paused: Option<bool>,
}

impl Entry {
    pub(crate) fn shared(&self) -> bool {
        self.scope.as_deref() == Some("shared")
    }

    pub(super) fn can_read_automations(&self, room: &str) -> bool {
        if self.shared() {
            return self.permissions.as_ref().is_some_and(|permissions| {
                permissions.iter().any(|p| p == "chatgpt.orbit.manage")
            });
        }
        self.personal_room() == Some(room)
            && matches!(self.scope.as_deref(), None | Some("personal"))
            && self.created_by_me != Some(false)
            && self.service_account_account_user_id.is_none()
            && self
                .active_root_thread_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
    }

    pub(crate) fn personal_room(&self) -> Option<&str> {
        self.messaging_room_id.as_deref().filter(|_| !self.shared())
    }
}

#[derive(Default)]
pub(crate) struct Catalog {
    pub entries: Vec<Entry>,
    pub primary_id: Option<String>,
}

impl Client {
    pub(crate) async fn primary_entry(&self) -> Result<Option<Entry>> {
        #[derive(Deserialize)]
        struct Primary {
            profile: Option<Entry>,
        }
        let response: Primary = self
            .json(self.http.get(format!("{}/tbo/primary", self.base)))
            .await?;
        Ok(response.profile)
    }

    pub(crate) async fn catalog(&self) -> Result<Catalog> {
        #[derive(Deserialize)]
        struct CatalogPage {
            items: Vec<Entry>,
            cursor: Option<String>,
        }
        let mut entries = Vec::new();
        let mut seen_cursors = HashSet::new();
        let mut cursor = None::<String>;
        loop {
            let mut request = self
                .http
                .get(format!("{}/tbo", self.base))
                .query(&[("limit", "25"), ("include_room_preview", "false")]);
            if let Some(cursor) = &cursor {
                request = request.query(&[("cursor", cursor)]);
            }
            let page: CatalogPage = self.json(request).await?;
            entries.extend(page.items);
            let Some(next) = page.cursor else { break };
            anyhow::ensure!(
                seen_cursors.insert(next.clone()),
                "Dot catalog repeated a cursor"
            );
            cursor = Some(next);
        }
        entries.retain(|entry| entry.status.as_deref() != Some("deleting"));
        let mut primary_id = entries
            .iter()
            .find(|entry| entry.is_primary == Some(true))
            .map(|entry| entry.id.clone());
        // Older servers omit the flag. Their primary endpoint is best-effort: a failed
        // lookup must not hide a successfully loaded directory.
        if entries.iter().all(|entry| entry.is_primary.is_none())
            && let Ok(Some(primary)) = self.primary_entry().await
            && primary.status.as_deref() != Some("deleting")
        {
            primary_id = Some(primary.id.clone());
            if let Some(index) = entries.iter().position(|entry| entry.id == primary.id) {
                let primary = entries.remove(index);
                entries.insert(0, primary);
            } else {
                entries.insert(0, primary);
            }
        }
        let mut seen = HashSet::new();
        entries.retain(|entry| seen.insert(entry.id.clone()));
        Ok(Catalog {
            entries,
            primary_id,
        })
    }

    pub(crate) async fn latest_message_time(&self, room: &str) -> Option<i64> {
        Uuid::parse_str(room).ok()?;
        let page: Page = self.json(self.message_page(room, /*limit*/ 1)).await.ok()?;
        page.items
            .iter()
            .filter(|message| message.deleted_at.is_none())
            .map(|message| message.created_at.timestamp())
            .max()
    }
}
