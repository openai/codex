//! Covers literal instruction templates and missing-versus-empty inputs.

use super::*;
use codex_protocol::openai_models::AsyncCompactionMessages;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::TruncationPolicyConfig;
use pretty_assertions::assert_eq;

fn test_model(model_messages: Option<ModelMessages>) -> ModelInfo {
    ModelInfo {
        slug: "test-model".to_string(),
        display_name: "Test Model".to_string(),
        description: None,
        default_reasoning_level: None,
        supported_reasoning_levels: vec![],
        shell_type: ConfigShellToolType::UnifiedExec,
        visibility: ModelVisibility::List,
        supported_in_api: true,
        priority: 1,
        additional_speed_tiers: vec![],
        service_tiers: vec![],
        default_service_tier: None,
        available_access_programs: None,
        availability_nux: None,
        upgrade: None,
        model_messages,
        skill_catalog_layout: None,
        defer_skill_tools: None,
        short_skill_tool_descriptions: None,
        include_skills_usage_instructions: false,
        include_plugin_usage_instructions: false,
        include_apps_usage_instructions: false,
        supports_reasoning_summary_parameter: true,
        default_reasoning_summary: Default::default(),
        support_verbosity: false,
        default_verbosity: None,
        apply_patch_tool_type: None,
        web_search_tool_type: Default::default(),
        truncation_policy: TruncationPolicyConfig::bytes(/*limit*/ 10_000),
        supports_image_detail_original: false,
        context_window: None,
        max_context_window: None,
        auto_compact_token_limit: None,
        comp_hash: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: vec![],
        input_modalities: vec![],
        supports_search_tool: false,
        deferred_message_user_tools: false,
        defer_environment_context: false,
        supports_experimental_context: false,
        use_responses_lite: false,
        supports_reasoning_effort_updates: false,
        guardian: None,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        auto_review_model_override: None,
        model_specialty: None,
        tool_mode: None,
        multi_agent_version: None,
        multi_agent_reasoning_effort: None,
        multi_agent_tools_in_code_mode: None,
        code_mode_all_tools_schema: None,
        compress_skill_paths: None,
        model_etag: None,
        pathless_host_skills: None,
        injected_additional_context_keys: None,
    }
}

#[test]
fn async_compaction_framing_requires_two_usable_literal_messages() {
    let at_limit = "é".repeat(256);
    let over_limit = "é".repeat(257);
    let before = "  {{ literal }}\n";
    for (start, end, expected) in [
        (
            Some(before),
            Some(at_limit.as_str()),
            Some((before, at_limit.as_str())),
        ),
        (None, Some("continue"), None),
        (Some(before), None, None),
        (Some(" \n"), Some("continue"), None),
        (Some(before), Some(""), None),
        (Some(over_limit.as_str()), Some("continue"), None),
        (Some(before), Some(over_limit.as_str()), None),
    ] {
        let model = test_model(Some(ModelMessages {
            async_compaction: Some(AsyncCompactionMessages {
                before_suffix: start.map(Into::into),
                after_suffix: end.map(Into::into),
            }),
            ..Default::default()
        }));
        assert_eq!(
            ResolvedModelMessages::from_model(&model).async_compaction_framing(),
            expected
        );
    }
}

#[test]
fn renders_literal_templates() {
    let template = "Hello {{ personality }}\n\n# Personality\n\nFixed instructions";
    let model = test_model(Some(ModelMessages {
        instructions_template: Some(template.into()),
        ..Default::default()
    }));
    assert_eq!(
        (
            ResolvedModelMessages::from_model(&model).instructions_template(),
            render_model_instructions(&model)
        ),
        (Some(template), template.to_string()),
    );
}

#[test]
fn missing_and_empty_templates_render_empty_but_retain_presence() {
    for (messages, template) in [
        (None, None),
        (Some(ModelMessages::default()), None),
        (
            Some(ModelMessages {
                instructions_template: Some("".into()),
                ..Default::default()
            }),
            Some(""),
        ),
    ] {
        let model = test_model(messages);
        assert_eq!(
            (
                render_model_instructions(&model),
                ResolvedModelMessages::from_model(&model).instructions_template()
            ),
            (String::new(), template),
        );
    }
}

#[test]
fn intelligent_ui_requires_a_complete_nonblank_guide_within_the_byte_limit() {
    // A multibyte string distinguishes a UTF-8 byte budget from a character count.
    let at_limit = "é".repeat(16 * 1024);
    for (guide, expected) in [
        (at_limit.clone(), Some(at_limit.as_str())),
        (format!("{at_limit}x"), None),
        ("  \n".to_string(), None),
    ] {
        let model = test_model(Some(ModelMessages {
            intelligent_ui_instructions: Some(guide.into()),
            ..Default::default()
        }));
        let messages = ResolvedModelMessages::from_model(&model);
        assert_eq!(
            messages
                .intelligent_ui_instructions()
                .map(codex_utils_cached_str::CodexCachedStr::as_str),
            expected
        );
    }
}
