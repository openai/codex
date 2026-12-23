//! `thread/delete` request handling.

use super::thread_processor::unsupported_thread_store_operation;
use super::*;
use codex_backend_client::DeleteRequestError;
use codex_model_provider::ChatgptBaseUrl;
use codex_model_provider::DEFAULT_CHATGPT_BASE_URL;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_protocol::protocol::ThreadSource;

fn record_delete_metrics(started: Instant, tags: &[(&str, &str)]) {
    let _ = codex_otel::record_global_operation(
        "codex.app_server.thread_delete",
        "codex.app_server.thread_delete.duration",
        started.elapsed(),
        tags,
    );
}

// Only the bounded category goes to metrics. The RPC error is safe to show the client.
type ReceiptFailure = (&'static str, JSONRPCErrorError);

fn request_failure(error: DeleteRequestError) -> ReceiptFailure {
    let kind = match error {
        DeleteRequestError::Auth => "auth",
        DeleteRequestError::Timeout => "timeout",
        DeleteRequestError::Transport => "transport",
        DeleteRequestError::UnexpectedStatus(status) if status.is_client_error() => "http_4xx",
        DeleteRequestError::UnexpectedStatus(status) if status.is_server_error() => "http_5xx",
        DeleteRequestError::UnexpectedStatus(_) => "unexpected_status",
    };
    (
        kind,
        internal_error(
            "Could not record the deletion with ChatGPT. Reconnect and try deleting again.",
        ),
    )
}

impl ThreadRequestProcessor {
    pub(crate) async fn thread_delete(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadDeleteParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let mut deleted_thread_ids = Vec::new();
        let started = Instant::now();
        let result = {
            let _thread_list_state_permit = self.acquire_thread_list_state_permit().await?;
            self.thread_delete_response(params, &mut deleted_thread_ids)
                .await
        };
        if self.thread_store.as_any().is::<LocalThreadStore>() {
            let outcome = if result.is_ok() { "success" } else { "error" };
            record_delete_metrics(started, &[("phase", "request"), ("outcome", outcome)]);
        }
        match result {
            Ok(response) => {
                self.outgoing
                    .send_response(request_id.clone(), response)
                    .await;
                self.send_thread_deleted_notifications(deleted_thread_ids)
                    .await;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn thread_delete_response(
        &self,
        params: ThreadDeleteParams,
        deleted_thread_ids: &mut Vec<String>,
    ) -> Result<ThreadDeleteResponse, JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(&params.thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let mut thread_ids = self.state_db_spawn_subtree_thread_ids(thread_id).await?;

        let local_store = self.local_store();
        let includes_saved_side_chats = params
            .saved_side_chat_ids
            .as_ref()
            .is_some_and(|children| !children.is_empty());
        for child in params.saved_side_chat_ids.into_iter().flatten() {
            if local_store.is_none() {
                return Err(invalid_request(
                    "saved side chat deletion requires a local thread store",
                ));
            }
            let child = ThreadId::from_string(&child)
                .map_err(|err| invalid_request(format!("invalid saved side chat id: {err}")))?;
            let saved = self
                .thread_store
                .read_thread(StoreReadThreadParams {
                    thread_id: child,
                    include_archived: true,
                    include_history: false,
                })
                .await
                .map_err(thread_store_delete_error)?;
            if saved.attached_to_thread_id != Some(thread_id)
                || saved.forked_from_id != Some(thread_id)
                || !matches!(
                    saved.thread_source.as_ref(),
                    Some(ThreadSource::Feature(source)) if source == ThreadSource::TUI_SIDE_CHAT
                )
            {
                return Err(invalid_request(format!(
                    "Thread {child} is an attachment outside the TUI sidebar for {thread_id}. Remove it before deleting the conversation."
                )));
            }
            for id in self.state_db_spawn_subtree_thread_ids(child).await? {
                if !thread_ids.contains(&id) {
                    thread_ids.push(id);
                }
            }
        }
        // After a failed batch cleanup the only remaining evidence of the root may
        // be a saved side chat. Count it only after verifying its parent and source.
        self.validate_root_thread_delete(thread_id, thread_ids.len() > 1)
            .await?;
        if let Some(store) = local_store {
            let require_receipts = self
                .config
                .features
                .enabled(Feature::BackendFirstThreadDelete);
            store
                .preflight_delete_threads(
                    &thread_ids,
                    includes_saved_side_chats || require_receipts,
                )
                .await
                .map_err(thread_store_delete_error)?;
            if require_receipts {
                let started = Instant::now();
                // Bound the whole phase while holding the exclusive thread-list permit.
                let receipt = tokio::time::timeout(
                    Duration::from_secs(5),
                    self.record_local_delete_requests(&thread_ids),
                )
                .await
                .unwrap_or_else(|_| Err(request_failure(DeleteRequestError::Timeout)));
                let tags: &[(&str, &str)] = match &receipt {
                    Ok(outcome) => &[("phase", "receipt"), ("outcome", outcome)],
                    Err((kind, _)) => &[
                        ("phase", "receipt"),
                        ("outcome", "error"),
                        ("error_kind", kind),
                    ],
                };
                record_delete_metrics(started, tags);
                receipt.map_err(|(_, error)| error)?;
            }
        }

        for thread_id_to_delete in thread_ids.iter().copied() {
            self.prepare_thread_for_delete(thread_id_to_delete).await?;
        }

        let mut delete_order: Vec<_> = thread_ids.iter().skip(1).rev().copied().collect();
        delete_order.push(thread_id);

        self.thread_store
            .delete_threads(StoreDeleteThreadsParams {
                thread_ids: delete_order.clone(),
            })
            .await
            .map_err(thread_store_delete_error)?;

        deleted_thread_ids.extend(
            delete_order
                .into_iter()
                .map(|thread_id| thread_id.to_string()),
        );
        Ok(ThreadDeleteResponse {})
    }

    async fn record_local_delete_requests(
        &self,
        thread_ids: &[ThreadId],
    ) -> Result<&'static str, ReceiptFailure> {
        let base_url = self.config.chatgpt_backend_url();
        let Some(scope) = self
            .auth_manager
            .auth_cached()
            .and_then(|auth| delete_request_scope(&auth, &base_url))
        else {
            return Ok("skipped");
        };
        let owner_error = || {
            (
                "local",
                internal_error("Could not verify the local session owner. Try deleting again."),
            )
        };
        let mut owned_threads = Vec::new();
        for &thread_id in thread_ids {
            let (creator_user, creator_account) = if let Some(db) = &self.state_db
                && let Some(thread) = db.get_thread(thread_id).await.map_err(|_| owner_error())?
            {
                (thread.creator_user_id, thread.creator_account_id)
            } else {
                // The local store can delete a rollout before SQLite has indexed it.
                match self
                    .thread_store
                    .read_session_meta(StoreLoadThreadHistoryParams {
                        thread_id,
                        include_archived: true,
                    })
                    .await
                {
                    Ok(meta) => (meta.creator_user_id, meta.creator_account_id),
                    Err(ThreadStoreError::ThreadNotFound { .. }) => continue,
                    Err(_) => return Err(owner_error()),
                }
            };
            if creator_user.zip(creator_account).as_ref() == Some(&scope) {
                owned_threads.push(thread_id);
            }
        }
        if owned_threads.is_empty() {
            return Ok("skipped");
        }

        let auth_error = || request_failure(DeleteRequestError::Auth);
        // Let a refresh persist rotated credentials even if the delete times out.
        let auth_manager = Arc::clone(&self.auth_manager);
        let lookup = async move { auth_manager.auth_with_http_client_factory().await };
        let (auth, http) = tokio::spawn(
            AuthStorageOriginator::current()
                .scope(lookup)
                .in_current_span(),
        )
        .await
        .map_err(|_| auth_error())?
        .ok_or_else(auth_error)?;
        if delete_request_scope(&auth, &base_url).as_ref() != Some(&scope) {
            return Err((
                "auth",
                invalid_request("The ChatGPT account changed. Switch back and try deleting again."),
            ));
        }
        let (user_id, account_id) = &scope;
        let runtime = self
            .thread_manager
            .runtime_auth_for_config(&self.config)
            .map_err(|_| auth_error())?;
        let client = BackendClient::from_auth_with_runtime_without_redirects(
            DEFAULT_CHATGPT_BASE_URL,
            &auth,
            http,
            runtime.as_ref(),
            &Default::default(),
        )
        .await
        .map_err(|_| auth_error())?
        .with_chatgpt_account_id(account_id.as_str());
        // Explicit deletion is independent of optional analytics. One 204 covers the subtree.
        client
            .record_local_thread_delete_requests(&owned_threads, user_id, account_id)
            .await
            .map_err(request_failure)?;
        Ok("acknowledged")
    }

    async fn send_thread_deleted_notifications(&self, deleted_thread_ids: Vec<String>) {
        for thread_id in deleted_thread_ids {
            self.outgoing
                .send_server_notification(ServerNotification::ThreadDeleted(
                    ThreadDeletedNotification { thread_id },
                ))
                .await;
        }
    }

    async fn validate_root_thread_delete(
        &self,
        thread_id: ThreadId,
        has_descendants: bool,
    ) -> Result<(), JSONRPCErrorError> {
        if let Ok(thread) = self.thread_manager.get_thread(thread_id).await {
            if !thread.config_snapshot().await.ephemeral {
                return Ok(());
            }
            return Err(invalid_request(format!(
                "thread is not persisted and cannot be deleted: {thread_id}"
            )));
        }
        match self
            .thread_store
            .read_thread(StoreReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(error)
                if matches!(&error, ThreadStoreError::ThreadNotFound { .. })
                    || matches!(
                        &error,
                        ThreadStoreError::InvalidRequest { message }
                            if message == &format!("no rollout found for thread id {thread_id}")
                    ) =>
            {
                if has_descendants {
                    return Ok(());
                }
                if let Some(state_db) = self.state_db.as_ref()
                    && state_db
                        .has_thread_deletion_state(thread_id)
                        .await
                        .map_err(|err| {
                            internal_error(format!(
                                "failed to read app-server state for {thread_id}: {err}"
                            ))
                        })?
                {
                    return Ok(());
                }

                if let Some(local_store) = self.local_store()
                    && local_store
                        .has_owned_thread_images(thread_id)
                        .await
                        .map_err(|error| {
                            internal_error(format!(
                                "failed to inspect thread image owners: {error}"
                            ))
                        })?
                {
                    return Ok(());
                }

                Err(thread_store_delete_error(error))
            }
            Err(err) => Err(thread_store_delete_error(err)),
        }
    }

    async fn prepare_thread_for_delete(
        &self,
        thread_id: ThreadId,
    ) -> Result<(), JSONRPCErrorError> {
        self.prepare_thread_for_removal(thread_id, "delete").await?;
        if let Some(log_db) = self.log_db.as_ref() {
            log_db.flush().await;
        }
        Ok(())
    }
}

fn delete_request_scope(auth: &CodexAuth, base_url: &ChatgptBaseUrl) -> Option<(String, String)> {
    if !auth.is_chatgpt_auth()
        || auth.is_fedramp_account()
        || base_url.resolve(auth).trim_end_matches('/')
            != DEFAULT_CHATGPT_BASE_URL.trim_end_matches('/')
    {
        return None;
    }
    Some((auth.get_chatgpt_user_id()?, auth.get_account_id()?))
}

fn thread_store_delete_error(err: ThreadStoreError) -> JSONRPCErrorError {
    match err {
        ThreadStoreError::ThreadNotFound { thread_id } => {
            invalid_request(format!("thread not found: {thread_id}"))
        }
        ThreadStoreError::InvalidRequest { message } | ThreadStoreError::Conflict { message } => {
            invalid_request(message)
        }
        ThreadStoreError::Unsupported { operation } => {
            unsupported_thread_store_operation(operation)
        }
        err => internal_error(format!("failed to delete thread: {err}")),
    }
}
