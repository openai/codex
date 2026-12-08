//! Ephemeral inline progress for one Dot subscription. The room's working
//! status is independent. A heartbeat with an inline label can have typing=false.
use super::Event;
use super::live::AddedMessage;
use super::transport::Message;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

/// An empty label still shows the pulse, including for image-only activity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Label {
    pub emoji: Option<&'static str>,
    pub text: Option<String>,
}

#[derive(Deserialize)]
struct Progress {
    request_id: String,
    revision: u64,
    after_reply_message_id: Option<String>,
}

pub(crate) struct Heartbeat {
    pub member: String,
    progress: Option<Progress>,
    tool_typing: bool,
    label: Option<Label>,
    until: Instant,
}

impl Heartbeat {
    pub(crate) fn from_payload(data: &Value) -> Option<Self> {
        if data["source"]["role"] != "user" {
            return None;
        }
        let member = data["source"]["account_user_id"].as_str()?.to_owned();
        let progress = Option::<Progress>::deserialize(&data["progress"]).ok()?;
        let inline = &data["progress"]["inline"];
        let tool_typing = data["tool_typing"] == true;
        let (label, seconds) = if inline.is_object() {
            let image = &inline["image"];
            let emoji = image["emoji"]
                .as_str()
                .filter(|_| image["type"] == "emoji")
                .and_then(emojis::get)
                .or_else(|| inline["emoji"].as_str().and_then(emojis::get))
                .map(emojis::Emoji::as_str);
            let text = ["text", "short_text"]
                .into_iter()
                .filter_map(|key| inline[key].as_str())
                .find(|text| !text.trim().is_empty())
                .map(|text| {
                    crate::history_cell::sanitize_user_text(text.into())
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                });
            (Some(Label { emoji, text }), 6)
        } else {
            let typing = data["typing"].as_bool().unwrap_or(/*default*/ true);
            (
                typing.then(Label::default),
                if tool_typing { 30 } else { 8 },
            )
        };
        Some(Self {
            member,
            progress,
            tool_typing,
            label,
            until: Instant::now() + Duration::from_secs(seconds),
        })
    }
}

struct Active {
    label: Label,
    after_reply: Option<String>,
    until: Instant,
    _expiry: AbortOnDropHandle<()>,
}

#[derive(Default)]
pub(crate) struct State {
    // The revision is scoped to the subscription, even across requests.
    revision: Option<u64>,
    request: Option<String>,
    latest_user: Option<(DateTime<Utc>, String)>,
    reply: Option<(DateTime<Utc>, String)>,
    active: Option<Active>,
    // A continuation may name the next reply before its dismissal reaches the socket.
    pending: Option<Active>,
}

impl State {
    pub(crate) fn label(&self) -> Option<&Label> {
        // A progress heartbeat can beat the user message it describes.
        if let (Some(request), Some((_, latest))) = (&self.request, &self.latest_user)
            && request != latest
        {
            return None;
        }
        self.active
            .as_ref()
            .filter(|active| active.until > Instant::now())
            .map(|active| &active.label)
    }

    pub(crate) fn receive(&mut self, beat: Heartbeat, id: Uuid, tx: &AppEventSender) {
        let mut after_reply = None;
        let mut defer = false;
        if let Some(progress) = beat.progress {
            if self.revision >= Some(progress.revision) {
                return;
            }
            self.revision = Some(progress.revision);
            // A reply can precede the first heartbeat for the latest user message.
            let previous = self
                .request
                .as_ref()
                .or_else(|| self.latest_user.as_ref().map(|(_, id)| id));
            if previous.is_some_and(|id| id != &progress.request_id) {
                self.reply = None;
            }
            self.request = Some(progress.request_id);
            after_reply = progress.after_reply_message_id;
            // A stop always clears activity. A label from before the reply cannot replace it.
            if beat.label.is_some()
                && let Some((_, reply)) = &self.reply
                && after_reply.as_ref() != Some(reply)
            {
                if after_reply.is_none() {
                    return;
                }
                defer = true;
            }
        } else if beat.tool_typing {
            self.request = None;
        } else if self.request.is_some() {
            // A mirrored legacy heartbeat cannot replace authoritative progress.
            return;
        }
        let next = beat.label.map(|label| {
            let until = beat.until;
            let tx = tx.clone();
            let expiry = tokio::spawn(async move {
                tokio::time::sleep_until(until).await;
                tx.send(AppEvent::Dot(Event::TypingExpired(id, until)));
            });
            Active {
                label,
                after_reply,
                until,
                _expiry: AbortOnDropHandle::new(expiry),
            }
        });
        if defer {
            self.pending = next;
        } else {
            self.pending = None;
            self.active = next;
        }
    }

    // Advance a live request on history recovery or send acknowledgement. Opening a
    // room with old history alone must not suppress proactive activity.
    pub(crate) fn recover_user(&mut self, message: &Message, viewer: &str) {
        if self.latest_user.is_some()
            && message.account_user_id.as_deref() == Some(viewer)
            && message.role == "user"
            && message.deleted_at.is_none()
        {
            self.user_message(message.created_at, &message.id);
        }
    }

    fn user_message(&mut self, at: DateTime<Utc>, id: &str) {
        if self
            .latest_user
            .as_ref()
            .is_some_and(|(time, latest)| (at, id) <= (*time, latest.as_str()))
        {
            return;
        }
        if let Some(request) = &self.request
            && request != id
            && self
                .latest_user
                .as_ref()
                .is_some_and(|(_, latest)| latest == request)
        {
            self.active = None;
            self.pending = None;
            self.request = None;
        }
        self.latest_user = Some((at, id.to_owned()));
        if self.reply.as_ref().is_some_and(|(time, _)| at > *time) {
            self.reply = None;
        }
    }

    pub(crate) fn message(&mut self, message: &AddedMessage, viewer: &str, member: &str) {
        let sender = message.account_user_id.as_deref();
        if sender == Some(viewer) {
            self.user_message(message.created_at, &message.id);
        } else if sender == Some(member)
            && message.hide_indicator
            && self
                .latest_user
                .as_ref()
                .is_none_or(|(at, _)| message.created_at >= *at)
            && self
                .reply
                .as_ref()
                .is_none_or(|(at, id)| (message.created_at, &message.id) > (*at, id))
        {
            let follows = |active: &Active| active.after_reply.as_ref() == Some(&message.id);
            if self.pending.as_ref().is_some_and(follows) {
                self.active = self.pending.take();
            } else if !self.active.as_ref().is_some_and(follows) {
                self.active = None;
            }
            self.reply = Some((message.created_at, message.id.clone()));
        }
    }

    pub(crate) fn expire(&mut self, until: Instant) -> bool {
        self.pending.take_if(|pending| pending.until == until);
        self.active
            .take_if(|active| active.until == until)
            .is_some()
    }
}
