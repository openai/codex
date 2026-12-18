//! Retain patch order and attach final counts without keeping diff bodies.

use std::collections::HashMap;

use crate::PatchApplyStatus;
use crate::PatchChangeKind;
use crate::ThreadItem;
use crate::ThreadItemPayload;
use crate::ThreadTurnMetadataFileEdit;
use crate::ThreadTurnMetadataRecord;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_string::serialized_json_bytes;

pub struct FilePatch {
    pub ordinal: i64,
    pub item_id: String,
    pub record: ThreadTurnMetadataRecord,
    pub budget: usize,
}

impl FilePatch {
    pub fn new(item: ThreadItem, ordinal: i64, cwd: Option<LegacyAppPathString>) -> Option<Self> {
        let payload = serialized_json_bytes(&item.payload).ok()?;
        let ThreadItemPayload::FileChange {
            id: item_id,
            changes,
            status: PatchApplyStatus::Completed,
        } = item.payload
        else {
            return None;
        };
        if item_id.is_empty() || changes.is_empty() {
            return None;
        }
        let mut files = Vec::with_capacity(changes.len());
        for change in changes {
            let renamed_to = match &change.kind {
                PatchChangeKind::Update {
                    move_path: Some(to),
                    ..
                } => Some(LegacyAppPathString::from_path(to)),
                _ => None,
            };
            files.push(ThreadTurnMetadataFileEdit {
                path: LegacyAppPathString::from_string(change.path),
                renamed_to,
                added: None,
                removed: None,
            });
        }
        // The turn ID cancels. The item payload replaces one opening brace
        // (its fields precede the timestamps); the record replaces one byte.
        let item_envelope = serde_json::json!({
            "item": {"startedAtMs": item.started_at_ms, "completedAtMs": item.completed_at_ms},
            "startedAtMs": item.started_at_ms, "completedAtMs": item.completed_at_ms,
        });
        let record_envelope = serde_json::json!({
            "sourceItemId": item_id, "firstSeenOrdinal": ordinal, "record": 0,
        });
        let overhead = serialized_json_bytes(&record_envelope)
            .ok()?
            .saturating_sub(serialized_json_bytes(&item_envelope).ok()?);
        Some(Self {
            ordinal,
            item_id,
            record: ThreadTurnMetadataRecord::FileEdits { cwd, files },
            budget: payload.saturating_sub(overhead),
        })
    }

    /// Track the last occurrence through a rename without losing either patch's paths.
    pub fn finish(patches: &mut [Self], edits: Vec<ThreadTurnMetadataFileEdit>) -> Option<()> {
        let mut last = HashMap::new();
        for patch in patches {
            let ThreadTurnMetadataRecord::FileEdits { files, .. } = &mut patch.record else {
                return None;
            };
            for file in files {
                (file.added, file.removed) = (None, None);
                let origin = last
                    .remove(&file.path)
                    .map_or(&file.path, |(path, _, _)| path);
                // Only one rename per net edit can be attributed unambiguously.
                if file.renamed_to.is_some() && origin != &file.path {
                    return None;
                }
                let destination = file.renamed_to.as_ref().unwrap_or(&file.path);
                if last
                    .insert(destination, (origin, &mut file.added, &mut file.removed))
                    .is_some()
                {
                    return None;
                }
            }
        }
        for edit in edits {
            let destination = edit.renamed_to.as_ref().unwrap_or(&edit.path);
            let (origin, added, removed) = last.remove(destination)?;
            if origin != &edit.path {
                return None;
            }
            *added = edit.added;
            *removed = edit.removed;
        }
        last.is_empty().then_some(())
    }
}
