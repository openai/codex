#![cfg(test)]
use super::SendQueue;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

#[tokio::test]
async fn ready_correction_waits_for_original_but_another_room_does_not() {
    let mut room = SendQueue::default();
    let mut other_room = SendQueue::default();
    let (posts, mut received) = mpsc::unbounded_channel();
    let (original_ready, wait_for_original) = oneshot::channel();
    let (correction_ready, wait_for_correction) = oneshot::channel();
    let first = posts.clone();
    room.push(async move {
        wait_for_original.await.unwrap();
        first.send("original").unwrap();
    });
    let second = posts.clone();
    room.push(async move {
        wait_for_correction.await.unwrap();
        second.send("correction").unwrap();
    });
    correction_ready.send(()).unwrap();
    other_room.push(async move { posts.send("other room").unwrap() });
    assert_eq!(received.recv().await, Some("other room"));
    assert!(received.try_recv().is_err());
    original_ready.send(()).unwrap();
    assert_eq!(received.recv().await, Some("original"));
    assert_eq!(received.recv().await, Some("correction"));
}
impl From<std::sync::Arc<crate::dot::transport::Message>> for super::PendingSend {
    fn from(message: std::sync::Arc<crate::dot::transport::Message>) -> Self {
        let request = message
            .request_id
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .unwrap_or_else(uuid::Uuid::new_v4);
        Self {
            attempt: request,
            retry: super::Retry {
                request,
                draft: message.content.text.clone().unwrap_or_default().into(),
                reply_to: message.reply_to.clone(),
                images: Vec::new(),
                unverified_images: false,
                restore_draft: true,
            },
            message,
            completed: None,
        }
    }
}
