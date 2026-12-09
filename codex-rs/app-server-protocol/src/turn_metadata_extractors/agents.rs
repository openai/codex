//! Emits child activity and ordered participants from one parent call.

use super::Records;
use crate::CollabAgentTool;
use crate::ThreadItemPayload;
use crate::ThreadTurnAgentActivity as Activity;
use crate::ThreadTurnMetadataAgent;
use crate::ThreadTurnMetadataRecord;

pub(super) fn collect(item: ThreadItemPayload, records: &mut Records) -> Option<()> {
    let mut push = |activity| {
        records.push(ThreadTurnMetadataRecord::Agent(ThreadTurnMetadataAgent {
            activity,
        }));
    };
    match item {
        ThreadItemPayload::SubAgentActivity {
            kind,
            agent_thread_id,
            agent_path,
            model,
            ..
        } => push(Activity::Lifecycle {
            kind,
            agent_thread_id,
            agent_path,
            model,
        }),
        ThreadItemPayload::CollabAgentToolCall {
            tool,
            status,
            sender_thread_id,
            receiver_thread_ids,
            mut agents_states,
            model,
            prompt,
            ..
        } => {
            let assignment = prompt
                .as_deref()
                .filter(|p| !receiver_thread_ids.is_empty() && !p.trim().is_empty());
            let assignment_preview = assignment.and_then(preview);
            push(Activity::Collaboration {
                model: model.filter(|_| tool == CollabAgentTool::SpawnAgent),
                tool,
                status,
                sender_thread_id,
                assignment_preview_deferred: assignment.is_some() && assignment_preview.is_none(),
                assignment_preview,
            });
            for (index, thread_id) in receiver_thread_ids.into_iter().enumerate() {
                let status = agents_states.remove(&thread_id).map(|state| state.status);
                push(Activity::Participant {
                    thread_id,
                    receiver_index: Some(index.try_into().ok()?),
                    status,
                });
            }
            // Calls can report additional agent states. Keep their order stable across replay.
            let mut additional = agents_states.into_iter().collect::<Vec<_>>();
            additional.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            for (thread_id, state) in additional {
                push(Activity::Participant {
                    thread_id,
                    receiver_index: None,
                    status: Some(state.status),
                });
            }
        }
        _ => return None,
    }
    Some(())
}

// Leave Markdown and title formatting to Desktop. Strip context before bounding the excerpt.
fn preview(prompt: &str) -> Option<String> {
    let request = if let Some((_, tail)) = prompt.split_once("\n</page-comment-context>\n") {
        let (_, request) = tail.split_once("## My request:\n")?;
        // Desktop would interpret a quoted heading as another request.
        if request.contains("## My request") {
            return None;
        }
        request
    } else {
        prompt
            .rsplit("## My request:")
            .next()?
            .rsplit("## My request for Codex:")
            .next()?
    }
    .trim();
    if request.is_empty() {
        return None;
    }
    let mut units = 0;
    let mut end = request.len();
    for (index, ch) in request.char_indices() {
        units += ch.len_utf16();
        if units > 256 {
            end = index;
            break;
        }
    }
    let excerpt = &request[..end];
    // A partial link or directive can expose hidden text in the label.
    if end < request.len() && excerpt.contains(['[', '<']) {
        return None;
    }
    Some(excerpt.to_owned())
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;
