//! Keep both client workers draining even when the caller stops reading events.
//! Only optional MCP progress is bounded. The first update reserves a queue position
//! between item start and completion, and later updates replace its message in place.

use crate::AppServerEvent;
use crate::InProcessServerEvent;
use codex_app_server_protocol::ServerNotification;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use tokio::sync::mpsc;

type CallKey = (String, String, String);
type Pending = Arc<Mutex<HashMap<CallKey, String>>>;

pub struct Sender<E> {
    tx: mpsc::UnboundedSender<E>,
    pending: Pending,
    progress_capacity: usize,
}

pub struct Receiver<E> {
    rx: mpsc::UnboundedReceiver<E>,
    pending: Pending,
}

pub fn channel<E: Event>(progress_capacity: usize) -> (Sender<E>, Receiver<E>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let pending = Pending::default();
    let sender = Sender {
        tx,
        pending: Arc::clone(&pending),
        progress_capacity,
    };
    (sender, Receiver { rx, pending })
}

/// Exposes only ordinary server notifications for progress coalescing.
/// All other event types pass through the queue unchanged.
pub trait Event {
    fn notification_mut(&mut self) -> Option<&mut ServerNotification>;
}

impl Event for InProcessServerEvent {
    fn notification_mut(&mut self) -> Option<&mut ServerNotification> {
        match self {
            Self::ServerNotification(notification) => Some(notification),
            Self::ServerRequest(_) | Self::Lagged { .. } => None,
        }
    }
}

impl Event for AppServerEvent {
    fn notification_mut(&mut self) -> Option<&mut ServerNotification> {
        match self {
            Self::ServerNotification(notification) => Some(notification),
            Self::ServerRequest(_)
            | Self::Lagged { .. }
            | Self::CloudInventoryChanged(_)
            | Self::ThreadStreamDisconnected(_)
            | Self::ThreadStreamReconnected(_)
            | Self::Disconnected { .. } => None,
        }
    }
}

fn progress(event: &mut impl Event) -> Option<(CallKey, &mut String)> {
    if let ServerNotification::McpToolCallProgress(update) = event.notification_mut()? {
        let key = (
            update.thread_id.clone(),
            update.turn_id.clone(),
            update.item_id.clone(),
        );
        return Some((key, &mut update.message));
    }
    None
}

impl<E: Event> Sender<E> {
    pub fn send(&self, mut event: E) -> Result<(), mpsc::error::SendError<E>> {
        if let Some((key, message)) = progress(&mut event) {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if pending.len() >= self.progress_capacity && !pending.contains_key(&key) {
                return Ok(());
            }
            if pending.insert(key, std::mem::take(message)).is_some() {
                return Ok(());
            }
        }
        self.tx.send(event)
    }
}

impl<E: Event> Receiver<E> {
    pub async fn recv(&mut self) -> Option<E> {
        let mut event = self.rx.recv().await?;
        if let Some((key, message)) = progress(&mut event) {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            *message = pending.remove(&key).unwrap_or_default();
        }
        Some(event)
    }
}
