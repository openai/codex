use chrono::DateTime;
use chrono::Utc;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_rollout::RolloutRecorder;
use codex_rollout::find_thread_name_by_id;
use codex_rollout::read_session_meta_line;
use codex_rollout::read_thread_item_from_rollout;
use codex_state::ThreadMetadata;

use super::LocalThreadStore;
use super::helpers::distinct_thread_metadata_title;
use super::helpers::git_info_from_parts;
use super::helpers::has_guardian_default_title;
use super::helpers::permission_profile_from_metadata_value;
use super::helpers::rollout_path_is_archived;
use super::helpers::set_thread_name;
use super::helpers::sqlite_thread_name;
use super::helpers::stored_thread_from_rollout_item;
use super::thread_rollout_resolver;
use crate::LoadThreadHistoryParams;
use crate::ReadThreadParams;
use crate::StoredThread;
use crate::StoredThreadHistory;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::error::reject_paginated_history_mode;

pub(super) async fn read_session_meta(
    store: &LocalThreadStore,
    params: LoadThreadHistoryParams,
) -> ThreadStoreResult<SessionMeta> {
    let (mut path, cached_meta) = resolve_session_meta_source(store, &params).await?;
    if let Some(meta) = cached_meta {
        return Ok(meta);
    }

    let not_found = || ThreadStoreError::ThreadNotFound {
        thread_id: params.thread_id,
    };
    let meta = match read_session_meta_line(&path).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Archive moves precede SQLite updates. Follow the selected immutable rollout.
            path = if let Some(rollout_id) = codex_rollout::rollout_id_from_path(&path) {
                codex_rollout::find_rollout_path_by_rollout_id(
                    store.config.codex_home.as_path(),
                    rollout_id,
                )
                .await
                .map_err(|err| ThreadStoreError::Internal {
                    message: err.to_string(),
                })?
                .ok_or_else(not_found)?
            } else {
                let (path, cached_meta) = resolve_session_meta_source(store, &params).await?;
                if let Some(meta) = cached_meta {
                    return Ok(meta);
                }
                path
            };
            read_required_session_meta_line(&path).await?
        }
        result => result.map_err(|err| ThreadStoreError::Internal {
            message: err.to_string(),
        })?,
    }
    .meta;
    if meta.id != params.thread_id
        || (!params.include_archived
            && rollout_path_is_archived(store.config.codex_home.as_path(), &path))
    {
        return Err(not_found());
    }
    Ok(meta)
}

async fn resolve_session_meta_source(
    store: &LocalThreadStore,
    params: &LoadThreadHistoryParams,
) -> ThreadStoreResult<(std::path::PathBuf, Option<SessionMeta>)> {
    if let Some(resolved) = thread_rollout_resolver::resolve_for_session_meta(store, params).await?
    {
        return Ok((resolved.path, resolved.session_meta));
    }
    let metadata = read_sqlite_metadata(store, params.thread_id).await.ok_or(
        ThreadStoreError::ThreadNotFound {
            thread_id: params.thread_id,
        },
    )?;
    Ok((metadata.rollout_path, None))
}

pub(super) async fn read_thread(
    store: &LocalThreadStore,
    params: ReadThreadParams,
) -> ThreadStoreResult<StoredThread> {
    let ReadThreadParams {
        thread_id,
        include_archived,
        include_history,
    } = params;
    let missing_rollout = || ThreadStoreError::InvalidRequest {
        message: format!("no rollout found for thread id {thread_id}"),
    };
    let sqlite_metadata = read_sqlite_metadata(store, thread_id).await;
    if !include_history
        && let Some((path, meta)) =
            super::live_writer::unpersisted_session_meta(store, thread_id).await
        && sqlite_metadata
            .as_ref()
            .is_none_or(|metadata| metadata.rollout_path == path && metadata.archived_at.is_none())
    {
        // A new writer already owns its metadata. Missing JSONL is intentional, so neither
        // filesystem discovery nor compression-race retries can find anything more authoritative.
        return match sqlite_metadata {
            Some(metadata) => Ok(stored_thread_from_metadata(store, metadata, Some(meta)).await),
            // Preserve the saved-thread contract used by fork/resume. A live but untouched
            // thread has no stored record yet; its absence is known without searching history.
            None => Err(missing_rollout()),
        };
    }

    let mut thread = match sqlite_metadata {
        Some(metadata)
            if (include_archived
                || (metadata.archived_at.is_none()
                    && !rollout_path_is_archived(
                        store.config.codex_home.as_path(),
                        &metadata.rollout_path,
                    )))
                && (!include_history
                    || sqlite_rollout_path_can_load_history_for_thread(
                        &metadata.rollout_path,
                        thread_id,
                    )
                    .await) =>
        {
            let metadata_sandbox_policy = metadata.sandbox_policy.clone();
            let thread = stored_thread_from_sqlite_metadata(store, metadata).await?;
            // Paginated history may contain only a suffix, so its display metadata lives in SQLite.
            // Legacy display metadata remains rollout-derived.
            if thread.history_mode == ThreadHistoryMode::Legacy
                && !include_history
                && let Some(rollout_path) = thread.rollout_path.as_deref()
                && let Ok(mut rollout_thread) =
                    read_thread_from_rollout_path(store, rollout_path).await
                && rollout_thread.thread_id == thread_id
                && (include_archived || rollout_thread.archived_at.is_none())
                && !rollout_thread.preview.is_empty()
            {
                rollout_thread.recency_at = thread.recency_at;
                rollout_thread.section = thread.section;
                rollout_thread.section_position = thread.section_position;
                rollout_thread.section_entered_at = thread.section_entered_at;
                if !thread.cwd.as_os_str().is_empty() {
                    rollout_thread.cwd = thread.cwd;
                }
                rollout_thread.name = thread.name.or(rollout_thread.name);
                rollout_thread.project_id = thread.project_id;
                rollout_thread.daybreak_enabled = thread.daybreak_enabled;
                rollout_thread.model = thread.model;
                rollout_thread.reasoning_effort = thread.reasoning_effort;
                rollout_thread.git_info = thread.git_info;
                rollout_thread.permission_profile = permission_profile_from_metadata_value(
                    &metadata_sandbox_policy,
                    rollout_thread.cwd.as_path(),
                );
                rollout_thread
            } else {
                thread
            }
        }
        metadata => {
            let resolved = if include_archived {
                thread_rollout_resolver::resolve_current_including_archived(store, thread_id)
                    .await?
            } else {
                thread_rollout_resolver::resolve_current(store, thread_id).await?
            }
            .ok_or_else(missing_rollout)?;

            let mut thread = read_thread_from_rollout_path(store, &resolved.path).await?;
            if let Some(metadata) = metadata {
                thread.daybreak_enabled = metadata.daybreak_enabled;
                thread.model = metadata.model;
                thread.reasoning_effort = metadata.reasoning_effort;
            }
            thread
        }
    };
    attach_history_if_requested(&mut thread, include_history).await?;
    Ok(thread)
}

async fn sqlite_rollout_path_can_load_history_for_thread(
    path: &std::path::Path,
    thread_id: codex_protocol::ThreadId,
) -> bool {
    if codex_rollout::existing_rollout_path(path).await.is_none() {
        return false;
    }
    // SQLite metadata can outlive a moved/recreated rollout path. When history is
    // requested, verify the path still resolves to the requested thread before
    // trusting it as the source replay.
    read_session_meta_line(path)
        .await
        .is_ok_and(|metadata| metadata.meta.id == thread_id)
}

pub(super) async fn read_thread_by_rollout_path(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
    include_archived: bool,
    include_history: bool,
) -> ThreadStoreResult<StoredThread> {
    let path = resolve_requested_rollout_path(store, rollout_path).await?;
    let mut thread = read_thread_from_rollout_path(store, &path).await?;
    if !include_archived && thread.archived_at.is_some() {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!("thread {} is archived", thread.thread_id),
        });
    }
    if let Some(mut metadata) = read_sqlite_metadata(store, thread.thread_id).await {
        if thread.history_mode == ThreadHistoryMode::Paginated {
            // Paginated display metadata lives in SQLite because rollout history may be partial.
            metadata.rollout_path = path;
            metadata.archived_at = thread.archived_at;
            thread = stored_thread_from_sqlite_metadata(store, metadata).await?;
        } else {
            thread.recency_at = metadata.recency_at;
            thread.section = metadata.section;
            thread.section_position = metadata.section_position;
            thread.section_entered_at = metadata.section_entered_at;
            thread.project_id = metadata.project_id;
            thread.daybreak_enabled = metadata.daybreak_enabled;
            thread.model = metadata.model;
            thread.reasoning_effort = metadata.reasoning_effort;
            if !metadata.cwd.as_os_str().is_empty()
                && resolve_requested_rollout_path(store, metadata.rollout_path)
                    .await
                    .is_ok_and(|metadata_rollout_path| metadata_rollout_path == path)
            {
                thread.cwd = metadata.cwd;
                thread.permission_profile = permission_profile_from_metadata_value(
                    &metadata.sandbox_policy,
                    thread.cwd.as_path(),
                );
            }
            let (fallback_sha, fallback_branch, fallback_origin_url) = match thread.git_info.take()
            {
                Some(info) => (
                    info.commit_hash.map(|sha| sha.0),
                    info.branch,
                    info.repository_url,
                ),
                None => (None, None, None),
            };
            thread.git_info = git_info_from_parts(
                metadata.git_sha.or(fallback_sha),
                metadata.git_branch.or(fallback_branch),
                metadata.git_origin_url.or(fallback_origin_url),
            );
        }
    }
    attach_history_if_requested(&mut thread, include_history).await?;
    Ok(thread)
}

pub(super) async fn resolve_requested_rollout_path(
    store: &LocalThreadStore,
    rollout_path: std::path::PathBuf,
) -> ThreadStoreResult<std::path::PathBuf> {
    let path = if rollout_path.is_relative() {
        store.config.codex_home.join(rollout_path)
    } else {
        rollout_path
    };
    if let Ok(metadata) = tokio::fs::metadata(&path).await
        && !metadata.is_file()
    {
        let reason = if metadata.is_dir() {
            "path is a directory"
        } else {
            "path is not a file"
        };
        return Err(ThreadStoreError::InvalidRequest {
            message: format!(
                "failed to resolve rollout path `{}`: {reason}",
                path.display()
            ),
        });
    }
    // Compression can replace the physical file after lookup, before canonicalization.
    // Resolve again from the requested path so either representation remains usable.
    const MAX_ROLLOUT_RESOLUTION_RETRIES: usize = 3;
    let mut retries_remaining = MAX_ROLLOUT_RESOLUTION_RETRIES;
    loop {
        if let Some(resolved_path) = codex_rollout::existing_rollout_path(&path).await {
            match std::fs::canonicalize(&resolved_path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound && retries_remaining > 0 => {
                }
                result => {
                    return result.map_err(|err| ThreadStoreError::InvalidRequest {
                        message: format!(
                            "failed to resolve rollout path `{}`: {err}",
                            resolved_path.display()
                        ),
                    });
                }
            }
        } else if retries_remaining == 0 {
            return Err(ThreadStoreError::InvalidRequest {
                message: format!(
                    "failed to resolve rollout path `{}`: file does not exist",
                    path.display()
                ),
            });
        }
        retries_remaining -= 1;
    }
}

async fn attach_history_if_requested(
    thread: &mut StoredThread,
    include_history: bool,
) -> ThreadStoreResult<()> {
    if !include_history {
        return Ok(());
    }
    reject_paginated_history_mode(thread.history_mode)?;
    let thread_id = thread.thread_id;
    let path = thread
        .rollout_path
        .as_deref()
        .ok_or_else(|| ThreadStoreError::Internal {
            message: format!("failed to load thread history for thread {thread_id}"),
        })?;
    let before = super::history_revision::read(path).await;
    let items = load_history_items(path).await?;
    let after = super::history_revision::read(path).await;
    thread.history = Some(StoredThreadHistory {
        revision: before.filter(|revision| Some(revision) == after.as_ref()),
        thread_id,
        items,
    });
    Ok(())
}

async fn read_thread_from_rollout_path(
    store: &LocalThreadStore,
    path: &std::path::Path,
) -> ThreadStoreResult<StoredThread> {
    let archived = rollout_path_is_archived(store.config.codex_home.as_path(), path);
    let Some(item) = read_thread_item_from_rollout(path.to_path_buf()).await else {
        let header = read_required_session_meta_line(path).await?;
        return Ok(stored_thread_from_meta_line(store, header, path, archived));
    };
    let mut thread = stored_thread_from_rollout_item(
        item,
        archived,
        store.config.default_model_provider_id.as_str(),
    )
    .ok_or_else(|| ThreadStoreError::Internal {
        message: format!("failed to read thread id from {}", path.display()),
    })?;
    let meta = read_required_session_meta_line(path).await?.meta;
    thread.creator_user_id = meta.creator_user_id;
    thread.creator_account_id = meta.creator_account_id;
    thread.forked_from_id = meta.forked_from_id;
    thread.parent_thread_id = meta.parent_thread_id;
    thread.history_mode = meta.history_mode;
    if let Some(model_provider) = meta.model_provider.filter(|provider| !provider.is_empty()) {
        thread.model_provider = model_provider;
    }
    if thread.history_mode == ThreadHistoryMode::Legacy
        && let Ok(Some(name)) =
            find_thread_name_by_id(store.config.codex_home.as_path(), &thread.thread_id).await
        && !name.trim().is_empty()
    {
        set_thread_name(&mut thread, name);
    }
    Ok(thread)
}

pub(super) async fn load_history_items(
    path: &std::path::Path,
) -> ThreadStoreResult<Vec<codex_rollout::RolloutItem>> {
    let (items, _, _) = RolloutRecorder::load_rollout_items(path)
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to load thread history {}: {err}", path.display()),
        })?;
    Ok(items)
}

async fn read_sqlite_metadata(
    store: &LocalThreadStore,
    thread_id: codex_protocol::ThreadId,
) -> Option<ThreadMetadata> {
    let runtime = store.state_db().await?;
    runtime.get_thread(thread_id).await.ok().flatten()
}

async fn stored_thread_from_sqlite_metadata(
    store: &LocalThreadStore,
    metadata: ThreadMetadata,
) -> ThreadStoreResult<StoredThread> {
    let session_meta = match read_session_meta_line(&metadata.rollout_path).await {
        Ok(line) => Some(line.meta),
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && codex_rollout::existing_rollout_path(&metadata.rollout_path)
                    .await
                    .is_none() =>
        {
            // Archiving moves the selected rollout before SQLite records its new path.
            // A thread may have older rollouts, so only follow the selected rollout ID.
            if metadata.attached_thread_parent_id.is_some()
                && let Some(id) = codex_rollout::rollout_id_from_path(&metadata.rollout_path)
                && let Some(path) =
                    codex_rollout::find_rollout_path_by_rollout_id(&store.config.codex_home, id)
                        .await
                        .map_err(|err| ThreadStoreError::Internal {
                            message: err.to_string(),
                        })?
            {
                Some(read_required_session_meta_line(&path).await?.meta)
            } else {
                None
            }
        }
        Err(err) => {
            return Err(ThreadStoreError::Internal {
                message: format!(
                    "failed to read session metadata {}: {err}",
                    metadata.rollout_path.display()
                ),
            });
        }
    };
    if let Some(meta) = &session_meta
        && meta.id != metadata.id
    {
        return Err(ThreadStoreError::Internal {
            message: format!(
                "session metadata {} belongs to thread {}, expected {}",
                metadata.rollout_path.display(),
                meta.id,
                metadata.id
            ),
        });
    }
    Ok(stored_thread_from_metadata(store, metadata, session_meta).await)
}

async fn stored_thread_from_metadata(
    store: &LocalThreadStore,
    metadata: ThreadMetadata,
    session_meta: Option<SessionMeta>,
) -> StoredThread {
    let parent_thread_id = session_meta.as_ref().and_then(|meta| meta.parent_thread_id);
    let history_mode = session_meta
        .as_ref()
        .map(|meta| meta.history_mode)
        .unwrap_or(metadata.history_mode);
    let name = thread_name_from_metadata(store, &metadata, history_mode).await;
    let mut thread = stored_thread_from_state_metadata(store, metadata, parent_thread_id);
    if let Some(meta) = session_meta {
        thread.forked_from_id = meta.forked_from_id;
        thread.attached_to_thread_id = meta.forked_from_id.filter(|_| meta.attached_thread);
        thread.thread_source = meta.thread_source;
        thread.creator_user_id = thread.creator_user_id.or(meta.creator_user_id);
        thread.creator_account_id = thread.creator_account_id.or(meta.creator_account_id);
        thread.originator = thread
            .originator
            .or_else(|| (!meta.originator.is_empty()).then_some(meta.originator));
    } else {
        // A deletion retry can outlive its rollout. SQLite records the fork parent for
        // attached threads only. Never substitute it for a surviving rollout's metadata.
        thread.forked_from_id = thread.attached_to_thread_id;
    }
    thread.history_mode = history_mode;
    thread.name = name;
    thread
}

pub(super) fn stored_thread_from_state_metadata(
    store: &LocalThreadStore,
    metadata: ThreadMetadata,
    parent_thread_id: Option<codex_protocol::ThreadId>,
) -> StoredThread {
    let name = match metadata.history_mode {
        ThreadHistoryMode::Paginated => sqlite_thread_name(&metadata),
        ThreadHistoryMode::Legacy => distinct_thread_metadata_title(&metadata),
    };
    let rollout_path = codex_rollout::plain_rollout_path(metadata.rollout_path.as_path());
    let preview = metadata
        .preview
        .or_else(|| metadata.first_user_message.clone())
        .unwrap_or_default();
    let permission_profile =
        permission_profile_from_metadata_value(&metadata.sandbox_policy, metadata.cwd.as_path());
    StoredThread {
        creator_user_id: metadata.creator_user_id,
        creator_account_id: metadata.creator_account_id,
        thread_id: metadata.id,
        extra_config: None,
        rollout_path: Some(rollout_path),
        attached_to_thread_id: metadata.attached_thread_parent_id,
        forked_from_id: None,
        parent_thread_id,
        preview,
        name,
        model_provider: if metadata.model_provider.is_empty() {
            store.config.default_model_provider_id.clone()
        } else {
            metadata.model_provider
        },
        model: metadata.model,
        reasoning_effort: metadata.reasoning_effort,
        created_at: metadata.created_at,
        updated_at: metadata.updated_at,
        recency_at: metadata.recency_at,
        archived_at: metadata.archived_at,
        section: metadata.section,
        section_position: metadata.section_position,
        section_entered_at: metadata.section_entered_at,
        project_id: metadata.project_id,
        daybreak_enabled: metadata.daybreak_enabled,
        cwd: metadata.cwd,
        cli_version: metadata.cli_version,
        originator: metadata.originator,
        source: parse_or_default(&metadata.source, SessionSource::Unknown),
        history_mode: metadata.history_mode,
        thread_source: metadata.thread_source,
        agent_nickname: metadata.agent_nickname,
        agent_role: metadata.agent_role,
        agent_path: metadata.agent_path,
        git_info: git_info_from_parts(
            metadata.git_sha,
            metadata.git_branch,
            metadata.git_origin_url,
        ),
        approval_mode: parse_or_default(&metadata.approval_mode, AskForApproval::OnRequest),
        permission_profile,
        token_usage: None,
        first_user_message: metadata.first_user_message,
        history: None,
    }
}

async fn thread_name_from_metadata(
    store: &LocalThreadStore,
    metadata: &ThreadMetadata,
    history_mode: ThreadHistoryMode,
) -> Option<String> {
    match history_mode {
        ThreadHistoryMode::Paginated => sqlite_thread_name(metadata),
        ThreadHistoryMode::Legacy => {
            let title = distinct_thread_metadata_title(metadata);
            if title.is_some() && !has_guardian_default_title(metadata) {
                title
            } else {
                find_thread_name_by_id(store.config.codex_home.as_path(), &metadata.id)
                    .await
                    .ok()
                    .flatten()
                    .filter(|name| !name.trim().is_empty())
                    .or(title)
            }
        }
    }
}

pub(super) async fn read_required_session_meta_line(
    path: &std::path::Path,
) -> ThreadStoreResult<SessionMetaLine> {
    read_session_meta_line(path)
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to read session metadata {}: {err}", path.display()),
        })
}

fn stored_thread_from_meta_line(
    store: &LocalThreadStore,
    meta_line: SessionMetaLine,
    path: &std::path::Path,
    archived: bool,
) -> StoredThread {
    let SessionMetaLine { meta, git } = meta_line;
    let created_at = DateTime::parse_from_rfc3339(&meta.timestamp)
        .map(|time| time.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    let updated_at = std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .map(DateTime::<Utc>::from)
        .unwrap_or(created_at);
    let rollout_path = codex_rollout::plain_rollout_path(path);
    StoredThread {
        creator_user_id: meta.creator_user_id,
        creator_account_id: meta.creator_account_id,
        thread_id: meta.id,
        extra_config: None,
        rollout_path: Some(rollout_path),
        attached_to_thread_id: meta.forked_from_id.filter(|_| meta.attached_thread),
        forked_from_id: meta.forked_from_id,
        parent_thread_id: meta.parent_thread_id,
        preview: String::new(),
        name: None,
        model_provider: meta
            .model_provider
            .filter(|provider| !provider.is_empty())
            .unwrap_or_else(|| store.config.default_model_provider_id.clone()),
        model: None,
        reasoning_effort: None,
        created_at,
        updated_at,
        recency_at: updated_at,
        archived_at: archived.then_some(updated_at),
        section: None,
        section_position: None,
        section_entered_at: None,
        project_id: None,
        daybreak_enabled: None,
        cwd: meta.cwd,
        cli_version: meta.cli_version,
        originator: (!meta.originator.is_empty()).then_some(meta.originator),
        source: meta.source,
        history_mode: meta.history_mode,
        thread_source: meta.thread_source,
        agent_nickname: meta.agent_nickname,
        agent_role: meta.agent_role,
        agent_path: meta.agent_path,
        git_info: git,
        approval_mode: AskForApproval::OnRequest,
        permission_profile: PermissionProfile::read_only(),
        token_usage: None,
        first_user_message: None,
        history: None,
    }
}

fn parse_or_default<T>(value: &str, default: T) -> T
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_str(value)
        .or_else(|_| serde_json::from_value(serde_json::Value::String(value.to_string())))
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use chrono::Utc;
    use codex_protocol::ThreadId;
    use codex_protocol::items::TurnItem;
    use codex_protocol::items::UserMessageItem;
    use codex_protocol::openai_models::ReasoningEffort;
    use codex_protocol::protocol::EventMsg;
    use codex_protocol::protocol::ItemCompletedEvent;
    use codex_protocol::protocol::SandboxPolicy;
    use codex_protocol::protocol::SessionSource;
    use codex_protocol::protocol::ThreadHistoryMode;
    use codex_protocol::user_input::UserInput;
    use codex_rollout::RolloutItem;
    use codex_state::ThreadMetadataBuilder;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use uuid::Uuid;

    use super::*;
    use crate::ThreadStore;
    use crate::local::LocalThreadStore;
    use crate::local::test_support::test_config;
    use crate::local::test_support::write_archived_session_file;
    use crate::local::test_support::write_session_file;
    use crate::local::test_support::write_session_file_with_fork;
    use crate::local::test_support::write_session_file_with_history_mode;

    #[tokio::test]
    async fn read_thread_returns_active_rollout_summary() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(205);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let active_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: true,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(active_path));
        assert_eq!(thread.archived_at, None);
        assert_eq!(thread.preview, "Hello from user");
        assert_eq!(
            thread.history.expect("history should load").thread_id,
            thread_id
        );
    }

    #[tokio::test]
    async fn read_thread_returns_rollout_path_summary() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(211);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let active_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        let relative_path = active_path
            .strip_prefix(home.path())
            .expect("path should be under codex home")
            .to_path_buf();

        let thread = store
            .read_thread_by_rollout_path(
                relative_path,
                /*include_archived*/ false,
                /*include_history*/ false,
            )
            .await
            .expect("read thread by rollout path");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(
            thread.rollout_path,
            Some(std::fs::canonicalize(active_path).expect("canonical path"))
        );
        assert_eq!(thread.preview, "Hello from user");
    }

    #[tokio::test]
    async fn read_thread_by_rollout_path_preserves_legacy_name_and_sqlite_git_info() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(223);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let active_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder = ThreadMetadataBuilder::new(
            thread_id,
            active_path.clone(),
            Utc::now(),
            SessionSource::Cli,
        )
        .with_model_provider(Some(config.default_model_provider_id.clone()))
        .with_git_branch(Some("sqlite-branch".to_string()));
        let recency_at = chrono::DateTime::parse_from_rfc3339("2026-01-03T12:00:00Z")
            .expect("timestamp should parse")
            .with_timezone(&Utc);
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.recency_at = recency_at;
        metadata.title = "Stale SQLite name".to_string();
        metadata.section = Some(codex_state::ThreadSection {
            id: codex_state::PINNED_THREAD_SECTION_ID.to_string(),
            name: codex_state::PINNED_THREAD_SECTION_NAME.to_string(),
            appearance: None,
        });
        metadata.section_position = Some(2_000_000);
        metadata.section_entered_at = Some(recency_at);
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");
        codex_rollout::append_thread_name(home.path(), thread_id, "Latest index name")
            .await
            .expect("append thread name");

        let thread = store
            .read_thread_by_rollout_path(
                active_path,
                /*include_archived*/ false,
                /*include_history*/ false,
            )
            .await
            .expect("read thread by rollout path");

        let git_info = thread.git_info.expect("git info should be present");
        assert_eq!(thread.name.as_deref(), Some("Latest index name"));
        assert_eq!(thread.recency_at, recency_at);
        assert_eq!(
            thread.section.as_ref().map(|section| section.id.as_str()),
            Some(codex_state::PINNED_THREAD_SECTION_ID)
        );
        assert_eq!(thread.section_position, Some(2_000_000));
        assert_eq!(thread.section_entered_at, Some(recency_at));
        assert_eq!(git_info.branch.as_deref(), Some("sqlite-branch"));
        assert_eq!(
            git_info.commit_hash.as_ref().map(|sha| sha.0.as_str()),
            Some("abcdef")
        );
        assert_eq!(
            git_info.repository_url.as_deref(),
            Some("https://example.com/repo.git")
        );
    }

    #[tokio::test]
    async fn read_thread_returns_archived_rollout_when_requested() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(207);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let archived_path = write_archived_session_file(home.path(), "2025-01-03T12-00-00", uuid)
            .expect("archived session file");

        let active_only_err = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect_err("active-only read should fail for archived rollout");
        let ThreadStoreError::InvalidRequest { message } = active_only_err else {
            panic!("expected invalid request error");
        };
        assert_eq!(
            message,
            format!("no rollout found for thread id {thread_id}")
        );

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            .expect("read archived thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(archived_path));
        assert!(thread.archived_at.is_some());
        assert_eq!(thread.preview, "Archived user message");
        assert!(thread.history.is_none());
    }

    #[tokio::test]
    async fn read_thread_prefers_active_rollout_over_archived() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(208);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let active_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        write_archived_session_file(home.path(), "2025-01-03T12-00-00", uuid)
            .expect("archived session file");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.rollout_path, Some(active_path));
        assert_eq!(thread.archived_at, None);
        assert_eq!(thread.preview, "Hello from user");
    }

    #[tokio::test]
    async fn read_thread_returns_forked_from_id() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(209);
        let parent_uuid = Uuid::from_u128(210);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let parent_thread_id =
            ThreadId::from_string(&parent_uuid.to_string()).expect("valid parent thread id");
        write_session_file_with_fork(
            home.path(),
            home.path().join("sessions/2025/01/03"),
            "2025-01-03T12-00-00",
            uuid,
            "Forked user message",
            Some("test-provider"),
            Some(parent_uuid),
            /*attached_thread*/ false,
            ThreadHistoryMode::Legacy,
        )
        .expect("forked session file");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.forked_from_id, Some(parent_thread_id));
    }

    #[tokio::test]
    async fn read_thread_applies_sqlite_thread_name() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(212);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder =
            ThreadMetadataBuilder::new(thread_id, rollout_path, Utc::now(), SessionSource::Cli)
                .with_model_provider(Some(config.default_model_provider_id.clone()))
                .with_cwd(home.path().to_path_buf())
                .with_cli_version("test_version".to_string());
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.title = "Saved title".to_string();
        metadata.first_user_message = Some("Hello from user".to_string());
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.name, Some("Saved title".to_string()));
    }

    #[tokio::test]
    async fn read_paginated_thread_prefers_sqlite_display_metadata() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(228);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path = write_session_file_with_history_mode(
            home.path(),
            "2025-01-03T12-00-00",
            uuid,
            ThreadHistoryMode::Paginated,
        )
        .expect("session file");
        codex_rollout::append_rollout_item_to_path(
            &rollout_path,
            &RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
                content_token_count: None,
                thread_id,
                turn_id: "turn-1".to_string(),
                item: TurnItem::UserMessage(UserMessageItem::new(&[UserInput::Text {
                    text: "Rollout user message".to_string(),
                    text_elements: Vec::new(),
                }])),
                started_at_ms: Some(0),
                completed_at_ms: 0,
            })),
        )
        .await
        .expect("append rollout user message");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder = ThreadMetadataBuilder::new(
            thread_id,
            rollout_path.clone(),
            Utc::now(),
            SessionSource::Cli,
        )
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_model_provider(Some("Canonical SQLite provider".to_string()))
        .with_cwd(home.path().to_path_buf());
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.name = Some("Canonical SQLite name".to_string());
        metadata.preview = Some("Canonical SQLite preview".to_string());
        metadata.first_user_message = Some("Canonical SQLite first user message".to_string());
        metadata.title = "Canonical SQLite derived title".to_string();
        metadata.model = Some("Canonical SQLite model".to_string());
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");
        codex_rollout::append_thread_name(home.path(), thread_id, "Stale index name")
            .await
            .expect("append legacy thread name");

        let thread_by_id = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread");
        let thread_by_path = store
            .read_thread_by_rollout_path(
                rollout_path,
                /*include_archived*/ false,
                /*include_history*/ false,
            )
            .await
            .expect("read thread by rollout path");

        for thread in [thread_by_id, thread_by_path] {
            assert_eq!(
                (
                    thread.name.as_deref(),
                    thread.preview.as_str(),
                    thread.first_user_message.as_deref(),
                    thread.model_provider.as_str(),
                    thread.model.as_deref(),
                    thread.originator.as_deref(),
                ),
                (
                    Some("Canonical SQLite name"),
                    "Canonical SQLite preview",
                    Some("Canonical SQLite first user message"),
                    "Canonical SQLite provider",
                    Some("Canonical SQLite model"),
                    Some("test_originator"),
                )
            );
        }
    }

    #[tokio::test]
    async fn read_thread_returns_permission_profile_from_sqlite_metadata() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(225);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder =
            ThreadMetadataBuilder::new(thread_id, rollout_path, Utc::now(), SessionSource::Cli)
                .with_model_provider(Some(config.default_model_provider_id.clone()))
                .with_cwd(home.path().to_path_buf());
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        for (value, expected) in [
            (
                metadata.sandbox_policy.clone(),
                PermissionProfile::read_only(),
            ),
            (
                serde_json::to_string(&PermissionProfile::Disabled).expect("serialize profile"),
                PermissionProfile::Disabled,
            ),
        ] {
            metadata.sandbox_policy = value;
            runtime
                .upsert_thread(&metadata)
                .await
                .expect("state db upsert should succeed");

            let thread = store
                .read_thread(ReadThreadParams {
                    thread_id,
                    include_archived: false,
                    include_history: false,
                })
                .await
                .expect("read thread");

            assert_eq!(thread.preview, "Hello from user");
            assert_eq!(thread.permission_profile, expected);
        }
    }

    #[tokio::test]
    async fn read_thread_accepts_legacy_sandbox_policy_metadata() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(226);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder =
            ThreadMetadataBuilder::new(thread_id, rollout_path, Utc::now(), SessionSource::Cli)
                .with_model_provider(Some(config.default_model_provider_id.clone()))
                .with_cwd(home.path().to_path_buf());
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        for value in [
            "danger-full-access".to_string(),
            serde_json::to_string(&SandboxPolicy::DangerFullAccess)
                .expect("serialize legacy policy"),
        ] {
            metadata.sandbox_policy = value;
            runtime
                .upsert_thread(&metadata)
                .await
                .expect("state db upsert should succeed");

            let thread = store
                .read_thread(ReadThreadParams {
                    thread_id,
                    include_archived: false,
                    include_history: true,
                })
                .await
                .expect("read thread");

            assert_eq!(thread.permission_profile, PermissionProfile::Disabled);
        }
    }

    #[tokio::test]
    async fn read_thread_preserves_sqlite_cwd_when_rollout_metadata_is_stale() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let uuid = Uuid::from_u128(224);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let day_dir = home.path().join("sessions/2025/01/03");
        std::fs::create_dir_all(&day_dir).expect("sessions dir");
        let rollout_path = day_dir.join(format!("rollout-2025-01-03T12-00-00-{uuid}.jsonl"));
        let mut file = std::fs::File::create(&rollout_path).expect("session file");
        let rollout_cwd = PathBuf::from("/");
        let meta = serde_json::json!({
            "timestamp": "2025-01-03T12:00:00Z",
            "type": "session_meta",
            "payload": {
                "session_id": uuid,
                "id": uuid,
                "timestamp": "2025-01-03T12:00:00Z",
                "cwd": rollout_cwd,
                "originator": "test_originator",
                "cli_version": "test_version",
                "source": "cli",
                "model_provider": "rollout-provider"
            },
        });
        writeln!(file, "{meta}").expect("write session meta");
        let user_event = serde_json::json!({
            "timestamp": "2025-01-03T12:00:00Z",
            "type": "event_msg",
            "payload": {
                "type": "user_message",
                "message": "Hello from rollout",
                "kind": "plain",
            },
        });
        writeln!(file, "{user_event}").expect("write user event");

        let builder = ThreadMetadataBuilder::new(
            thread_id,
            rollout_path.clone(),
            Utc::now(),
            SessionSource::Cli,
        )
        .with_model_provider(Some(config.default_model_provider_id.clone()));
        let sqlite_cwd = home.path().join("sqlite-workspace");
        let builder = builder.with_cwd(sqlite_cwd.clone());
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.title = "Saved title".to_string();
        metadata.first_user_message = Some("Hello from sqlite".to_string());
        metadata.sandbox_policy = "workspace-write".to_string();
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(rollout_path.clone()));
        assert_eq!(thread.preview, "Hello from rollout");
        assert_eq!(thread.name, Some("Saved title".to_string()));
        assert_eq!(thread.model_provider, "rollout-provider");
        assert_eq!(thread.cwd, sqlite_cwd);
        let legacy_policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: Vec::new(),
            network_access: false,
            exclude_tmpdir_env_var: false,
            exclude_slash_tmp: false,
        };
        assert_eq!(
            thread.permission_profile,
            PermissionProfile::from_legacy_sandbox_policy_for_cwd(
                &legacy_policy,
                sqlite_cwd.as_path()
            )
        );

        let thread_by_rollout_path = store
            .read_thread_by_rollout_path(
                rollout_path.clone(),
                /*include_archived*/ false,
                /*include_history*/ false,
            )
            .await
            .expect("read thread by rollout path");

        assert_eq!(thread_by_rollout_path.cwd, sqlite_cwd);
        assert_eq!(
            thread_by_rollout_path.permission_profile,
            thread.permission_profile
        );

        metadata.cwd = PathBuf::new();
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("update state db with empty cwd");

        for thread in [
            store
                .read_thread(ReadThreadParams {
                    thread_id,
                    include_archived: false,
                    include_history: false,
                })
                .await
                .expect("read thread with empty sqlite cwd"),
            store
                .read_thread_by_rollout_path(
                    rollout_path.clone(),
                    /*include_archived*/ false,
                    /*include_history*/ false,
                )
                .await
                .expect("read rollout path with empty sqlite cwd"),
        ] {
            assert_eq!(thread.cwd, rollout_cwd);
        }

        metadata.cwd = sqlite_cwd;
        metadata.rollout_path =
            write_session_file(home.path(), "2025-01-04T12-00-00", uuid).expect("newer rollout");
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("update state db with newer rollout");

        let thread_from_requested_rollout = store
            .read_thread_by_rollout_path(
                rollout_path,
                /*include_archived*/ false,
                /*include_history*/ false,
            )
            .await
            .expect("read explicitly requested rollout");

        assert_eq!(thread_from_requested_rollout.cwd, rollout_cwd);
    }

    #[tokio::test]
    async fn read_thread_uses_legacy_thread_name_when_sqlite_title_is_missing() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(213);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        codex_rollout::append_thread_name(home.path(), thread_id, "Legacy title")
            .await
            .expect("append legacy thread name");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.name, Some("Legacy title".to_string()));
    }

    #[tokio::test]
    async fn read_thread_uses_sqlite_metadata_for_rollout_without_user_preview() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(217);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let day_dir = home.path().join("sessions/2025/01/03");
        std::fs::create_dir_all(&day_dir).expect("sessions dir");
        let rollout_path = day_dir.join(format!("rollout-2025-01-03T12-00-00-{uuid}.jsonl"));
        let mut file = std::fs::File::create(&rollout_path).expect("session file");
        let mut meta = serde_json::json!({
            "timestamp": "2025-01-03T12-00-00",
            "type": "session_meta",
            "payload": {
                "session_id": uuid,
                "id": uuid,
                "timestamp": "2025-01-03T12-00-00",
                "cwd": home.path(),
                "originator": "test_originator",
                "cli_version": "test_version",
                "source": "cli",
                "model_provider": "rollout-provider"
            },
        });
        writeln!(file, "{meta}").expect("write session meta");

        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder = ThreadMetadataBuilder::new(
            thread_id,
            rollout_path.clone(),
            Utc::now(),
            SessionSource::Cli,
        )
        .with_model_provider(Some("sqlite-provider".to_string()))
        .with_cwd(home.path().join("workspace"))
        .with_cli_version("sqlite-cli".to_string());
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.title = "Command-only thread".to_string();
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: true,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(rollout_path));
        assert_eq!(thread.preview, "");
        assert_eq!(thread.name.as_deref(), Some("Command-only thread"));
        assert_eq!(thread.model_provider, "sqlite-provider");
        assert_eq!(thread.cwd, home.path().join("workspace"));
        assert_eq!(thread.cli_version, "sqlite-cli");
        assert_eq!(thread.originator.as_deref(), Some("test_originator"));
        let history = thread.history.expect("history should load");
        assert_eq!(history.thread_id, thread_id);
        assert_eq!(history.items.len(), 1);

        for (sqlite_originator, rollout_originator, expected_originator) in [
            (
                Some("saved_client"),
                "test_originator",
                Some("saved_client"),
            ),
            (None, "", None),
        ] {
            meta["payload"]["originator"] = serde_json::json!(rollout_originator);
            std::fs::write(&metadata.rollout_path, format!("{meta}\n"))
                .expect("write session meta");
            metadata.originator = sqlite_originator.map(str::to_owned);
            let thread = stored_thread_from_sqlite_metadata(&store, metadata.clone())
                .await
                .expect("read SQLite and session metadata");
            assert_eq!(thread.originator.as_deref(), expected_originator);
        }
    }

    #[tokio::test]
    async fn read_thread_falls_back_to_rollout_search_when_sqlite_path_is_stale() {
        let home = TempDir::new().expect("temp dir");
        let external = TempDir::new().expect("external temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(220);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        let stale_path = external.path().join("missing-rollout.jsonl");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder = ThreadMetadataBuilder::new(
            thread_id,
            stale_path.clone(),
            Utc::now(),
            SessionSource::Cli,
        )
        .with_model_provider(Some("stale-sqlite-provider".to_string()));
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.first_user_message = Some("stale sqlite preview".to_string());
        metadata.model = Some("persisted-model".to_string());
        metadata.reasoning_effort = Some(ReasoningEffort::High);
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: true,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(rollout_path));
        assert_eq!(thread.preview, "Hello from user");
        assert_eq!(thread.model_provider, config.default_model_provider_id);
        assert_eq!(
            (thread.model.as_deref(), thread.reasoning_effort),
            (Some("persisted-model"), Some(ReasoningEffort::High))
        );
        let history = thread.history.expect("history should load");
        assert_eq!(history.thread_id, thread_id);
        assert_eq!(history.items.len(), 2);
    }

    #[tokio::test]
    async fn read_thread_falls_back_when_sqlite_path_points_to_another_thread() {
        let home = TempDir::new().expect("temp dir");
        let external = TempDir::new().expect("external temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(221);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path =
            write_session_file(home.path(), "2025-01-03T12-00-00", uuid).expect("session file");
        let other_uuid = Uuid::from_u128(222);
        let stale_path = write_session_file(external.path(), "2025-01-04T12-00-00", other_uuid)
            .expect("other session file");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder =
            ThreadMetadataBuilder::new(thread_id, stale_path, Utc::now(), SessionSource::Cli)
                .with_model_provider(Some("wrong-sqlite-provider".to_string()));
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.first_user_message = Some("wrong sqlite preview".to_string());
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: true,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(rollout_path));
        assert_eq!(thread.preview, "Hello from user");
        assert_eq!(thread.model_provider, config.default_model_provider_id);
        let history = thread.history.expect("history should load");
        assert_eq!(history.thread_id, thread_id);
        assert_eq!(history.items.len(), 2);
    }

    #[tokio::test]
    async fn read_thread_uses_session_meta_for_rollout_without_user_preview_or_sqlite_metadata() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(218);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let day_dir = home.path().join("sessions/2025/01/03");
        std::fs::create_dir_all(&day_dir).expect("sessions dir");
        let rollout_path = day_dir.join(format!("rollout-2025-01-03T12-00-00-{uuid}.jsonl"));
        let mut file = std::fs::File::create(&rollout_path).expect("session file");
        let meta = serde_json::json!({
            "timestamp": "2025-01-03T12:00:00Z",
            "type": "session_meta",
            "payload": {
                "session_id": uuid,
                "id": uuid,
                "timestamp": "2025-01-03T12:00:00Z",
                "cwd": home.path(),
                "originator": "test_originator",
                "cli_version": "test_version",
                "source": "cli",
                "model_provider": "rollout-provider"
            },
        });
        writeln!(file, "{meta}").expect("write session meta");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: true,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(rollout_path));
        assert_eq!(thread.preview, "");
        assert_eq!(thread.name, None);
        assert_eq!(thread.model_provider, "rollout-provider");
        assert_eq!(
            thread.created_at,
            DateTime::parse_from_rfc3339("2025-01-03T12:00:00Z")
                .expect("test rollout timestamp")
                .with_timezone(&Utc)
        );
        assert!(thread.updated_at >= thread.created_at);
        assert_eq!(thread.archived_at, None);
        assert_eq!(thread.cwd, home.path());
        assert_eq!(thread.cli_version, "test_version");
        assert_eq!(thread.source, SessionSource::Cli);
        let history = thread.history.expect("history should load");
        assert_eq!(history.thread_id, thread_id);
        assert_eq!(history.items.len(), 1);
    }

    #[tokio::test]
    async fn read_thread_falls_back_to_sqlite_summary() {
        let home = TempDir::new().expect("temp dir");
        let external = TempDir::new().expect("external temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(214);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path = external
            .path()
            .join(format!("rollout-2025-01-03T12-00-00-{uuid}.jsonl"));
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder = ThreadMetadataBuilder::new(
            thread_id,
            rollout_path.clone(),
            Utc::now(),
            SessionSource::Exec,
        )
        .with_model_provider(Some("sqlite-provider".to_string()))
        .with_cwd(external.path().join("workspace"))
        .with_cli_version("sqlite-cli".to_string());
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.preview = Some("optimize the benchmark".to_string());
        metadata.first_user_message = Some("next normal prompt".to_string());
        metadata.title = "next normal prompt".to_string();
        metadata.model = Some("sqlite-model".to_string());
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect("read thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(rollout_path));
        assert_eq!(thread.preview, "optimize the benchmark");
        assert_eq!(
            thread.first_user_message.as_deref(),
            Some("next normal prompt")
        );
        assert_eq!(thread.name, None);
        assert_eq!(thread.model_provider, "sqlite-provider");
        assert_eq!(thread.model.as_deref(), Some("sqlite-model"));
        assert_eq!(thread.cwd, external.path().join("workspace"));
        assert_eq!(thread.cli_version, "sqlite-cli");
        assert_eq!(thread.source, SessionSource::Exec);
        assert_eq!(thread.archived_at, None);
        assert!(thread.history.is_none());
    }

    #[tokio::test]
    async fn read_thread_sqlite_fallback_respects_include_archived() {
        let home = TempDir::new().expect("temp dir");
        let external = TempDir::new().expect("external temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(216);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let rollout_path = external
            .path()
            .join(format!("rollout-2025-01-03T12-00-00-{uuid}.jsonl"));
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let builder =
            ThreadMetadataBuilder::new(thread_id, rollout_path, Utc::now(), SessionSource::Cli);
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder = builder.with_archived_at(Some(Utc::now()));
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.first_user_message = Some("Archived SQLite preview".to_string());
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");

        let active_only_err = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect_err("active-only read should fail for archived metadata");
        let ThreadStoreError::InvalidRequest { message } = active_only_err else {
            panic!("expected invalid request error");
        };
        assert_eq!(
            message,
            format!("no rollout found for thread id {thread_id}")
        );

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: false,
            })
            .await
            .expect("read archived thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.preview, "Archived SQLite preview");
        assert!(thread.archived_at.is_some());
    }

    #[tokio::test]
    async fn read_thread_sqlite_fallback_loads_archived_history() {
        let home = TempDir::new().expect("temp dir");
        let config = test_config(home.path());
        let uuid = Uuid::from_u128(219);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");
        let archived_path = write_archived_session_file(home.path(), "2025-01-03T12-00-00", uuid)
            .expect("archived session file");
        let runtime = codex_state::StateRuntime::init(
            config.sqlite.clone(),
            config.default_model_provider_id.clone(),
        )
        .await
        .expect("state db should initialize");
        let store = LocalThreadStore::new(config.clone(), Some(runtime.clone()));
        let builder = ThreadMetadataBuilder::new(
            thread_id,
            archived_path.clone(),
            Utc::now(),
            SessionSource::Cli,
        )
        .with_archived_at(Some(Utc::now()));
        let mut metadata = builder.build(config.default_model_provider_id.as_str());
        metadata.first_user_message = Some("Archived SQLite preview".to_string());
        runtime
            .upsert_thread(&metadata)
            .await
            .expect("state db upsert should succeed");

        let thread = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: true,
                include_history: true,
            })
            .await
            .expect("read archived thread");

        assert_eq!(thread.thread_id, thread_id);
        assert_eq!(thread.rollout_path, Some(archived_path));
        assert_eq!(thread.preview, "Archived SQLite preview");
        assert!(thread.archived_at.is_some());
        let history = thread.history.expect("history should load");
        assert_eq!(history.thread_id, thread_id);
        assert_eq!(history.items.len(), 2);
    }

    #[tokio::test]
    async fn read_thread_fails_without_rollout() {
        let home = TempDir::new().expect("temp dir");
        let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
        let uuid = Uuid::from_u128(206);
        let thread_id = ThreadId::from_string(&uuid.to_string()).expect("valid thread id");

        let err = store
            .read_thread(ReadThreadParams {
                thread_id,
                include_archived: false,
                include_history: false,
            })
            .await
            .expect_err("read should fail without rollout");

        let ThreadStoreError::InvalidRequest { message } = err else {
            panic!("expected invalid request error");
        };
        assert_eq!(
            message,
            format!("no rollout found for thread id {thread_id}")
        );
    }
}
