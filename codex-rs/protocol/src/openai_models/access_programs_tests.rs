#![cfg(test)]

use super::DaybreakAvailability;
use super::ModelAccessPrograms;
use super::SavedDaybreakChoice;
use crate::turn_input::CyberAccessProgram;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn unknown_programs_do_not_hide_known_choices_or_change_the_wire_shape() {
    let programs: ModelAccessPrograms = serde_json::from_value(json!({
        "cyber": ["standard", "future_program"],
        "daybreak_availability": "unavailable_for_model",
        "has_unknown_cyber_programs": false,
    }))
    .expect("accept future programs");
    assert!(programs.has_unknown_cyber_programs);
    assert_eq!(programs.standard(), Some(CyberAccessProgram::Standard));
    assert_eq!(programs.daybreak(), None);
    assert_eq!(
        serde_json::to_value(programs).expect("serialize recognized choices"),
        json!({"cyber": ["standard"], "daybreak_availability": "unavailable_for_model"})
    );
}

#[test]
fn selects_only_advertised_programs_with_blue_preferred() {
    use CyberAccessProgram::*;
    for (cyber, expected_daybreak, expected_standard) in [
        (
            vec![Standard, DaybreakRed, DaybreakBlue],
            Some(DaybreakBlue),
            Some(Standard),
        ),
        (vec![DaybreakRed], Some(DaybreakRed), None),
        (vec![Standard], None, Some(Standard)),
        (vec![], None, None),
    ] {
        for availability in [
            DaybreakAvailability::Available,
            DaybreakAvailability::EnrollmentRequired,
            DaybreakAvailability::UnavailableForModel,
            DaybreakAvailability::Default,
        ] {
            let programs = ModelAccessPrograms {
                cyber: cyber.clone(),
                daybreak_availability: availability,
                has_unknown_cyber_programs: false,
            };
            assert_eq!(
                (
                    programs.daybreak(),
                    programs.standard(),
                    programs.select_saved(SavedDaybreakChoice::from(Some(true))),
                    programs.select_saved(SavedDaybreakChoice::from(Some(false))),
                    programs.select_saved(SavedDaybreakChoice::from(/* enabled */ None)),
                ),
                (
                    expected_daybreak,
                    expected_standard,
                    expected_daybreak,
                    expected_standard,
                    None,
                )
            );
        }
    }
}
