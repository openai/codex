//! Decode Dot's native automation reviews and resolve their labels in the owning Dot.
//! Widget content is untrusted. Only a verified setup result supplies an ID, never display text.
use super::Client;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;

#[derive(Clone, Deserialize, PartialEq, Eq, Hash)]
pub(crate) struct Id(String);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Label {
    pub title: String,
    pub status: String,
}

/// A missing label also records that we already checked this ID during this refresh.
pub(crate) type Labels = HashMap<Id, Option<Label>>;

/// Only a definitive result can invalidate a previously selected reply target.
#[derive(Clone)]
pub(crate) enum Lookup {
    Complete(Labels),
    Transient(Labels),
}

pub(super) fn review(widget: &Value) -> Option<Id> {
    let [call, result] = widget["messages"].as_array()?.as_slice() else {
        return None;
    };
    let call_id = call["id"].as_str()?;
    if widget["product_sku"] != "aeon"
        || call_id.is_empty()
        || widget["original_message_id"] != call_id
        || call["author"]["role"] != "assistant"
        || result["author"]["role"] != "tool"
        || result["metadata"]["is_visually_hidden_from_conversation"] == true
        || result["metadata"]["is_error"] == true
    {
        return None;
    }
    for message in [call, result] {
        let sdk = &message["metadata"]["chatgpt_sdk"];
        if sdk["resource_name"] != "user_message.request_setup"
            || sdk["attribution_id"] != "connector_openai_orbit_user_channel"
            || sdk["resolved_pineapple_uri"] != "connectors://connector_openai_orbit_user_channel"
            || sdk["distribution_channel"] != "openai"
            || sdk["html_asset_pointer"] != "internal://plugin-management-suggestions"
            || sdk["is_error"] == true
            || sdk["is_widget_closed"] == true
        {
            return None;
        }
    }
    let tool = &result["metadata"]["chatgpt_sdk"]["tool_response_metadata"]["call_tool_result"];
    let body = &tool["structuredContent"];
    let id = body["automation_id"].as_str()?.trim();
    (tool["isError"] != true
        && body["kind"] == "setup_suggestion"
        && body["version"] == 1
        && body["status"] == "suggested"
        && body["action"] == "review_automation"
        && !id.is_empty())
    .then(|| Id(id.to_owned()))
}

#[derive(Deserialize)]
struct Page {
    items: Vec<Task>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct Task {
    id: Id,
    title: Option<String>,
    display_title: Option<String>,
    display_schedule: Option<String>,
    timing_mode: Option<String>,
    executor: Option<String>,
    next_run_times: Vec<serde::de::IgnoredAny>,
    is_enabled: bool,
}

fn label_text(value: Option<String>) -> Option<String> {
    let clean = crate::history_cell::sanitize_user_text(value?.into())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!clean.is_empty()).then_some(clean)
}

impl Task {
    fn label(self) -> Option<Label> {
        let watch = self.timing_mode.as_deref() == Some("condition_watch");
        // Desktop classifies completed cloud schedules before checking the pause flag.
        if !watch && self.executor.as_deref() != Some("local") && self.next_run_times.is_empty() {
            return None;
        }
        let title = label_text(self.display_title).or_else(|| label_text(self.title))?;
        let status = if !self.is_enabled {
            "Paused".into()
        } else if watch {
            "Monitoring".into()
        } else {
            label_text(self.display_schedule).unwrap_or_else(|| "Scheduled".into())
        };
        Some(Label { title, status })
    }
}

impl Client {
    pub(crate) async fn automation_labels(
        &self,
        profile: &super::Profile,
        labels: &mut Labels,
    ) -> Result<()> {
        // A cached room may outlive a manager grant or revocation. This read never opens a DM.
        let dot = &profile.id;
        let entry = self.named_entry(dot).await?;
        if !entry.can_read_automations(&profile.messaging_room_id) {
            return Ok(());
        }
        let mut url = url::Url::parse(&self.base)?;
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid Dot service URL"))?
            .extend(["tbo", dot, "automations"]);
        let mut cursor = None;
        let mut seen = HashSet::new();
        loop {
            let request = self
                .http
                .get(url.clone())
                .query(&[("limit", 100)])
                .query(&[("cursor", cursor.as_deref())]);
            let page: Page = self.json(request).await?;
            for task in page.items {
                if let Some(slot) = labels.get_mut(&task.id) {
                    *slot = task.label();
                }
            }
            let Some(next) = page.cursor else { break };
            if labels.values().all(Option::is_some) {
                break;
            }
            ensure!(
                seen.insert(next.clone()),
                "Dot automation list repeated a cursor"
            );
            cursor = Some(next);
        }
        Ok(())
    }
}
