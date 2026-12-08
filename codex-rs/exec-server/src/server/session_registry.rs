use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;
use std::time::Duration;

use codex_exec_server_protocol::JSONRPCErrorError;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ExecServerRuntimeOptions;
use crate::noise_relay::stream_handler::DirectNoiseAttachment;
use crate::rpc::RpcNotificationSender;
use crate::rpc::invalid_request;
use crate::rpc::session_already_attached;
use crate::server::process_handler::ProcessHandler;
use crate::telemetry::ExecServerTelemetry;
use crate::telemetry::record_recovery_retention_expired;

// Allow the 50s client window, up to 25s of disconnect detection skew, and 5s of margin.
#[cfg(not(test))]
const RECOVERY_RETENTION: Duration = Duration::from_secs(80);
#[cfg(test)]
const DETACHED_SESSION_TTL: Duration = Duration::from_millis(200);
#[cfg(not(test))]
const DETACHED_SESSION_TTL: Duration = RECOVERY_RETENTION;
#[cfg(test)]
const RPC_OUTPUT_RETENTION: Duration = Duration::from_millis(25);
#[cfg(not(test))]
const RPC_OUTPUT_RETENTION: Duration = RECOVERY_RETENTION;

pub(crate) struct SessionRegistry {
    sessions: Mutex<HashMap<String, Arc<SessionEntry>>>,
    telemetry: ExecServerTelemetry,
}

struct SessionEntry {
    session_id: String,
    process: ProcessHandler,
    attachment: StdMutex<SessionAttachment>,
}

struct SessionAttachment {
    owner: AttachmentState,
    // The resume future holds the claim. Cancellation releases it automatically.
    pending: Weak<DirectNoiseAttachment>,
}

enum AttachmentState {
    Attached {
        connection_id: ConnectionId,
        direct_attachment: Option<DirectNoiseAttachment>,
    },
    Detached {
        connection_id: ConnectionId,
        expires_at: tokio::time::Instant,
    },
}

enum ResumeOutcome {
    Attached,
    WaitForDetach(CancellationToken),
    Expired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ConnectionId(Uuid);

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone)]
pub(crate) struct SessionHandle {
    registry: Arc<SessionRegistry>,
    entry: Arc<SessionEntry>,
    connection_id: ConnectionId,
}

impl SessionRegistry {
    pub(crate) fn new(telemetry: ExecServerTelemetry) -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            telemetry,
        })
    }

    pub(crate) async fn attach(
        self: &Arc<Self>,
        resume_session_id: Option<String>,
        notifications: RpcNotificationSender,
        runtime_paths: ExecServerRuntimeOptions,
        direct_attachment: Option<DirectNoiseAttachment>,
    ) -> Result<SessionHandle, JSONRPCErrorError> {
        let connection_id = ConnectionId(Uuid::new_v4());
        let entry = if let Some(session_id) = resume_session_id {
            let direct_resume = direct_attachment.map(Arc::new);
            let mut waited_for_detach = false;
            loop {
                let (entry, outcome) = {
                    let mut sessions = self.sessions.lock().await;
                    let entry = sessions.get(&session_id).cloned().ok_or_else(|| {
                        invalid_request(format!("unknown session id {session_id}"))
                    })?;
                    let outcome = entry.try_resume(
                        connection_id,
                        direct_resume.as_ref(),
                        &notifications,
                        waited_for_detach,
                    )?;
                    if matches!(outcome, ResumeOutcome::Expired) {
                        sessions.remove(&session_id);
                    }
                    (entry, outcome)
                };
                match outcome {
                    ResumeOutcome::Attached => break entry,
                    ResumeOutcome::WaitForDetach(detached) => {
                        waited_for_detach = true;
                        detached.cancelled().await;
                    }
                    ResumeOutcome::Expired => {
                        record_recovery_retention_expired(
                            "detached_session_resume",
                            DETACHED_SESSION_TTL,
                        );
                        entry.process.shutdown().await;
                        return Err(invalid_request(format!("unknown session id {session_id}")));
                    }
                }
            }
        } else {
            let session_id = Uuid::new_v4().to_string();
            let entry = Arc::new(SessionEntry::new(
                session_id.clone(),
                ProcessHandler::new(
                    notifications,
                    self.telemetry.clone(),
                    runtime_paths,
                    RPC_OUTPUT_RETENTION,
                ),
                connection_id,
                direct_attachment,
            ));
            self.sessions
                .lock()
                .await
                .insert(session_id, Arc::clone(&entry));
            entry
        };

        Ok(SessionHandle {
            registry: Arc::clone(self),
            entry,
            connection_id,
        })
    }

    pub(crate) async fn shutdown(&self) {
        let sessions = std::mem::take(&mut *self.sessions.lock().await);
        for entry in sessions.into_values() {
            entry.process.shutdown().await;
        }
    }

    async fn expire_if_detached(&self, session_id: String, connection_id: ConnectionId) {
        tokio::time::sleep(DETACHED_SESSION_TTL).await;

        let removed = {
            let mut sessions = self.sessions.lock().await;
            let Some(entry) = sessions.get(&session_id) else {
                return;
            };
            if !entry.is_detached_connection_expired(connection_id, tokio::time::Instant::now()) {
                return;
            }
            sessions.remove(&session_id)
        };

        if let Some(entry) = removed {
            record_recovery_retention_expired("detached_session_timer", DETACHED_SESSION_TTL);
            entry.process.shutdown().await;
        }
    }
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            telemetry: ExecServerTelemetry::default(),
        }
    }
}

impl SessionEntry {
    fn new(
        session_id: String,
        process: ProcessHandler,
        connection_id: ConnectionId,
        direct_attachment: Option<DirectNoiseAttachment>,
    ) -> Self {
        Self {
            session_id,
            process,
            attachment: StdMutex::new(SessionAttachment {
                owner: AttachmentState::Attached {
                    connection_id,
                    direct_attachment,
                },
                pending: Weak::new(),
            }),
        }
    }

    fn try_resume(
        &self,
        connection_id: ConnectionId,
        direct_resume: Option<&Arc<DirectNoiseAttachment>>,
        notifications: &RpcNotificationSender,
        waited_for_detach: bool,
    ) -> Result<ResumeOutcome, JSONRPCErrorError> {
        let mut attachment = self
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A fresh same-harness request can replace a pending claim. A waiter
        // must still own that exact claim when it wakes, even if its successor
        // has already detached or canceled.
        let pending_blocks_resume = match (attachment.pending.upgrade(), direct_resume) {
            (Some(pending), Some(resume)) if waited_for_detach => !Arc::ptr_eq(&pending, resume),
            (Some(pending), Some(resume)) => pending.harness_key != resume.harness_key,
            (Some(_), None) => true,
            (None, _) => waited_for_detach,
        };
        let busy = || {
            session_already_attached(format!(
                "session {} is already attached to another connection",
                self.session_id
            ))
        };
        match (&attachment.owner, direct_resume) {
            (AttachmentState::Detached { expires_at, .. }, _)
                if tokio::time::Instant::now() >= *expires_at =>
            {
                return Ok(ResumeOutcome::Expired);
            }
            _ if pending_blocks_resume => return Err(busy()),
            (
                AttachmentState::Attached {
                    direct_attachment: Some(previous),
                    ..
                },
                Some(replacement),
            ) if replacement.harness_key == previous.harness_key => {
                // The old dispatcher drains received replies and stops its
                // requests before detaching and releasing ownership.
                if let Some(disconnect) = previous.disconnect.upgrade() {
                    disconnect.send_replace(true);
                }
                let detached = previous.detached.clone();
                attachment.pending = Arc::downgrade(replacement);
                return Ok(ResumeOutcome::WaitForDetach(detached));
            }
            (AttachmentState::Attached { .. }, _) => return Err(busy()),
            (AttachmentState::Detached { .. }, _) => {}
        }

        self.process
            .set_notification_sender(Some(notifications.clone()));
        attachment.owner = AttachmentState::Attached {
            connection_id,
            direct_attachment: direct_resume.map(Arc::as_ref).cloned(),
        };
        attachment.pending = Weak::new();
        Ok(ResumeOutcome::Attached)
    }

    fn detach(&self, connection_id: ConnectionId) -> bool {
        let mut attachment = self
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let AttachmentState::Attached {
            connection_id: current,
            direct_attachment,
        } = &attachment.owner
        else {
            return false;
        };
        if *current != connection_id {
            return false;
        }

        let detached = direct_attachment
            .as_ref()
            .map(|direct| direct.detached.clone());
        self.process.set_notification_sender(/*notifications*/ None);
        attachment.owner = AttachmentState::Detached {
            connection_id,
            expires_at: tokio::time::Instant::now() + DETACHED_SESSION_TTL,
        };
        if let Some(detached) = detached {
            detached.cancel();
        }
        true
    }

    fn is_attached_to(&self, connection_id: ConnectionId) -> bool {
        matches!(self.attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).owner, AttachmentState::Attached { connection_id: current, .. } if current == connection_id)
    }

    fn is_detached_connection_expired(
        &self,
        connection_id: ConnectionId,
        now: tokio::time::Instant,
    ) -> bool {
        let attachment = self
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        matches!(attachment.owner, AttachmentState::Detached { connection_id: detached, expires_at, .. } if detached == connection_id && now >= expires_at)
    }
}

impl SessionHandle {
    pub(crate) fn session_id(&self) -> &str {
        &self.entry.session_id
    }

    pub(crate) fn connection_id(&self) -> String {
        self.connection_id.to_string()
    }

    pub(crate) fn is_session_attached(&self) -> bool {
        self.entry.is_attached_to(self.connection_id)
    }

    pub(crate) fn process(&self) -> &ProcessHandler {
        &self.entry.process
    }

    pub(crate) async fn detach(&self) {
        if !self.entry.detach(self.connection_id) {
            return;
        }

        let registry = Arc::clone(&self.registry);
        let session_id = self.entry.session_id.clone();
        let connection_id = self.connection_id;
        tokio::spawn(async move {
            registry.expire_if_detached(session_id, connection_id).await;
        });
    }
}

#[cfg(test)]
#[path = "session_registry_tests.rs"]
mod tests;
