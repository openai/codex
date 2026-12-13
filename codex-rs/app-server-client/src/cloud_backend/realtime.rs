//! Signals one TUI-owned call on an unsubscribed Cloud socket. Only the native
//! attachment publishes notifications. Starts are fenced at CCA and cancellation
//! keeps the socket alive until CCA acknowledges a stop for that exact call.
//! An uncertain Start error is returned before silent, exact-session cleanup.

use super::CloudPluginCatalog;
use super::PreflightRejection;
use super::realtime_closes::Closes;
use crate::AppServerEvent;
use crate::RequestResult;
use codex_app_server_protocol as rpc;
use codex_cloud_client as cloud;
use color_eyre::eyre::Result;
use color_eyre::eyre::eyre;
use futures::Stream;
use futures::StreamExt;
use futures::stream::Peekable;
use serde_json::Value;
use serde_json::json;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use std::time::UNIX_EPOCH;
use tokio::sync::mpsc;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct Session {
    socket: cloud::RealtimeConnection,
    thread: String,
    // Only this call may be stopped, even if a new call starts in another client.
    session_id: String,
    // A rejected cleanup can be retried, but passive EOF must not report a call close.
    cleanup_only: bool,
}

struct Voice {
    login: Option<Arc<CloudPluginCatalog>>,
    session: Option<Session>,
    closes: Arc<Closes>,
}

type Response = oneshot::Sender<std::io::Result<RequestResult>>;

pub(super) enum Command {
    Request(
        Box<rpc::ClientRequest>,
        Result<(), super::MissingReplyAttachment>,
        Response,
    ),
    Unload(String),
}

// Only consume a stop at the front of the queue. Looking through the next Start
// would let a stop intended for the *new* call cancel its predecessor instead.
async fn next_stop(
    commands: Pin<&mut Peekable<impl Stream<Item = Command>>>,
    thread: Option<&str>,
) {
    let Some(thread) = thread else {
        return std::future::pending().await;
    };
    let command = commands
        .next_if(|command| match command {
            Command::Unload(id) => id == thread,
            Command::Request(request, _, _) => matches!(
                request.as_ref(),
                rpc::ClientRequest::ThreadRealtimeStop { params, .. } if params.thread_id == thread
            ),
        })
        .await;
    match command {
        Some(Command::Request(_, _, ack)) => {
            let _ = ack.send(Ok(Ok(json!({}))));
        }
        Some(Command::Unload(_)) => {}
        None => std::future::pending().await,
    }
}

pub(super) async fn run(
    client: Arc<cloud::Client>,
    login: Option<Arc<CloudPluginCatalog>>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut stopping: oneshot::Receiver<()>,
    output: UnboundedSender<AppServerEvent>,
    closes: Arc<Closes>,
) {
    let mut voice = Voice {
        login,
        session: None,
        closes,
    };
    let commands = futures::stream::poll_fn(|cx| commands.poll_recv(cx)).peekable();
    tokio::pin!(commands);
    loop {
        let command = tokio::select! {
            _ = &mut stopping => break,
            () = output.closed() => break,
            () = voice.listen(&output) => continue,
            command = commands.next() => match command { Some(c) => c, None => break },
        };
        let (request, admission, mut response) = match command {
            Command::Unload(thread) => {
                if voice.owns(&thread) {
                    voice.shutdown(&output, Some("requested")).await;
                }
                continue;
            }
            Command::Request(request, admission, response) => (request, admission, response),
        };

        // Even a rejected start owns its subsequent Stop. Register before polling
        // cancellation or checking admission, so neither can close the previous call.
        let registered = voice.register_start(&request, &output).await;
        let starting = match registered.and_then(|start| {
            admission?;
            Ok(start)
        }) {
            Ok(start) => start,
            Err(error) => {
                let _ = response.send(Ok(super::request_result(Err(error))));
                continue;
            }
        };
        let result = tokio::select! {
            biased;
            _ = &mut stopping => break,
            () = output.closed() => break,
            // Once we've admitted a Stop its caller going away doesn't undo it.
            () = next_stop(commands.as_mut(), starting.map(|(thread, _)| thread)) => None,
            () = response.closed(), if starting.is_some() => None,
            reply = voice.request(&client, &request, starting, &output) => Some(reply),
        };
        let result = match (result, starting) {
            (Some(Ok(reply)), _) => reply,
            (Some(Err(error)), _) => {
                voice.shutdown(&output, Some("transport_closed")).await;
                super::request_result(Err(error))
            }
            (None, Some((thread, _))) => {
                if voice.owns(thread) {
                    let stop = voice.shutdown(&output, Some("requested"));
                    tokio::pin!(stop);
                    loop {
                        tokio::select! {
                            () = &mut stop => break,
                            () = next_stop(commands.as_mut(), Some(thread)) => {}
                        }
                    }
                } else {
                    voice.closes.local(&output, thread, "requested");
                }
                super::request_result(Err(eyre!("Cloud voice startup was cancelled.")))
            }
            (None, None) => continue, // Only starts are cancellable.
        };
        let failed_start = starting.is_some() && result.is_err();
        if matches!(response.send(Ok(result)), Err(Ok(Ok(_)))) && starting.is_some() {
            // Cloud accepted Start, but its caller left while the reply was in flight.
            voice.shutdown(&output, Some("requested")).await;
        } else if failed_start {
            voice.shutdown(&output, /*reason*/ None).await;
        }
    }
    voice.shutdown(&output, Some("requested")).await;
}

pub(super) fn handles(request: &rpc::ClientRequest) -> bool {
    // CCA's appendSpeech targets whichever call is active on the thread; unlike
    // stop it cannot be scoped to our call. Never send another call our text.
    matches!(
        request,
        rpc::ClientRequest::ThreadRealtimeStart { .. }
            | rpc::ClientRequest::ThreadRealtimeStop { .. }
    )
}

impl Voice {
    async fn register_start<'a>(
        &mut self,
        request: &'a rpc::ClientRequest,
        output: &UnboundedSender<AppServerEvent>,
    ) -> Result<Option<(&'a str, &'a str)>> {
        let rpc::ClientRequest::ThreadRealtimeStart { params, .. } = request else {
            return Ok(None);
        };
        let Some(rpc::ThreadRealtimeStartTransport::ExistingCall { call_id, .. }) =
            &params.transport
        else {
            return Err(PreflightRejection("Cloud voice requires an existing call.").into());
        };
        if self.session.is_some() && !self.owns(&params.thread_id) {
            return Err(PreflightRejection("Stop the active Cloud voice call first.").into());
        }
        // Retire the previous call by ID before its replacement owns queued stops.
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.session_id != *call_id)
        {
            self.shutdown(output, /*reason*/ None).await;
            self.session = None;
        }
        self.closes.start(&params.thread_id, call_id);
        Ok(Some((&params.thread_id, call_id)))
    }

    async fn request(
        &mut self,
        client: &cloud::Client,
        request: &rpc::ClientRequest,
        starting: Option<(&str, &str)>,
        output: &UnboundedSender<AppServerEvent>,
    ) -> Result<RequestResult> {
        let mut wire = serde_json::to_value(request)?;
        if let Some((thread, call_id)) = starting {
            if matches!(thread, "" | "." | "..") {
                return Err(cloud::Error::InvalidEndpoint.into());
            }
            // Creating the call may have refreshed the bearer after the text connection opened.
            let credentials = match &self.login {
                Some(catalog) => Some(cloud::Credentials::new(
                    &catalog.current_token().await?,
                    &catalog.login.account,
                )?),
                None => None,
            };
            let socket = client.attach_realtime(credentials).await?;
            let deadline =
                (socket.estimated_server_time() + REQUEST_TIMEOUT).duration_since(UNIX_EPOCH)?;
            wire["params"]["startBeforeUnixMs"] = json!(u64::try_from(deadline.as_millis())?);
            wire["params"]["realtimeSessionId"] = json!(call_id);
            self.session = Some(Session {
                socket,
                thread: thread.to_owned(),
                session_id: call_id.to_owned(),
                cleanup_only: false,
            });
        } else if let rpc::ClientRequest::ThreadRealtimeStop { params, .. } = request {
            if self.owns(&params.thread_id) {
                return self
                    .stop_session(output, Some("requested"), wire["id"].take())
                    .await;
            }
            // Start is queued before Stop. If EOF already closed this call, avoid
            // closing it twice: the widget may now be draining its final caption.
            self.closes.local(output, &params.thread_id, "requested");
            return Ok(Ok(json!({})));
        }
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| eyre!("Cloud voice is not connected to this thread."))?;
        session.exchange(&wire).await
    }

    fn owns(&self, thread: &str) -> bool {
        self.session.as_ref().is_some_and(|s| s.thread == thread)
    }

    async fn listen(&mut self, output: &UnboundedSender<AppServerEvent>) {
        let Some(session) = self.session.as_mut() else {
            return std::future::pending().await;
        };
        // No notifications on this socket are authoritative. Drain until loss or another command.
        if session.socket.recv().await.is_err()
            && let Some(session) = self.session.take()
            && !session.cleanup_only
        {
            self.closes
                .local(output, &session.thread, "transport_closed");
        }
    }

    async fn shutdown(&mut self, output: &UnboundedSender<AppServerEvent>, reason: Option<&str>) {
        let _ = self
            .stop_session(output, reason, json!("cloud-voice-shutdown"))
            .await;
    }

    /// Explicit hangup and cancellation both end local media before Cloud confirms the stop.
    async fn stop_session(
        &mut self,
        output: &UnboundedSender<AppServerEvent>,
        reason: Option<&str>,
        id: Value,
    ) -> Result<RequestResult> {
        // Keep ownership until the exchange finishes so worker shutdown can still clean up.
        if let Some(session) = self.session.as_mut() {
            let stop = json!({"id":id,"method":"thread/realtime/stop",
                "params":{"threadId":session.thread,"realtimeSessionId":session.session_id}});
            // A write alone does not admit stop: Cloud queues it behind the pending start.
            let mut result = session.exchange(&stop).await;
            if reason == Some("requested") && matches!(result, Ok(Err(_))) {
                // The UI has already ended the call. Retry once on its owning socket.
                let mut retry = stop;
                retry["id"] = json!("cloud-voice-shutdown-retry");
                result = session.exchange(&retry).await;
            }
            let confirmed = matches!(&result, Ok(Ok(_)));
            if !confirmed {
                super::send_notification(
                    output,
                    rpc::ServerNotification::Warning(rpc::WarningNotification {
                        thread_id: Some(session.thread.clone()),
                        message: "Your local voice call ended, but Cloud did not confirm that it disconnected.".into(),
                    }),
                );
            }
            if let Some(mut reason) = reason {
                if !confirmed {
                    reason = "transport_closed";
                }
                self.closes.local(output, &session.thread, reason);
            } else if matches!(result, Ok(Err(_))) {
                session.cleanup_only = true;
                return result;
            }
            self.session = None;
            return result;
        }
        Ok(Ok(json!({})))
    }
}

impl Session {
    async fn exchange(&mut self, wire: &Value) -> Result<RequestResult> {
        let reply = tokio::time::timeout(REQUEST_TIMEOUT, self.socket.exchange(wire))
            .await
            .map_err(|_| eyre!("Timed out waiting for Cloud voice."))??;
        match serde_json::from_value(reply) {
            Ok(rpc::JSONRPCMessage::Response(reply)) => Ok(Ok(reply.result)),
            // Only the numeric code is safe to carry into client errors and diagnostics.
            Ok(rpc::JSONRPCMessage::Error(reply)) => Ok(Err(rpc::JSONRPCErrorError {
                code: reply.error.code,
                message: "Cloud rejected the voice request.".into(),
                data: None,
            })),
            _ => Err(eyre!("Invalid Cloud voice response.")),
        }
    }
}
