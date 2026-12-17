use super::feedback_rollout_attachment::prepare_feedback_rollout_attachments;
use super::feedback_thread_index::FeedbackThreadIndex;
use super::*;
use crate::error_code::OVERLOADED_ERROR_CODE;
use codex_app_server_protocol::FeedbackParams;
use codex_app_server_protocol::FeedbackSaveParams;
use codex_app_server_protocol::FeedbackSaveResponse;
use codex_connectors::ConnectorDirectoryCacheContext;
use codex_connectors::ConnectorDirectoryCacheKey;
use codex_connectors::connector_runtime_cache_path;
use codex_feedback::CODEX_APP_DIRECTORY_CACHE_ATTACHMENT_FILENAME;
use codex_feedback::CODEX_APPS_TOOLS_CACHE_ATTACHMENT_FILENAME;
use codex_feedback::FeedbackAttachment;
use codex_feedback::FeedbackSnapshot;
use codex_feedback::GUARDIAN_MESSAGE_BOARD_ATTACHMENT_FILENAME;
#[cfg(target_os = "windows")]
use codex_feedback::WINDOWS_SANDBOX_LOG_ATTACHMENT_FILENAME;
use codex_feedback::guardian_review_failures;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use sha2::Digest;
use sha2::Sha256;
use std::path::Path;
use tokio::sync::Semaphore;

mod model_request_share;
use model_request_share::ModelRequestShare;

const MAX_CONCURRENT_UPLOADS: usize = 3;

#[derive(Clone)]
pub(crate) struct FeedbackRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    config: Arc<Config>,
    config_manager: ConfigManager,
    feedback: CodexFeedback,
    log_db: Option<LogDbLayer>,
    state_db: Option<StateDbHandle>,
    uploads: Arc<Semaphore>,
    share_setups: Arc<Semaphore>,
}

impl FeedbackRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        config: Arc<Config>,
        config_manager: ConfigManager,
        feedback: CodexFeedback,
        log_db: Option<LogDbLayer>,
        state_db: Option<StateDbHandle>,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            config,
            config_manager,
            feedback,
            log_db,
            state_db,
            uploads: Arc::new(Semaphore::new(MAX_CONCURRENT_UPLOADS)),
            share_setups: Arc::new(Semaphore::new(MAX_CONCURRENT_UPLOADS)),
        }
    }

    pub(crate) async fn feedback_upload(
        &self,
        params: FeedbackUploadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if !self.config.feedback_enabled {
            return Err(invalid_request(
                "sending feedback is disabled by configuration",
            ));
        }
        self.feedback_response(params, /*save_path*/ None)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn feedback_save(
        &self,
        params: FeedbackSaveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if !Path::new(params.save_path.as_str()).is_absolute() {
            return Err(invalid_request(
                "feedback savePath must be an absolute host path",
            ));
        }
        let save_path = AbsolutePathBuf::try_from(params.save_path)
            .map_err(|error| invalid_request(format!("invalid feedback savePath: {error}")))?;
        let saved_path = LegacyAppPathString::from_abs_path(&save_path);
        let params = FeedbackUploadParams {
            feedback: params.feedback,
            model_request_share: None,
        };
        let response = self.feedback_response(params, Some(save_path)).await?;
        Ok(Some(
            FeedbackSaveResponse {
                saved_path,
                thread_id: response.thread_id,
                prompt_hash: response.prompt_hash,
            }
            .into(),
        ))
    }

    async fn feedback_response(
        &self,
        params: FeedbackUploadParams,
        save_path: Option<AbsolutePathBuf>,
    ) -> Result<FeedbackUploadResponse, JSONRPCErrorError> {
        let permit = self
            .uploads
            .clone()
            .try_acquire_owned()
            .map_err(|_| JSONRPCErrorError {
                code: OVERLOADED_ERROR_CODE,
                message:
                    "Three feedback uploads are already in progress; try again after one finishes"
                        .to_string(),
                data: None,
            })?;

        let FeedbackParams {
            classification,
            reason,
            thread_id,
            include_logs,
            extra_log_files,
            tags,
        } = params.feedback;
        let mut upload_tags = tags.unwrap_or_default();

        let conversation_id = match thread_id.as_deref() {
            Some(thread_id) => match ThreadId::from_string(thread_id) {
                Ok(conversation_id) => Some(conversation_id),
                Err(err) => return Err(invalid_request(format!("invalid thread id: {err}"))),
            },
            None => None,
        };

        let http_client_factory = self.config.http_client_factory();
        let auth = self.auth_manager.auth_cached();
        upload_tags.remove("cot_removed");
        if let Some(id) = conversation_id
            && let Ok(thread) = self.thread_manager.get_thread(id).await
            && let Some(removed) = thread.last_sampling_cot_removed().await
        {
            upload_tags.insert("cot_removed".to_string(), removed.to_string());
        }
        let share = if include_logs
            && let (Some(account), Some(id), Some(turn_id)) = (
                &params.model_request_share,
                conversation_id,
                upload_tags.get_mut("turn_id"),
            )
            && let Ok(selected) = uuid::Uuid::parse_str(turn_id)
        {
            *turn_id = selected.to_string();
            ModelRequestShare::prepare(self, auth.as_ref(), account, id, turn_id).await
        } else {
            None
        };
        if let Some(share) = &share
            && Some(ThreadId::from(share.session_id)) != conversation_id
        {
            upload_tags.insert("root_session_id".into(), share.session_id.to_string());
        }
        let turn_metadata = if let Some(conversation_id) = conversation_id
            && let Some(rollout_path) = self
                .resolve_rollout_path(conversation_id, self.state_db.as_ref(), save_path.as_ref())
                .await?
        {
            feedback_turn_metadata_from_rollout(
                &rollout_path,
                upload_tags.get("turn_id").map(String::as_str),
            )
            .await
        } else {
            None
        };
        apply_feedback_turn_metadata(&mut upload_tags, turn_metadata);
        let prompt_hash = upload_tags.get("prompt_hash").cloned();

        if let Some(chatgpt_user_id) = auth
            .as_ref()
            .and_then(codex_login::CodexAuth::get_chatgpt_user_id)
        {
            tracing::info!(target: "feedback_tags", chatgpt_user_id);
        }
        if let Some(account_id) = auth
            .as_ref()
            .and_then(codex_login::CodexAuth::get_account_id)
        {
            tracing::info!(target: "feedback_tags", account_id);
        }
        let snapshot = self.feedback.snapshot(conversation_id);
        let mut extra_attachments = Vec::new();
        let mut feedback_index = None;
        let (snapshot, sqlite_feedback_logs, state_db_ctx) = if include_logs {
            let state_db_ctx = self.state_db.clone();
            let mut feedback_thread_ids = match conversation_id {
                Some(conversation_id) => match self
                    .thread_manager
                    .list_agent_subtree_thread_ids(conversation_id)
                    .await
                {
                    Ok(thread_ids) => thread_ids,
                    Err(err) => {
                        warn!(
                            "failed to list feedback subtree for thread_id={conversation_id}: {err}"
                        );
                        vec![conversation_id]
                    }
                },
                None => Vec::new(),
            };
            if let (Some(state_db), Some(thread_id)) = (&state_db_ctx, conversation_id) {
                match state_db.list_attached_thread_ids(thread_id).await {
                    Ok(attached_ids) => feedback_thread_ids.extend(attached_ids),
                    Err(err) => {
                        warn!("failed to list attached threads for feedback on {thread_id}: {err}")
                    }
                }
            }
            let failures =
                guardian_review_failures(state_db_ctx.as_deref(), &feedback_thread_ids).await;
            if let Some(conversation_id) = conversation_id {
                let index =
                    FeedbackThreadIndex::new(conversation_id, feedback_thread_ids, &failures);
                feedback_thread_ids = index
                    .threads
                    .iter()
                    .map(|thread| thread.thread_id)
                    .collect();
                feedback_index = Some(index);
            }
            extra_attachments.extend(failures.attachment);
            if let Some(id) = conversation_id
                && let Some(buffer) =
                    codex_guardian_v3::feedback_board(&self.thread_manager, id).await
            {
                extra_attachments.push(FeedbackAttachment {
                    filename: GUARDIAN_MESSAGE_BOARD_ATTACHMENT_FILENAME.to_string(),
                    content_type: Some("application/json".to_string()),
                    buffer,
                });
            }
            let (snapshot, sqlite_feedback_logs, legacy_logs) = collect_feedback_logs(
                &self.feedback,
                self.log_db.as_ref(),
                state_db_ctx.as_ref(),
                &self.config,
                snapshot,
                &feedback_thread_ids,
            )
            .await;
            if let Some(buffer) = legacy_logs {
                extra_attachments.push(FeedbackAttachment {
                    filename: "codex-logs-legacy.log".to_string(),
                    content_type: Some("text/plain".to_string()),
                    buffer,
                });
            }
            (snapshot, sqlite_feedback_logs, state_db_ctx)
        } else {
            (snapshot, None, None)
        };
        let thread_id = snapshot.thread_id.clone();

        let mut rollout_paths = Vec::new();
        let mut attachment_paths = Vec::new();
        let mut seen_attachment_paths = HashSet::new();
        // Keep actor/reviewer pairs together: reported thread, recent failed-review
        // children, then newest remaining children. Captured failures precede these files.
        if include_logs {
            for thread in feedback_index
                .iter_mut()
                .flat_map(|index| &mut index.threads)
            {
                if let Some(rollout_path) = self
                    .resolve_rollout_path(
                        thread.thread_id,
                        state_db_ctx.as_ref(),
                        save_path.as_ref(),
                    )
                    .await?
                    && seen_attachment_paths.insert(rollout_path.clone())
                {
                    thread.rollout_filename = codex_rollout::plain_rollout_path(&rollout_path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned());
                    rollout_paths.push(FeedbackAttachmentPath {
                        path: rollout_path,
                        attachment_filename_override: None,
                    });
                }
                if let Ok(conversation) = self.thread_manager.get_thread(thread.thread_id).await
                    && let Some(guardian_rollout_path) =
                        conversation.guardian_trunk_rollout_path().await
                    && seen_attachment_paths.insert(guardian_rollout_path.clone())
                {
                    let filename = auto_review_rollout_filename(thread.thread_id);
                    thread.guardian_rollout_filename = Some(filename.clone());
                    rollout_paths.push(FeedbackAttachmentPath {
                        path: guardian_rollout_path,
                        attachment_filename_override: Some(filename),
                    });
                }
            }
            if let Some(mut index) = feedback_index {
                if save_path.is_some() {
                    index.rollout_archive_filename = None;
                }
                match index.attachment() {
                    Ok(attachment) => extra_attachments.insert(0, attachment),
                    Err(err) => warn!("failed to serialize feedback thread index: {err}"),
                }
            }
            if let Some(sandbox_log_attachment) =
                windows_sandbox_log_attachment(&self.config.codex_home)
                && seen_attachment_paths.insert(sandbox_log_attachment.path.clone())
            {
                attachment_paths.push(sandbox_log_attachment);
            }
            for cache_attachment in tool_cache_feedback_attachments(
                self.config.codex_home.as_path(),
                &self.config.chatgpt_base_url,
                auth.as_ref(),
            ) {
                if seen_attachment_paths.insert(cache_attachment.path.clone()) {
                    attachment_paths.push(cache_attachment);
                }
            }
        }
        let mut explicit = extra_log_files
            .into_iter()
            .flatten()
            .filter_map(|path| {
                seen_attachment_paths
                    .insert(path.clone())
                    .then_some(FeedbackAttachmentPath {
                        path,
                        attachment_filename_override: None,
                    })
            })
            .collect::<Vec<_>>();

        if include_logs {
            let doctor_cwd = feedback_cwd(
                &self.thread_manager,
                self.state_db.as_ref(),
                conversation_id,
                self.config.cwd.as_path(),
            )
            .await;
            if let Some(doctor_report) =
                super::feedback_doctor_report::doctor_feedback_report(&self.config, &doctor_cwd)
                    .await
            {
                extra_attachments.push(doctor_report.attachment);
                for (key, value) in doctor_report.tags {
                    upload_tags.entry(key).or_insert(value);
                }
            }
        }
        let history_bases = super::feedback_rollout_history::history_base_prefixes(
            self.config.codex_home.as_path(),
            &mut rollout_paths,
            &mut explicit,
            include_logs,
        )
        .await;
        attachment_paths.extend(explicit);
        let mut rollouts = codex_feedback::FeedbackRollouts::default();
        let prepared = prepare_feedback_rollout_attachments(
            self.config.codex_home.as_path(),
            rollout_paths,
            history_bases,
            &mut rollouts,
            save_path.is_none().then_some(&mut attachment_paths),
            codex_feedback::MAX_DECODED_UPLOAD_BYTES,
        )
        .await;
        if save_path.is_some() {
            prepared.map_err(|error| {
                internal_error(format!(
                    "failed to save feedback: could not prepare selected attachment: {error}"
                ))
            })?;
        }

        let session_source = self.thread_manager.session_source();
        let runtime_handle = tokio::runtime::Handle::current();
        let origin = AuthStorageOriginator::current();
        let codex_home = self.config.codex_home.clone();

        let operation = if save_path.is_some() {
            "save"
        } else {
            "upload"
        };
        let share_setups = Arc::clone(&self.share_setups);
        let upload_result = tokio::task::spawn_blocking(move || {
            // Both uploads can outlive the RPC waiter. Hold the slot until both finish.
            let _permit = permit;
            if include_logs {
                extra_attachments
                    .extend(codex_feedback::daemon_log_attachments(codex_home.as_path()));
            }
            let tags = (!upload_tags.is_empty()).then_some(&upload_tags);
            let options = FeedbackUploadOptions {
                classification: &classification,
                reason: reason.as_deref(),
                tags,
                include_logs,
                rollouts,
                extra_attachments,
                extra_attachment_paths: &attachment_paths,
                session_source: Some(session_source),
                logs_override: sqlite_feedback_logs,
            };
            let mut publication = None;
            let result = match save_path {
                Some(path) => snapshot.save_feedback(options, path.as_path()),
                None => runtime_handle.block_on(snapshot.upload_feedback(
                    options,
                    &http_client_factory,
                    |report_id| {
                        publication = share.map(|share| {
                            tokio::spawn(origin.scope(share.publish(report_id, share_setups)))
                        });
                    },
                )),
            };
            if let Some(job) = publication {
                let _ = runtime_handle.block_on(job);
            }
            result
        })
        .await
        .map_err(|err| internal_error(format!("failed to {operation} feedback: {err}")))?;

        upload_result
            .map_err(|err| internal_error(format!("failed to {operation} feedback: {err:#}")))?;
        Ok(FeedbackUploadResponse {
            thread_id,
            prompt_hash,
        })
    }

    async fn resolve_rollout_path(
        &self,
        conversation_id: ThreadId,
        state_db_ctx: Option<&StateDbHandle>,
        save_path: Option<&AbsolutePathBuf>,
    ) -> Result<Option<PathBuf>, JSONRPCErrorError> {
        if let Ok(conversation) = self.thread_manager.get_thread(conversation_id).await {
            if save_path.is_some() {
                // Explicit extraLogFiles are collected separately and remain strict, even
                // when they name this same not-yet-materialized automatic rollout.
                return conversation.feedback_rollout_path().await.map_err(|error| {
                    internal_error(format!("failed to select feedback rollout: {error}"))
                });
            }
            if let Some(rollout_path) = conversation.rollout_path() {
                return Ok(Some(rollout_path));
            }
        }

        let Some(state_db_ctx) = state_db_ctx else {
            return Ok(None);
        };
        Ok(state_db_ctx
            .find_rollout_path_by_id(conversation_id, /*archived_only*/ None)
            .await
            .unwrap_or_else(|err| {
                warn!("failed to resolve rollout path for thread_id={conversation_id}: {err}");
                None
            }))
    }
}

async fn feedback_cwd(
    thread_manager: &ThreadManager,
    state_db: Option<&StateDbHandle>,
    conversation_id: Option<ThreadId>,
    fallback_cwd: &Path,
) -> PathBuf {
    let Some(conversation_id) = conversation_id else {
        return fallback_cwd.to_path_buf();
    };

    if let Ok(conversation) = thread_manager.get_thread(conversation_id).await {
        return conversation.config_snapshot().await.cwd().to_path_buf();
    }

    let Some(state_db) = state_db else {
        return fallback_cwd.to_path_buf();
    };
    match state_db.get_thread(conversation_id).await {
        Ok(Some(metadata)) => metadata.cwd,
        Ok(None) => fallback_cwd.to_path_buf(),
        Err(err) => {
            warn!("failed to resolve cwd for feedback thread_id={conversation_id}: {err}");
            fallback_cwd.to_path_buf()
        }
    }
}

#[derive(Debug, PartialEq)]
struct FeedbackRolloutMetadata {
    model_and_effort: Option<(String, Option<ReasoningEffort>)>,
    prompt_hash: Option<String>,
}

fn apply_feedback_turn_metadata(
    upload_tags: &mut BTreeMap<String, String>,
    turn_metadata: Option<FeedbackRolloutMetadata>,
) {
    // These reserved tags come from the persisted rollout, not the feedback request.
    upload_tags.remove("prompt_hash");
    upload_tags.remove("prompt_version");

    let Some(metadata) = turn_metadata else {
        return;
    };
    if let Some((model, effort)) = metadata.model_and_effort {
        upload_tags.insert("model".to_string(), model);
        upload_tags.insert("effort".to_string(), format!("{effort:?}"));
    }
    if let Some(prompt_hash) = metadata.prompt_hash {
        upload_tags.insert("prompt_hash".to_string(), prompt_hash);
    }
}

async fn feedback_turn_metadata_from_rollout(
    rollout_path: &Path,
    turn_id: Option<&str>,
) -> Option<FeedbackRolloutMetadata> {
    let turn_id = turn_id.map(str::to_owned);
    codex_rollout::read_bounded_rollout_lines(
        rollout_path,
        codex_feedback::MAX_DECODED_UPLOAD_BYTES,
        move |lines| feedback_turn_metadata(lines, turn_id.as_deref()),
    )
    .await
    .ok()
}

fn feedback_turn_metadata(
    lines: &mut dyn Iterator<Item = std::io::Result<String>>,
    turn_id: Option<&str>,
) -> std::io::Result<FeedbackRolloutMetadata> {
    let mut prompt_hash = None;
    let mut turn = None;
    for line in lines {
        let raw = match line {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::FileTooLarge => {
                // Keep the session prompt and any explicit match. A partial scan
                // cannot tell us which turn was last.
                if turn_id.is_none() {
                    turn = None;
                }
                break;
            }
            Err(err) => return Err(err),
        };
        let Ok(line) = codex_rollout::parse_rollout_line(&raw) else {
            continue;
        };
        match line.item {
            RolloutItem::SessionMeta(meta) if prompt_hash.is_none() => {
                prompt_hash = meta
                    .meta
                    .base_instructions
                    .as_ref()
                    .map(|prompt| normalized_prompt_hash(&prompt.text));
            }
            RolloutItem::TurnContext(context)
                if turn_id.is_none() || context.turn_id.as_deref() == turn_id =>
            {
                turn = Some((context.model, context.effort));
            }
            _ => {}
        }
    }
    Ok(FeedbackRolloutMetadata {
        model_and_effort: turn,
        prompt_hash,
    })
}

fn normalized_prompt_hash(prompt: &str) -> String {
    let normalized_prompt = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{:x}", Sha256::digest(normalized_prompt.as_bytes()))
}

fn tool_cache_feedback_attachments(
    codex_home: &Path,
    chatgpt_base_url: &str,
    auth: Option<&CodexAuth>,
) -> Vec<FeedbackAttachmentPath> {
    let mut attachments = Vec::with_capacity(2);
    let tools_cache_path = connector_runtime_cache_path(codex_home, auth);
    if tools_cache_path.is_file() {
        attachments.push(FeedbackAttachmentPath {
            path: tools_cache_path,
            attachment_filename_override: Some(
                CODEX_APPS_TOOLS_CACHE_ATTACHMENT_FILENAME.to_string(),
            ),
        });
    }

    let Some(auth) = auth.filter(|auth| auth.uses_codex_backend()) else {
        return attachments;
    };
    let directory_cache_context = ConnectorDirectoryCacheContext::new(
        codex_home.to_path_buf(),
        ConnectorDirectoryCacheKey::new(
            chatgpt_base_url.to_string(),
            auth.get_account_id(),
            auth.get_chatgpt_user_id(),
            auth.is_workspace_account(),
        ),
    );
    let directory_cache_path = directory_cache_context.cache_path();
    if directory_cache_path.is_file() {
        attachments.push(FeedbackAttachmentPath {
            path: directory_cache_path,
            attachment_filename_override: Some(
                CODEX_APP_DIRECTORY_CACHE_ATTACHMENT_FILENAME.to_string(),
            ),
        });
    }

    attachments
}

fn auto_review_rollout_filename(thread_id: ThreadId) -> String {
    format!("auto-review-rollout-{thread_id}.jsonl")
}

#[cfg(target_os = "windows")]
fn windows_sandbox_log_attachment(codex_home: &Path) -> Option<FeedbackAttachmentPath> {
    let sandbox_log_path = codex_windows_sandbox::current_log_file_path_for_codex_home(codex_home);
    sandbox_log_path
        .is_file()
        .then_some(FeedbackAttachmentPath {
            path: sandbox_log_path,
            attachment_filename_override: Some(WINDOWS_SANDBOX_LOG_ATTACHMENT_FILENAME.to_string()),
        })
}

#[cfg(not(target_os = "windows"))]
fn windows_sandbox_log_attachment(_codex_home: &Path) -> Option<FeedbackAttachmentPath> {
    None
}

// Refresh logs after SQLite collection without changing the earlier metadata snapshot.
async fn collect_feedback_logs(
    feedback: &CodexFeedback,
    log_db: Option<&LogDbLayer>,
    state_db: Option<&StateDbHandle>,
    config: &Config,
    mut snapshot: FeedbackSnapshot,
    thread_ids: &[ThreadId],
) -> (FeedbackSnapshot, Option<Vec<u8>>, Option<Vec<u8>>) {
    if let Some(log_db) = log_db {
        log_db.flush().await;
    }
    let mut sqlite_logs = None;
    let mut legacy_logs = None;
    if let Some(state_db) = state_db
        && !thread_ids.is_empty()
    {
        let thread_ids = thread_ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let thread_id_refs = thread_ids.iter().map(String::as_str).collect::<Vec<_>>();
        match state_db
            .query_feedback_logs_for_threads(&thread_id_refs)
            .await
        {
            Ok(logs) if logs.is_empty() => {}
            Ok(logs) => sqlite_logs = Some(logs),
            Err(err) => {
                let thread_ids = thread_ids.join(", ");
                tracing::warn!(
                    "failed to query feedback logs from sqlite for thread_ids=[{thread_ids}]: {err}"
                );
            }
        }
        // Earlier versions stored logs in sqlite_home/logs_2.sqlite.
        // Keep this temporary read path so feedback can include logs from before the directory change.
        // Read the old database when log_dir is unset or the current query returns no logs.
        if config.configured_log_dir().is_none() || sqlite_logs.is_none() {
            match state_db
                .query_legacy_feedback_logs_for_threads(&thread_id_refs)
                .await
            {
                Ok(logs) if logs.is_empty() => {}
                Ok(logs) => legacy_logs = Some(logs),
                Err(err) => {
                    tracing::warn!("failed to query legacy feedback logs from sqlite: {err}")
                }
            }
        }
    }
    if log_db.is_some_and(LogDbLayer::has_write_failure) {
        sqlite_logs = None;
    }

    // new logs might arrive to the buffer while collecting metadata e.g. if log db flush fails
    snapshot.refresh_logs(feedback);
    (snapshot, sqlite_logs, legacy_logs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::protocol::TurnContextItem;
    use codex_rollout::RolloutLine;
    use core_test_support::responses::start_mock_server;
    use core_test_support::test_codex::test_codex;
    use http::HeaderMap;
    use pretty_assertions::assert_eq;

    #[tokio::test]
    async fn doctor_uses_loaded_feedback_thread_cwd() -> anyhow::Result<()> {
        let server = start_mock_server().await;
        let test = test_codex().build_with_auto_env(&server).await?;
        let daemon_workspace = tempfile::tempdir()?;

        let cwd = feedback_cwd(
            &test.thread_manager,
            /*state_db*/ None,
            Some(test.session_configured.thread_id),
            daemon_workspace.path(),
        )
        .await;

        assert_eq!(cwd, test.cwd_path());
        Ok(())
    }

    #[test]
    fn feedback_tags_drop_unverified_client_prompt_tags() {
        let mut upload_tags = BTreeMap::from([
            ("custom".to_string(), "preserved".to_string()),
            (
                "prompt_hash".to_string(),
                "unverified-client-hash".to_string(),
            ),
            ("prompt_version".to_string(), "client-prompt-v1".to_string()),
        ]);

        apply_feedback_turn_metadata(&mut upload_tags, /*turn_metadata*/ None);

        assert_eq!(
            upload_tags,
            BTreeMap::from([("custom".to_string(), "preserved".to_string())])
        );
    }

    #[test]
    fn feedback_tags_drop_client_prompt_hash_when_rollout_has_no_hash() {
        let mut upload_tags = BTreeMap::from([(
            "prompt_hash".to_string(),
            "unverified-client-hash".to_string(),
        )]);

        apply_feedback_turn_metadata(
            &mut upload_tags,
            Some(FeedbackRolloutMetadata {
                model_and_effort: Some(("reported-model".to_string(), Some(ReasoningEffort::High))),
                prompt_hash: None,
            }),
        );

        assert_eq!(
            upload_tags,
            BTreeMap::from([
                ("effort".to_string(), "Some(High)".to_string()),
                ("model".to_string(), "reported-model".to_string()),
            ])
        );
    }

    #[test]
    fn feedback_tags_replace_client_prompt_hash_with_rollout_hash() {
        let mut upload_tags = BTreeMap::from([(
            "prompt_hash".to_string(),
            "unverified-client-hash".to_string(),
        )]);

        apply_feedback_turn_metadata(
            &mut upload_tags,
            Some(FeedbackRolloutMetadata {
                model_and_effort: Some(("reported-model".to_string(), Some(ReasoningEffort::High))),
                prompt_hash: Some("rollout-prompt-hash".to_string()),
            }),
        );

        assert_eq!(
            upload_tags,
            BTreeMap::from([
                ("effort".to_string(), "Some(High)".to_string()),
                ("model".to_string(), "reported-model".to_string()),
                ("prompt_hash".to_string(), "rollout-prompt-hash".to_string(),),
            ])
        );
    }

    #[tokio::test]
    async fn feedback_tags_do_not_trust_the_prompt_version_from_the_reported_rollout() {
        let (_tempdir, rollout_path) =
            feedback_rollout(&[("turn-1", "synthetic-model", Some(ReasoningEffort::High))]);
        let mut upload_tags = BTreeMap::from([(
            "prompt_version".to_string(),
            "unverified-client-prompt".to_string(),
        )]);

        let turn_metadata =
            feedback_turn_metadata_from_rollout(&rollout_path, Some("turn-1")).await;
        apply_feedback_turn_metadata(&mut upload_tags, turn_metadata);

        assert_eq!(
            upload_tags,
            BTreeMap::from([
                ("effort".to_string(), "Some(High)".to_string()),
                ("model".to_string(), "synthetic-model".to_string()),
                (
                    "prompt_hash".to_string(),
                    normalized_prompt_hash("actual developer prompt"),
                ),
            ])
        );
    }

    #[tokio::test]
    async fn feedback_metadata_uses_the_reported_turn() {
        let (_tempdir, rollout_path) = feedback_rollout(&[
            ("turn-1", "reported-model", Some(ReasoningEffort::High)),
            ("turn-2", "newer-model", Some(ReasoningEffort::Ultra)),
        ]);

        let expected = Some(FeedbackRolloutMetadata {
            model_and_effort: Some(("reported-model".to_string(), Some(ReasoningEffort::High))),
            prompt_hash: Some(normalized_prompt_hash("actual developer prompt")),
        });
        assert_eq!(
            feedback_turn_metadata_from_rollout(&rollout_path, Some("turn-1")).await,
            expected
        );

        // Stop midway through the second turn, after the requested one.
        let limit = std::fs::read(&rollout_path).unwrap().len() - 2;
        let read = |turn_id| {
            codex_rollout::read_bounded_rollout_lines(&rollout_path, limit, move |lines| {
                feedback_turn_metadata(lines, turn_id)
            })
        };
        assert_eq!(read(Some("turn-1")).await.ok(), expected);
        for turn_id in [None, Some("turn-2")] {
            assert_eq!(
                read(turn_id).await.ok(),
                Some(FeedbackRolloutMetadata {
                    model_and_effort: None,
                    prompt_hash: Some(normalized_prompt_hash("actual developer prompt")),
                })
            );
        }
    }

    #[tokio::test]
    async fn feedback_metadata_uses_the_latest_turn_when_no_turn_is_reported() {
        let (_tempdir, rollout_path) = feedback_rollout(&[
            ("turn-1", "older-model", Some(ReasoningEffort::High)),
            ("turn-2", "latest-model", Some(ReasoningEffort::Ultra)),
        ]);

        assert_eq!(
            feedback_turn_metadata_from_rollout(&rollout_path, /*turn_id*/ None).await,
            Some(FeedbackRolloutMetadata {
                model_and_effort: Some(("latest-model".to_string(), Some(ReasoningEffort::Ultra))),
                prompt_hash: Some(normalized_prompt_hash("actual developer prompt")),
            })
        );
    }

    #[tokio::test]
    async fn feedback_metadata_does_not_substitute_a_different_turn() {
        let (_tempdir, rollout_path) =
            feedback_rollout(&[("turn-1", "different-model", Some(ReasoningEffort::High))]);

        assert_eq!(
            feedback_turn_metadata_from_rollout(&rollout_path, Some("missing-turn")).await,
            Some(FeedbackRolloutMetadata {
                model_and_effort: None,
                prompt_hash: Some(normalized_prompt_hash("actual developer prompt")),
            })
        );
    }

    #[tokio::test]
    async fn feedback_metadata_preserves_unspecified_effort_and_prompt_hash() {
        let (_tempdir, rollout_path) =
            feedback_rollout(&[("turn-1", "reported-model", /*effort*/ None)]);

        assert_eq!(
            feedback_turn_metadata_from_rollout(&rollout_path, Some("turn-1")).await,
            Some(FeedbackRolloutMetadata {
                model_and_effort: Some(("reported-model".to_string(), None)),
                prompt_hash: Some(normalized_prompt_hash("actual developer prompt")),
            })
        );
    }

    #[tokio::test]
    async fn feedback_hashes_the_actual_developer_prompt_from_session_metadata() {
        let (_tempdir, rollout_path) = feedback_rollout(&[("turn-1", "reported-model", None)]);

        assert_eq!(
            feedback_turn_metadata_from_rollout(&rollout_path, Some("turn-1"))
                .await
                .and_then(|metadata| metadata.prompt_hash),
            Some(normalized_prompt_hash("actual developer prompt")),
        );
    }

    #[test]
    fn prompt_hash_normalizes_whitespace() {
        assert_eq!(
            normalized_prompt_hash("actual  developer\r\nprompt\t"),
            "9ae77301cc2a30e729c28661b7a0f9490c80a72e7d23277e7e74f0ac81779541"
        );
    }

    fn feedback_rollout(
        turns: &[(&str, &str, Option<ReasoningEffort>)],
    ) -> (tempfile::TempDir, PathBuf) {
        let tempdir = tempfile::tempdir().expect("create feedback rollout directory");
        let rollout_path = tempdir.path().join("feedback-rollout.jsonl");
        let mut lines = vec![RolloutLine {
            timestamp: "2026-07-24T00:00:00Z".to_string(),
            ordinal: None,
            item: RolloutItem::SessionMeta(Box::new(SessionMetaLine {
                meta: codex_protocol::protocol::SessionMeta {
                    cwd: tempdir.path().to_path_buf(),
                    base_instructions: Some(codex_protocol::models::BaseInstructions {
                        text: "actual developer prompt".to_string(),
                        provenance: None,
                    }),
                    ..Default::default()
                },
                git: None,
            })),
        }];
        lines.extend(turns.iter().map(|(turn_id, model, effort)| {
            RolloutLine {
                timestamp: "2026-07-24T00:00:01Z".to_string(),
                ordinal: None,
                item: RolloutItem::TurnContext(TurnContextItem {
                    turn_id: Some((*turn_id).to_string()),
                    root_turn_id: None,
                    direct_only_tool_namespaces: None,
                    disabled_plugin_ids: None,
                    cwd: AbsolutePathBuf::from_absolute_path(tempdir.path())
                        .expect("absolute feedback rollout directory"),
                    approval_policy: codex_protocol::protocol::AskForApproval::Never,
                    approvals_reviewer: None,
                    permission_profile: codex_protocol::models::PermissionProfile::read_only(),
                    active_permission_profile: None,
                    model: (*model).to_string(),
                    comp_hash: None,
                    collaboration_mode: None,
                    multi_agent_version: None,
                    realtime_active: None,
                    cyber_access_program: None,
                    effort: effort.clone(),
                    summary: Some(ReasoningSummary::Auto),
                }),
            }
        }));
        let contents = lines
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()
            .expect("serialize feedback rollout")
            .join("\n");
        std::fs::write(&rollout_path, format!("{contents}\n")).expect("write feedback rollout");

        (tempdir, rollout_path)
    }

    #[test]
    fn tool_cache_feedback_attachments_include_existing_active_cache_files() {
        let codex_home = tempfile::tempdir().expect("create tempdir");
        let auth = CodexAuth::create_dummy_chatgpt_auth_for_testing();
        let tools_cache_path = connector_runtime_cache_path(codex_home.path(), Some(&auth));
        std::fs::create_dir_all(tools_cache_path.parent().expect("tools cache parent"))
            .expect("create tools cache directory");
        std::fs::write(&tools_cache_path, b"tools").expect("write tools cache");

        let account_id = auth.get_account_id().expect("dummy auth account id");
        let directory_cache_context = ConnectorDirectoryCacheContext::new(
            codex_home.path().to_path_buf(),
            ConnectorDirectoryCacheKey::new(
                "https://chatgpt.com/backend-api".to_string(),
                Some(account_id),
                auth.get_chatgpt_user_id(),
                auth.is_workspace_account(),
            ),
        );
        let directory_cache_path = directory_cache_context.cache_path();
        std::fs::create_dir_all(
            directory_cache_path
                .parent()
                .expect("directory cache parent"),
        )
        .expect("create directory cache directory");
        std::fs::write(&directory_cache_path, b"directory").expect("write directory cache");

        let attachments = tool_cache_feedback_attachments(
            codex_home.path(),
            "https://chatgpt.com/backend-api",
            Some(&auth),
        )
        .into_iter()
        .map(|attachment| (attachment.path, attachment.attachment_filename_override))
        .collect::<Vec<_>>();

        assert_eq!(
            attachments,
            vec![
                (
                    tools_cache_path,
                    Some(CODEX_APPS_TOOLS_CACHE_ATTACHMENT_FILENAME.to_string()),
                ),
                (
                    directory_cache_path,
                    Some(CODEX_APP_DIRECTORY_CACHE_ATTACHMENT_FILENAME.to_string()),
                ),
            ]
        );
    }

    #[test]
    fn tool_cache_feedback_attachments_include_directory_cache_without_account_id() {
        let codex_home = tempfile::tempdir().expect("create tempdir");
        let auth = CodexAuth::Headers(codex_login::AuthHeaders::new(HeaderMap::new()));
        let directory_cache_context = ConnectorDirectoryCacheContext::new(
            codex_home.path().to_path_buf(),
            ConnectorDirectoryCacheKey::new(
                "https://chatgpt.com/backend-api".to_string(),
                /*account_id*/ None,
                auth.get_chatgpt_user_id(),
                auth.is_workspace_account(),
            ),
        );
        let directory_cache_path = directory_cache_context.cache_path();
        std::fs::create_dir_all(
            directory_cache_path
                .parent()
                .expect("directory cache parent"),
        )
        .expect("create directory cache directory");
        std::fs::write(&directory_cache_path, b"directory").expect("write directory cache");

        let attachments = tool_cache_feedback_attachments(
            codex_home.path(),
            "https://chatgpt.com/backend-api",
            Some(&auth),
        )
        .into_iter()
        .map(|attachment| (attachment.path, attachment.attachment_filename_override))
        .collect::<Vec<_>>();

        assert_eq!(
            attachments,
            vec![(
                directory_cache_path,
                Some(CODEX_APP_DIRECTORY_CACHE_ATTACHMENT_FILENAME.to_string()),
            )]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_sandbox_log_attachment_uses_current_log() {
        let codex_home = tempfile::tempdir().expect("create tempdir");
        let sandbox_dir = codex_windows_sandbox::sandbox_dir(codex_home.path());
        std::fs::create_dir_all(&sandbox_dir).expect("create sandbox dir");
        let sandbox_log_path =
            codex_windows_sandbox::current_log_file_path_for_codex_home(codex_home.path());
        std::fs::write(&sandbox_log_path, "sandbox log").expect("write sandbox log");

        let attachment = windows_sandbox_log_attachment(codex_home.path())
            .map(|attachment| (attachment.path, attachment.attachment_filename_override));

        assert_eq!(
            attachment,
            Some((
                sandbox_log_path,
                Some(WINDOWS_SANDBOX_LOG_ATTACHMENT_FILENAME.to_string())
            ))
        );
    }
}

#[cfg(test)]
#[path = "feedback_log_snapshot_tests.rs"]
mod feedback_log_snapshot_tests;
