#![cfg(test)]

use super::*;
use crate::session::tests::HeldStepTask;
use crate::session::tests::make_session_and_context_with_auth_and_config_and_rx;
use crate::session::turn_context::NewTurnContextOptions;
use crate::state::TaskKind;
use codex_login::CodexAuth;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use pretty_assertions::assert_eq;
use tokio::sync::Notify;

#[test_case::test_case(Some(CyberAccessProgram::Standard); "explicit standard")]
#[test_case::test_case(None; "omitted")]
#[tokio::test]
async fn prediction_source_records_admission_and_tracks_model_switches(
    program: Option<CyberAccessProgram>,
) {
    let (session, _, _events) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        Vec::new(),
        |config| {
            config.model = Some("gpt-6.2-sol".into());
            config.features.enable(Feature::StepModelSwitching).unwrap();
            config
                .features
                .enable(Feature::DaybreakProgramPropagation)
                .unwrap();
        },
    )
    .await;
    let data = &session.services.thread_extension_data;
    data.insert(Enrollment::Root);
    let id = "source";
    let turn = session
        .new_turn_with_default_settings(
            id.into(),
            NewTurnContextOptions {
                cyber_access_program: program,
                ..Default::default()
            },
        )
        .await;
    assert!(data.get::<PredictionSource>().is_none());
    let finish = Arc::new(Notify::new());
    session
        .spawn_task(
            turn,
            Vec::new(),
            HeldStepTask {
                kind: TaskKind::Regular,
                finish: Arc::clone(&finish),
            },
        )
        .await;
    let source = data.get::<PredictionSource>().expect("admitted source");
    assert_eq!(source.turn_id, id);
    assert_eq!(
        source.selection.as_ref().map(|selection| selection.program),
        program
    );
    // A fork can hold this record across settings changes.
    let bound = source.as_ref().clone();
    for (model, invalidated) in [
        ("gpt-6.2-sol", false),
        ("gpt-6.2-astra", true),
        ("gpt-6.2-sol", true),
    ] {
        let result = session
            .apply_turn_settings(
                id,
                TurnSettingsUpdate {
                    model: Some(model.into()),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(result, TurnSettingsUpdateOutcome::Applied);
        assert_eq!(
            bound.invalidated.is_cancelled(),
            invalidated && program.is_some()
        );
    }
    finish.notify_one();
}
