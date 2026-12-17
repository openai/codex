//! Drives SEP-2663 Tasks on the peer that accepted a tool call. A task never
//! falls back to issuing a new tool call when a follow-up request fails.

use crate::RmcpClient;
use crate::TaskProgress;
use crate::elicitation_client_service::ElicitationClientService;
use crate::oauth::OAuthRuntime;
use crate::request_cancellation::RequestCancellation;
use crate::request_cancellation::TaskCancellation;
use crate::request_input;
use crate::rmcp_client::ClientOperationError;
use crate::rmcp_client::remaining_operation_timeout;
use crate::service_error::TaskError;
use futures::future::TryMaybeDone;
use futures::future::try_join_all;
use futures::future::try_maybe_done;
use rmcp::RoleClient;
use rmcp::model::CallToolRequest;
use rmcp::model::CallToolResult;
use rmcp::model::CancelTaskParams;
use rmcp::model::CancelTaskRequest;
use rmcp::model::ClientRequest;
use rmcp::model::GetTaskParams;
use rmcp::model::GetTaskRequest;
use rmcp::model::RequestMetaObject;
use rmcp::model::ServerResult;
use rmcp::model::TASKS_EXTENSION_ID;
use rmcp::model::Task;
use rmcp::model::TaskPayload;
use rmcp::model::TaskStatus;
use rmcp::model::UpdateTaskParams;
use rmcp::model::UpdateTaskRequest;
use rmcp::service::PeerRequestOptions;
use rmcp::service::RunningService;
use rmcp::service::Service;
use rmcp::service::ServiceError;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::btree_map::Entry;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

type Connection = RunningService<RoleClient, ElicitationClientService>;

// A per-request timeout ends when the server accepts the call. Keep the
// original peer alive for subsequent requests without replaying tools/call.
pub(crate) enum ToolResponse {
    Complete(CallToolResult),
    Pending(Box<PendingTask>),
}

pub(crate) struct PendingTask {
    service: Arc<Connection>,
    inputs: ElicitationClientService,
    meta: Option<RequestMetaObject>,
    caps: RequestMetaObject,
    task: Task,
    oauth: Option<OAuthRuntime>,
    cancellation: TaskCancellation,
}

pub(crate) async fn call(
    service: Arc<Connection>,
    inputs: ElicitationClientService,
    request: CallToolRequest,
    meta: Option<RequestMetaObject>,
    oauth: Option<OAuthRuntime>,
) -> Result<ToolResponse, ServiceError> {
    let supports_tasks = service.peer().peer_info().is_some_and(|info| {
        info.capabilities
            .extensions
            .as_ref()
            .is_some_and(|extensions| extensions.contains_key(TASKS_EXTENSION_ID))
    });
    let mut caps = RequestMetaObject::new();
    if supports_tasks {
        let mut capabilities = inputs.get_info().capabilities;
        capabilities
            .extensions
            .get_or_insert_default()
            .insert(TASKS_EXTENSION_ID.to_owned(), Default::default());
        caps.set_client_capabilities(capabilities);
    }
    let (task, cancellation) = match request_input::request(
        &service,
        &inputs,
        ClientRequest::CallToolRequest(request),
        RequestCancellation::OnDrop,
        supports_tasks.then(|| TaskOptions {
            service: Arc::clone(&service),
            meta: meta.clone(),
            caps: caps.clone(),
        }),
    )
    .await?
    {
        (ServerResult::CreateTaskResult(result), Some(cancellation)) => (result.task, cancellation),
        (result, _) => {
            return request_input::complete_tool_result(result).map(ToolResponse::Complete);
        }
    };
    Ok(ToolResponse::Pending(Box::new(PendingTask {
        service,
        inputs,
        meta,
        caps,
        task,
        oauth,
        cancellation,
    })))
}

#[derive(Clone)]
pub(crate) struct TaskOptions {
    service: Arc<Connection>,
    meta: Option<RequestMetaObject>,
    pub(crate) caps: RequestMetaObject,
}

impl TaskOptions {
    pub(crate) fn cancel_on_drop(self, task: &Task) -> TaskCancellation {
        let mut params = CancelTaskParams::new(&task.task_id);
        params.meta = self.meta;
        let options = PeerRequestOptions::no_options().with_meta(self.caps);
        TaskCancellation::register(move || async move {
            let _ = RequestCancellation::OnDrop
                .send(
                    self.service.peer(),
                    ClientRequest::CancelTaskRequest(CancelTaskRequest::new(params)),
                    options,
                )
                .await;
        })
    }
}

// Keep the most recent server hint, including intervals longer than a minute.
// With no hint, back off until the task makes progress that needs our input.
#[derive(Default)]
struct PollSchedule {
    server_ms: Option<u64>,
    fallback: Duration,
}

impl PollSchedule {
    fn next_delay(&mut self, task: &Task, elapsed: Duration) -> Duration {
        self.server_ms = task.poll_interval_ms.or(self.server_ms);
        if let Some(ms) = self.server_ms {
            // A zero hint must not turn the poll loop into a tight retry.
            return Duration::from_millis(if ms == 0 { 100 } else { ms });
        }
        self.fallback = (self.fallback * 2).clamp(
            Duration::from_secs(/*secs*/ 1),
            Duration::from_secs(/*secs*/ 30),
        );
        // Leave time for a round trip if our backoff would outlive the task.
        // Expiry permits eviction but does not prove the result is gone.
        if let Some(ttl) = task.ttl_ms.map(Duration::from_millis) {
            let remaining = ttl.saturating_sub(elapsed);
            if !remaining.is_zero() && remaining <= self.fallback {
                return remaining / 2;
            }
        }
        self.fallback
    }
}

// Only show a fallback when the phase changes. Some servers omit an unchanged
// statusMessage, so an empty poll should not erase the last useful update.
struct Progress<'a> {
    on_progress: Option<&'a TaskProgress<'a>>,
    previous: Option<(TaskStatus, String)>,
}

impl Progress<'_> {
    async fn report(&mut self, task: &Task) {
        let Some(on_progress) = self.on_progress else {
            return;
        };
        let fallback = match task.status {
            TaskStatus::Working => "Working",
            TaskStatus::InputRequired => "Waiting for input",
            _ => return,
        };
        let message = task
            .status_message
            .as_deref()
            .filter(|s| !s.trim().is_empty());
        if let Some((status, previous)) = &self.previous
            && *status == task.status
            && message.is_none_or(|message| message == previous)
        {
            return;
        }
        let message = message.unwrap_or(fallback).to_owned();
        self.previous = Some((task.status, message.clone()));
        on_progress(message).await;
    }
}

impl PendingTask {
    async fn send(
        &self,
        request: ClientRequest,
        timeout: Option<Duration>,
    ) -> Result<ServerResult, ClientOperationError> {
        let mut options = PeerRequestOptions::no_options();
        options.meta = Some(self.caps.clone());
        options.timeout = timeout;
        RequestCancellation::OnDrop
            .send(self.service.peer(), request, options)
            .await
            .map_err(|error| match error {
                ServiceError::McpError(error) => ClientOperationError::Task(TaskError(error)),
                error => ClientOperationError::Service(error),
            })
    }

    // Retry only the read, on the accepting peer. The caller's deadline still
    // covers the wait, and neither server timing hint can be shortened.
    async fn poll(
        &self,
        interval: Duration,
        timeout: Option<Duration>,
    ) -> anyhow::Result<ServerResult> {
        // A failed poll and its retries share one budget, excluding OAuth preparation.
        let mut remaining = timeout;
        let mut attempt = 0;
        loop {
            if let Some(oauth) = &self.oauth {
                oauth.refresh_if_needed().await?;
            }
            let deadline = remaining.map(|budget| std::time::Instant::now() + budget);
            let mut get = GetTaskParams::new(self.task.task_id.clone());
            get.meta = self.meta.clone();
            let request = ClientRequest::GetTaskRequest(GetTaskRequest::new(get));
            match self.send(request, remaining).await {
                Ok(result) => return Ok(result),
                Err(error) => {
                    let Some(backoff) = RmcpClient::task_poll_retry_delay(&error, attempt) else {
                        return Err(error.redact_task_http_error().into());
                    };
                    let delay = interval.max(backoff);
                    if deadline.is_some_and(|end| {
                        delay >= end.saturating_duration_since(std::time::Instant::now())
                    }) {
                        return Err(error.redact_task_http_error().into());
                    }
                    tokio::time::sleep(delay).await;
                    remaining = remaining_operation_timeout("tasks/get", timeout, deadline)?;
                    attempt += 1;
                }
            }
        }
    }

    pub(crate) async fn finish<'a>(
        mut self: Box<Self>,
        timeout: Option<Duration>,
        shutdown: &CancellationToken,
        on_progress: Option<&'a TaskProgress<'a>>,
    ) -> anyhow::Result<CallToolResult> {
        let service = Arc::clone(&self.service);
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {}
            result = self.drive(timeout, on_progress) => return result,
            () = request_input::wait_for_close(&service) => {}
        }
        self.cancellation.disarm();
        Err(ClientOperationError::Service(ServiceError::TransportClosed).into())
    }

    async fn drive<'a>(
        &mut self,
        timeout: Option<Duration>,
        on_progress: Option<&'a TaskProgress<'a>>,
    ) -> anyhow::Result<CallToolResult> {
        // Measure every TTL from the initial task response, even if the server
        // changes it on a later poll.
        let started = tokio::time::Instant::now();
        let mut schedule = PollSchedule::default();
        let mut answered = HashSet::new();
        let mut prompts = BTreeMap::<String, TryMaybeDone<_>>::new();
        let mut progress = Progress {
            on_progress,
            previous: None,
        };
        progress.report(&self.task).await;
        loop {
            let interval = schedule.next_delay(&self.task, started.elapsed());
            let result = if prompts.is_empty() {
                tokio::time::sleep(interval).await;
                self.poll(interval, timeout).await?
            } else {
                // Borrow the prompts so an intervening poll can reconcile the
                // input IDs without losing pending prompts or completed answers.
                let mut ready = try_join_all(prompts.values_mut());
                if let Ok(done) = tokio::time::timeout(interval, &mut ready).await {
                    done?;
                    drop(ready);
                    let mut responses = BTreeMap::new();
                    for (key, prompt) in std::mem::take(&mut prompts) {
                        let TryMaybeDone::Done(value) = prompt else {
                            anyhow::bail!("missing MCP task input response");
                        };
                        responses.insert(key, value);
                    }
                    schedule.fallback = Duration::ZERO;
                    answered.extend(responses.keys().cloned());
                    let mut update = UpdateTaskParams::new(&self.task.task_id, responses);
                    update.meta = self.meta.clone();
                    if let Some(oauth) = &self.oauth {
                        oauth.refresh_if_needed().await?;
                    }
                    let ack = self
                        .send(
                            ClientRequest::UpdateTaskRequest(UpdateTaskRequest::new(update)),
                            timeout,
                        )
                        .await
                        .map_err(ClientOperationError::redact_task_http_error)?;
                    match ack {
                        ServerResult::TaskAckResult(_) | ServerResult::EmptyResult(_) => continue,
                        _ => anyhow::bail!("unexpected MCP task acknowledgement"),
                    }
                }
                // Keep driving prompts to unpause the caller's deadline. Check
                // the poll result before sending answers collected during it.
                let poll = self.poll(interval, timeout);
                tokio::pin!(poll);
                tokio::select! {
                    result = &mut poll => result?,
                    done = ready => {
                        done?;
                        poll.await?
                    }
                }
            };
            let ServerResult::GetTaskResult(result) = result else {
                anyhow::bail!("unexpected MCP task response");
            };
            let task = result.task;
            anyhow::ensure!(
                task.task.task_id == self.task.task_id,
                "MCP task identity changed"
            );
            self.task = task.task;
            match task.payload {
                TaskPayload::Working => {
                    progress.report(&self.task).await;
                    answered.clear();
                    prompts.clear();
                }
                TaskPayload::InputRequired { input_requests } => {
                    anyhow::ensure!(!input_requests.is_empty(), "empty MCP task input round");
                    progress.report(&self.task).await;
                    // A stale read can still include an acknowledged input. IDs
                    // are unique, so only keep those in the current snapshot.
                    answered.retain(|key| input_requests.contains_key(key));
                    prompts.retain(|key, _| input_requests.contains_key(key));
                    for (key, request) in input_requests {
                        if !answered.contains(&key)
                            && let Entry::Vacant(entry) = prompts.entry(key)
                        {
                            let request = request_input::standard_input(request)?;
                            let prompt =
                                request_input::respond_one(&self.service, &self.inputs, request);
                            entry.insert(try_maybe_done(Box::pin(prompt)));
                        }
                    }
                }
                TaskPayload::Completed { mut result } => {
                    // Decode as a tool result directly. The task already identifies
                    // the method, and rmcp requires a tool field even on receipts.
                    if result.get("content").is_none_or(Value::is_null)
                        && (result.is_empty()
                            || result.get("_meta").is_some_and(Value::is_object)
                            || (result.len() == 1
                                && result.get("resultType").and_then(Value::as_str)
                                    == Some("complete")))
                    {
                        result.insert("content".to_string(), Value::Array(Vec::new()));
                    }
                    return serde_json::from_value(Value::Object(result))
                        .map_err(|_| anyhow::anyhow!("invalid MCP task tool result"));
                }
                TaskPayload::Failed { error } => {
                    let error = serde_json::from_value(Value::Object(error)).map_err(|_| {
                        ClientOperationError::Service(ServiceError::UnexpectedResponse)
                    })?;
                    return Err(ClientOperationError::Task(TaskError(error)).into());
                }
                TaskPayload::Cancelled => anyhow::bail!("MCP task was cancelled"),
                _ => anyhow::bail!("unsupported MCP task status"),
            }
        }
    }
}

impl Drop for PendingTask {
    fn drop(&mut self) {
        if self.task.status.is_terminal() || self.service.is_closed() {
            self.cancellation.disarm();
        }
    }
}

#[cfg(test)]
#[path = "tool_task_tests.rs"]
mod tests;
