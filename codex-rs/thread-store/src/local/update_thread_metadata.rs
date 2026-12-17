use std::path::Path;
use std::path::PathBuf;

use chrono::Utc;
use codex_protocol::SanitizedGitUrl;
use codex_protocol::ThreadId;
use codex_protocol::protocol::GitInfo;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadMemoryMode;
use codex_rollout::RolloutConfig;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutRecorder;
use codex_rollout::RolloutRecorderParams;
use codex_rollout::append_thread_name;
use codex_rollout::read_session_meta_line;
use codex_state::ThreadMetadataBuilder;
use tracing::warn;

use super::LocalThreadStore;
use super::helpers::git_info_from_parts;
use super::helpers::permission_profile_to_metadata_value;
use super::live_writer;
use super::pending_thread_metadata;
use super::thread_rollout_resolver;
use super::thread_rollout_resolver::ResolvedThreadRollout;
use super::thread_rollout_resolver::RolloutLocation;
use crate::GitInfoPatch;
use crate::ReadThreadParams;
use crate::StoredThread;
use crate::ThreadMetadataPatch;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::UpdateThreadMetadataParams;
use crate::local::read_thread;

pub(super) async fn update_thread_metadata(
    store: &LocalThreadStore,
    params: UpdateThreadMetadataParams,
) -> ThreadStoreResult<StoredThread> {
    let thread_id = params.thread_id;
    let mut pending_metadata = store.pending_thread_metadata.lock(thread_id).await;
    let pending_patch = pending_metadata
        .as_ref()
        .and_then(|metadata| metadata.as_ref().cloned());
    let mut patch = params.patch;
    if let Some(staged_patch) = pending_patch.as_ref() {
        let mut merged_patch = staged_patch.clone();
        merged_patch.merge(patch);
        patch = merged_patch;
    }
    if patch.project_id.is_some() && store.state_db().await.is_none() {
        return Err(ThreadStoreError::Unsupported {
            operation: "projects",
        });
    }
    if patch.is_empty() {
        return read_thread::read_thread(
            store,
            ReadThreadParams {
                thread_id,
                include_archived: params.include_archived,
                include_history: false,
            },
        )
        .await;
    }

    let staged_requires_rollout_compat = pending_patch
        .as_ref()
        .is_some_and(|patch| patch.memory_mode.is_some() || patch.git_info.is_some());
    let requires_rollout_compat =
        staged_requires_rollout_compat || requires_rollout_compatibility_update(&patch);
    let has_explicit_metadata = patch.name.is_some() || requires_rollout_compat;
    // Retain failed observed writes when indexing is available, while preserving callers
    // that intentionally run without a state runtime.
    let history_mode = if has_explicit_metadata || store.state_db.is_some() {
        match live_writer::live_writer_parts(store, thread_id).await {
            Ok((_recorder, _rollout_id, history_mode)) => Some(history_mode),
            Err(ThreadStoreError::ThreadNotFound { .. }) if has_explicit_metadata => Some(
                read_thread::read_thread(
                    store,
                    ReadThreadParams {
                        thread_id,
                        include_archived: params.include_archived,
                        include_history: false,
                    },
                )
                .await?
                .history_mode,
            ),
            Err(ThreadStoreError::ThreadNotFound { .. }) => None,
            Err(err) => return Err(err),
        }
    } else {
        None
    };
    let paginated = matches!(history_mode, Some(ThreadHistoryMode::Paginated));
    if paginated
        && patch.name.is_some()
        && live_writer::rollout_path(store, thread_id).await.is_ok()
    {
        // Naming saves a new thread even before its first turn. Persist its live recorder before
        // updating SQLite so the named thread can be resumed immediately or after a restart.
        live_writer::persist_thread(store, thread_id).await?;
    }
    let needs_rollout_compat = requires_rollout_compat || patch.name.is_some();
    // Reject competing writers before committing any part of a legacy rollout patch to SQLite.
    let writer_lock = if !paginated
        && needs_rollout_compat
        && (patch.memory_mode.is_some() || patch.git_info.is_some())
    {
        let live = store
            .live_recorders
            .lock()
            .await
            .get(&thread_id)
            .map(|entry| entry.writer_lock.clone());
        Some(match live {
            Some(guard) => guard,
            None => store.acquire_writer_lock(thread_id)?,
        })
    } else {
        None
    };
    let require_sqlite_write =
        pending_patch.is_some() || sqlite_write_failure_should_block(&patch) || paginated;
    let mut updated = apply_metadata_update(
        store,
        thread_id,
        patch.clone(),
        params.include_archived,
        require_sqlite_write,
        history_mode,
    )
    .await?;
    if paginated
        && requires_rollout_compat
        && let Some(git_info) = patch.git_info.as_ref()
    {
        // The generic upsert preserves non-null Git fields for rollout reconciliation. Apply the
        // explicit patch afterward so clears are written to SQLite too.
        let Some(state_db) = store.state_db().await else {
            return Err(ThreadStoreError::Internal {
                message: format!("sqlite state db unavailable for thread {thread_id}"),
            });
        };
        apply_thread_git_info_patch(state_db.as_ref(), thread_id, git_info).await?;
        updated = read_thread::read_thread(
            store,
            ReadThreadParams {
                thread_id,
                include_archived: params.include_archived,
                include_history: false,
            },
        )
        .await?;
    }
    if paginated {
        // Paginated metadata lives in SQLite. Keep the name index update, then stop before the
        // legacy SessionMeta compatibility path below.
        if let Some(name) = patch.name.as_ref()
            && let Err(err) = append_thread_name(
                store.config.codex_home.as_path(),
                thread_id,
                name.as_deref().unwrap_or_default(),
            )
            .await
        {
            warn!("failed to index paginated thread name for {thread_id}: {err}");
        }
        if pending_patch.is_some() {
            remove_pending_thread_metadata(store, thread_id, &mut pending_metadata).await;
        }
        return Ok(updated);
    }
    if !needs_rollout_compat {
        if pending_patch.is_some() {
            remove_pending_thread_metadata(store, thread_id, &mut pending_metadata).await;
        }
        return Ok(updated);
    }

    if live_writer::rollout_path(store, thread_id).await.is_ok() {
        live_writer::persist_thread(store, thread_id).await?;
    }
    let mut resolved_rollout = if params.include_archived {
        thread_rollout_resolver::resolve_current_including_archived(store, thread_id).await?
    } else {
        thread_rollout_resolver::resolve_current(store, thread_id).await?
    }
    .ok_or_else(|| ThreadStoreError::InvalidRequest {
        message: format!("thread not found: {thread_id}"),
    })?;
    let name = patch.name;
    let git_info = patch.git_info;
    if let Some(memory_mode) = patch.memory_mode
        && let Some(writer_lock) = writer_lock.as_ref()
    {
        update_rollout_metadata(
            store,
            thread_id,
            &resolved_rollout.path,
            writer_lock,
            |meta| {
                // Replay retains prior git metadata when this marker omits it.
                meta.git = None;
                meta.meta.memory_mode = Some(memory_mode_as_str(memory_mode).to_string());
            },
        )
        .await?;
        refresh_resolved_rollout_path(&mut resolved_rollout).await;
    }

    let state_db_ctx = store.state_db().await;
    codex_rollout::state_db::reconcile_rollout(
        state_db_ctx.as_deref(),
        resolved_rollout.path.as_path(),
        store.config.default_model_provider_id.as_str(),
        /*builder*/ None,
        &[],
        /*archived_only*/
        (resolved_rollout.location == RolloutLocation::Archived).then_some(true),
        /*new_thread_memory_mode*/ None,
    )
    .await;

    if let Some(name) = name {
        append_thread_name(
            store.config.codex_home.as_path(),
            thread_id,
            &name.unwrap_or_default(),
        )
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to index thread name: {err}"),
        })?;
    }

    let resolved_git_info = match git_info {
        Some(git_info) => {
            let Some(state_db) = store.state_db().await else {
                return Err(ThreadStoreError::Internal {
                    message: format!("sqlite state db unavailable for thread {thread_id}"),
                });
            };
            let metadata =
                state_db
                    .get_thread(thread_id)
                    .await
                    .map_err(|err| ThreadStoreError::Internal {
                        message: format!(
                            "failed to read git metadata for thread {thread_id}: {err}"
                        ),
                    })?;
            let Some(metadata) = metadata else {
                return Err(ThreadStoreError::Internal {
                    message: format!("thread metadata unavailable before git update: {thread_id}"),
                });
            };
            let memory_mode = state_db
                .get_thread_memory_mode(thread_id)
                .await
                .map_err(|err| ThreadStoreError::Internal {
                    message: format!("failed to read memory mode for thread {thread_id}: {err}"),
                })?;
            let existing_git_info = git_info_from_parts(
                metadata.git_sha,
                metadata.git_branch,
                metadata.git_origin_url,
            );
            Some((
                resolve_git_info_patch(existing_git_info, git_info),
                memory_mode,
            ))
        }
        None => None,
    };
    if let Some(((sha, branch, origin_url), memory_mode)) = resolved_git_info.as_ref()
        && let Some(writer_lock) = writer_lock.as_ref()
    {
        update_rollout_metadata(
            store,
            thread_id,
            &resolved_rollout.path,
            writer_lock,
            |meta| {
                meta.git = Some(GitInfo {
                    commit_hash: sha.as_deref().map(codex_git_utils::GitSha::new),
                    branch: branch.clone(),
                    repository_url: origin_url.clone(),
                });
                meta.meta.memory_mode = memory_mode.clone();
            },
        )
        .await?;
        refresh_resolved_rollout_path(&mut resolved_rollout).await;
        apply_thread_git_info(store, thread_id, sha, branch, origin_url).await?;
    }

    let mut thread = match read_thread::read_thread(
        store,
        ReadThreadParams {
            thread_id,
            include_archived: params.include_archived,
            include_history: false,
        },
    )
    .await
    {
        Ok(thread) => thread,
        Err(_) => {
            read_thread::read_thread_by_rollout_path(
                store,
                resolved_rollout.path,
                params.include_archived,
                /*include_history*/ false,
            )
            .await?
        }
    };
    if let Some(((sha, branch, origin_url), _memory_mode)) = resolved_git_info {
        thread.git_info = git_info_from_parts(sha, branch, origin_url);
    }
    if pending_patch.is_some() {
        remove_pending_thread_metadata(store, thread_id, &mut pending_metadata).await;
    }
    Ok(thread)
}

async fn remove_pending_thread_metadata(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    pending_metadata: &mut Option<pending_thread_metadata::LockedPendingThreadMetadata>,
) {
    if let Some(mut metadata) = pending_metadata.take() {
        *metadata = None;
        drop(metadata);
        store.pending_thread_metadata.remove(thread_id).await;
    }
}

async fn refresh_resolved_rollout_path(resolved: &mut ResolvedThreadRollout) {
    if let Some(path) = codex_rollout::existing_rollout_path(resolved.path.as_path()).await {
        resolved.path = path;
    }
}

async fn apply_metadata_update(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    patch: ThreadMetadataPatch,
    include_archived: bool,
    require_sqlite_write: bool,
    history_mode: Option<ThreadHistoryMode>,
) -> ThreadStoreResult<StoredThread> {
    let live_rollout_path = live_writer::rollout_path(store, thread_id).await.ok();
    let mut rollout_path = patch.rollout_path.clone().or(live_rollout_path);
    let mut rollout_path_archived = rollout_path
        .as_deref()
        .is_some_and(|path| rollout_path_is_archived(store, path));
    let state_db = store.state_db().await;
    let sqlite_write_result: ThreadStoreResult<()> = if let Some(state_db) = state_db.as_ref() {
        let patch = patch.clone();
        async {
            let read_existing = || async {
                state_db
                    .get_thread(thread_id)
                    .await
                    .map_err(|err| ThreadStoreError::Internal {
                        message: format!("failed to read thread metadata for {thread_id}: {err}"),
                    })
            };
            let mut existing = read_existing().await?;
            // Timestamp and token observations need only the activity columns on an indexed
            // thread. Keep the full write for path repairs, history promotion, and preview backfill.
            if let Some(updated_at) = patch.updated_at
                && patch.is_empty_except_updated_at_and_token_usage()
                && let Some(metadata) = existing.as_ref()
                && rollout_path.as_ref().is_none_or(|path| path == &metadata.rollout_path)
            {
                let updated = match patch.token_usage.as_ref() {
                    None => state_db.touch_thread_updated_at(thread_id, updated_at).await,
                    Some(usage)
                        if history_mode.is_none_or(|mode| mode == metadata.history_mode)
                            && (metadata.preview.is_some() || metadata.first_user_message.is_none()) =>
                    {
                        state_db.update_thread_token_usage(metadata, updated_at, usage.total_tokens).await
                    }
                    Some(_) => Ok(false),
                }
                .map_err(|err| ThreadStoreError::Internal {
                    message: format!("failed to update thread activity for {thread_id}: {err}"),
                })?;
                if updated {
                    return Ok(());
                }
                if patch.token_usage.is_some() {
                    // A source change or deletion can race the first read. Repair from the
                    // current row so an older snapshot cannot supply the wrong spawn parent.
                    existing = read_existing().await?;
                }
            }
            let project_id = if existing.is_none()
                && let Some(Some(project_id)) = patch.project_id.as_ref()
                && state_db
                    .get_project(project_id)
                    .await
                    .map_err(|err| ThreadStoreError::Internal {
                        message: format!(
                            "failed to read initial thread project for {thread_id}: {err}"
                        ),
                    })?
                    .is_none()
            {
                Some(None)
            } else {
                patch.project_id.clone()
            };
            let advance_recency_at = patch.advance_recency_at;
            if existing.is_none() && rollout_path.is_none() {
                let resolved = if include_archived {
                    thread_rollout_resolver::resolve_current_including_archived(store, thread_id)
                        .await?
                } else {
                    thread_rollout_resolver::resolve_current(store, thread_id).await?
                }
                .ok_or_else(|| ThreadStoreError::InvalidRequest {
                    message: format!("thread not found: {thread_id}"),
                })?;
                rollout_path_archived = resolved.location == RolloutLocation::Archived;
                rollout_path = Some(resolved.path);
            }
            let mut metadata = match existing.clone() {
                Some(metadata) => metadata,
                None => {
                    let rollout_path =
                        rollout_path
                            .as_deref()
                            .ok_or_else(|| ThreadStoreError::Internal {
                                message: format!(
                                    "thread metadata missing rollout path for {thread_id}"
                                ),
                            })?;
                    metadata_for_missing_sqlite_row(
                        store,
                        thread_id,
                        rollout_path,
                        rollout_path_archived,
                        &patch,
                    )
                    .await?
                }
            };
            if let Some(rollout_path) = rollout_path {
                metadata.rollout_path = rollout_path;
            }
            if let Some(history_mode) = history_mode {
                // The read above gets the canonical mode from the rollout. Persist it before an
                // explicit paginated patch makes SQLite metadata authoritative.
                metadata.history_mode = history_mode;
            }
            if let Some(preview) = patch.preview {
                metadata.preview = Some(preview);
            }
            if let Some(title) = patch.title {
                metadata.title = title;
            }
            if let Some(model_provider) = patch.model_provider {
                metadata.model_provider = model_provider;
            }
            if let Some(model) = patch.model {
                metadata.model = Some(model);
            }
            if let Some(reasoning_effort) = patch.reasoning_effort {
                metadata.reasoning_effort = reasoning_effort;
            }
            if let Some(created_at) = patch.created_at {
                metadata.created_at = created_at;
            }
            if let Some(updated_at) = patch.updated_at {
                metadata.updated_at = updated_at;
            }
            if existing.is_none()
                && let Some(recency_at) = advance_recency_at
            {
                metadata.recency_at = recency_at;
            }
            if let Some(source) = patch.source {
                metadata.source = enum_to_string(&source);
            }
            metadata.originator = metadata.originator.or(patch.originator);
            metadata.creator_user_id = metadata.creator_user_id.or(patch.creator_user_id);
            metadata.creator_account_id = metadata.creator_account_id.or(patch.creator_account_id);
            if let Some(thread_source) = patch.thread_source {
                metadata.thread_source = thread_source;
            }
            if let Some(agent_nickname) = patch.agent_nickname {
                metadata.agent_nickname = agent_nickname;
            }
            if let Some(agent_role) = patch.agent_role {
                metadata.agent_role = agent_role;
            }
            if let Some(agent_path) = patch.agent_path {
                metadata.agent_path = agent_path;
            }
            if let Some(cwd) = patch.cwd {
                metadata.cwd = normalize_cwd(cwd);
            }
            if let Some(cli_version) = patch.cli_version {
                metadata.cli_version = cli_version;
            }
            if let Some(approval_mode) = patch.approval_mode {
                metadata.approval_mode = enum_to_string(&approval_mode);
            }
            if let Some(permission_profile) = patch.permission_profile {
                metadata.sandbox_policy = permission_profile_to_metadata_value(&permission_profile);
            }
            if let Some(token_usage) = patch.token_usage {
                metadata.tokens_used = token_usage.total_tokens.max(0);
            }
            if let Some(first_user_message) = patch.first_user_message {
                metadata.first_user_message = Some(first_user_message);
            }
            if let Some(git_info) = patch.git_info {
                let existing_git_info = git_info_from_parts(
                    metadata.git_sha.clone(),
                    metadata.git_branch.clone(),
                    metadata.git_origin_url.clone(),
                );
                let (sha, branch, origin_url) = resolve_git_info_patch(existing_git_info, git_info);
                metadata.git_sha = sha;
                metadata.git_branch = branch;
                metadata.git_origin_url = origin_url;
            }
            if let Some(project_id) = project_id.as_ref() {
                metadata.project_id = project_id.clone();
            }
            if let Some(daybreak_enabled) = patch.daybreak_enabled {
                metadata.daybreak_enabled = Some(daybreak_enabled);
            }
            let memory_mode = patch.memory_mode.map(memory_mode_as_str);
            let recency_at = existing.as_ref().and(advance_recency_at);
            let upsert_result = state_db
                .upsert_thread_with_observed_metadata(&metadata, memory_mode, recency_at)
                .await;
            if existing.is_none()
                && metadata.project_id.is_some()
                && matches!(&upsert_result, Err(err) if err.to_string().contains("FOREIGN KEY constraint failed"))
            {
                metadata.project_id = None;
                state_db.upsert_thread_with_observed_metadata(&metadata, memory_mode, recency_at).await.map_err(|err| {
                    ThreadStoreError::Internal {
                        message: format!("failed to update thread metadata for {thread_id}: {err}"),
                    }
                })?;
            } else {
                upsert_result.map_err(|err| ThreadStoreError::Internal {
                    message: format!("failed to update thread metadata for {thread_id}: {err}"),
                })?;
            }
            if existing.is_some()
                && let Some(project_id) = project_id.as_ref()
            {
                state_db
                    .set_thread_project(&thread_id.to_string(), project_id.as_deref())
                    .await
                    .map_err(|err| {
                        let message = err.to_string();
                        if message.contains("project not found") {
                            ThreadStoreError::InvalidRequest { message }
                        } else {
                            ThreadStoreError::Internal {
                                message: format!(
                                    "failed to update thread project for {thread_id}: {err}"
                                ),
                            }
                        }
                    })?
                    .ok_or_else(|| ThreadStoreError::Internal {
                        message: format!(
                            "thread metadata unavailable before project update: {thread_id}"
                        ),
                    })?;
            }
            if let Some(name) = patch.name.as_ref() {
                let history_mode = history_mode.ok_or_else(|| ThreadStoreError::Internal {
                    message: format!(
                        "thread history mode unavailable before name update: {thread_id}"
                    ),
                })?;
                let updated = match history_mode {
                    ThreadHistoryMode::Legacy => {
                        state_db
                            .update_thread_title(thread_id, name.as_deref().unwrap_or_default())
                            .await
                    }
                    ThreadHistoryMode::Paginated => {
                        state_db
                            .update_thread_name(thread_id, name.as_deref())
                            .await
                    }
                }
                .map_err(|err| ThreadStoreError::Internal {
                    message: format!("failed to set thread name: {err}"),
                })?;
                if !updated {
                    return Err(ThreadStoreError::Internal {
                        message: format!(
                            "thread metadata unavailable before name update: {thread_id}"
                        ),
                    });
                }
            }
            if let Some(daybreak_enabled) = patch.daybreak_enabled
                && !state_db
                    .set_thread_daybreak_enabled(thread_id, daybreak_enabled)
                    .await
                    .map_err(|err| ThreadStoreError::Internal {
                        message: format!(
                            "failed to update Daybreak preference for {thread_id}: {err}"
                        ),
                    })?
            {
                return Err(ThreadStoreError::Internal {
                    message: format!(
                        "thread metadata unavailable before Daybreak update: {thread_id}"
                    ),
                });
            }
            Ok(())
        }
        .await
    } else if require_sqlite_write {
        Err(ThreadStoreError::Internal {
            message: format!("sqlite state db unavailable for thread {thread_id}"),
        })
    } else {
        Ok(())
    };
    match sqlite_write_result {
        Ok(()) => {}
        Err(err) if require_sqlite_write || !sqlite_write_error_is_best_effort(&err) => {
            return Err(err);
        }
        Err(err) => {
            warn!("state db update_thread_metadata failed for {thread_id}: {err}");
        }
    }

    read_thread::read_thread(
        store,
        ReadThreadParams {
            thread_id,
            include_archived,
            include_history: false,
        },
    )
    .await
}

async fn metadata_for_missing_sqlite_row(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout_path: &Path,
    rollout_path_archived: bool,
    patch: &ThreadMetadataPatch,
) -> ThreadStoreResult<codex_state::ThreadMetadata> {
    let created_at = patch
        .created_at
        .or(patch.updated_at)
        .unwrap_or_else(Utc::now);
    let builder = ThreadMetadataBuilder::new(
        thread_id,
        rollout_path.to_path_buf(),
        created_at,
        patch.source.clone().unwrap_or(SessionSource::Unknown),
    )
    .with_model_provider(patch.model_provider.clone());
    let (history_mode, attached_thread_parent_id) =
        canonical_history_mode_and_attachment(store, thread_id, rollout_path).await?;
    let builder = builder
        .with_history_mode(history_mode)
        .with_thread_source(patch.thread_source.clone().flatten())
        .with_agent_nickname(patch.agent_nickname.clone().flatten())
        .with_agent_role(patch.agent_role.clone().flatten())
        .with_agent_path(patch.agent_path.clone().flatten())
        .with_cwd(patch.cwd.clone().map(normalize_cwd).unwrap_or_default())
        .with_cli_version(patch.cli_version.clone().unwrap_or_default());
    let mut metadata = builder.build(store.config.default_model_provider_id.as_str());
    metadata.attached_thread_parent_id = attached_thread_parent_id;
    if rollout_path_archived {
        metadata.archived_at = Some(metadata.updated_at);
    }
    Ok(metadata)
}

async fn canonical_history_mode_and_attachment(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    rollout_path: &Path,
) -> ThreadStoreResult<(ThreadHistoryMode, Option<ThreadId>)> {
    if let Some((path, meta)) = live_writer::unpersisted_session_meta(store, thread_id).await
        && path == rollout_path
    {
        return Ok((
            meta.history_mode,
            meta.forked_from_id.filter(|_| meta.attached_thread),
        ));
    }
    let session_meta = match read_session_meta_line(rollout_path).await {
        Ok(session_meta) => session_meta,
        Err(err) => {
            if codex_rollout::existing_rollout_path(rollout_path)
                .await
                .is_none()
                && let Some(history_mode) = store
                    .live_recorders
                    .lock()
                    .await
                    .get(&thread_id)
                    .map(|entry| entry.history_mode)
            {
                // The live writer retains the canonical mode selected before its deferred
                // SessionMeta reaches JSONL.
                return Ok((history_mode, None));
            }
            return Err(ThreadStoreError::Internal {
                message: format!(
                    "failed to read canonical session metadata for {thread_id}: {err}"
                ),
            });
        }
    };
    if session_meta.meta.id != thread_id {
        return Err(ThreadStoreError::Internal {
            message: format!(
                "failed to rebuild thread metadata: rollout session metadata id mismatch: expected {thread_id}, found {}",
                session_meta.meta.id
            ),
        });
    }
    Ok((
        session_meta.meta.history_mode,
        session_meta
            .meta
            .forked_from_id
            .filter(|_| session_meta.meta.attached_thread),
    ))
}

fn requires_rollout_compatibility_update(patch: &ThreadMetadataPatch) -> bool {
    if patch.memory_mode.is_none() && patch.git_info.is_none() {
        return false;
    }
    !has_observed_metadata_facts(patch)
}

fn sqlite_write_failure_should_block(patch: &ThreadMetadataPatch) -> bool {
    // Before live metadata sync moved above the rollout writer, SQLite sync failures for
    // transcript-derived metadata, thread names, and memory-mode indexing were log-only. Keep that
    // failure isolation so a corrupted optional state DB does not make JSONL transcript durability
    // look broken. Explicit git-only updates still require SQLite because partial git patches need
    // the existing SQLite value to preserve unspecified fields. Project and Daybreak updates
    // require SQLite because those preferences only exist in the state database.
    patch.project_id.is_some()
        || patch.daybreak_enabled.is_some()
        || (patch.git_info.is_some() && !has_observed_metadata_facts(patch))
}

fn sqlite_write_error_is_best_effort(err: &ThreadStoreError) -> bool {
    matches!(err, ThreadStoreError::Internal { .. })
}

fn has_observed_metadata_facts(patch: &ThreadMetadataPatch) -> bool {
    patch.rollout_path.is_some()
        || patch.preview.is_some()
        || patch.title.is_some()
        || patch.model_provider.is_some()
        || patch.model.is_some()
        || patch.reasoning_effort.is_some()
        || patch.created_at.is_some()
        || patch.source.is_some()
        || patch.originator.is_some()
        || patch.creator_user_id.is_some()
        || patch.creator_account_id.is_some()
        || patch.thread_source.is_some()
        || patch.agent_nickname.is_some()
        || patch.agent_role.is_some()
        || patch.agent_path.is_some()
        || patch.cwd.is_some()
        || patch.cli_version.is_some()
        || patch.approval_mode.is_some()
        || patch.permission_profile.is_some()
        || patch.token_usage.is_some()
        || patch.first_user_message.is_some()
}

fn enum_to_string<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(value)) => value,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

fn normalize_cwd(cwd: PathBuf) -> PathBuf {
    codex_utils_path::normalize_for_path_comparison(cwd.as_path()).unwrap_or(cwd)
}

async fn apply_thread_git_info_patch(
    state_db: &codex_state::StateRuntime,
    thread_id: ThreadId,
    git_info: &GitInfoPatch,
) -> ThreadStoreResult<()> {
    let updated = state_db
        .update_thread_git_info(
            thread_id,
            git_info.sha.as_ref().map(|sha| sha.as_deref()),
            git_info.branch.as_ref().map(|branch| branch.as_deref()),
            git_info
                .origin_url
                .as_ref()
                .map(|origin_url| origin_url.as_ref()),
        )
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to update git metadata for thread {thread_id}: {err}"),
        })?;
    if updated {
        Ok(())
    } else {
        Err(ThreadStoreError::Internal {
            message: format!("thread metadata unavailable before git update: {thread_id}"),
        })
    }
}

async fn apply_thread_git_info(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    sha: &Option<String>,
    branch: &Option<String>,
    origin_url: &Option<SanitizedGitUrl>,
) -> ThreadStoreResult<()> {
    let Some(state_db) = store.state_db().await else {
        return Err(ThreadStoreError::Internal {
            message: format!("sqlite state db unavailable for thread {thread_id}"),
        });
    };
    let updated = state_db
        .update_thread_git_info(
            thread_id,
            Some(sha.as_deref()),
            Some(branch.as_deref()),
            Some(origin_url.as_ref()),
        )
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to update git metadata for thread {thread_id}: {err}"),
        })?;
    if updated {
        Ok(())
    } else {
        Err(ThreadStoreError::Internal {
            message: format!("thread metadata disappeared before update completed: {thread_id}"),
        })
    }
}

fn resolve_git_info_patch(
    existing: Option<GitInfo>,
    git_info: GitInfoPatch,
) -> (Option<String>, Option<String>, Option<SanitizedGitUrl>) {
    let (existing_sha, existing_branch, existing_origin_url) = match existing {
        Some(info) => (
            info.commit_hash.map(|sha| sha.0),
            info.branch,
            info.repository_url,
        ),
        None => (None, None, None),
    };
    let sha = git_info.sha.unwrap_or(existing_sha);
    let branch = git_info.branch.unwrap_or(existing_branch);
    let origin_url = git_info.origin_url.unwrap_or(existing_origin_url);
    (sha, branch, origin_url)
}

// Both metadata patches use the same owned recorder; temporary writers also survive cancellation.
async fn update_rollout_metadata(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    path: &Path,
    writer_lock: &super::WriterLockGuard,
    patch: impl FnOnce(&mut SessionMetaLine),
) -> ThreadStoreResult<()> {
    // Keep shutdown from closing the selected recorder before its metadata append is flushed.
    let _live_writer_guard = store.live_writer_locks.lock(thread_id).await;
    let io_error = |err| ThreadStoreError::Internal {
        message: format!("failed to update rollout metadata: {err}"),
    };
    let recorder = store
        .live_recorders
        .lock()
        .await
        .get(&thread_id)
        .map(|entry| entry.recorder.clone());
    let mut metadata = codex_rollout::read_session_meta_line(path)
        .await
        .map_err(io_error)?;
    if metadata.meta.id != thread_id {
        return Err(ThreadStoreError::Internal {
            message: format!(
                "rollout session metadata id mismatch: expected {thread_id}, found {}",
                metadata.meta.id
            ),
        });
    }
    let temporary = recorder.is_none();
    let recorder = match recorder {
        Some(recorder) => recorder,
        None => RolloutRecorder::new_with_writer_lock(
            &RolloutConfig {
                codex_home: store.config.codex_home.clone(),
                sqlite: store.config.sqlite.clone(),
                cwd: metadata.meta.cwd.clone(),
                model_provider_id: store.config.default_model_provider_id.clone(),
                generate_memories: metadata.meta.memory_mode.as_deref() != Some("disabled"),
            },
            RolloutRecorderParams::resume(path.to_path_buf()),
            writer_lock.clone(),
        )
        .await
        .map_err(io_error)?,
    };
    patch(&mut metadata);
    recorder
        .record_canonical_items(&[RolloutItem::SessionMeta(Box::new(metadata))])
        .await
        .map_err(io_error)?;
    recorder.flush().await.map_err(io_error)?;
    if temporary {
        recorder.shutdown().await.map_err(io_error)?;
    }
    Ok(())
}

fn memory_mode_as_str(mode: ThreadMemoryMode) -> &'static str {
    match mode {
        ThreadMemoryMode::Enabled => "enabled",
        ThreadMemoryMode::Disabled => "disabled",
    }
}

fn rollout_path_is_archived(store: &LocalThreadStore, path: &Path) -> bool {
    super::helpers::rollout_path_is_archived(store.config.codex_home.as_path(), path)
}

#[cfg(test)]
mod tests {
    use codex_protocol::models::PermissionProfile;
    use codex_protocol::openai_models::ReasoningEffort;
    use codex_protocol::protocol::ThreadHistoryMode;
    use codex_rollout::RolloutImageMode;
    use codex_utils_absolute_path::test_support::PathExt;
    use futures::FutureExt;
    use pretty_assertions::assert_eq;
    use serde_json::Value;
    use serde_json::json;
    use tempfile::TempDir;
    use uuid::Uuid;

    use super::*;
    use crate::GitInfoPatch;
    use crate::ListThreadsParams;
    use crate::MoveThreadToSectionParams;
    use crate::ResumeThreadParams;
    use crate::SortDirection;
    use crate::ThreadMetadataPatch;
    use crate::ThreadPersistenceMetadata;
    use crate::ThreadSortKey;
    use crate::ThreadStore;
    use crate::local::LocalThreadStore;
    use crate::local::test_support::test_config;
    use crate::local::test_support::write_archived_session_file;
    use crate::local::test_support::write_session_file;
    use crate::local::test_support::write_session_file_with_history_mode;

    #[tokio::test]
    async fn update_thread_metadata_sets_name_on_active_rollout_and_indexes_name() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(301);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file(home.path(), "2025-01-03T14-00-00", uuid).expect("session file");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("A sharper name".to_string())),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set thread name")
            .expect("local store returns updated thread");

        assert_eq!(thread.name.as_deref(), Some("A sharper name"));
        let latest_name = codex_rollout::find_thread_name_by_id(home.path(), &thread_id)
            .await
            .expect("find thread name");
        assert_eq!(latest_name.as_deref(), Some("A sharper name"));
    }

    #[tokio::test]
    async fn section_moves_persist_in_sqlite_without_changing_the_rollout() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(320);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path =
            write_session_file(home.path(), "2025-01-03T14-20-00", uuid).expect("session file");
        let original_rollout = std::fs::read_to_string(&rollout_path).expect("read rollout");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));

        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            rollout_path.as_path(),
            "test-provider",
            /*builder*/ None,
            &[],
            /*archived_only*/ None,
            /*new_thread_memory_mode*/ None,
        )
        .await;
        store
            .move_thread_to_section(MoveThreadToSectionParams {
                thread_id,
                section: Some(codex_state::PINNED_THREAD_SECTION_ID.to_string()),
                before_thread_id: None,
            })
            .await
            .expect("pin thread");

        let pinned = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read pinned thread");

        assert_eq!(
            pinned.section,
            Some(codex_state::ThreadSection {
                id: codex_state::PINNED_THREAD_SECTION_ID.to_string(),
                name: codex_state::PINNED_THREAD_SECTION_NAME.to_string(),
                appearance: None,
            })
        );
        let pinned_metadata = runtime
            .get_thread(thread_id)
            .await
            .expect("read pinned metadata")
            .expect("pinned metadata");
        assert_eq!(
            pinned_metadata.section,
            Some(codex_state::ThreadSection {
                id: codex_state::PINNED_THREAD_SECTION_ID.to_string(),
                name: codex_state::PINNED_THREAD_SECTION_NAME.to_string(),
                appearance: None,
            })
        );
        assert_eq!(pinned_metadata.preview.as_deref(), Some("Hello from user"));
        assert_eq!(pinned_metadata.source, "cli");
        let pinned_page = store
            .list_threads(ListThreadsParams {
                included_thread_ids: None,
                page_size: 10,
                cursor: None,
                sort_key: ThreadSortKey::RecencyAt,
                sort_direction: SortDirection::Desc,
                allowed_sources: Vec::new(),
                model_providers: None,
                cwd_filters: None,
                section: Some(Some(codex_state::PINNED_THREAD_SECTION_ID.to_string())),
                project_id: None,
                archived: false,
                search_term: None,
                relation_filter: None,
                use_state_db_only: true,
            })
            .await
            .expect("list pinned thread");
        assert_eq!(
            pinned_page
                .items
                .iter()
                .map(|thread| thread.thread_id)
                .collect::<Vec<_>>(),
            vec![thread_id]
        );
        let read_by_path = store
            .read_thread_by_rollout_path(
                rollout_path.clone(),
                /*include_archived*/ false,
                /*include_history*/ false,
            )
            .await
            .expect("read pinned thread by rollout path");
        assert_eq!(
            read_by_path.section,
            Some(codex_state::ThreadSection {
                id: codex_state::PINNED_THREAD_SECTION_ID.to_string(),
                name: codex_state::PINNED_THREAD_SECTION_NAME.to_string(),
                appearance: None,
            })
        );
        assert_eq!(
            std::fs::read_to_string(&rollout_path).expect("read rollout"),
            original_rollout
        );

        store
            .move_thread_to_section(MoveThreadToSectionParams {
                thread_id,
                section: None,
                before_thread_id: None,
            })
            .await
            .expect("clear thread section");

        let unpinned = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read unpinned thread");

        assert_eq!(unpinned.section, None);
        assert_eq!(
            runtime
                .get_thread(thread_id)
                .await
                .expect("read cleared metadata")
                .expect("cleared metadata")
                .section,
            None
        );
        assert_eq!(
            std::fs::read_to_string(&rollout_path).expect("read rollout"),
            original_rollout
        );
    }

    #[tokio::test]
    async fn paginated_name_updates_use_sqlite_without_rollout_writes() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(318);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let path = write_session_file_with_history_mode(
            home.path(),
            "2025-01-03T14-15-00",
            uuid,
            ThreadHistoryMode::Paginated,
        )
        .expect("session file");
        let original_rollout = std::fs::read_to_string(&path).expect("read rollout");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));
        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("Canonical paginated name".to_string())),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set paginated thread name")
            .expect("local store returns updated thread");

        assert_eq!(thread.name.as_deref(), Some("Canonical paginated name"));
        let metadata = runtime
            .get_thread(thread_id)
            .await
            .expect("read metadata")
            .expect("thread metadata");
        assert_eq!(metadata.name.as_deref(), Some("Canonical paginated name"));
        assert!(metadata.title.is_empty());
        assert_eq!(
            codex_rollout::find_thread_name_by_id(home.path(), &thread_id)
                .await
                .expect("find thread name")
                .as_deref(),
            Some("Canonical paginated name")
        );

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    title: Some("Derived first message".to_string()),
                    preview: Some("Derived first message".to_string()),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("apply derived paginated metadata")
            .expect("local store returns updated thread");
        assert_eq!(thread.name.as_deref(), Some("Canonical paginated name"));

        let session_index_path = home.path().join("session_index.jsonl");
        std::fs::remove_file(&session_index_path).expect("remove session index");
        std::fs::create_dir(&session_index_path).expect("block session index writes");
        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("Updated SQLite name".to_string())),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set paginated thread name with unavailable index")
            .expect("local store returns updated thread");
        assert_eq!(thread.name.as_deref(), Some("Updated SQLite name"));

        let err = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None)
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("Unpersistable name".to_string())),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect_err("paginated name update without sqlite should fail");

        assert!(matches!(err, ThreadStoreError::Internal { .. }));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read rollout"),
            original_rollout
        );
    }

    #[tokio::test]
    async fn update_thread_metadata_sets_memory_mode_on_active_rollout() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(302);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let path =
            write_session_file(home.path(), "2025-01-03T14-30-00", uuid).expect("session file");
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    memory_mode: Some(ThreadMemoryMode::Disabled),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set thread memory mode")
            .expect("local store returns updated thread");

        assert_eq!(thread.thread_id, thread_id);
        let appended = last_rollout_item(path.as_path());
        assert_eq!(appended["type"], "session_meta");
        assert_eq!(appended["payload"]["id"], thread_id.to_string());
        assert_eq!(appended["payload"]["memory_mode"], "disabled");
        let memory_mode = runtime
            .get_thread_memory_mode(thread_id)
            .await
            .expect("thread memory mode should be readable");
        assert_eq!(memory_mode.as_deref(), Some("disabled"));
    }

    #[tokio::test]
    async fn metadata_patch_completes_before_concurrent_shutdown()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = TempDir::new()?;
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::new_v4();
        let thread_id = ThreadId::from_string(&uuid.to_string())?;
        let path = write_session_file(home.path(), "2025-01-03T12-00-00", uuid)?;
        store
            .resume_thread(ResumeThreadParams {
                history_revision: None,
                thread_id,
                rollout_path: Some(path.clone()),
                history: None,
                include_archived: true,
                metadata: test_thread_metadata(),
            })
            .await?;
        let writer_lock = store.live_recorders.lock().await[&thread_id]
            .writer_lock
            .clone();
        let (mut expected, _, _) = RolloutRecorder::load_rollout_items(&path).await?;
        let mut metadata = read_session_meta_line(&path).await?;
        metadata.meta.memory_mode = Some("disabled".into());
        expected.push(RolloutItem::SessionMeta(Box::new(metadata)));

        let mut shutdown = Box::pin(store.shutdown_thread(thread_id));
        update_rollout_metadata(&store, thread_id, &path, &writer_lock, |meta| {
            meta.meta.memory_mode = Some("disabled".into());
            // Poll shutdown in the read/append gap; the writer mutex must keep it pending.
            assert!(
                tokio::task::unconstrained(shutdown.as_mut())
                    .now_or_never()
                    .is_none()
            );
        })
        .await?;
        shutdown.await?;

        let (actual, _, _) = RolloutRecorder::load_rollout_items(&path).await?;
        assert_eq!(json!(actual), json!(expected));
        Ok(())
    }

    #[tokio::test]
    async fn update_thread_metadata_updates_paginated_git_info_in_sqlite_only() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(303);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let path = write_session_file_with_history_mode(
            home.path(),
            "2025-01-03T14-35-00",
            uuid,
            ThreadHistoryMode::Paginated,
        )
        .expect("session file");
        let original_rollout = std::fs::read_to_string(&path).expect("read rollout");
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            path.as_path(),
            config.default_model_provider_id.as_str(),
            /*builder*/ None,
            &[],
            /*archived_only*/ None,
            /*new_thread_memory_mode*/ None,
        )
        .await;
        let mut stale_metadata = runtime
            .get_thread(thread_id)
            .await
            .expect("read metadata")
            .expect("thread metadata");
        stale_metadata.history_mode = ThreadHistoryMode::Legacy;
        runtime
            .upsert_thread(&stale_metadata)
            .await
            .expect("seed stale history mode");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    git_info: Some(GitInfoPatch {
                        sha: Some(None),
                        branch: Some(Some("feature".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("paginated metadata update")
            .expect("local store returns updated thread");

        let git_info = thread.git_info.expect("git info");
        assert_eq!(git_info.commit_hash, None);
        assert_eq!(git_info.branch.as_deref(), Some("feature"));
        assert_eq!(
            git_info.repository_url.as_deref(),
            Some("https://example.com/repo.git")
        );
        assert_eq!(
            runtime
                .get_thread(thread_id)
                .await
                .expect("read metadata")
                .expect("thread metadata")
                .history_mode,
            ThreadHistoryMode::Paginated
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read rollout"),
            original_rollout
        );
        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            path.as_path(),
            config.default_model_provider_id.as_str(),
            /*builder*/ None,
            &[],
            /*archived_only*/ None,
            /*new_thread_memory_mode*/ None,
        )
        .await;
        let thread = store
            .read_thread_by_rollout_path(
                path, /*include_archived*/ false, /*include_history*/ false,
            )
            .await
            .expect("read paginated thread by rollout path");
        let git_info = thread.git_info.expect("git info");
        assert_eq!(git_info.commit_hash, None);
        assert_eq!(git_info.branch.as_deref(), Some("feature"));
        assert_eq!(
            git_info.repository_url.as_deref(),
            Some("https://example.com/repo.git")
        );
    }

    #[tokio::test]
    async fn update_thread_metadata_preserves_memory_mode_when_updating_git_info() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(312);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let path =
            write_session_file(home.path(), "2025-01-03T18-30-00", uuid).expect("session file");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));

        store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    memory_mode: Some(ThreadMemoryMode::Disabled),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set memory mode");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    git_info: Some(GitInfoPatch {
                        branch: Some(Some("feature".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set git metadata")
            .expect("local store returns updated thread");

        assert_eq!(
            thread.git_info.expect("git info").branch.as_deref(),
            Some("feature")
        );
        let appended = last_rollout_item(path.as_path());
        assert_eq!(appended["type"], "session_meta");
        assert_eq!(appended["payload"]["memory_mode"], "disabled");
        assert_eq!(appended["payload"]["git"]["branch"], "feature");

        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            path.as_path(),
            config.default_model_provider_id.as_str(),
            /*builder*/ None,
            &[],
            /*archived_only*/ None,
            /*new_thread_memory_mode*/ None,
        )
        .await;
        let memory_mode = runtime
            .get_thread_memory_mode(thread_id)
            .await
            .expect("thread memory mode should be readable");
        assert_eq!(memory_mode.as_deref(), Some("disabled"));
    }

    #[tokio::test]
    async fn update_thread_metadata_uses_live_rollout_path_for_external_resume() {
        let home = TempDir::new().expect("temp dir");
        let external_home = TempDir::new().expect("external temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(307);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let path = write_session_file(external_home.path(), "2025-01-03T14-45-00", uuid)
            .expect("external session file");

        store
            .resume_thread(ResumeThreadParams {
                history_revision: None,
                thread_id,
                rollout_path: Some(path.clone()),
                history: None,
                include_archived: true,
                metadata: test_thread_metadata(),
            })
            .await
            .expect("resume external live thread");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    memory_mode: Some(ThreadMemoryMode::Disabled),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set memory mode on external live thread")
            .expect("local store returns updated thread");

        assert_eq!(thread.thread_id, thread_id);
        assert!(thread.rollout_path.is_some());
        let appended = last_rollout_item(path.as_path());
        assert_eq!(appended["type"], "session_meta");
        assert_eq!(appended["payload"]["memory_mode"], "disabled");
    }

    #[tokio::test]
    async fn update_thread_metadata_sets_git_info() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime));
        let uuid = Uuid::from_u128(309);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file(home.path(), "2025-01-03T17-00-00", uuid).expect("session file");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    git_info: Some(GitInfoPatch {
                        sha: Some(Some("abc123".to_string())),
                        branch: Some(Some("main".to_string())),
                        origin_url: Some(Some(
                            SanitizedGitUrl::try_from("https://github.com/openai/codex")
                                .expect("valid git remote URL"),
                        )),
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set git metadata")
            .expect("local store returns updated thread");

        let git_info = thread.git_info.expect("git info should be present");
        assert_eq!(
            git_info.commit_hash.as_ref().map(|sha| sha.0.as_str()),
            Some("abc123")
        );
        assert_eq!(git_info.branch.as_deref(), Some("main"));
        assert_eq!(
            git_info.repository_url.as_deref(),
            Some("https://github.com/openai/codex")
        );
    }

    #[tokio::test]
    async fn update_thread_metadata_updates_permission_profile_and_reasoning_effort() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));
        let uuid = Uuid::from_u128(317);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file(home.path(), "2025-01-03T20-30-00", uuid).expect("session file");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    permission_profile: Some(PermissionProfile::Disabled),
                    reasoning_effort: Some(Some(ReasoningEffort::Ultra)),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set permission profile")
            .expect("local store returns updated thread");

        assert_eq!(thread.permission_profile, PermissionProfile::Disabled);
        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    reasoning_effort: Some(None),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("clear reasoning effort")
            .expect("local store returns updated thread");

        assert_eq!(thread.reasoning_effort, None);
        let metadata = runtime
            .get_thread(thread_id)
            .await
            .expect("sqlite metadata read")
            .expect("sqlite metadata");
        let permission_profile: PermissionProfile = PermissionProfile::Disabled;
        assert_eq!(
            metadata.sandbox_policy,
            serde_json::to_string(&permission_profile).expect("serialize profile")
        );
        assert_eq!(metadata.reasoning_effort, None);
    }

    #[tokio::test]
    async fn update_thread_metadata_partially_updates_git_info() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime));
        let uuid = Uuid::from_u128(310);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file(home.path(), "2025-01-03T17-30-00", uuid).expect("session file");

        store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    git_info: Some(GitInfoPatch {
                        sha: Some(Some("abc123".to_string())),
                        branch: Some(Some("main".to_string())),
                        origin_url: Some(Some(
                            SanitizedGitUrl::try_from("https://github.com/openai/codex")
                                .expect("valid git remote URL"),
                        )),
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("seed git metadata");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    git_info: Some(GitInfoPatch {
                        branch: Some(Some("feature".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("partially update git metadata")
            .expect("local store returns updated thread");

        let git_info = thread.git_info.expect("git info should be present");
        assert_eq!(
            git_info.commit_hash.as_ref().map(|sha| sha.0.as_str()),
            Some("abc123")
        );
        assert_eq!(git_info.branch.as_deref(), Some("feature"));
        assert_eq!(
            git_info.repository_url.as_deref(),
            Some("https://github.com/openai/codex")
        );
    }

    #[tokio::test]
    async fn update_thread_metadata_clears_git_info_fields() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let uuid = Uuid::from_u128(311);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let path =
            write_session_file(home.path(), "2025-01-03T18-00-00", uuid).expect("session file");

        store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    git_info: Some(GitInfoPatch {
                        sha: Some(Some("abc123".to_string())),
                        branch: Some(Some("main".to_string())),
                        origin_url: Some(Some(
                            SanitizedGitUrl::try_from("https://github.com/openai/codex")
                                .expect("valid git remote URL"),
                        )),
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("seed git metadata");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    git_info: Some(GitInfoPatch {
                        sha: Some(None),
                        branch: Some(None),
                        origin_url: Some(None),
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("clear git metadata")
            .expect("local store returns updated thread");

        assert!(thread.git_info.is_none());
        let appended = last_rollout_item(path.as_path());
        assert_eq!(appended["type"], "session_meta");
        assert_eq!(appended["payload"]["git"], json!({}));

        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            path.as_path(),
            config.default_model_provider_id.as_str(),
            /*builder*/ None,
            &[],
            /*archived_only*/ None,
            /*new_thread_memory_mode*/ None,
        )
        .await;
        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread after reconcile");
        assert!(thread.git_info.is_none());

        store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    memory_mode: Some(ThreadMemoryMode::Disabled),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set memory mode after git clear");
        let appended = last_rollout_item(path.as_path());
        assert_eq!(appended["type"], "session_meta");
        assert_eq!(appended["payload"].get("git"), None);
        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            path.as_path(),
            config.default_model_provider_id.as_str(),
            /*builder*/ None,
            &[],
            /*archived_only*/ None,
            /*new_thread_memory_mode*/ None,
        )
        .await;
        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread after memory mode update with no git");
        assert!(thread.git_info.is_none());

        assert_eq!(
            runtime
                .delete_thread(thread_id)
                .await
                .expect("delete sqlite thread row"),
            1
        );
        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    git_info: Some(GitInfoPatch {
                        branch: Some(Some("feature".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("partially update after clear with missing sqlite row")
            .expect("local store returns updated thread");
        let git_info = thread.git_info.expect("branch should be present");
        assert_eq!(git_info.commit_hash, None);
        assert_eq!(git_info.branch.as_deref(), Some("feature"));
        assert_eq!(git_info.repository_url, None);

        store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    memory_mode: Some(ThreadMemoryMode::Disabled),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set memory mode after git clear and partial update");
        let appended = last_rollout_item(path.as_path());
        assert_eq!(appended["type"], "session_meta");
        assert_eq!(appended["payload"].get("git"), None);
        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            path.as_path(),
            config.default_model_provider_id.as_str(),
            /*builder*/ None,
            &[],
            /*archived_only*/ None,
            /*new_thread_memory_mode*/ None,
        )
        .await;
        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread after memory mode update");
        let git_info = thread.git_info.expect("branch should remain present");
        assert_eq!(git_info.commit_hash, None);
        assert_eq!(git_info.branch.as_deref(), Some("feature"));
        assert_eq!(git_info.repository_url, None);
    }

    #[tokio::test]
    async fn update_thread_metadata_rejects_mismatched_session_meta_id() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let filename_uuid = Uuid::from_u128(303);
        let metadata_uuid = Uuid::from_u128(304);
        let thread_id = ThreadId::from_string(&filename_uuid.to_string()).expect("valid thread id");
        let path = write_session_file(home.path(), "2025-01-03T15-00-00", filename_uuid)
            .expect("session file");
        let content = std::fs::read_to_string(&path).expect("read rollout");
        std::fs::write(
            &path,
            content.replace(&filename_uuid.to_string(), &metadata_uuid.to_string()),
        )
        .expect("rewrite rollout");

        let err = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    memory_mode: Some(ThreadMemoryMode::Enabled),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect_err("mismatch should fail");

        assert!(matches!(err, ThreadStoreError::Internal { .. }));
        assert!(err.to_string().contains("metadata id mismatch"));
    }

    #[tokio::test]
    async fn update_thread_metadata_applies_combined_explicit_patch() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));
        let uuid = Uuid::from_u128(305);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let path =
            write_session_file(home.path(), "2025-01-03T15-30-00", uuid).expect("session file");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("Combined metadata".to_string())),
                    memory_mode: Some(ThreadMemoryMode::Disabled),
                    git_info: Some(GitInfoPatch {
                        branch: Some(Some("combined".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("combined patch should apply")
            .expect("local store returns updated thread");

        assert_eq!(thread.name.as_deref(), Some("Combined metadata"));
        assert_eq!(
            thread.git_info.expect("git info").branch.as_deref(),
            Some("combined")
        );
        let appended = last_rollout_item(path.as_path());
        assert_eq!(appended["type"], "session_meta");
        assert_eq!(appended["payload"]["memory_mode"], "disabled");
        assert_eq!(appended["payload"]["git"]["branch"], "combined");
        let latest_name = codex_rollout::find_thread_name_by_id(home.path(), &thread_id)
            .await
            .expect("find thread name");
        assert_eq!(latest_name.as_deref(), Some("Combined metadata"));
        let memory_mode = runtime
            .get_thread_memory_mode(thread_id)
            .await
            .expect("thread memory mode should be readable");
        assert_eq!(memory_mode.as_deref(), Some("disabled"));
    }

    #[test]
    fn sqlite_failures_are_best_effort_for_legacy_rollout_compat_updates() {
        assert!(!sqlite_write_failure_should_block(&ThreadMetadataPatch {
            name: Some(Some("User chosen name".to_string())),
            ..Default::default()
        }));
        assert!(!sqlite_write_failure_should_block(&ThreadMetadataPatch {
            memory_mode: Some(ThreadMemoryMode::Disabled),
            ..Default::default()
        }));
    }

    #[test]
    fn sqlite_failures_are_best_effort_for_observed_metadata_updates() {
        assert!(!sqlite_write_failure_should_block(&ThreadMetadataPatch {
            updated_at: Some(Utc::now()),
            ..Default::default()
        }));
        assert!(!sqlite_write_failure_should_block(&ThreadMetadataPatch {
            preview: Some("Observed preview".to_string()),
            git_info: Some(GitInfoPatch {
                branch: Some(Some("main".to_string())),
                ..Default::default()
            }),
            memory_mode: Some(ThreadMemoryMode::Enabled),
            ..Default::default()
        }));
    }

    #[test]
    fn sqlite_failures_still_block_for_explicit_git_only_updates() {
        assert!(sqlite_write_failure_should_block(&ThreadMetadataPatch {
            git_info: Some(GitInfoPatch {
                branch: Some(Some("main".to_string())),
                ..Default::default()
            }),
            ..Default::default()
        }));
    }

    #[tokio::test]
    async fn metadata_patch_applies_title_over_existing_name() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime));
        let uuid = Uuid::from_u128(306);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file(home.path(), "2025-01-03T15-45-00", uuid).expect("session file");

        store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("User chosen name".to_string())),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set explicit name");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    title: Some("Derived first message".to_string()),
                    preview: Some("Derived first message".to_string()),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("apply observed metadata")
            .expect("local store returns updated thread");

        assert_eq!(thread.name.as_deref(), Some("Derived first message"));
    }

    #[tokio::test]
    async fn metadata_patch_applies_latest_preview_and_first_user_message() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));
        let uuid = Uuid::from_u128(313);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file(home.path(), "2025-01-03T19-00-00", uuid).expect("session file");

        store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    preview: Some("Original preview".to_string()),
                    first_user_message: Some("Original first message".to_string()),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("set observed metadata");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    preview: Some("Later preview".to_string()),
                    first_user_message: Some("Later first message".to_string()),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("apply later observed metadata")
            .expect("local store returns updated thread");

        assert_eq!(thread.preview, "Hello from user");
        assert_eq!(
            thread.first_user_message.as_deref(),
            Some("Hello from user")
        );
        let metadata = runtime
            .get_thread(thread_id)
            .await
            .expect("sqlite metadata read")
            .expect("sqlite metadata");
        assert_eq!(metadata.preview.as_deref(), Some("Later preview"));
        assert_eq!(
            metadata.first_user_message.as_deref(),
            Some("Later first message")
        );
    }

    #[tokio::test]
    async fn observed_metadata_rejects_unknown_thread_without_rollout() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));
        let uuid = Uuid::from_u128(314);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");

        let err = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    preview: Some("phantom".to_string()),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect_err("metadata-only update should not create a missing thread");

        assert!(matches!(
            err,
            ThreadStoreError::InvalidRequest { message }
                if message == format!("thread not found: {thread_id}")
        ));
        let metadata = runtime
            .get_thread(thread_id)
            .await
            .expect("sqlite metadata read");
        assert!(metadata.is_none());
    }

    #[tokio::test]
    async fn observed_metadata_rebuilds_history_mode_from_canonical_session_meta() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(317);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file_with_history_mode(
            home.path(),
            "2025-01-03T19-15-00",
            uuid,
            ThreadHistoryMode::Paginated,
        )
        .expect("session file");
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    preview: Some("Paginated preview".to_string()),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("update paginated thread without sqlite row")
            .expect("local store returns updated thread");

        assert_eq!(thread.history_mode, ThreadHistoryMode::Paginated);
        assert_eq!(
            runtime
                .get_thread(thread_id)
                .await
                .expect("sqlite metadata read")
                .expect("sqlite metadata")
                .history_mode,
            ThreadHistoryMode::Paginated
        );
    }

    #[tokio::test]
    async fn update_thread_metadata_recreates_missing_archived_sqlite_row_as_archived() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(315);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_archived_session_file(home.path(), "2025-01-03T19-30-00", uuid)
            .expect("archived session file");
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    preview: Some("Archived missing sqlite row".to_string()),
                    ..Default::default()
                },
                include_archived: true,
            })
            .await
            .expect("update archived thread without sqlite row")
            .expect("local store returns updated thread");

        assert!(thread.archived_at.is_some());
        assert!(
            runtime
                .get_thread(thread_id)
                .await
                .expect("get metadata")
                .expect("metadata")
                .archived_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn observed_metadata_normalizes_cwd_for_list_filters() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config, Some(runtime.clone()));
        let uuid = Uuid::from_u128(316);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file(home.path(), "2025-01-03T20-00-00", uuid).expect("session file");
        let workspace = home.path().join("workspace");
        let child = workspace.join("child");
        std::fs::create_dir_all(child.as_path()).expect("create workspace");
        let unnormalized_cwd = child.join("..");
        let normalized_cwd = codex_utils_path::normalize_for_path_comparison(workspace.as_path())
            .expect("normalize cwd");

        store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    cwd: Some(unnormalized_cwd),
                    preview: Some("cwd preview".to_string()),
                    ..Default::default()
                },
                include_archived: false,
            })
            .await
            .expect("update observed cwd");

        let metadata = runtime
            .get_thread(thread_id)
            .await
            .expect("get metadata")
            .expect("metadata");
        assert_eq!(metadata.cwd, normalized_cwd);
        let page = store
            .list_threads(ListThreadsParams {
                included_thread_ids: None,
                page_size: 10,
                cursor: None,
                sort_key: ThreadSortKey::UpdatedAt,
                sort_direction: SortDirection::Desc,
                allowed_sources: Vec::new(),
                model_providers: Some(Vec::new()),
                cwd_filters: Some(vec![workspace]),
                section: None,
                project_id: None,
                archived: false,
                search_term: None,
                relation_filter: None,
                use_state_db_only: true,
            })
            .await
            .expect("list threads by cwd");
        assert_eq!(
            page.items
                .iter()
                .map(|thread| thread.thread_id)
                .collect::<Vec<_>>(),
            vec![thread_id]
        );
    }

    #[tokio::test]
    async fn update_thread_metadata_keeps_archived_thread_archived_in_sqlite() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(307);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let archived_path = write_archived_session_file(home.path(), "2025-01-03T16-00-00", uuid)
            .expect("archived session file");
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        runtime
            .mark_backfill_complete(/*last_watermark*/ None)
            .await
            .expect("backfill should be complete");
        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            archived_path.as_path(),
            config.default_model_provider_id.as_str(),
            /*builder*/ None,
            &[],
            /*archived_only*/ Some(true),
            /*new_thread_memory_mode*/ None,
        )
        .await;
        assert!(
            runtime
                .get_thread(thread_id)
                .await
                .expect("get metadata")
                .expect("metadata")
                .archived_at
                .is_some()
        );

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("Archived title".to_string())),
                    ..Default::default()
                },
                include_archived: true,
            })
            .await
            .expect("set archived thread name")
            .expect("local store returns updated thread");

        assert!(thread.archived_at.is_some());
        assert!(
            runtime
                .get_thread(thread_id)
                .await
                .expect("get metadata")
                .expect("metadata")
                .archived_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn update_thread_metadata_keeps_live_archived_thread_archived_in_sqlite() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(308);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let archived_path = write_archived_session_file(home.path(), "2025-01-03T16-30-00", uuid)
            .expect("archived session file");
        let runtime = codex_state::StateRuntime::init(
            codex_state::SqliteConfig::new_for_testing(home.path().abs()),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        runtime
            .mark_backfill_complete(/*last_watermark*/ None)
            .await
            .expect("backfill should be complete");
        codex_rollout::state_db::reconcile_rollout(
            Some(runtime.as_ref()),
            archived_path.as_path(),
            config.default_model_provider_id.as_str(),
            /*builder*/ None,
            &[],
            /*archived_only*/ Some(true),
            /*new_thread_memory_mode*/ None,
        )
        .await;
        store
            .resume_thread(ResumeThreadParams {
                history_revision: None,
                thread_id,
                rollout_path: Some(archived_path.clone()),
                history: None,
                include_archived: true,
                metadata: test_thread_metadata(),
            })
            .await
            .expect("resume archived live thread");

        let thread = store
            .update_thread_metadata(UpdateThreadMetadataParams {
                thread_id,
                patch: ThreadMetadataPatch {
                    name: Some(Some("Live archived title".to_string())),
                    ..Default::default()
                },
                include_archived: true,
            })
            .await
            .expect("set archived thread name")
            .expect("local store returns updated thread");

        assert!(thread.archived_at.is_some());
        assert!(
            runtime
                .get_thread(thread_id)
                .await
                .expect("get metadata")
                .expect("metadata")
                .archived_at
                .is_some()
        );
    }

    fn test_thread_metadata() -> ThreadPersistenceMetadata {
        ThreadPersistenceMetadata {
            cwd: Some(std::env::current_dir().expect("cwd")),
            model_provider: "test-provider".to_string(),
            memory_mode: ThreadMemoryMode::Enabled,
            rollout_image_mode: RolloutImageMode::Inline,
        }
    }

    fn last_rollout_item(path: &std::path::Path) -> Value {
        let last_line = std::fs::read_to_string(path)
            .expect("read rollout")
            .lines()
            .last()
            .expect("last line")
            .to_string();
        serde_json::from_str(&last_line).expect("json line")
    }
}
