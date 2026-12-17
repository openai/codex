use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_feedback::FeedbackAttachment;
use codex_feedback::FeedbackAttachmentPath;
use codex_feedback::MAX_ATTACHMENT_BYTES;
use codex_feedback::MAX_ATTACHMENTS_BYTES;
use codex_protocol::protocol::SessionMetaLine;
use codex_rollout::find_rollout_path_by_rollout_id;
use codex_rollout::rollout_id_from_path;

const MAX_HISTORY_ROLLOUTS: usize = 64;
const HISTORY_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounds the decoded bytes inspected for a feedback rollout header, including skipped records.
async fn read_feedback_session_meta(path: &Path) -> std::io::Result<SessionMetaLine> {
    let lines = codex_rollout::open_bounded_rollout_line_reader(
        path,
        codex_feedback::MAX_DECODED_UPLOAD_BYTES,
    )
    .await?;
    codex_rollout::read_session_meta_from_lines(path, lines).await
}

#[derive(Default)]
pub(super) struct FeedbackHistory {
    pub(super) prefixes: Vec<(PathBuf, usize)>,
    pub(super) omitted_external_parent: bool,
}

/// Classify explicit files and discover each inherited prefix under one deadline.
/// Uninspected files stay in the caller's ordinary attachment list on timeout.
pub(super) async fn history_base_prefixes(
    codex_home: &Path,
    rollouts: &mut Vec<FeedbackAttachmentPath>,
    explicit: &mut Vec<FeedbackAttachmentPath>,
    include_ancestors: bool,
) -> FeedbackHistory {
    let mut history = FeedbackHistory::default();
    let mut recognized = HashSet::new();
    let discovery = async {
        let Ok(home) = tokio::fs::canonicalize(codex_home).await else {
            return;
        };
        let mut pending = rollouts
            .iter()
            .map(|file| (file.path.clone(), false))
            .chain(explicit.iter().map(|file| (file.path.clone(), true)))
            .collect::<Vec<_>>();
        let mut positions = HashMap::new();
        let mut next = 0;
        while next < pending.len() {
            let (path, is_explicit) = &pending[next];
            next += 1;
            if !include_ancestors && !is_explicit {
                continue;
            }
            if !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
            {
                continue;
            }
            let Ok((_, source_home)) = codex_rollout::rollout_image_home(&home, path).await else {
                continue;
            };
            let canonical = rollout_id_from_path(path).is_some();
            if *is_explicit && canonical {
                recognized.insert(path.clone());
                if !include_ancestors {
                    continue;
                }
            }
            let Ok(header) = read_feedback_session_meta(path).await else {
                continue;
            };
            if *is_explicit && !canonical {
                recognized.insert(path.clone());
            }
            let Some(base) = header.meta.history_base.filter(|_| include_ancestors) else {
                continue;
            };
            if source_home != home {
                history.omitted_external_parent = true;
                continue;
            }
            let Ok(end) = usize::try_from(base.end_byte_offset) else {
                continue;
            };
            if end > MAX_ATTACHMENT_BYTES {
                continue;
            }
            if let Some(&index) = positions.get(&base.thread_id) {
                let (_, previous): &mut (PathBuf, usize) = &mut history.prefixes[index];
                *previous = (*previous).max(end);
                continue;
            }
            if positions.len() == MAX_HISTORY_ROLLOUTS {
                continue;
            }
            let Ok(Some(parent)) = find_rollout_path_by_rollout_id(&home, base.thread_id).await
            else {
                continue;
            };
            // A history reference cannot grant access to a different home's files.
            if !codex_rollout::rollout_image_home(&home, &parent)
                .await
                .is_ok_and(|(_, parent_home)| parent_home == home)
            {
                history.omitted_external_parent = true;
                continue;
            }
            positions.insert(base.thread_id, history.prefixes.len());
            history.prefixes.push((parent.clone(), end));
            pending.push((parent, false));
        }
    };
    if tokio::time::timeout(HISTORY_LOOKUP_TIMEOUT, discovery)
        .await
        .is_err()
    {
        tracing::warn!("feedback history lookup timed out");
    }
    rollouts.extend(explicit.extract_if(.., |file| recognized.contains(&file.path)));
    history
}

/// Reads optional ancestor prefixes within the bytes left after selecting full rollouts.
pub(super) async fn read_history_base_attachments(
    ancestors: Vec<(PathBuf, usize)>,
    remaining_snapshot_bytes: usize,
) -> Vec<(PathBuf, FeedbackAttachment)> {
    if ancestors.is_empty() {
        return Vec::new();
    }
    // Freeze exactly the inherited bytes before upload. Unreadable or oversized
    // ancestors are best effort and cannot turn an accepted report into an error.
    tokio::task::spawn_blocking(move || {
        let mut remaining = MAX_ATTACHMENTS_BYTES.min(remaining_snapshot_bytes);
        let mut result = Vec::new();
        for (path, end_byte_offset) in ancestors {
            if end_byte_offset > remaining {
                continue;
            }
            let plain_path = codex_rollout::plain_rollout_path(&path);
            let Some(filename) = plain_path.file_name() else {
                continue;
            };
            match codex_rollout::read_rollout_prefix(&path, end_byte_offset) {
                Ok(Some(buffer)) if buffer.len() == end_byte_offset => {
                    remaining -= buffer.len();
                    result.push((
                        path,
                        FeedbackAttachment {
                            buffer,
                            filename: filename.to_string_lossy().into_owned(),
                            content_type: Some(codex_feedback::ROLLOUT_CONTENT_TYPE.to_string()),
                        },
                    ));
                }
                Ok(_) => tracing::error!(
                    "couldn't attach history: incomplete feedback history prefix at {}",
                    path.display()
                ),
                Err(err) => tracing::error!(
                    ?err,
                    "couldn't read feedback history prefix at {}",
                    path.display()
                ),
            }
        }
        result
    })
    .await
    .unwrap_or_default()
}

#[cfg(test)]
#[path = "feedback_rollout_history_tests.rs"]
mod tests;
