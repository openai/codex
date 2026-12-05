#![cfg(test)]

use super::web_run_description;
use pretty_assertions::assert_eq;

#[test]
fn defaults_to_compact_unless_the_slug_contains_a_listed_model_name() {
    let without_literature =
        |slug| web_run_description(slug, /*supports_literature_search*/ false);
    let legacy = without_literature(Some("gpt-6.1-sol"));
    let compact = without_literature(None);
    assert!(legacy.contains("## Examples"));
    assert!(legacy.contains("## Usage hints"));
    assert!(compact.contains("<situations_where_you_must_browse>"));
    assert!(!compact.contains("## Examples"));
    assert!(!compact.contains("## Usage hints"));

    let response_guidance = |prompt: &'static str| {
        prompt
            .split_once("## Citations")
            .expect("citation guidance")
            .1
    };
    assert_eq!(response_guidance(legacy), response_guidance(compact));

    for slug in [
        "gpt-next",
        "codex_alpha:preview",
        "unknown",
        "openai.gpt-5.5",
        "gpt-6.1",
        "gpt-6.0-sol",
        "gpt-6.2-astra-priority",
        "gpt-6.10-sol",
        "global.openai.gpt-6.2-sol",
    ] {
        assert_eq!(without_literature(Some(slug)), compact, "{slug}");
    }
    for slug in [
        "gpt-5.6-luna",
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-6-astra",
        "gpt-6-luna",
        "gpt-6-sol",
        "gpt-6.1-sol-priority",
        "openai/gpt-6.1-terra",
        "global.openai.gpt-6.1-sol",
        "codex_alpha:gpt-6.1-sol:preview",
    ] {
        assert_eq!(without_literature(Some(slug)), legacy, "{slug}");
    }
}

#[test]
fn only_compact_models_with_literature_search_get_full_text_guidance() {
    let with_literature =
        |slug| web_run_description(slug, /*supports_literature_search*/ true);
    let without_literature =
        |slug| web_run_description(slug, /*supports_literature_search*/ false);
    for slug in [Some("gpt-5.6-sol"), Some("global.openai.gpt-6.1-sol")] {
        assert_eq!(with_literature(slug), without_literature(slug));
    }

    let slug = Some("gpt-next");
    let compact = without_literature(slug);
    assert!(!compact.contains("literature_search_query"));
    let guidance = with_literature(slug)
        .strip_prefix(compact)
        .expect("literature guidance follows the compact instructions");
    assert!(guidance.contains("literature_search_query also searches the full text"));
    assert_eq!(with_literature(Some("gpt-6.2-sol")), with_literature(slug));
}
