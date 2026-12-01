#![cfg(test)]

use std::sync::Barrier;

use pretty_assertions::assert_eq;

use super::*;

const TEXT: AssistantTextCandidate<'static> = AssistantTextCandidate {
    text: "answer",
    response_id: Some("response-a"),
    item_id: "message",
};

#[test]
fn unspent_watches_can_only_be_taken_by_one_turn() {
    let registration = TurnMilestoneWatches::<()>::new(
        MilestoneWatches {
            assistant_text: Some(AssistantText::new(|_| true)),
            direct_apps_tool_start: None,
        },
        |_| {},
    );
    let watches = registration.take().unwrap();
    assert!(watches.assistant_text().is_some());
    assert!(watches.direct_apps_tool_start().is_none());
    assert!(registration.take().is_none());
}

#[test]
fn concurrent_matching_uris_claim_one_tool_watch_and_leave_text_pending() {
    let watches = TurnMilestoneWatches::<()>::new(
        MilestoneWatches {
            assistant_text: Some(AssistantText::new(|candidate| candidate.text == TEXT.text)),
            direct_apps_tool_start: Some(DirectAppsToolStart::new(|uri| {
                matches!(uri, "app://link-a/send" | "app://link-b/send")
            })),
        },
        |_| {},
    )
    .take()
    .unwrap();

    let tool = watches.direct_apps_tool_start().unwrap();
    assert!(!tool.matches("app://link-a/read"));
    let barrier = Barrier::new(2);
    let attempt = |uri| {
        let matches = tool.matches(uri);
        barrier.wait();
        (matches, matches && tool.try_claim())
    };
    let ((first_match, first_claim), (second_match, second_claim)) = std::thread::scope(|scope| {
        let other = scope.spawn(|| attempt("app://link-b/send"));
        (attempt("app://link-a/send"), other.join().unwrap())
    });
    assert_eq!((first_match, second_match), (true, true));
    assert_ne!(first_claim, second_claim);
    assert!(watches.direct_apps_tool_start().is_none());

    let text = watches.assistant_text().unwrap();
    assert!(text.matches(TEXT));
    assert!(text.try_claim());
    assert!(watches.assistant_text().is_none());
}
