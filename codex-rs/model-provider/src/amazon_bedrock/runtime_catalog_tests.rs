use pretty_assertions::assert_eq;

use super::static_model_catalog;
use super::static_runtime_model_catalog;

#[test]
fn runtime_catalog_includes_supported_cross_region_models_in_priority_order() {
    let catalog = static_runtime_model_catalog();

    assert_eq!(
        catalog
            .models
            .iter()
            .map(|model| (
                model.slug.as_str(),
                model.display_name.as_str(),
                model.priority,
            ))
            .collect::<Vec<_>>(),
        vec![
            ("global.openai.gpt-6.2-sol", "GPT-6.2 Sol (Global)", 0),
            ("global.openai.gpt-6.2-astra", "GPT-6.2 Astra (Global)", 1),
            ("global.openai.gpt-6.1-terra", "GPT-6.1 Terra (Global)", 2),
            ("global.openai.gpt-6.1-sol", "GPT-6.1 Sol (Global)", 3),
            ("global.openai.gpt-6-astra", "GPT-6-Astra (Global)", 4),
            ("global.openai.gpt-6-sol", "GPT-6 Sol (Global)", 5),
            ("global.openai.gpt-6-luna", "GPT-6 Luna (Global)", 6),
            ("global.openai.gpt-5.6-sol", "GPT-5.6 Sol (Global)", 7),
            ("global.openai.gpt-5.6-terra", "GPT-5.6 Terra (Global)", 8),
            ("global.openai.gpt-5.6-luna", "GPT-5.6 Luna (Global)", 9),
            ("us.openai.gpt-6.2-sol", "GPT-6.2 Sol (US cross-region)", 10),
            (
                "us.openai.gpt-6.2-astra",
                "GPT-6.2 Astra (US cross-region)",
                11
            ),
            (
                "us.openai.gpt-6.1-terra",
                "GPT-6.1 Terra (US cross-region)",
                12
            ),
            ("us.openai.gpt-6.1-sol", "GPT-6.1 Sol (US cross-region)", 13),
            ("us.openai.gpt-6-astra", "GPT-6-Astra (US cross-region)", 14),
            ("us.openai.gpt-6-sol", "GPT-6 Sol (US cross-region)", 15),
            ("us.openai.gpt-6-luna", "GPT-6 Luna (US cross-region)", 16),
            ("us.openai.gpt-5.6-sol", "GPT-5.6 Sol (US cross-region)", 17),
            (
                "us.openai.gpt-5.6-terra",
                "GPT-5.6 Terra (US cross-region)",
                18
            ),
            (
                "us.openai.gpt-5.6-luna",
                "GPT-5.6 Luna (US cross-region)",
                19
            ),
        ]
    );
}

#[test]
fn runtime_profiles_inherit_model_capabilities() {
    let base = static_model_catalog();
    for profile in static_runtime_model_catalog().models {
        let (_, slug) = profile.slug.split_once('.').expect("routing prefix");
        let model = base
            .models
            .iter()
            .find(|model| model.slug == slug)
            .expect("base model");
        assert_eq!(
            (
                profile.supports_search_tool,
                profile.multi_agent_version,
                profile.auto_review_model_override,
                profile.tool_mode,
                profile.use_responses_lite,
            ),
            (
                model.supports_search_tool,
                model.multi_agent_version,
                None,
                model.tool_mode,
                model.use_responses_lite,
            ),
            "{}",
            profile.slug
        );
    }
}
