use crate::agent::host::AgentConcurrencyLimit;
use crate::agent::types::ResolvedMultiAgentV2UsageHints;
use crate::config::MultiAgentV2Config;
use crate::context::MultiAgentRoleInstructions;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_features::Feature;
use codex_prompts::ResolvedMessage;
use codex_prompts::ResolvedModelMessages;
use codex_prompts::ResolvedMultiAgentMessages;
use codex_protocol::config_types::MultiAgentMode;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;

const HOSTED_MULTI_AGENT_SKILL_GUIDANCE: &str = "Before calling any multi-agent tool, read the full multi-agent skill using its listed package locator. Skip the read only if the full skill text is already in your current context. If the read fails, make note of the blocker.";

pub(super) fn usage_hint_text(
    session: &Session,
    step_context: &StepContext,
) -> Option<MultiAgentRoleInstructions> {
    let turn_context = step_context.turn.as_ref();
    if !turn_context.multi_agent_version.uses_v2_runtime() {
        return None;
    }

    let multi_agent_messages = ResolvedMultiAgentMessages::for_roles(
        turn_context.multi_agent_version,
        Some(&step_context.settings.model_info),
    );
    let snapshot = session_usage_hints(
        session,
        &turn_context.config.multi_agent_v2,
        multi_agent_messages,
        !turn_context.config.update_plan_enabled && turn_context.config.model_catalog.is_none(),
        !turn_context.root_capabilities_restricted
            && turn_context.config.features.enabled(Feature::ConfigTools),
    );
    match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }) => snapshot.subagent,
        SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => snapshot.root,
        SessionSource::Internal(_) | SessionSource::SubAgent(_) => None,
    }
}

// Forks build the child's role before its session exists. Use the same capacity
// snapshot as the parent's world state without making a host request.
pub(crate) fn session_usage_hints(
    session: &Session,
    config: &MultiAgentV2Config,
    multi_agent_messages: ResolvedMultiAgentMessages<'_>,
    omit_update_plan_instructions: bool,
    config_tools_enabled: bool,
) -> ResolvedMultiAgentV2UsageHints {
    let (subagent_limit, can_increase) = match session.host_turn_admission() {
        Some(host) => {
            let limit = host.concurrency_limit();
            (
                limit.and_then(AgentConcurrencyLimit::last_known),
                limit.is_some_and(AgentConcurrencyLimit::can_increase),
            )
        }
        None => (
            session
                .services
                .local_agent_runtime
                .subagent_limit_override(),
            true,
        ),
    };
    resolve_usage_hints(
        config,
        multi_agent_messages,
        omit_update_plan_instructions,
        subagent_limit,
        can_increase && config_tools_enabled,
    )
}

// Older unmarked roles used the parent's ConfigTools flag for both roles.
// Live callers supply the settings access of the destination thread.
pub(crate) fn resolve_usage_hints(
    config: &MultiAgentV2Config,
    multi_agent_messages: ResolvedMultiAgentMessages<'_>,
    omit_update_plan_instructions: bool,
    subagent_limit: Option<usize>,
    config_tools_enabled: bool,
) -> ResolvedMultiAgentV2UsageHints {
    // The role describes all slots, including the root.
    let max_concurrency = subagent_limit
        .map_or(config.max_concurrent_threads_per_session, |limit| {
            limit.saturating_add(1)
        });
    let resolve_role = |configured: Option<&str>, message: ResolvedMessage<'_>| {
        // Configured roles take precedence; empty configured or catalog roles suppress fallback.
        if let Some(configured) = configured {
            return (!configured.is_empty())
                .then(|| MultiAgentRoleInstructions::Configured(configured.to_owned()));
        }

        let base = message.text();
        if base.is_empty() {
            return None;
        }
        if config.disable_native_tools {
            return Some(MultiAgentRoleInstructions::concurrency_only(
                max_concurrency,
                config_tools_enabled,
            ));
        }
        Some(MultiAgentRoleInstructions::Composed {
            version: multi_agent_messages.role_version,
            base: base.to_owned(),
            omit_update_plan_instructions,
            max_concurrency,
            config_tools_enabled,
            tools_in_code_mode: multi_agent_messages
                .tools_in_code_mode
                .unwrap_or(!config.non_code_mode_only),
            wait_agent_enabled: config.wait_agent_enabled,
            expose_model_overrides: config.expose_spawn_agent_model_overrides,
        })
    };

    ResolvedMultiAgentV2UsageHints {
        root: resolve_role(
            config.root_agent_usage_hint_text.as_deref(),
            multi_agent_messages.root,
        ),
        subagent: resolve_role(
            config.subagent_usage_hint_text.as_deref(),
            multi_agent_messages.subagent,
        ),
    }
}

pub(crate) fn effective_multi_agent_mode(step_context: &StepContext) -> Option<MultiAgentMode> {
    let turn_context = step_context.turn.as_ref();
    let settings = &step_context.settings;
    if !turn_context.multi_agent_version.uses_v2_runtime() {
        return None;
    }

    let config = &turn_context.config.multi_agent_v2;
    let model_messages = if config.disable_native_tools {
        ResolvedModelMessages::bundled()
    } else {
        ResolvedModelMessages::from_model(&settings.model_info)
    };
    let multi_agent_messages = model_messages.multi_agent();
    let hint = config
        .multi_agent_mode_hint_text
        .as_deref()
        .or(multi_agent_messages.hint);
    let mut multi_agent_mode = match hint {
        Some(text) => MultiAgentMode::Custom(text.to_owned()),
        None => {
            let (message, builtin) =
                if settings.effective_reasoning_effort() == Some(ReasoningEffort::Ultra) {
                    (multi_agent_messages.proactive, MultiAgentMode::Proactive)
                } else {
                    (
                        multi_agent_messages.explicit,
                        MultiAgentMode::ExplicitRequestOnly,
                    )
                };
            if config.disable_native_tools {
                let policy = message
                    .text()
                    .replace("collaboration tools", "multi-agent tools");
                MultiAgentMode::Custom(format!("\n{policy}"))
            } else {
                match message {
                    ResolvedMessage::Catalog(text) => MultiAgentMode::Custom(text.to_owned()),
                    ResolvedMessage::Bundled(_) => builtin,
                }
            }
        }
    };

    if config.disable_native_tools
        && let MultiAgentMode::Custom(text) = &mut multi_agent_mode
        && !text.contains(HOSTED_MULTI_AGENT_SKILL_GUIDANCE)
    {
        text.push_str(if text.is_empty() { "\n" } else { "\n\n" });
        text.push_str(HOSTED_MULTI_AGENT_SKILL_GUIDANCE);
        text.push('\n');
    }

    match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        | SessionSource::Cli
        | SessionSource::VSCode
        | SessionSource::Exec
        | SessionSource::Mcp
        | SessionSource::Custom(_)
        | SessionSource::Unknown => Some(multi_agent_mode),
        SessionSource::Internal(_) | SessionSource::SubAgent(_) => None,
    }
}
