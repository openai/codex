#![cfg(test)]
//! A terminal event is pending. Keep the slot and its prompts available to late replies.

use super::*;

pub(crate) fn leave_finishing(turn: &mut ActiveTurn, context: &TurnContext) {
    assert!(matches!(turn.phase, Phase::Preparing { turn_id: None, .. }));
    // The fixture has no writer. Only terminal publication is pending.
    let recorded = CancellationToken::new();
    recorded.cancel();
    turn.phase = Phase::Finishing {
        admission: TurnAdmissionState::Admitted {
            turn_id: context.sub_id.clone(),
        },
        recorded,
    };
}
