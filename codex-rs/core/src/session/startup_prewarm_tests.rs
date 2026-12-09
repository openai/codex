#![cfg(test)]

use super::PrewarmInput;
use crate::context_manager::ContextManager;
use std::task::Poll;

#[tokio::test]
async fn stopping_image_preparation_preserves_the_restore_barrier() {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let mut input = PrewarmInput::Restoring(receiver);
    {
        let image_readiness = input.take_restored_history();
        tokio::pin!(image_readiness);
        assert!(matches!(
            futures::poll!(&mut image_readiness),
            Poll::Pending
        ));
    }
    let frame_readiness = input.take_restored_history();
    tokio::pin!(frame_readiness);
    assert!(matches!(
        futures::poll!(&mut frame_readiness),
        Poll::Pending
    ));
    assert!(sender.send(ContextManager::default()).is_ok());
    assert!(frame_readiness.await.unwrap().is_some());
}
