#![cfg(test)]

use super::super::ModelInfo;
use super::super::ModelVisibility;
use super::super::tests::test_model;
use super::*;
use pretty_assertions::assert_eq;

#[test]
fn selects_hidden_models_but_only_suggests_visible_names_in_catalog_order() {
    let preset = |slug: &str, visibility| {
        ModelPreset::from(ModelInfo {
            slug: slug.to_string(),
            visibility,
            ..test_model(/*spec*/ None)
        })
    };
    let models = [
        preset("hidden", ModelVisibility::Hide),
        preset("second", ModelVisibility::List),
        preset("first", ModelVisibility::List),
        preset("last", ModelVisibility::List),
    ];
    let find = |requested: &str| find_model(models.iter(), requested, /*max_suggestions*/ 2);
    assert_eq!(find("hidden"), Ok(&models[0]));
    assert_eq!(find("missing"), Err(vec!["second", "first"]));
}

#[test]
fn accepts_exactly_the_advertised_efforts() {
    let supported = [
        ReasoningEffort::High,
        ReasoningEffort::Persistent,
        ReasoningEffort::Custom("future".into()),
    ];
    for effort in &supported {
        assert_eq!(
            ensure_reasoning_effort_supported("test", supported.iter(), effort),
            Ok(())
        );
    }
    assert_eq!(
        ensure_reasoning_effort_supported("test", supported.iter(), &ReasoningEffort::Low),
        Err("Reasoning effort `low` is not supported for model `test`. Supported reasoning efforts: high, persistent, future".into())
    );
    assert_eq!(
        ensure_reasoning_effort_supported("test", std::iter::empty(), &ReasoningEffort::Persistent),
        Err("Reasoning effort `persistent` is not supported for model `test`. Supported reasoning efforts: ".into())
    );
}
