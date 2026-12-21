//! A view owns only the result channel. Dropping it cancels the worker on its next poll.
//! Use `spawn_blocking` for expensive synchronous work.

use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::RemoteHandle;
use std::future::poll_fn;
use std::task::Context;
use std::task::Poll;
use tokio::sync::mpsc;

/// Only the worker polls the submitted future. In the input loop, use `Some(reply) = task(&mut slot)`.
#[must_use = "store the task in the view that should receive its result"]
pub(crate) struct Task<T>(RemoteHandle<T>);

impl<T: Send + 'static> Task<T> {
    pub(crate) fn spawn(work: impl Future<Output = T> + Send + 'static) -> Self {
        let (worker, result) = work.remote_handle();
        tokio::spawn(worker);
        Self(result)
    }

    /// Empty slots disable a `Some(result)` select branch. Losing a race leaves the
    /// task in its slot so a keystroke can never cancel an in-flight request.
    pub(crate) async fn take(slot: &mut Option<Self>) -> Option<T> {
        let task = slot.as_mut()?;
        let result = poll_fn(|cx| task.poll_result(cx)).await;
        *slot = None;
        Some(result)
    }

    pub(crate) fn poll_result(&mut self, cx: &mut Context<'_>) -> Poll<T> {
        self.0.poll_unpin(cx)
    }
}

/// Poll a small group of concurrent requests in submission order, even after backpressure.
/// No request waits for another's reply.
#[derive(Default)]
pub(crate) struct OrderedStarts(Option<mpsc::UnboundedSender<BoxFuture<'static, ()>>>);

impl OrderedStarts {
    pub(crate) fn spawn<T: Send + 'static>(
        &mut self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Task<T> {
        let sender = self.0.get_or_insert_with(|| {
            let (sender, mut queue) = mpsc::unbounded_channel();
            let mut requests: Vec<BoxFuture<'static, ()>> = Vec::new();
            tokio::spawn(poll_fn(move |cx| {
                while let Poll::Ready(Some(request)) = queue.poll_recv(cx) {
                    requests.push(request);
                }
                requests.retain_mut(|request| request.poll_unpin(cx).is_pending());
                if queue.is_closed() && queue.is_empty() && requests.is_empty() {
                    return Poll::Ready(());
                }
                Poll::Pending
            }));
            sender
        });
        let (worker, result) = work.remote_handle();
        let _ = sender.send(worker.boxed());
        Task(result)
    }
}
