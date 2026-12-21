#![cfg(test)]
//! Exercise both discovery evidence and ranking with synthetic model identities.

use super::*;
use codex_models_manager::bundled_models_response;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::openai_models::ReasoningEffortPreset;
use pretty_assertions::assert_eq;
use test_case::test_case;

fn pair() -> (CatalogModel, ModelInfo) {
    let mut source = bundled_models_response().unwrap().models.remove(0);
    source.slug = "source".into();
    source.priority = 1;
    source.visibility = ModelVisibility::List;
    source.model_specialty = None;
    source.available_access_programs = Some(ModelAccessPrograms {
        cyber: vec![CyberAccessProgram::Standard],
        daybreak_availability: DaybreakAvailability::UnavailableForModel,
        has_unknown_cyber_programs: false,
    });
    source.input_modalities = vec![InputModality::Text];
    source.supported_reasoning_levels = vec![ReasoningEffortPreset {
        effort: ReasoningEffort::Medium,
        description: "Medium".into(),
    }];
    source.context_window = Some(20_000);
    source.effective_context_window_percent = 95;
    source.auto_compact_token_limit = None;
    let mut target = source.clone();
    target.slug = "blue".into();
    target.available_access_programs = Some(ModelAccessPrograms {
        cyber: vec![
            CyberAccessProgram::Standard,
            CyberAccessProgram::DaybreakBlue,
        ],
        daybreak_availability: DaybreakAvailability::Available,
        has_unknown_cyber_programs: false,
    });
    (
        CatalogModel {
            origin: ModelOrigin::Provider,
            model: source.into(),
        },
        target,
    )
}

fn selection(source: &CatalogModel) -> Selection<'_> {
    Selection {
        source,
        program: Some(CyberAccessProgram::Standard),
        saved_choice: SavedDaybreakChoice::Unset,
        effort: Some(&ReasoningEffort::Medium),
        input_tokens: Some(500),
    }
}

#[test]
fn follows_picker_priority_then_stable_order_without_relaxing_live_constraints() {
    let (source, target) = pair();
    let mut first = target.clone();
    first.slug = "default".into();
    first.priority = 0;
    let mut last = target.clone();
    last.slug = "last".into();
    let catalog = vec![
        source.model.as_ref().clone(),
        target.clone(),
        first.clone(),
        last,
    ];
    assert_eq!(
        selection(&source).select(Some(catalog.clone()), Ok),
        Ok(first.clone())
    );
    let mut query = selection(&source);
    query.program = None;
    assert_eq!(
        query.select(Some(catalog), |model| {
            if model.slug == first.slug {
                Err(Skip::IncompatibleSettings)
            } else {
                Ok(model)
            }
        }),
        Ok(target)
    );
}

#[test]
fn reports_the_highest_ranked_rejection_when_all_candidates_fail() {
    let (source, target) = pair();
    let mut preferred = target.clone();
    preferred.slug = "preferred".into();
    preferred.priority = 0;
    preferred.auto_compact_token_limit = Some(500);
    let catalog = vec![source.model.as_ref().clone(), target, preferred];
    assert_eq!(
        selection(&source).select(Some(catalog), |_| Err::<(), _>(Skip::IncompatibleSettings)),
        Err(Skip::ContextLimit)
    );
}

#[test_case(DaybreakAvailability::Default)]
#[test_case(DaybreakAvailability::Available)]
#[test_case(DaybreakAvailability::EnrollmentRequired)]
fn standard_alone_does_not_establish_source_incompatibility(availability: DaybreakAvailability) {
    let (mut source, target) = pair();
    source
        .available_access_programs
        .as_mut()
        .unwrap()
        .daybreak_availability = availability;
    let catalog = vec![source.model.as_ref().clone(), target];
    assert_eq!(
        selection(&source).select(Some(catalog), Ok),
        Err(Skip::SourceIneligible)
    );
}

#[test]
fn rejects_missing_stale_and_ambiguous_access_or_user_opt_out() {
    let (source, target) = pair();
    assert_eq!(
        selection(&source).select(/*catalog*/ None, Ok),
        Err(Skip::AccessUnknown)
    );
    let mut stale = source.model.as_ref().clone();
    stale.available_access_programs = None;
    assert_eq!(
        selection(&source).select(Some(vec![stale, target.clone()]), Ok),
        Err(Skip::AccessUnknown)
    );
    let mut catalog = vec![source.model.as_ref().clone(), target.clone()];
    let mut off = selection(&source);
    off.saved_choice = SavedDaybreakChoice::Off;
    assert_eq!(
        off.select(Some(catalog.clone()), Ok),
        Err(Skip::DaybreakOff)
    );
    let mut explicit = selection(&source);
    explicit.program = Some(CyberAccessProgram::DaybreakRed);
    assert_eq!(
        explicit.select(Some(catalog.clone()), Ok),
        Err(Skip::SourceIneligible)
    );
    catalog.push(target);
    assert_eq!(
        selection(&source).select(Some(catalog), Ok),
        Err(Skip::AccessUnknown)
    );
}

#[test_case(|m| m.available_access_programs = None; "missing access")]
#[test_case(|m| m.available_access_programs.as_mut().unwrap().cyber = vec![CyberAccessProgram::DaybreakRed]; "red only")]
#[test_case(|m| m.available_access_programs.as_mut().unwrap().daybreak_availability = DaybreakAvailability::Default; "unknown")]
#[test_case(|m| m.visibility = ModelVisibility::Hide; "hidden")]
#[test_case(|m| m.model_specialty = Some("cyber".into()); "specialty")]
#[test_case(|m| m.slug = "codex-auto-example".into(); "automatic")]
#[test_case(|m| m.slug = "gpt-daybreak-blue-latest".into(); "alias")]
#[test_case(|m| m.input_modalities.clear(); "no text")]
fn requires_an_ordinary_authorized_target(change: fn(&mut ModelInfo)) {
    let (source, mut target) = pair();
    change(&mut target);
    let catalog = vec![source.model.as_ref().clone(), target];
    assert_eq!(
        selection(&source).select(Some(catalog), Ok),
        Err(Skip::NoEligibleTarget)
    );
}

#[test]
fn both_models_need_room_and_matching_tool_support() {
    let (source, mut target) = pair();
    let mut current = source.model.as_ref().clone();
    current.auto_compact_token_limit = Some(500);
    assert_eq!(
        selection(&source).select(Some(vec![current, target.clone()]), Ok),
        Err(Skip::ContextLimit)
    );
    target.auto_compact_token_limit = Some(500);
    let current = source.model.as_ref().clone();
    assert_eq!(
        selection(&source).select(Some(vec![current.clone(), target.clone()]), Ok),
        Err(Skip::ContextLimit)
    );
    target.auto_compact_token_limit = None;
    target.supports_search_tool = !source.supports_search_tool;
    assert_eq!(
        selection(&source).select(Some(vec![current, target]), Ok),
        Err(Skip::IncompatibleSettings)
    );
}

#[test_case(|m| m.use_responses_lite = !m.use_responses_lite; "responses lite")]
#[test_case(|m| m.deferred_message_user_tools = !m.deferred_message_user_tools; "message namespace")]
fn rejects_a_change_to_the_tool_protocol(change: fn(&mut ModelInfo)) {
    let (source, mut target) = pair();
    change(&mut target);
    let catalog = vec![source.model.as_ref().clone(), target];
    assert_eq!(
        selection(&source).select(Some(catalog), Ok),
        Err(Skip::IncompatibleSettings)
    );
}

#[test]
fn requires_room_for_the_existing_context_and_the_selected_effort() {
    let (source, target) = pair();
    let catalog = vec![source.model.as_ref().clone(), target];
    let mut full = selection(&source);
    full.input_tokens = Some(18_000);
    assert_eq!(
        full.select(Some(catalog.clone()), Ok),
        Err(Skip::ContextLimit)
    );
    let mut forced = selection(&source);
    forced.effort = Some(&ReasoningEffort::High);
    assert_eq!(
        forced.select(Some(catalog), Ok),
        Err(Skip::IncompatibleSettings)
    );
}
