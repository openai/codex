//! Summarizes intermediate work while leaving command output and reasoning in history.

use super::Records;
use crate::CommandAction;
use crate::ThreadItemPayload;
use crate::ThreadTurnMetadataRecord;
use codex_protocol::models::MessagePhase;

pub(super) fn collect(item: ThreadItemPayload, records: &mut Records) -> Option<()> {
    let record = match item {
        ThreadItemPayload::Reasoning { summary, .. } => {
            if summary.iter().all(String::is_empty) {
                return Some(());
            }
            ThreadTurnMetadataRecord::Reasoning
        }
        ThreadItemPayload::CommandExecution {
            command_actions, ..
        } => {
            // Skill labels require the original action. Conservatively fall back for skill roots.
            let skill = |path: &str| {
                let mut parts = path.trim().split(['/', '\\']);
                parts.any(|part| {
                    part.eq_ignore_ascii_case(".codex")
                        || part.eq_ignore_ascii_case(".agents")
                        || part.eq_ignore_ascii_case("plugins")
                }) && parts.any(|part| {
                    part.eq_ignore_ascii_case("skills") || part.eq_ignore_ascii_case("skill.md")
                })
            };
            if command_actions.iter().any(|action| match action {
                CommandAction::Read { path, name, .. } => skill(path.as_str()) || skill(name),
                CommandAction::Search { path, .. } | CommandAction::ListFiles { path, .. } => {
                    path.as_deref().is_some_and(skill)
                }
                CommandAction::Unknown { .. } => false,
            }) {
                return None;
            }
            ThreadTurnMetadataRecord::Command
        }
        ThreadItemPayload::AgentMessage {
            phase: Some(MessagePhase::Commentary),
            text,
            moderation: None,
            delivery: None,
            questions: None,
            memory_citation: None,
            ..
        } if !text.lines().any(|line| {
            line.trim_start().starts_with("::")
                || (line.contains("::") && line.contains(['{', '[']))
        }) && !text.contains('')
            && !text.contains("†L")
            && !text.contains(":codex-file-citation") =>
        {
            if text.trim().is_empty() {
                return Some(());
            }
            ThreadTurnMetadataRecord::Commentary
        }
        ThreadItemPayload::Sleep(_) => return Some(()),
        _ => return None,
    };
    records.push(record);
    Some(())
}

#[cfg(test)]
#[path = "activity_tests.rs"]
mod tests;
