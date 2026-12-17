//! Tracks pending approvals and questions on their originating connections.
//! A question or permission reply consumes only the matching thread and RPC ID.

use std::collections::HashMap;

use crate::app_command::AppCommand;
use crate::app_server_approval_conversions::granted_permission_profile_from_request;
use crate::history_cell;
use codex_app_server_client::AppServerReplyHandle;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::CommandExecutionRequestApprovalResponse;
use codex_app_server_protocol::FileChangeRequestApprovalResponse;
use codex_app_server_protocol::McpServerElicitationRequest;
use codex_app_server_protocol::McpServerElicitationRequestResponse;
use codex_app_server_protocol::PermissionsRequestApprovalResponse;
use codex_app_server_protocol::RequestId as AppServerRequestId;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ToolRequestUserInputQuestion;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile as CoreRequestPermissionProfile;

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AppServerRequestResolution {
    pub(super) request_id: AppServerRequestId,
    pub(super) result: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnsupportedAppServerRequest {
    pub(super) request_id: AppServerRequestId,
    pub(super) message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedAppServerRequest {
    ExecApproval {
        thread_id: String,
        id: String,
    },
    FileChangeApproval {
        thread_id: String,
        id: String,
    },
    PermissionsApproval {
        thread_id: String,
        request_id: AppServerRequestId,
    },
    UserInput {
        request_id: AppServerRequestId,
    },
    AppSignIn {
        thread_id: String,
        server_name: String,
        request_id: AppServerRequestId,
    },
    McpElicitation {
        server_name: String,
        request_id: AppServerRequestId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedThreadAppServerRequest {
    pub(crate) thread_id: String,
    pub(crate) request: ResolvedAppServerRequest,
}

pub(in crate::app) struct BufferedServerRequest {
    pub(in crate::app) request: ServerRequest,
    pub(in crate::app) reply: AppServerReplyHandle,
}

impl BufferedServerRequest {
    pub(in crate::app) fn new(request: ServerRequest, origin: &AppServerRequestHandle) -> Self {
        Self {
            reply: origin.server_request_reply_handle(request.id().clone()),
            request,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct PendingAppServerRequests {
    exec_approvals: HashMap<(String, String), PendingServerRequest>,
    file_change_approvals: HashMap<(String, String), PendingServerRequest>,
    permissions_approvals: HashMap<(String, AppServerRequestId), PendingServerRequest>,
    user_inputs: HashMap<(String, AppServerRequestId), PendingUserInputRequest>,
    mcp_requests: HashMap<McpRequestKey, PendingServerRequest>,
    pub(super) user_verification: super::user_verification_requests::UserVerificationRequests,
}

impl PendingAppServerRequests {
    fn canonical_thread_id(thread_id: &str) -> String {
        codex_protocol::ThreadId::from_string(thread_id)
            .map(|thread_id| thread_id.to_string())
            .unwrap_or_else(|_| thread_id.to_string())
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.retain_threads(|_| false);
    }

    pub(super) fn retain_threads(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.user_verification.retain_threads(&mut keep);
        self.retain_replayable_requests(keep);
    }

    /// A verification belongs to its original connection. The server excludes it
    /// from thread/resume replay, so it lives until resolved or its owner disconnects.
    pub(super) fn retain_replayable_requests(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.exec_approvals.retain(|(thread, _), _| keep(thread));
        self.file_change_approvals
            .retain(|(thread, _), _| keep(thread));
        self.permissions_approvals
            .retain(|(thread, _), _| keep(thread));
        self.user_inputs.retain(|(thread, _), _| keep(thread));
        self.mcp_requests.retain(|key, _| {
            keep(&key.thread_id)
                || self.user_verification.contains(
                    &key.thread_id,
                    &key.server_name,
                    &key.request_id,
                )
        });
    }

    pub(super) fn cancel_thread_verification(&mut self, thread_id: &str) {
        for (server_name, request_id) in self.user_verification.cancel_thread(thread_id) {
            self.mcp_requests.remove(&McpRequestKey {
                thread_id: Self::canonical_thread_id(thread_id),
                server_name,
                request_id,
            });
        }
    }

    #[cfg(test)]
    pub(super) fn note_server_request(
        &mut self,
        request: &ServerRequest,
    ) -> Option<UnsupportedAppServerRequest> {
        self.note_server_request_owned(request, /*reply*/ None)
    }

    fn note_server_request_owned(
        &mut self,
        request: &ServerRequest,
        reply: Option<AppServerReplyHandle>,
    ) -> Option<UnsupportedAppServerRequest> {
        let pending = |request_id: &AppServerRequestId| PendingServerRequest {
            app_sign_in: false,
            request_id: request_id.clone(),
            reply: reply.clone(),
        };
        match request {
            ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
                let approval_id = params
                    .approval_id
                    .clone()
                    .unwrap_or_else(|| params.item_id.clone());
                self.exec_approvals.insert(
                    (Self::canonical_thread_id(&params.thread_id), approval_id),
                    pending(request_id),
                );
                None
            }
            ServerRequest::FileChangeRequestApproval { request_id, params } => {
                self.file_change_approvals.insert(
                    (
                        Self::canonical_thread_id(&params.thread_id),
                        params.item_id.clone(),
                    ),
                    pending(request_id),
                );
                None
            }
            ServerRequest::PermissionsRequestApproval { request_id, params } => {
                // TODO(anp): Remove this duplicate validation once core permission paths remain
                // PathUri after crossing the app-server boundary. Native permission paths do not
                // yet have an ingress validation step, so validate them here before recording the
                // request as pending. Discovering an invalid path later in a UI delivery path
                // would leave the app-server RPC waiting without a clean rejection path.
                if let Err(err) = CoreRequestPermissionProfile::try_from(params.permissions.clone())
                {
                    return Some(UnsupportedAppServerRequest {
                        request_id: request_id.clone(),
                        message: format!("failed to localize requested filesystem paths: {err}"),
                    });
                }
                self.permissions_approvals.insert(
                    (
                        Self::canonical_thread_id(&params.thread_id),
                        request_id.clone(),
                    ),
                    pending(request_id),
                );
                None
            }
            ServerRequest::ToolRequestUserInput { request_id, params } => {
                self.user_inputs.insert(
                    (
                        Self::canonical_thread_id(&params.thread_id),
                        request_id.clone(),
                    ),
                    PendingUserInputRequest {
                        request: pending(request_id),
                        questions: params.questions.clone(),
                    },
                );
                None
            }
            ServerRequest::McpServerElicitationRequest { request_id, params } => {
                let thread_id = Self::canonical_thread_id(&params.thread_id);
                self.user_verification
                    .note_request(&thread_id, request_id, params);
                let mut request = pending(request_id);
                request.app_sign_in =
                    matches!(params.request, McpServerElicitationRequest::Url { .. })
                        && crate::bottom_pane::AppLinkViewParams::is_app_sign_in_url(
                            &params.server_name,
                            params.environment_id.as_deref(),
                        );
                self.mcp_requests.insert(
                    McpRequestKey {
                        thread_id,
                        server_name: params.server_name.clone(),
                        request_id: request_id.clone(),
                    },
                    request,
                );
                None
            }
            ServerRequest::DynamicToolCall { .. } => None,
            ServerRequest::ChatgptAuthTokensRefresh { .. } => None,
            ServerRequest::AttestationGenerate { request_id, .. } => {
                Some(UnsupportedAppServerRequest {
                    request_id: request_id.clone(),
                    message: "Attestation generation is not available in TUI.".to_string(),
                })
            }
            ServerRequest::ApplyPatchApproval { request_id, .. } => {
                Some(UnsupportedAppServerRequest {
                    request_id: request_id.clone(),
                    message: "Legacy patch approval requests are not available in TUI yet."
                        .to_string(),
                })
            }
            ServerRequest::ExecCommandApproval { request_id, .. } => {
                Some(UnsupportedAppServerRequest {
                    request_id: request_id.clone(),
                    message: "Legacy command approval requests are not available in TUI yet."
                        .to_string(),
                })
            }
        }
    }

    pub(in crate::app) fn note_buffered_request(
        &mut self,
        request: &BufferedServerRequest,
    ) -> Option<UnsupportedAppServerRequest> {
        self.note_server_request_owned(&request.request, Some(request.reply.clone()))
    }

    #[cfg(test)]
    pub(super) fn take_resolution<T>(
        &mut self,
        thread_id: &str,
        op: T,
    ) -> Result<Option<AppServerRequestResolution>, String>
    where
        T: Into<AppCommand>,
    {
        Ok(self
            .take_resolution_record(thread_id, op)?
            .map(|resolution| AppServerRequestResolution {
                request_id: resolution.request.request_id,
                result: resolution.result,
            }))
    }

    pub(in crate::app) fn take_resolution_record<T>(
        &mut self,
        thread_id: &str,
        op: T,
    ) -> Result<Option<PendingResolution>, String>
    where
        T: Into<AppCommand>,
    {
        let thread_id = Self::canonical_thread_id(thread_id);
        let op: AppCommand = match op.into() {
            AppCommand::ResolveAppSignIn {
                server_name,
                request_id,
                decision,
            } => AppCommand::resolve_elicitation(
                server_name,
                request_id,
                decision,
                /*content*/ None,
                /*meta*/ None,
            ),
            AppCommand::ResolveUserVerification {
                server_name,
                request_id,
                response,
            } => {
                let (decision, content, meta) = match response {
                    crate::app_command::UserVerificationResponse::Accept { proof } => (
                        codex_app_server_protocol::McpServerElicitationAction::Accept,
                        Some(
                            serde_json::to_value(proof)
                                .map_err(|_| "Invalid verification proof".to_string())?,
                        ),
                        None,
                    ),
                    crate::app_command::UserVerificationResponse::Cancel => (
                        codex_app_server_protocol::McpServerElicitationAction::Cancel,
                        None,
                        Some(serde_json::json!({"openai/userVerificationReason": "userCancelled"})),
                    ),
                    crate::app_command::UserVerificationResponse::Failed { error } => {
                        // Serialize only the closed protocol reason, never the display message.
                        let error = serde_json::to_value(error)
                            .map_err(|_| "Invalid verification error".to_string())?;
                        (
                            codex_app_server_protocol::McpServerElicitationAction::Cancel,
                            None,
                            Some(
                                serde_json::json!({"openai/userVerificationReason": error["reason"]}),
                            ),
                        )
                    }
                };
                AppCommand::ResolveElicitation {
                    server_name,
                    request_id,
                    decision,
                    content,
                    meta,
                }
            }
            op => op,
        };
        if let AppCommand::ResolveElicitation {
            server_name,
            request_id,
            ..
        } = &op
        {
            self.user_verification
                .remove(&thread_id, server_name, request_id);
        }
        let resolution = match &op {
            AppCommand::ExecApproval { id, decision, .. } => self
                .exec_approvals
                .remove(&(thread_id.clone(), id.clone()))
                .map(|request| {
                    Ok::<PendingResolution, String>(PendingResolution {
                        request,
                        history: None,
                        result: serde_json::to_value(CommandExecutionRequestApprovalResponse {
                            decision: decision.clone(),
                        })
                        .map_err(|err| {
                            format!(
                                "failed to serialize command execution approval response: {err}"
                            )
                        })?,
                    })
                })
                .transpose()?,
            AppCommand::PatchApproval { id, decision } => self
                .file_change_approvals
                .remove(&(thread_id.clone(), id.clone()))
                .map(|request| {
                    Ok::<PendingResolution, String>(PendingResolution {
                        request,
                        history: None,
                        result: serde_json::to_value(FileChangeRequestApprovalResponse {
                            decision: decision.clone(),
                        })
                        .map_err(|err| {
                            format!("failed to serialize file change approval response: {err}")
                        })?,
                    })
                })
                .transpose()?,
            AppCommand::RequestPermissionsResponse { id, response } => self
                .permissions_approvals
                .remove(&(thread_id.clone(), id.clone()))
                .map(|request| {
                    let message = if response.permissions.is_empty() {
                        "You did not grant additional permissions"
                    } else if response.strict_auto_review {
                        "You granted additional permissions with strict auto review"
                    } else if response.scope == PermissionGrantScope::Session {
                        "You granted additional permissions for this session"
                    } else {
                        "You granted additional permissions"
                    };
                    Ok::<PendingResolution, String>(PendingResolution {
                        request,
                        history: Some(Box::new(history_cell::PlainHistoryCell::new(vec![
                            message.into(),
                        ]))),
                        result: serde_json::to_value(PermissionsRequestApprovalResponse {
                            permissions: granted_permission_profile_from_request(
                                response.permissions.clone(),
                            ),
                            scope: response.scope.into(),
                            strict_auto_review: response.strict_auto_review.then_some(true),
                        })
                        .map_err(|err| {
                            format!("failed to serialize permissions approval response: {err}")
                        })?,
                    })
                })
                .transpose()?,
            AppCommand::UserInputAnswer { id, response } => self
                .user_inputs
                .remove(&(thread_id.clone(), id.clone()))
                .map(|pending| {
                    Ok::<PendingResolution, String>(PendingResolution {
                        request: pending.request,
                        history: Some(Box::new(history_cell::RequestUserInputResultCell {
                            questions: pending.questions,
                            answers: response.answers.clone(),
                            interrupted: false,
                        })),
                        result: serde_json::to_value(response).map_err(|err| {
                            format!("failed to serialize request_user_input response: {err}")
                        })?,
                    })
                })
                .transpose()?,
            AppCommand::ResolveElicitation {
                server_name,
                request_id,
                decision,
                content,
                meta,
            } => self
                .mcp_requests
                .remove(&McpRequestKey {
                    thread_id: thread_id.clone(),
                    server_name: server_name.to_string(),
                    request_id: request_id.clone(),
                })
                .map(|request| {
                    Ok::<PendingResolution, String>(PendingResolution {
                        request,
                        history: None,
                        result: serde_json::to_value(McpServerElicitationRequestResponse {
                            action: *decision,
                            content: content.clone(),
                            meta: meta.clone(),
                        })
                        .map_err(|err| {
                            format!("failed to serialize MCP elicitation response: {err}")
                        })?,
                    })
                })
                .transpose()?,
            _ => None,
        };
        Ok(resolution)
    }

    pub(super) fn resolve_notification(
        &mut self,
        thread_id: &str,
        request_id: &AppServerRequestId,
    ) -> Option<ResolvedThreadAppServerRequest> {
        let thread_id = Self::canonical_thread_id(thread_id);
        if let Some(key) = self.exec_approvals.iter().find_map(|(key, value)| {
            (key.0 == thread_id && &value.request_id == request_id).then(|| key.clone())
        }) {
            self.exec_approvals.remove(&key);
            return Some(ResolvedThreadAppServerRequest {
                thread_id: key.0.clone(),
                request: ResolvedAppServerRequest::ExecApproval {
                    thread_id: key.0,
                    id: key.1,
                },
            });
        }

        if let Some(key) = self.file_change_approvals.iter().find_map(|(key, value)| {
            (key.0 == thread_id && &value.request_id == request_id).then(|| key.clone())
        }) {
            self.file_change_approvals.remove(&key);
            return Some(ResolvedThreadAppServerRequest {
                thread_id: key.0.clone(),
                request: ResolvedAppServerRequest::FileChangeApproval {
                    thread_id: key.0,
                    id: key.1,
                },
            });
        }

        let key = (thread_id.clone(), request_id.clone());
        if self.permissions_approvals.remove(&key).is_some() {
            return Some(ResolvedThreadAppServerRequest {
                thread_id: thread_id.clone(),
                request: ResolvedAppServerRequest::PermissionsApproval {
                    thread_id,
                    request_id: request_id.clone(),
                },
            });
        }

        if self.user_inputs.remove(&key).is_some() {
            return Some(ResolvedThreadAppServerRequest {
                thread_id,
                request: ResolvedAppServerRequest::UserInput {
                    request_id: request_id.clone(),
                },
            });
        }

        if let Some(key) = self.mcp_requests.iter().find_map(|(key, value)| {
            (key.thread_id == thread_id && &value.request_id == request_id).then(|| key.clone())
        }) {
            let pending = self.mcp_requests.remove(&key)?;
            self.user_verification
                .remove(&key.thread_id, &key.server_name, &key.request_id);
            return Some(ResolvedThreadAppServerRequest {
                thread_id: key.thread_id,
                request: if pending.app_sign_in {
                    ResolvedAppServerRequest::AppSignIn {
                        thread_id,
                        server_name: key.server_name,
                        request_id: key.request_id,
                    }
                } else {
                    ResolvedAppServerRequest::McpElicitation {
                        server_name: key.server_name,
                        request_id: key.request_id,
                    }
                },
            });
        }

        None
    }

    pub(super) fn contains_server_request(&self, request: &ServerRequest) -> bool {
        matches!(request, ServerRequest::ChatgptAuthTokensRefresh { .. })
            || self.pending_request(request).is_some()
    }

    fn pending_request(&self, request: &ServerRequest) -> Option<&PendingServerRequest> {
        match request {
            ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
                let approval_id = params.approval_id.as_ref().unwrap_or(&params.item_id);
                self.exec_approvals
                    .get(&(
                        Self::canonical_thread_id(&params.thread_id),
                        approval_id.clone(),
                    ))
                    .filter(|pending| &pending.request_id == request_id)
            }
            ServerRequest::FileChangeRequestApproval { request_id, params } => self
                .file_change_approvals
                .get(&(
                    Self::canonical_thread_id(&params.thread_id),
                    params.item_id.clone(),
                ))
                .filter(|pending| &pending.request_id == request_id),
            ServerRequest::PermissionsRequestApproval { request_id, params } => {
                self.permissions_approvals.get(&(
                    Self::canonical_thread_id(&params.thread_id),
                    request_id.clone(),
                ))
            }
            ServerRequest::ToolRequestUserInput { request_id, params } => self
                .user_inputs
                .get(&(
                    Self::canonical_thread_id(&params.thread_id),
                    request_id.clone(),
                ))
                .map(|pending| &pending.request),
            ServerRequest::McpServerElicitationRequest { request_id, params } => {
                self.mcp_requests.get(&McpRequestKey {
                    thread_id: Self::canonical_thread_id(&params.thread_id),
                    server_name: params.server_name.clone(),
                    request_id: request_id.clone(),
                })
            }
            ServerRequest::ChatgptAuthTokensRefresh { .. } => None,
            ServerRequest::DynamicToolCall { .. }
            | ServerRequest::AttestationGenerate { .. }
            | ServerRequest::ApplyPatchApproval { .. }
            | ServerRequest::ExecCommandApproval { .. } => None,
        }
    }

    pub(in crate::app) fn buffered_request(
        &self,
        request: ServerRequest,
    ) -> Option<BufferedServerRequest> {
        let reply = self.pending_request(&request)?.reply.clone()?;
        Some(BufferedServerRequest { request, reply })
    }
}

#[derive(Debug)]
struct PendingUserInputRequest {
    questions: Vec<ToolRequestUserInputQuestion>,
    request: PendingServerRequest,
}

#[derive(Debug)]
pub(in crate::app) struct PendingServerRequest {
    app_sign_in: bool,
    pub(in crate::app) request_id: AppServerRequestId,
    pub(in crate::app) reply: Option<AppServerReplyHandle>,
}

pub(in crate::app) struct PendingResolution {
    pub(in crate::app) request: PendingServerRequest,
    pub(in crate::app) result: serde_json::Value,
    /// Only publish the decision after the original connection accepts the reply.
    pub(in crate::app) history: Option<Box<dyn history_cell::HistoryCell>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct McpRequestKey {
    thread_id: String,
    server_name: String,
    request_id: AppServerRequestId,
}

#[cfg(test)]
mod tests {
    use super::PendingAppServerRequests;
    use super::ResolvedAppServerRequest;
    use super::ResolvedThreadAppServerRequest;
    use super::UnsupportedAppServerRequest;
    use crate::app_command::AppCommand as Op;
    use codex_app_server_protocol::AdditionalFileSystemPermissions;
    use codex_app_server_protocol::AdditionalNetworkPermissions;
    use codex_app_server_protocol::CommandExecutionApprovalDecision;
    use codex_app_server_protocol::CommandExecutionRequestApprovalParams;
    use codex_app_server_protocol::FileChangeApprovalDecision;
    use codex_app_server_protocol::FileChangeRequestApprovalParams;
    use codex_app_server_protocol::McpElicitationObjectType;
    use codex_app_server_protocol::McpElicitationSchema;
    use codex_app_server_protocol::McpServerElicitationAction;
    use codex_app_server_protocol::McpServerElicitationRequest;
    use codex_app_server_protocol::McpServerElicitationRequestParams;
    use codex_app_server_protocol::PermissionGrantScope;
    use codex_app_server_protocol::PermissionsRequestApprovalParams;
    use codex_app_server_protocol::PermissionsRequestApprovalResponse;
    use codex_app_server_protocol::RequestId as AppServerRequestId;
    use codex_app_server_protocol::ServerRequest;
    use codex_app_server_protocol::ToolRequestUserInputAnswer;
    use codex_app_server_protocol::ToolRequestUserInputParams;
    use codex_app_server_protocol::ToolRequestUserInputResponse;
    use codex_protocol::models::FileSystemPermissions;
    use codex_protocol::models::NetworkPermissions;
    use codex_protocol::request_permissions::RequestPermissionProfile;
    use codex_utils_absolute_path::AbsolutePathBuf;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn resolves_exec_approval_through_app_server_request_id() {
        let mut pending = PendingAppServerRequests::default();
        let request = ServerRequest::CommandExecutionRequestApproval {
            request_id: AppServerRequestId::Integer(41),
            params: CommandExecutionRequestApprovalParams {
                kind: Default::default(),
                thread_id: "thread-1".to_string(),
                turn_id: "turn-1".to_string(),
                item_id: "call-1".to_string(),
                started_at_ms: 0,
                approval_id: Some("approval-1".to_string()),
                environment_id: None,
                reason: None,
                network_approval_context: None,
                command: Some("ls".to_string()),
                cwd: None,
                command_actions: None,
                additional_permissions: None,
                proposed_execpolicy_amendment: None,
                proposed_network_policy_amendments: None,
                available_decisions: None,
            },
        };

        assert_eq!(pending.note_server_request(&request), None);

        let resolution = pending
            .take_resolution(
                "thread-1",
                &Op::ExecApproval {
                    id: "approval-1".to_string(),
                    turn_id: None,
                    decision: CommandExecutionApprovalDecision::Accept,
                },
            )
            .expect("resolution should serialize")
            .expect("request should be pending");

        assert_eq!(resolution.request_id, AppServerRequestId::Integer(41));
        assert_eq!(resolution.result, json!({ "decision": "accept" }));
    }

    #[test]
    fn colliding_approvals_resolve_only_on_their_own_thread() {
        let approvals = [
            (
                "item/commandExecution/requestApproval",
                Op::ExecApproval {
                    id: "shared-id".to_string(),
                    turn_id: None,
                    decision: CommandExecutionApprovalDecision::Accept,
                },
            ),
            (
                "item/fileChange/requestApproval",
                Op::PatchApproval {
                    id: "shared-id".to_string(),
                    decision: FileChangeApprovalDecision::Accept,
                },
            ),
            (
                "item/permissions/requestApproval",
                Op::RequestPermissionsResponse {
                    id: AppServerRequestId::Integer(1),
                    response: codex_protocol::request_permissions::RequestPermissionsResponse {
                        permissions: RequestPermissionProfile::default(),
                        scope: codex_protocol::request_permissions::PermissionGrantScope::Turn,
                        strict_auto_review: false,
                    },
                },
            ),
        ];

        for (method, op) in approvals {
            let mut pending = PendingAppServerRequests::default();
            let thread_ids = [
                codex_protocol::ThreadId::new().to_string(),
                codex_protocol::ThreadId::new().to_string(),
            ];
            for (index, thread_id) in thread_ids.iter().enumerate() {
                let wire_thread_id = if index == 0 {
                    thread_id.to_ascii_uppercase()
                } else {
                    thread_id.replace('-', "")
                };
                let request: ServerRequest = serde_json::from_value(json!({
                    "method": method,
                    "id": 1,
                    "params": {
                        "threadId": wire_thread_id,
                        "turnId": "turn-1",
                        "itemId": "shared-id",
                        "startedAtMs": 0,
                        "cwd": if cfg!(windows) { r"C:\tmp" } else { "/tmp" },
                        "permissions": {},
                    },
                }))
                .expect("approval request should deserialize");
                assert_eq!(pending.note_server_request(&request), None);
                assert!(pending.contains_server_request(&request));
            }
            assert!(
                pending
                    .take_resolution("unrelated-thread", &op)
                    .unwrap()
                    .is_none()
            );
            let [remote, local] = thread_ids;
            let id = AppServerRequestId::Integer(1);
            let resolved = pending.resolve_notification(&remote, &id).unwrap();
            assert_eq!(resolved.thread_id, remote);
            assert_eq!(pending.take_resolution(&remote, &op).unwrap(), None);
            let resolution = pending
                .take_resolution(&local, &op)
                .unwrap()
                .expect("the other thread's approval should still be pending");
            assert_eq!(resolution.request_id, id);
        }
    }

    #[test]
    fn rejects_permissions_with_paths_that_cannot_be_localized() {
        let mut pending = PendingAppServerRequests::default();
        let request_id = AppServerRequestId::Integer(7);
        let permissions = codex_app_server_protocol::RequestPermissionProfile {
            network: None,
            file_system: Some(AdditionalFileSystemPermissions {
                read: Some(vec![
                    serde_json::from_value(json!("relative/path"))
                        .expect("relative API path should deserialize"),
                ]),
                write: None,
                glob_scan_max_depth: None,
                entries: None,
            }),
        };
        let localization_error =
            RequestPermissionProfile::try_from(permissions.clone()).expect_err("relative path");
        let cwd = AbsolutePathBuf::try_from(PathBuf::from(if cfg!(windows) {
            r"C:\tmp"
        } else {
            "/tmp"
        }))
        .expect("path must be absolute");

        assert_eq!(
            pending.note_server_request(&ServerRequest::PermissionsRequestApproval {
                request_id: request_id.clone(),
                params: PermissionsRequestApprovalParams {
                    thread_id: "thread-1".to_string(),
                    turn_id: "turn-1".to_string(),
                    item_id: "perm-1".to_string(),
                    environment_id: None,
                    started_at_ms: 0,
                    cwd: cwd.into(),
                    reason: None,
                    permissions,
                },
            }),
            Some(UnsupportedAppServerRequest {
                request_id,
                message: format!(
                    "failed to localize requested filesystem paths: {localization_error}"
                ),
            })
        );
    }

    #[test]
    fn resolves_permissions_and_user_input_through_app_server_request_id() {
        let mut pending = PendingAppServerRequests::default();
        let read_path = if cfg!(windows) {
            r"C:\tmp\read-only"
        } else {
            "/tmp/read-only"
        };
        let write_path = if cfg!(windows) {
            r"C:\tmp\write"
        } else {
            "/tmp/write"
        };
        let absolute_path = |path: &str| {
            AbsolutePathBuf::try_from(PathBuf::from(path)).expect("path must be absolute")
        };

        let permission = |id| ServerRequest::PermissionsRequestApproval {
            request_id: AppServerRequestId::Integer(id),
            params: PermissionsRequestApprovalParams {
                thread_id: "thread-1".to_string(),
                turn_id: "turn-1".to_string(),
                item_id: "perm-1".to_string(),
                environment_id: None,
                started_at_ms: 0,
                cwd: absolute_path(if cfg!(windows) { r"C:\tmp" } else { "/tmp" }).into(),
                reason: None,
                permissions: serde_json::from_value(json!({
                    "network": { "enabled": null }
                }))
                .expect("valid permissions"),
            },
        };
        // A later request can reuse the same item ID while the first is still visible.
        assert_eq!(pending.note_server_request(&permission(/*id*/ 7)), None);
        assert_eq!(pending.note_server_request(&permission(/*id*/ 9)), None);
        assert!(
            pending
                .resolve_notification("thread-1", &AppServerRequestId::Integer(9))
                .is_some()
        );
        assert_eq!(
            pending.note_server_request(&ServerRequest::ToolRequestUserInput {
                request_id: AppServerRequestId::Integer(8),
                params: ToolRequestUserInputParams {
                    thread_id: "thread-1".to_string(),
                    turn_id: "turn-2".to_string(),
                    item_id: "tool-1".to_string(),
                    questions: Vec::new(),
                    is_blocking: true,
                    auto_resolution_ms: None,
                },
            }),
            None
        );

        let permissions = pending
            .take_resolution(
                "thread-1",
                &Op::RequestPermissionsResponse {
                    id: AppServerRequestId::Integer(7),
                    response: codex_protocol::request_permissions::RequestPermissionsResponse {
                        permissions: RequestPermissionProfile {
                            network: Some(NetworkPermissions {
                                enabled: Some(true),
                            }),
                            file_system: Some(FileSystemPermissions::from_read_write_roots(
                                Some(vec![absolute_path(read_path)]),
                                Some(vec![absolute_path(write_path)]),
                            )),
                        },
                        scope: codex_protocol::request_permissions::PermissionGrantScope::Session,
                        strict_auto_review: false,
                    },
                },
            )
            .expect("permissions response should serialize")
            .expect("permissions request should be pending");
        assert_eq!(permissions.request_id, AppServerRequestId::Integer(7));
        assert_eq!(
            serde_json::from_value::<PermissionsRequestApprovalResponse>(permissions.result)
                .expect("permissions response should decode"),
            PermissionsRequestApprovalResponse {
                permissions: codex_app_server_protocol::GrantedPermissionProfile {
                    network: Some(AdditionalNetworkPermissions {
                        enabled: Some(true),
                    }),
                    file_system: Some(AdditionalFileSystemPermissions {
                        read: Some(vec![absolute_path(read_path).into()]),
                        write: Some(vec![absolute_path(write_path).into()]),
                        glob_scan_max_depth: None,
                        entries: Some(vec![
                            codex_app_server_protocol::FileSystemSandboxEntry {
                                path: codex_app_server_protocol::FileSystemPath::Path {
                                    path: absolute_path(read_path).into(),
                                },
                                access: codex_app_server_protocol::FileSystemAccessMode::Read,
                            },
                            codex_app_server_protocol::FileSystemSandboxEntry {
                                path: codex_app_server_protocol::FileSystemPath::Path {
                                    path: absolute_path(write_path).into(),
                                },
                                access: codex_app_server_protocol::FileSystemAccessMode::Write,
                            },
                        ]),
                    }),
                },
                scope: PermissionGrantScope::Session,
                strict_auto_review: None,
            }
        );

        let user_input = pending
            .take_resolution(
                "thread-1",
                &Op::UserInputAnswer {
                    id: AppServerRequestId::Integer(8),
                    response: ToolRequestUserInputResponse {
                        answers: std::iter::once((
                            "question".to_string(),
                            ToolRequestUserInputAnswer {
                                answers: vec!["yes".to_string()],
                            },
                        ))
                        .collect(),
                    },
                },
            )
            .expect("user input response should serialize")
            .expect("user input request should be pending");
        assert_eq!(user_input.request_id, AppServerRequestId::Integer(8));
        assert_eq!(
            serde_json::from_value::<ToolRequestUserInputResponse>(user_input.result)
                .expect("user input response should decode"),
            ToolRequestUserInputResponse {
                answers: std::iter::once((
                    "question".to_string(),
                    ToolRequestUserInputAnswer {
                        answers: vec!["yes".to_string()],
                    },
                ))
                .collect(),
            }
        );
    }

    #[test]
    fn correlates_mcp_elicitation_server_request_with_resolution() {
        let mut pending = PendingAppServerRequests::default();

        assert_eq!(
            pending.note_server_request(&ServerRequest::McpServerElicitationRequest {
                request_id: AppServerRequestId::Integer(12),
                params: McpServerElicitationRequestParams {
                    environment_id: None,
                    thread_id: "thread-1".to_string(),
                    turn_id: Some("turn-1".to_string()),
                    server_name: "example".to_string(),
                    request: McpServerElicitationRequest::Form {
                        meta: None,
                        message: "Need input".to_string(),
                        requested_schema: McpElicitationSchema {
                            schema_uri: None,
                            type_: McpElicitationObjectType::Object,
                            properties: BTreeMap::new(),
                            required: None,
                        },
                    },
                },
            }),
            None
        );

        let resolution = pending
            .take_resolution(
                "thread-1",
                &Op::ResolveElicitation {
                    server_name: "example".to_string(),
                    request_id: AppServerRequestId::Integer(12),
                    decision: McpServerElicitationAction::Accept,
                    content: Some(json!({ "answer": "yes" })),
                    meta: Some(json!({ "source": "tui" })),
                },
            )
            .expect("elicitation response should serialize")
            .expect("elicitation request should be pending");

        assert_eq!(resolution.request_id, AppServerRequestId::Integer(12));
        assert_eq!(
            resolution.result,
            json!({
                "action": "accept",
                "content": { "answer": "yes" },
                "_meta": { "source": "tui" }
            })
        );
    }

    #[test]
    fn does_not_mark_chatgpt_auth_refresh_as_unsupported() {
        let mut pending = PendingAppServerRequests::default();

        assert_eq!(
            pending.note_server_request(&ServerRequest::ChatgptAuthTokensRefresh {
                request_id: AppServerRequestId::Integer(100),
                params: codex_app_server_protocol::ChatgptAuthTokensRefreshParams {
                    reason: codex_app_server_protocol::ChatgptAuthTokensRefreshReason::Unauthorized,
                    previous_account_id: Some("workspace-1".to_string()),
                },
            }),
            None
        );
    }

    #[test]
    fn resolves_patch_approval_through_app_server_request_id() {
        let mut pending = PendingAppServerRequests::default();
        assert_eq!(
            pending.note_server_request(&ServerRequest::FileChangeRequestApproval {
                request_id: AppServerRequestId::Integer(13),
                params: FileChangeRequestApprovalParams {
                    thread_id: "thread-1".to_string(),
                    turn_id: "turn-1".to_string(),
                    item_id: "patch-1".to_string(),
                    started_at_ms: 0,
                    reason: None,
                    grant_root: None,
                },
            }),
            None
        );

        let resolution = pending
            .take_resolution(
                "thread-1",
                &Op::PatchApproval {
                    id: "patch-1".to_string(),
                    decision: FileChangeApprovalDecision::Cancel,
                },
            )
            .expect("resolution should serialize")
            .expect("request should be pending");

        assert_eq!(resolution.request_id, AppServerRequestId::Integer(13));
        assert_eq!(resolution.result, json!({ "decision": "cancel" }));
    }

    #[test]
    fn resolve_notification_returns_resolved_exec_request() {
        let mut pending = PendingAppServerRequests::default();
        let thread_id = codex_protocol::ThreadId::new().to_string();
        assert_eq!(
            pending.note_server_request(&ServerRequest::CommandExecutionRequestApproval {
                request_id: AppServerRequestId::Integer(41),
                params: CommandExecutionRequestApprovalParams {
                    kind: Default::default(),
                    thread_id: thread_id.to_ascii_uppercase(),
                    turn_id: "turn-1".to_string(),
                    item_id: "call-1".to_string(),
                    started_at_ms: 0,
                    approval_id: Some("approval-1".to_string()),
                    environment_id: None,
                    reason: None,
                    network_approval_context: None,
                    command: Some("ls".to_string()),
                    cwd: None,
                    command_actions: None,
                    additional_permissions: None,
                    proposed_execpolicy_amendment: None,
                    proposed_network_policy_amendments: None,
                    available_decisions: None,
                },
            }),
            None
        );

        assert_eq!(
            pending.resolve_notification(
                &thread_id.replace('-', ""),
                &AppServerRequestId::Integer(41)
            ),
            Some(ResolvedThreadAppServerRequest {
                thread_id: thread_id.clone(),
                request: ResolvedAppServerRequest::ExecApproval {
                    thread_id: thread_id.clone(),
                    id: "approval-1".to_string(),
                },
            })
        );
        assert_eq!(
            pending.resolve_notification(&thread_id, &AppServerRequestId::Integer(41)),
            None
        );
    }

    #[test]
    fn resolve_notification_returns_resolved_mcp_request() {
        let mut pending = PendingAppServerRequests::default();
        assert_eq!(
            pending.note_server_request(&ServerRequest::McpServerElicitationRequest {
                request_id: AppServerRequestId::Integer(12),
                params: McpServerElicitationRequestParams {
                    environment_id: None,
                    thread_id: "thread-1".to_string(),
                    turn_id: Some("turn-1".to_string()),
                    server_name: "example".to_string(),
                    request: McpServerElicitationRequest::Form {
                        meta: None,
                        message: "Need input".to_string(),
                        requested_schema: McpElicitationSchema {
                            schema_uri: None,
                            type_: McpElicitationObjectType::Object,
                            properties: BTreeMap::new(),
                            required: None,
                        },
                    },
                },
            }),
            None
        );

        assert_eq!(
            pending.resolve_notification("thread-1", &AppServerRequestId::Integer(12)),
            Some(ResolvedThreadAppServerRequest {
                thread_id: "thread-1".to_string(),
                request: ResolvedAppServerRequest::McpElicitation {
                    server_name: "example".to_string(),
                    request_id: AppServerRequestId::Integer(12),
                },
            })
        );
    }

    #[test]
    fn resolve_notification_returns_resolved_user_input_request_id() {
        let mut pending = PendingAppServerRequests::default();
        pending.note_server_request(&ServerRequest::ToolRequestUserInput {
            request_id: AppServerRequestId::Integer(8),
            params: ToolRequestUserInputParams {
                thread_id: "thread-1".to_string(),
                turn_id: "turn-1".to_string(),
                item_id: "tool-1".to_string(),
                questions: Vec::new(),
                is_blocking: true,
                auto_resolution_ms: None,
            },
        });

        assert_eq!(
            pending.resolve_notification("thread-1", &AppServerRequestId::Integer(8)),
            Some(ResolvedThreadAppServerRequest {
                thread_id: "thread-1".to_string(),
                request: ResolvedAppServerRequest::UserInput {
                    request_id: AppServerRequestId::Integer(8),
                },
            })
        );
    }
}

#[cfg(test)]
#[path = "retained_reply_tests.rs"]
mod retained_reply_tests;
