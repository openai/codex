//! Listen for room changes while the Dot is open. Complete message pushes can be
//! displayed immediately. History fills gaps and remains the source of paging cursors.
use super::Event;
use super::transport::Client;
use super::transport::Receipt;
use super::typing::Heartbeat;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use chrono::DateTime;
use chrono::Utc;
use futures::Sink;
use futures::SinkExt;
use futures::Stream;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;
const TOPIC: &str = "calpico-chatgpt-messaging";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    Idle,
    Working,
    Waiting,
    Failed,
}

impl Activity {
    fn from_thread(thread: &Value) -> Option<Self> {
        if thread["stream_state"] != "attached" {
            return None;
        }
        Some(if thread["is_active"].as_bool()? {
            Self::Working
        } else if thread["turn_status"] == "failed" {
            Self::Failed
        } else if thread["activity_status"]["status_type"]
            .as_str()
            .is_some_and(|status| status.eq_ignore_ascii_case("needs input"))
        {
            Self::Waiting
        } else {
            Self::Idle
        })
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Waiting => "waiting on you",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn color(self) -> ratatui::style::Color {
        use ratatui::style::Color;
        match self {
            Self::Idle => Color::Green,
            Self::Working => Color::Cyan,
            Self::Waiting => Color::Yellow,
            Self::Failed => Color::Red,
        }
    }
}

/// A checkpoint belongs to this login, room and topic. The app commits it with its events.
#[derive(Default, Clone)]
pub(crate) struct Offsets {
    messaging: Option<String>,
}

pub(crate) enum Update {
    Subscribed { gap: bool },
    Disconnected,
    Added(Option<AddedMessage>),
    Changed(String),
    Receipt(Receipt),
    ViewerRead(DateTime<Utc>),
    Typing(Heartbeat),
    Activity(Option<Activity>),
    Refresh,
}

#[derive(Deserialize)]
pub(crate) struct AddedMessage {
    #[serde(skip)]
    pub hide_indicator: bool,
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub account_user_id: Option<String>,
    #[serde(skip)]
    pub body: Option<Box<super::transport::Message>>,
}

impl AddedMessage {
    pub(crate) fn from_payload(data: &Value) -> Option<Self> {
        let value = &data["message"];
        let mut added = Self::deserialize(value).ok()?;
        added.hide_indicator = data["hide_indicator"] == true;
        // History tolerates missing content on other roles. A partial add still needs a read.
        if !added.id.is_empty()
            && value["content"].get("text").is_some()
            && let Ok(message) = super::transport::Message::deserialize(value)
            && message.updated_at.is_some()
        {
            added.body = Some(Box::new(message));
        }
        Some(added)
    }
}

pub(crate) struct Batch {
    pub updates: Vec<Update>,
    pub offsets: Offsets,
}

/// Buffer frames while the initial HTTP history request is in flight.
pub(crate) struct Subscription {
    client: Client,
    receiver: mpsc::Receiver<Batch>,
    _socket: AbortOnDropHandle<()>,
}

impl Subscription {
    pub fn start(client: Client, room: String, mut offsets: Offsets) -> Self {
        let (tx, receiver) = mpsc::channel(/*buffer*/ 32);
        let reader = client.clone();
        let socket = tokio::spawn(async move {
            loop {
                let _ = listen(&reader, &room, &mut offsets, &tx).await;
                if tx
                    .send(Batch {
                        updates: vec![Update::Disconnected],
                        offsets: offsets.clone(),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        Self {
            client,
            receiver,
            _socket: AbortOnDropHandle::new(socket),
        }
    }

    pub async fn forward(mut self, generation: Uuid, tx: AppEventSender) {
        let mut retry = tokio::time::interval(Duration::from_secs(5));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                frame = self.receiver.recv() => {
                    let Some(mut batch) = frame else { return };
                    // An open socket can outlive a login. Fall back to authenticated
                    // history if the current identity cannot be verified off the UI thread.
                    if batch.updates.iter().any(|u| matches!(u, Update::Added(Some(_)) | Update::Typing(_)))
                        && self.client.check_login().await.is_err()
                    {
                        batch.updates.retain_mut(|update| {
                            if let Update::Added(Some(added)) = update {
                                added.body = None;
                            }
                            !matches!(update, Update::Typing(_))
                        });
                    }
                    tx.send(AppEvent::Dot(Event::Live(generation, batch)));
                }
                _ = retry.tick() => tx.send(AppEvent::Dot(Event::Retry(generation))),
            }
        }
    }
}

async fn listen(
    client: &Client,
    room: &str,
    offsets: &mut Offsets,
    tx: &mpsc::Sender<Batch>,
) -> Option<()> {
    let url = client.socket_url().await.ok()?;
    if !client.accepts_socket(&url::Url::parse(&url).ok()?) {
        return None;
    }
    let request = url.into_client_request().ok()?;
    let (socket, _) = tokio::time::timeout(
        Duration::from_secs(12),
        client.connector.connect(request, Default::default()),
    )
    .await
    .ok()?
    .ok()?;
    // Presence is a short-lived HTTP lease. Neither its handshake nor renewal
    // should stall the messaging socket or reset its checkpoint.
    let mut retry = tokio::time::interval(Duration::from_secs(5));
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let leases = futures::stream::unfold(
        (None::<codex_http_client::HttpResponse>, retry),
        |(lease, mut retry)| async move {
            if let Some(mut response) = lease {
                while let Ok(Some(_)) = response.chunk().await {}
                return Some((None, (None, retry)));
            }
            loop {
                retry.tick().await;
                if let Ok(Ok((id, response))) =
                    tokio::time::timeout(Duration::from_secs(8), client.presence(room)).await
                {
                    return Some((Some(id), (Some(response), retry)));
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        },
    );
    listen_socket(socket, room, offsets, tx, leases).await
}

async fn listen_socket<E>(
    mut socket: impl Sink<Message> + Stream<Item = Result<Message, E>> + Unpin,
    room: &str,
    offsets: &mut Offsets,
    tx: &mpsc::Sender<Batch>,
    leases: impl Stream<Item = Option<String>>,
) -> Option<()> {
    let activity_topic = format!("calpico-room-live:{room}");
    let mut commands = json!([
        {"id": 1, "command": {"type": "connect", "presence": {"type": "presence", "state": "foreground"}}},
        {"id": 2, "command": {"type": "subscribe", "topic_id": TOPIC}},
        {"id": 3, "command": {"type": "subscribe", "topic_id": activity_topic}},
    ]);
    if let Some(offset) = &offsets.messaging {
        commands[1]["command"]["offset"] = json!(offset);
    }
    socket
        .send(Message::text(commands.to_string()))
        .await
        .ok()?;
    tokio::pin!(leases);
    let mut activity_subscribed = false;
    let mut subscription = None;
    let mut revision = None;
    // The first state push can race the HTTP ready frame.
    let mut early_states = VecDeque::<(String, u64, Option<Activity>)>::new();

    loop {
        let frame = tokio::select! {
            Some(id) = leases.next(), if activity_subscribed => {
                subscription = id;
                revision = None;
                let mut activity = None;
                if let Some(index) = early_states.iter().position(|(id, _, _)| {
                    subscription.as_ref() == Some(id)
                })
                    && let Some((_, next, state)) = early_states.remove(index)
                {
                    revision = Some(next);
                    activity = state;
                }
                tx.send(Batch { updates: vec![Update::Activity(activity)], offsets: offsets.clone() }).await.ok()?;
                continue;
            }
            next = socket.next() => next?.ok()?,
        };
        let Message::Text(text) = frame else {
            if frame.is_close() {
                return None;
            }
            continue;
        };
        let Ok(frames) = serde_json::from_str::<Vec<Value>>(&text) else {
            continue;
        };
        let mut checkpoint = offsets.clone();
        let mut updates = Vec::new();
        let mut pending = std::collections::VecDeque::from(frames);
        while let Some(push) = pending.pop_front() {
            // Every lease has a fresh subscription ID; previous activity cannot be replayed.
            if push["id"] == 3 {
                activity_subscribed = push["reply"]["topic_id"] == activity_topic;
                continue;
            }
            if push["id"] == 2 {
                let reply = &push["reply"];
                if reply["topic_id"] != TOPIC {
                    return None;
                }
                let offset = &mut checkpoint.messaging;
                let recovered = reply["recovered"] == true;
                updates.push(Update::Subscribed {
                    gap: offset.is_none() || !recovered,
                });
                if let Some(last) = reply["last_offset"].as_str() {
                    *offset = Some(last.to_owned());
                }
                if recovered && let Some(catchups) = reply["catchups"].as_array() {
                    for frame in catchups.iter().rev().filter(|frame| {
                        frame["topic_id"] == TOPIC
                            && frame["payload"]["type"] != "calpico-is-responding-heartbeat"
                    }) {
                        pending.push_front(frame.clone());
                    }
                }
                continue;
            }
            if push["topic_id"] == activity_topic {
                let state = &push["payload"]["payload"];
                if push["payload"]["type"] == "calpico-room-live"
                    && state["version"] == 1
                    && state["room_id"] == room
                    && state["type"] == "calpico-room-live-state"
                    && let Some(next) = state["revision"].as_u64()
                    && let Some(id) = state["subscription_id"].as_str()
                {
                    let activity = Activity::from_thread(&state["threads"][0]);
                    if subscription.as_deref() == Some(id) {
                        if Some(next) > revision {
                            revision = Some(next);
                            updates.push(Update::Activity(activity));
                        }
                    } else {
                        if let Some(index) = early_states.iter().position(|(key, _, _)| key == id) {
                            if early_states[index].1 >= next {
                                continue;
                            }
                            early_states.remove(index);
                        }
                        if early_states.len() == 16 {
                            early_states.pop_front();
                        }
                        early_states.push_back((id.to_owned(), next, activity));
                    }
                }
            }
            if push["topic_id"] != TOPIC {
                continue;
            }
            if let Some(offset) = push["offset"].as_str().filter(|o| !o.is_empty()) {
                checkpoint.messaging = Some(offset.to_owned());
            }
            let event = &push["payload"];
            let data = &event["payload"];
            if data["room_id"] != room {
                continue;
            }
            match event["type"].as_str() {
                Some("calpico-is-responding-heartbeat") => {
                    if let Some(heartbeat) = Heartbeat::from_payload(data) {
                        updates.push(Update::Typing(heartbeat));
                    }
                }
                Some("calpico-message-add") => {
                    updates.push(Update::Added(AddedMessage::from_payload(data)));
                }
                Some("calpico-message-update" | "calpico-message-task-associated") => {
                    if let Some(id) = data["message_id"].as_str() {
                        updates.push(Update::Changed(id.to_owned()));
                    }
                }
                Some("calpico-room-read-receipt") => {
                    if let Ok(receipt) = serde_json::from_value(data.clone()) {
                        updates.push(Update::Receipt(receipt));
                    }
                }
                Some("calpico-room-read") => {
                    if let Ok(at) = serde_json::from_value(data["last_read_at"].clone()) {
                        updates.push(Update::ViewerRead(at));
                    }
                }
                Some("calpico-room-metadata-update") => updates.push(Update::Refresh),
                _ => {}
            }
        }
        tx.send(Batch {
            updates,
            offsets: checkpoint.clone(),
        })
        .await
        .ok()?;
        *offsets = checkpoint;
    }
}
#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
