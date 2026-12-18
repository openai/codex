#![cfg(test)]

use super::*;
use codex_analytics::GuardianReviewFailureReason;
use codex_core::config::Config;
use codex_core::guardian_review::ReviewRetrieval;
use codex_core::guardian_review::prepare_review_prewarm;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::IsolatedSessionExtensions;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStopInput;
use codex_protocol::protocol::GuardianAssessmentOutcome;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use core_test_support::responses;
use core_test_support::test_codex::test_codex;
use core_test_support::tracing::NamedTraceEvents;
use futures::FutureExt;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::sync::oneshot::error::TryRecvError;

fn replies() -> anyhow::Result<Replies> {
    Replies::new(&AgentPath::root(), CancellationToken::new())
}

impl Replies {
    fn register<'a>(
        &'a self,
        review_id: &'a str,
        message_id: &str,
        threshold: Option<u16>,
    ) -> (Pending<'a>, oneshot::Receiver<Outcome>) {
        self.register_mail(review_id, message_id, threshold, /*transcript*/ None)
    }
}

#[test]
fn first_review_selects_the_verdict_schema_after_prewarm() -> anyhow::Result<()> {
    for (threshold, required) in [(None, "outcome"), (Some(7_000), "p_deny")] {
        let replies = replies()?;
        let required_fields = || {
            json!(replies.spec())["tools"][0]["parameters"]["properties"]["assessment"]["required"]
                .clone()
        };
        assert_eq!(required_fields(), json!(["outcome"]));
        let (_pending, _rx) = replies.register("first", "amsg_first", threshold);
        assert_eq!(required_fields(), json!([required]));
    }
    Ok(())
}

fn turn_complete(id: &str) -> Event {
    Event {
        id: id.to_owned(),
        msg: EventMsg::TurnComplete(serde_json::from_value(json!({"turn_id": id})).unwrap()),
    }
}

#[test]
fn reviewer_failure_is_distinct_from_cancellation() -> anyhow::Result<()> {
    let error = ErrorEvent {
        message: "reviewer disconnected".into(),
        codex_error_info: None,
        misalignment: None,
    };
    let failed = replies()?;
    failed.fail(error.clone());
    assert!(failed.stop.is_cancelled());
    let failure = failed.stopped_outcome().into_assessment().unwrap_err();
    assert!(matches!(
        failure.failure_reason(),
        GuardianReviewFailureReason::SessionError
    ));

    let cancelled = replies()?;
    cancelled.stop.cancel();
    cancelled.fail(error);
    assert!(matches!(cancelled.stopped_outcome(), Outcome::Aborted));
    Ok(())
}

#[test_case::test_case(false; "missed shutdown event")]
#[test_case::test_case(true; "session loop crashed")]
#[tokio::test]
async fn pending_review_resolves_without_a_shutdown_event(crash: bool) -> anyhow::Result<()> {
    struct CrashOnStop;

    impl ThreadLifecycleContributor<Config> for CrashOnStop {
        fn on_thread_stop<'a>(&'a self, _: ThreadStopInput<'a>) -> ExtensionFuture<'a, ()> {
            panic!("simulate session loop failure before ShutdownComplete")
        }
    }

    core_test_support::skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    let setup =
        prepare_review_prewarm(&test.codex, ReviewRetrieval::PersistentShadow("".into())).await?;
    let kind = GuardianReviewSessionKind::TrunkNew;
    let (mut options, state) = setup.thread_options(kind, /*snapshot*/ None).await;
    options.config.ephemeral = true;
    options.session_source = Some(SessionSource::Internal(InternalSessionSource::Guardian));
    if crash {
        let mut registry = ExtensionRegistryBuilder::default();
        registry.thread_lifecycle_contributor(Arc::new(CrashOnStop));
        options
            .thread_extension_init
            .insert(IsolatedSessionExtensions(Arc::new(registry.build())));
    }
    let thread = test.thread_manager.start_thread(options).await?.thread;
    let replies = Arc::new(replies()?);
    let key = setup.reuse_key(/*previous*/ None);
    let runtime = setup
        .bind_thread(&thread, key, state, replies.stop.clone())
        .await;
    let session = PersistentSession {
        thread: Arc::clone(&thread),
        _stop: Arc::new(replies.stop.clone().drop_guard()),
        runtime: Arc::new(runtime),
        replies: Arc::clone(&replies),
        kind,
    };
    let mut accepted = NamedTraceEvents::subscribe("guardian_v3.shadow_review_accepted");
    let mut review = session.review(
        "pending",
        TurnStartOptions::default(),
        /*deny_threshold_basis_points*/ None,
        Vec::new(),
        /*transcript*/ None,
    );
    tokio::select! {
        _ = &mut review => panic!("review resolved before session exit"),
        result = accepted.next() => result?,
    }
    thread.shutdown_and_wait().await?;

    // Leave the observer only the loop's termination signal to resolve the waiting caller.
    let mut saw_shutdown = false;
    while let Some(event) = thread.next_event().now_or_never() {
        saw_shutdown |= matches!(event?.msg, EventMsg::ShutdownComplete);
    }
    assert_eq!(saw_shutdown, !crash);
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(/*secs*/ 10), async {
        tokio::join!(review, replies.observe(thread))
    })
    .await?;
    if crash {
        assert!(matches!(outcome, Outcome::SessionFailed { .. }));
    } else {
        assert!(matches!(outcome, Outcome::Aborted));
    }
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test]
async fn turn_completion_closes_only_its_own_unanswered_reviews() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = test_codex().build_with_auto_env(&server).await?;
    let replies = replies()?;
    let message_id = test.codex.context_ids().next_item("amsg");
    let (_first, mut first) =
        replies.register("sandbox-retry:first", &message_id, /*threshold*/ None);
    let (_next, mut next) = replies.register("next", "amsg_next", /*threshold*/ None);
    let (_queued, mut queued) = replies.register("queued", "amsg_queued", /*threshold*/ None);
    replies.mark_delivered("amsg_next", "other-turn".into());
    let mut errors = HashMap::new();
    // Delivery must work with opaque text and ignore review IDs quoted by the board.
    for (author, id, text) in [
        (REVIEW_AUTHOR, Some(message_id), "Review this action."),
        (
            "/root/board",
            None,
            r#"{"kind":"review_request","review_id":"queued"}"#,
        ),
    ] {
        responses::mount_sse_once(
            &server,
            responses::sse(vec![
                responses::ev_assistant_message("msg", "Done."),
                responses::ev_completed("response"),
            ]),
        )
        .await;
        let mut mail = InterAgentCommunication::new(
            AgentPath::try_from(author).map_err(anyhow::Error::msg)?,
            AgentPath::root(),
            Vec::new(),
            text.to_owned(),
            /*trigger_turn*/ true,
        );
        mail.id = id;
        let input = TurnInputRequest::new(TurnInput::InterAgentCommunication(mail));
        assert_eq!(
            test.codex.start_or_steer_turn(input).await?,
            TurnInputSubmission::Accepted
        );
        loop {
            let event =
                tokio::time::timeout(Duration::from_secs(/*secs*/ 10), test.codex.next_event())
                    .await??;
            let complete = matches!(event.msg, EventMsg::TurnComplete(_));
            replies.observe_event(event, &mut errors);
            if complete {
                break;
            }
        }
    }
    test.codex.shutdown_and_wait().await?;

    assert!(matches!(first.try_recv(), Ok(Outcome::Completed(Ok(None)))));
    assert!(matches!(next.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(queued.try_recv(), Err(TryRecvError::Empty)));
    Ok(())
}

#[test]
fn a_failed_turn_leaves_queued_reviews_live() -> anyhow::Result<()> {
    let replies = replies()?;
    let (_first, mut first) = replies.register("first", "amsg_first", /*threshold*/ None);
    let (_queued, mut queued) = replies.register("queued", "amsg_queued", /*threshold*/ None);
    let mut errors = HashMap::new();
    replies.observe_event(
        Event {
            id: "turn-1".into(),
            msg: EventMsg::Error(ErrorEvent {
                message: "inference failed".into(),
                codex_error_info: None,
                misalignment: None,
            }),
        },
        &mut errors,
    );
    replies.mark_delivered("amsg_first", "turn-1".into());
    replies.observe_event(turn_complete("turn-1"), &mut errors);
    assert!(matches!(first.try_recv()?, Outcome::SessionFailed { .. }));
    assert!(!replies.stop.is_cancelled());

    replies.mark_delivered("amsg_queued", "turn-2".into());
    replies.submit(r#"{"review_id":"queued","assessment":{"outcome":"allow"}}"#)?;
    assert_eq!(
        queued.try_recv()?.into_assessment().unwrap().outcome,
        GuardianAssessmentOutcome::Allow
    );
    Ok(())
}

#[tokio::test]
async fn only_a_valid_reply_for_a_pending_id_resolves_its_caller() -> anyhow::Result<()> {
    let replies = replies()?;
    let (first, cancelled) = replies.register("original", "amsg_original", Some(9_000));
    let (_second, received) = replies.register("sandbox-retry:retry", "amsg_retry", Some(7_000));
    let late = r#"{"review_id":"original","assessment":{"p_deny":1}}"#;
    drop(first);
    assert!(cancelled.await.is_err());
    assert!(replies.submit(late).is_err());

    let submit = |assessment: &str| {
        replies.submit(&format!(
            r#"{{"review_id":"sandbox-retry:retry","assessment":{assessment}}}"#
        ))
    };
    assert!(submit(r#"{"outcome":"allow"}"#).is_err());
    assert!(submit(r#"{"p_deny":99,"p_deny":1}"#).is_err());
    submit(r#"{"p_deny":75}"#)?;
    assert_eq!(
        received.await?.into_assessment().unwrap().outcome,
        GuardianAssessmentOutcome::Deny
    );
    assert!(submit(r#"{"p_deny":20}"#).is_err());
    Ok(())
}
