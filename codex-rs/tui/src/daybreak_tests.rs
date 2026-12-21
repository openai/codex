use super::*;
use codex_protocol::openai_models::ModelAccessPrograms;
use pretty_assertions::assert_eq;

#[test]
fn turn_program_uses_catalog_and_preserves_legacy_models() {
    let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    model.available_access_programs = Some(ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![
            CyberAccessProgram::Standard,
            CyberAccessProgram::DaybreakBlue,
        ],
    });
    let models = vec![model.clone()];
    for (name, enabled, expected) in [
        (
            model.model.as_str(),
            true,
            Some(CyberAccessProgram::DaybreakBlue),
        ),
        (
            model.model.as_str(),
            false,
            Some(CyberAccessProgram::Standard),
        ),
        ("unlisted-model", false, None),
        ("unlisted-model", true, None),
    ] {
        assert_eq!(
            program_for_turn(&models, name, /*eligible_account*/ true, enabled),
            Ok(expected)
        );
    }
    assert!(
        program_for_turn(
            &models,
            &model.model,
            /*eligible_account*/ false,
            /*enabled*/ true
        )
        .is_err()
    );
    for (programs, rejects) in [
        (None, false),
        (Some(vec![]), false),
        (Some(vec![CyberAccessProgram::Standard]), true),
    ] {
        model.available_access_programs = programs.map(|cyber| ModelAccessPrograms {
            cyber,
            daybreak_availability: Default::default(),
            has_unknown_cyber_programs: false,
        });
        let result = program_for_turn(
            std::slice::from_ref(&model),
            &model.model,
            /*eligible_account*/ true,
            /*enabled*/ true,
        );
        if rejects {
            assert!(result.is_err());
        } else {
            assert_eq!(result, Ok(None));
        }
    }
}

#[test]
fn refusal_guidance_uses_the_model_catalog() {
    let mut model = crate::test_support::TEST_MODEL_PRESETS[0].clone();
    model.available_access_programs = Some(ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![CyberAccessProgram::Standard],
    });
    for (name, expected) in [
        ("gpt-5.6-sol", Notice::Apply),
        ("gpt-6-astra", Notice::Astra),
        ("gpt-6-astra-wm", Notice::Astra),
    ] {
        model.model = name.into();
        assert_eq!(
            notice_for_setting(
                std::slice::from_ref(&model),
                name,
                /*enabled*/ false,
                /*can_switch_model*/ true,
            ),
            expected
        );
    }
    model
        .available_access_programs
        .as_mut()
        .unwrap()
        .cyber
        .push(CyberAccessProgram::DaybreakBlue);
    assert_eq!(
        notice_for_setting(
            std::slice::from_ref(&model),
            &model.model,
            /*enabled*/ false,
            /*can_switch_model*/ true,
        ),
        Notice::Disabled
    );
    assert_eq!(
        notice_for_setting(
            std::slice::from_ref(&model),
            &model.model,
            /*enabled*/ true,
            /*can_switch_model*/ true,
        ),
        Notice::Enabled
    );
    model.available_access_programs.as_mut().unwrap().cyber =
        vec![CyberAccessProgram::DaybreakBlue];
    assert_eq!(
        notice_for_setting(
            std::slice::from_ref(&model),
            &model.model,
            /*enabled*/ false,
            /*can_switch_model*/ true
        ),
        Notice::Disabled
    );
    let mut other = model.clone();
    other.show_in_picker = true;
    other.model_specialty = None;
    model.model = "gpt-5.6-sol".into();
    model.available_access_programs.as_mut().unwrap().cyber = vec![CyberAccessProgram::Standard];
    assert_eq!(
        notice_for_setting(
            &[model.clone(), other.clone()],
            &model.model,
            /*enabled*/ false,
            /*can_switch_model*/ true
        ),
        Notice::SwitchModel(other.model.clone())
    );
    let mut preferred = other.clone();
    other.is_default = false;
    preferred.model = "preferred".into();
    preferred.is_default = true;
    let mut hidden = preferred.clone();
    hidden.show_in_picker = false;
    hidden.model = "hidden".into();
    let mut auto = preferred.clone();
    auto.model = "auto".into();
    let mut red = preferred.clone();
    red.model = "red".into();
    red.available_access_programs.as_mut().unwrap().cyber = vec![CyberAccessProgram::DaybreakRed];
    let mut models = vec![model.clone(), hidden, auto, red];
    let notice = |models: &[ModelPreset], enabled| {
        notice_for_setting(
            models,
            &model.model,
            enabled,
            /*can_switch_model*/ true,
        )
    };
    assert_eq!(notice(&models, /*enabled*/ false), Notice::Apply);
    models.extend([other, preferred]);
    for enabled in [false, true] {
        assert_eq!(
            notice(&models, enabled),
            Notice::SwitchModel("preferred".into())
        );
    }
    assert_eq!(
        notice_for_setting(
            &models,
            &model.model,
            /*enabled*/ false,
            /*can_switch_model*/ false
        ),
        Notice::Apply
    );
    models[0].available_access_programs = None;
    assert_eq!(notice(&models, /*enabled*/ false), Notice::Apply);
    assert_eq!(
        notice_for_setting(
            &[],
            "gpt-6-astra",
            /*enabled*/ false,
            /*can_switch_model*/ true
        ),
        Notice::Apply
    );
}
