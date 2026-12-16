use std::path::Path;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde_json::Map;
use serde_json::Value;

use codex_protocol::hooks::HOOK_TIMING_TARGET;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use codex_protocol::protocol::HookHandlerType;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_protocol::protocol::HookScope;

use super::ClaudeHooksEngine;
use super::ConfiguredHandler;
use super::ConfiguredHandlerKind;
use super::HandlerRunResult;
use super::HandlerSourcePath;
use super::command_runner::run_command;
use super::mcp_runner::run_mcp_tool;
use crate::events::common::matches_matcher;

const SLOW_HOOK_MS: i64 = 2_000;

#[derive(Debug)]
pub(crate) struct ParsedHandler<T> {
    pub completed: HookCompletedEvent,
    pub data: T,
    pub completion_order: usize,
}

pub(crate) fn select_handlers(
    handlers: &[ConfiguredHandler],
    event_name: HookEventName,
    matcher_input: Option<&str>,
) -> Vec<ConfiguredHandler> {
    let matcher_inputs = matcher_input.into_iter().collect::<Vec<_>>();
    select_handlers_for_matcher_inputs(handlers, event_name, &matcher_inputs)
}

pub(crate) fn select_handlers_for_matcher_inputs(
    handlers: &[ConfiguredHandler],
    event_name: HookEventName,
    matcher_inputs: &[&str],
) -> Vec<ConfiguredHandler> {
    matching_handlers(handlers, event_name, matcher_inputs)
        .cloned()
        .collect()
}

pub(crate) fn matching_handlers<'a>(
    handlers: &'a [ConfiguredHandler],
    event_name: HookEventName,
    matcher_inputs: &[&str],
) -> impl Iterator<Item = &'a ConfiguredHandler> {
    // Check each configured handler once, even when several compatibility names
    // match the same regex. A hook like `apply_patch|Write|Edit` should run a
    // single time for one tool call, not once per matching alias.
    handlers
        .iter()
        .filter(move |handler| handler.event_name == event_name)
        .filter(move |handler| match event_name {
            HookEventName::PreToolUse
            | HookEventName::PermissionRequest
            | HookEventName::PostToolUse
            | HookEventName::SessionStart
            | HookEventName::SessionEnd
            | HookEventName::SubagentStart
            | HookEventName::SubagentStop
            | HookEventName::PreCompact
            | HookEventName::PostCompact => {
                if matcher_inputs.is_empty() {
                    matches_matcher(handler.matcher.as_ref(), /*input*/ None)
                } else {
                    matcher_inputs
                        .iter()
                        .any(|input| matches_matcher(handler.matcher.as_ref(), Some(input)))
                }
            }
            HookEventName::PreModelRequest
            | HookEventName::PostModelRequest
            | HookEventName::UserPromptSubmit
            | HookEventName::Stop
            | HookEventName::Interrupt => true,
        })
}

pub(crate) fn running_summary(handler: &ConfiguredHandler) -> HookRunSummary {
    let source_path = match &handler.source_path {
        HandlerSourcePath::Local(path) => path.clone().into(),
        HandlerSourcePath::Environment {
            source_path: path, ..
        } => path.clone().into(),
        HandlerSourcePath::ExecutorScoped { .. } => {
            unreachable!("executor-scoped hooks do not produce public hook summaries")
        }
    };
    HookRunSummary {
        builtin: handler.builtin,
        id: handler.run_id(),
        event_name: handler.event_name,
        handler_type: handler.handler_type(),
        execution_mode: handler.execution_mode(),
        scope: scope_for_event(handler.event_name),
        source_path,
        source: handler.source,
        display_order: handler.display_order,
        status: HookRunStatus::Running,
        status_message: handler.status_message.clone(),
        started_at: chrono::Utc::now().timestamp(),
        completed_at: None,
        duration_ms: None,
        entries: Vec::new(),
    }
}

pub(crate) async fn execute_handlers<T: 'static>(
    engine: &ClaudeHooksEngine,
    handlers: Vec<ConfiguredHandler>,
    input: &Value,
    cwd: &Path,
    turn_id: Option<String>,
    parse: fn(&ConfiguredHandler, HandlerRunResult, Option<String>) -> ParsedHandler<T>,
) -> Vec<ParsedHandler<T>> {
    execute_handlers_with_metadata(
        engine, handlers, input, cwd, turn_id, /*metadata*/ None, parse,
    )
    .await
}

pub(crate) async fn execute_handlers_with_metadata<T: 'static>(
    engine: &ClaudeHooksEngine,
    handlers: Vec<ConfiguredHandler>,
    input: &Value,
    cwd: &Path,
    turn_id: Option<String>,
    metadata: Option<&Map<String, Value>>,
    parse: fn(&ConfiguredHandler, HandlerRunResult, Option<String>) -> ParsedHandler<T>,
) -> Vec<ParsedHandler<T>> {
    execute_handlers_with_progress(
        engine,
        handlers,
        input,
        cwd,
        turn_id,
        metadata,
        parse,
        |_| {},
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_handlers_with_progress<T: 'static>(
    engine: &ClaudeHooksEngine,
    handlers: Vec<ConfiguredHandler>,
    input: &Value,
    cwd: &Path,
    turn_id: Option<String>,
    metadata: Option<&Map<String, Value>>,
    parse: impl Fn(&ConfiguredHandler, HandlerRunResult, Option<String>) -> ParsedHandler<T>
    + Copy
    + Send
    + Sync
    + 'static,
    mut on_completed: impl FnMut(&HookCompletedEvent) + Send,
) -> Vec<ParsedHandler<T>> {
    let mut executor_handlers = Vec::new();
    let mut pending = FuturesUnordered::new();
    for (configured_order, handler) in handlers.into_iter().enumerate() {
        if matches!(
            handler.source_path,
            HandlerSourcePath::ExecutorScoped { .. }
        ) {
            executor_handlers.push(handler);
            continue;
        }
        let event_input = handler.event_input(
            input,
            engine.command_runtime.environment_executor.as_deref(),
        );
        if handler.execution_mode() == HookExecutionMode::Async {
            engine.command_runtime.schedule_async_hook(
                engine.clone(),
                handler,
                event_input.into_owned(),
                cwd.to_path_buf(),
                turn_id.clone(),
                parse,
            );
            continue;
        }
        let turn_id = turn_id.clone();
        pending.push(async move {
            let result =
                execute_handler(engine, &handler, &event_input, cwd, /*metadata*/ None).await;
            let exit_code = result.exit_code;
            let parsed = parse(&handler, result, turn_id);
            record_timing(
                engine,
                &parsed.completed.run,
                handler.timeout_sec,
                exit_code,
            );
            (configured_order, parsed)
        });
    }

    let mut completed = Vec::new();
    let mut completion_order = 0;
    let mut should_stop = false;
    let mut should_block = false;
    while let Some((configured_order, mut parsed)) = pending.next().await {
        should_stop |= parsed.completed.run.status == HookRunStatus::Stopped;
        should_block |= parsed.completed.run.status == HookRunStatus::Blocked;
        parsed.completion_order = completion_order;
        completion_order += 1;
        on_completed(&parsed.completed);
        completed.push((configured_order, parsed));
    }
    completed.sort_by_key(|(configured_order, _)| *configured_order);

    if should_stop || !should_block {
        for handler in executor_handlers {
            let task_engine = engine.clone();
            let event_input = handler
                .event_input(
                    input,
                    engine.command_runtime.environment_executor.as_deref(),
                )
                .into_owned();
            let cwd = cwd.to_path_buf();
            let metadata = metadata.cloned();
            engine.command_runtime.schedule_async_task(async move {
                let result = execute_handler(
                    &task_engine,
                    &handler,
                    &event_input,
                    &cwd,
                    metadata.as_ref(),
                )
                .await;
                if let Some(error) = result.error {
                    tracing::warn!(
                        source_path = %handler.source_path,
                        %error,
                        "executor-scoped hook failed"
                    );
                }
            });
        }
    }

    completed.into_iter().map(|(_, parsed)| parsed).collect()
}

fn record_timing(
    engine: &ClaudeHooksEngine,
    run: &HookRunSummary,
    timeout_sec: u64,
    exit_code: Option<i32>,
) {
    let Some(ms) = run.duration_ms else { return };
    // A hook's on_failure policy can turn a failure into a blocking decision.
    let failed = run.status == HookRunStatus::Failed
        || (run.status == HookRunStatus::Blocked
            && run
                .entries
                .iter()
                .any(|e| e.kind == HookOutputEntryKind::Error));
    if run.builtin || (ms < SLOW_HOOK_MS && !failed) {
        return;
    }
    // Discovery indexes entries by display order within this engine snapshot.
    let entry = engine.hook_entries.get(run.display_order as usize);
    tracing::info!(
        target: HOOK_TIMING_TARGET, parent: None,
        thread_id = %engine.command_runtime.thread_id,
        event = hook_event_name_label(run.event_name),
        source = hook_source_label(run.source),
        plugin = entry.and_then(timing_plugin).as_deref(),
        ms, timeout_sec, status = ?run.status, failed, exit_code,
        "hook_timing"
    );
}

pub(super) fn timing_plugin(entry: &super::HookListEntry) -> Option<String> {
    let id = codex_plugin::PluginId::parse(entry.plugin_id.as_deref()?).ok()?;
    (id.plugin_name.len() <= 64).then_some(id.plugin_name)
}

pub(super) async fn execute_handler(
    engine: &ClaudeHooksEngine,
    handler: &ConfiguredHandler,
    event_input: &Value,
    cwd: &Path,
    metadata: Option<&Map<String, Value>>,
) -> HandlerRunResult {
    match &handler.kind {
        ConfiguredHandlerKind::Command { command, env, .. } => {
            run_command(
                &engine.command_runtime,
                handler,
                command,
                env,
                &event_input.to_string(),
                cwd,
            )
            .await
        }
        ConfiguredHandlerKind::McpTool {
            server,
            tool,
            input,
            ..
        } => {
            run_mcp_tool(
                engine.mcp_executor.as_ref(),
                handler,
                server,
                tool,
                input,
                event_input,
                metadata,
            )
            .await
        }
    }
}

pub(crate) fn completed_summary(
    handler: &ConfiguredHandler,
    run_result: &HandlerRunResult,
    status: HookRunStatus,
    entries: Vec<codex_protocol::protocol::HookOutputEntry>,
) -> HookRunSummary {
    let source_path = match &handler.source_path {
        HandlerSourcePath::Local(path) => path.clone().into(),
        HandlerSourcePath::Environment {
            source_path: path, ..
        } => path.clone().into(),
        HandlerSourcePath::ExecutorScoped { .. } => {
            unreachable!("executor-scoped hooks do not produce public hook summaries")
        }
    };
    HookRunSummary {
        builtin: handler.builtin,
        id: handler.run_id(),
        event_name: handler.event_name,
        handler_type: handler.handler_type(),
        execution_mode: handler.execution_mode(),
        scope: scope_for_event(handler.event_name),
        source_path,
        source: handler.source,
        display_order: handler.display_order,
        status,
        status_message: handler.status_message.clone(),
        started_at: run_result.started_at,
        completed_at: Some(run_result.completed_at),
        duration_ms: Some(run_result.duration_ms),
        entries,
    }
}

pub(crate) fn scope_for_event(event_name: HookEventName) -> HookScope {
    match event_name {
        HookEventName::SessionStart | HookEventName::SessionEnd | HookEventName::SubagentStart => {
            HookScope::Thread
        }
        HookEventName::PreToolUse
        | HookEventName::PermissionRequest
        | HookEventName::PostToolUse
        | HookEventName::PreCompact
        | HookEventName::PostCompact
        | HookEventName::UserPromptSubmit
        | HookEventName::SubagentStop
        | HookEventName::Stop
        | HookEventName::PreModelRequest
        | HookEventName::PostModelRequest
        | HookEventName::Interrupt => HookScope::Turn,
    }
}

pub(crate) fn hook_event_name_label(event_name: HookEventName) -> &'static str {
    match event_name {
        HookEventName::PreToolUse => "PreToolUse",
        HookEventName::PermissionRequest => "PermissionRequest",
        HookEventName::PostToolUse => "PostToolUse",
        HookEventName::PreCompact => "PreCompact",
        HookEventName::PostCompact => "PostCompact",
        HookEventName::PreModelRequest => "PreModelRequest",
        HookEventName::PostModelRequest => "PostModelRequest",
        HookEventName::SessionStart => "SessionStart",
        HookEventName::SessionEnd => "SessionEnd",
        HookEventName::UserPromptSubmit => "UserPromptSubmit",
        HookEventName::SubagentStart => "SubagentStart",
        HookEventName::SubagentStop => "SubagentStop",
        HookEventName::Stop => "Stop",
        HookEventName::Interrupt => "Interrupt",
    }
}

/// Returns the canonical label for a hook execution mode.
pub fn hook_execution_mode_label(mode: HookExecutionMode) -> &'static str {
    match mode {
        HookExecutionMode::Sync => "sync",
        HookExecutionMode::Async => "async",
    }
}

/// Returns the canonical label for a hook handler type.
pub fn hook_handler_type_label(handler_type: HookHandlerType) -> &'static str {
    match handler_type {
        HookHandlerType::Command => "command",
        HookHandlerType::McpTool => "mcp_tool",
        HookHandlerType::Prompt => "prompt",
        HookHandlerType::Agent => "agent",
    }
}

pub(crate) fn hook_scope_label(scope: HookScope) -> &'static str {
    match scope {
        HookScope::Thread => "thread",
        HookScope::Turn => "turn",
    }
}

pub(crate) fn hook_source_label(source: codex_protocol::protocol::HookSource) -> &'static str {
    match source {
        codex_protocol::protocol::HookSource::System => "system",
        codex_protocol::protocol::HookSource::User => "user",
        codex_protocol::protocol::HookSource::Project => "project",
        codex_protocol::protocol::HookSource::Mdm => "mdm",
        codex_protocol::protocol::HookSource::SessionFlags => "session_flags",
        codex_protocol::protocol::HookSource::Plugin => "plugin",
        codex_protocol::protocol::HookSource::CloudRequirements => "cloud_requirements",
        codex_protocol::protocol::HookSource::CloudManagedConfig => "cloud_managed_config",
        codex_protocol::protocol::HookSource::LegacyManagedConfigFile => {
            "legacy_managed_config_file"
        }
        codex_protocol::protocol::HookSource::LegacyManagedConfigMdm => "legacy_managed_config_mdm",
        codex_protocol::protocol::HookSource::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use codex_protocol::protocol::HookEventName;
    use codex_protocol::protocol::HookSource;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;
    use pretty_assertions::assert_eq;

    use super::ConfiguredHandler;
    use super::ConfiguredHandlerKind;
    use super::select_handlers;
    use super::select_handlers_for_matcher_inputs;

    fn make_handler(
        event_name: HookEventName,
        matcher: Option<&str>,
        command: &str,
        display_order: i64,
    ) -> ConfiguredHandler {
        ConfiguredHandler {
            builtin: false,
            plugin_trust: None,
            event_name,
            matcher: matcher
                .map(|pattern| crate::engine::HookMatcher::new(pattern).expect("valid matcher")),
            timeout_sec: 5,
            status_message: None,
            on_failure: Default::default(),
            include_workspace_roots: false,
            additional_context_limit: Default::default(),
            source_path: test_path_buf("/tmp/hooks.json").abs().into(),
            source: HookSource::User,
            display_order,
            kind: ConfiguredHandlerKind::Command {
                command: command.to_string(),
                r#async: false,
                env: std::collections::HashMap::new(),
            },
        }
    }

    #[test]
    fn select_handlers_keeps_duplicate_stop_handlers() {
        let handlers = vec![
            make_handler(
                HookEventName::Stop,
                /*matcher*/ None,
                "echo same",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::Stop,
                /*matcher*/ None,
                "echo same",
                /*display_order*/ 1,
            ),
        ];

        let selected = select_handlers(&handlers, HookEventName::Stop, /*matcher_input*/ None);

        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].display_order, 0);
        assert_eq!(selected[1].display_order, 1);
    }

    #[test]
    fn select_handlers_ignores_interrupt_matchers() {
        let handlers = vec![
            make_handler(
                HookEventName::Interrupt,
                Some("^interrupted$"),
                "echo first",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::Interrupt,
                /*matcher*/ None,
                "echo second",
                /*display_order*/ 1,
            ),
        ];

        let selected = select_handlers(
            &handlers,
            HookEventName::Interrupt,
            /*matcher_input*/ None,
        );

        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].display_order, 0);
        assert_eq!(selected[1].display_order, 1);
    }

    #[test]
    fn select_handlers_keeps_overlapping_session_start_matchers() {
        let handlers = vec![
            make_handler(
                HookEventName::SessionStart,
                Some("start.*"),
                "echo same",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::SessionStart,
                Some("^startup$"),
                "echo same",
                /*display_order*/ 1,
            ),
        ];

        let selected = select_handlers(&handlers, HookEventName::SessionStart, Some("startup"));

        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].display_order, 0);
        assert_eq!(selected[1].display_order, 1);
    }

    #[test]
    fn compact_hooks_match_trigger() {
        let handlers = vec![
            make_handler(
                HookEventName::PreCompact,
                Some("manual"),
                "echo manual",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::PreCompact,
                Some("auto"),
                "echo auto",
                /*display_order*/ 1,
            ),
        ];

        let selected = select_handlers(&handlers, HookEventName::PreCompact, Some("manual"));

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].display_order, 0);
    }

    #[test]
    fn pre_tool_use_matches_tool_name() {
        let handlers = vec![
            make_handler(
                HookEventName::PreToolUse,
                Some("^Bash$"),
                "echo same",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::PreToolUse,
                Some("^Edit$"),
                "echo same",
                /*display_order*/ 1,
            ),
        ];

        let selected = select_handlers(&handlers, HookEventName::PreToolUse, Some("Bash"));

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].display_order, 0);
    }

    #[test]
    fn post_tool_use_matches_tool_name() {
        let handlers = vec![
            make_handler(
                HookEventName::PostToolUse,
                Some("^Bash$"),
                "echo same",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::PostToolUse,
                Some("^Edit$"),
                "echo same",
                /*display_order*/ 1,
            ),
        ];

        let selected = select_handlers(&handlers, HookEventName::PostToolUse, Some("Bash"));

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].display_order, 0);
    }

    #[test]
    fn pre_tool_use_star_matcher_matches_all_tools() {
        let handlers = vec![
            make_handler(
                HookEventName::PreToolUse,
                Some("*"),
                "echo same",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::PreToolUse,
                Some("^Edit$"),
                "echo same",
                /*display_order*/ 1,
            ),
        ];

        let selected = select_handlers(&handlers, HookEventName::PreToolUse, Some("Bash"));

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].display_order, 0);
    }

    #[test]
    fn pre_tool_use_regex_alternation_matches_each_tool_name() {
        let handlers = vec![make_handler(
            HookEventName::PreToolUse,
            Some("Edit|Write"),
            "echo same",
            /*display_order*/ 0,
        )];

        let selected_edit = select_handlers(&handlers, HookEventName::PreToolUse, Some("Edit"));
        let selected_write = select_handlers(&handlers, HookEventName::PreToolUse, Some("Write"));
        let selected_bash = select_handlers(&handlers, HookEventName::PreToolUse, Some("Bash"));

        assert_eq!(selected_edit.len(), 1);
        assert_eq!(selected_write.len(), 1);
        assert_eq!(selected_bash.len(), 0);
    }

    #[test]
    fn pre_tool_use_aliases_match_once_per_handler() {
        let handlers = vec![
            make_handler(
                HookEventName::PreToolUse,
                Some("^apply_patch$"),
                "echo apply_patch",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::PreToolUse,
                Some("^Write$"),
                "echo write",
                /*display_order*/ 1,
            ),
            make_handler(
                HookEventName::PreToolUse,
                Some("^Edit$"),
                "echo edit",
                /*display_order*/ 2,
            ),
            make_handler(
                HookEventName::PreToolUse,
                Some("apply_patch|Write|Edit"),
                "echo combined",
                /*display_order*/ 3,
            ),
        ];

        let selected = select_handlers_for_matcher_inputs(
            &handlers,
            HookEventName::PreToolUse,
            &["apply_patch", "Write", "Edit"],
        );

        assert_eq!(selected.len(), 4);
        assert_eq!(
            selected
                .iter()
                .map(|handler| handler.display_order)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3],
        );
    }

    #[test]
    fn user_prompt_submit_ignores_matcher() {
        let handlers = vec![
            make_handler(
                HookEventName::UserPromptSubmit,
                Some("^hello"),
                "echo first",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::UserPromptSubmit,
                Some("^unmatched$"),
                "echo second",
                /*display_order*/ 1,
            ),
        ];

        let selected = select_handlers(
            &handlers,
            HookEventName::UserPromptSubmit,
            /*matcher_input*/ None,
        );

        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].display_order, 0);
        assert_eq!(selected[1].display_order, 1);
    }

    #[test]
    fn select_handlers_preserves_declaration_order() {
        let handlers = vec![
            make_handler(
                HookEventName::Stop,
                /*matcher*/ None,
                "first",
                /*display_order*/ 0,
            ),
            make_handler(
                HookEventName::Stop,
                /*matcher*/ None,
                "second",
                /*display_order*/ 1,
            ),
            make_handler(
                HookEventName::Stop,
                /*matcher*/ None,
                "third",
                /*display_order*/ 2,
            ),
        ];

        let selected = select_handlers(&handlers, HookEventName::Stop, /*matcher_input*/ None);

        assert_eq!(selected, handlers);
    }
}
