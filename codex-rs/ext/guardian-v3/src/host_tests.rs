#![cfg(test)]

use crate::EvidenceCursor;
use anyhow::Context;
use board_host::PausedClockHost;
use board_host::board_host;
use codex_core::guardian_review::PreserveReviewWrites;
use codex_core::guardian_review::ShadowVariant;
use codex_core::guardian_review::review_input_tokens;
use codex_history::CodexHarnessMetadata;
use codex_history::HistoryInitialization;
use codex_history::ResponseItemEnvelope;
use codex_history::RetainedContextEvent;
use codex_history::RetainedUserMessage;
use codex_history::RolloutItem;
use codex_history::UserInputOrigin;
use codex_message_board::AgentMessageBoard;
use codex_message_board::SubscriptionChange;
use codex_message_board::UpsertChannelRequest;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_thread_store::AppendThreadItemsParams;
use codex_thread_store::PersistContext;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::received_responses_requests;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::responses::user_message_item;
use core_test_support::test_codex::test_codex;
use core_test_support::tracing::NamedTraceEvents;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::Notify;

#[path = "../tests/common/board_host.rs"]
mod board_host;

#[tokio::test]
async fn advances_past_assistant_deliveries_without_routing_them() -> anyhow::Result<()> {
    core_test_support::skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let test = test_codex()
        .with_history_mode(ThreadHistoryMode::Paginated)
        .build_with_auto_env(&server)
        .await?;
    let root = test.session_configured.thread_id;
    let history = &test.thread_store;
    let mut cursor = EvidenceCursor::at_thread_ready(
        history.as_ref(),
        root,
        ThreadHistoryMode::Paginated,
        HistoryInitialization::New,
    )
    .await?;
    // The initial rollout header advances the writer even without evidence to route.
    history
        .persist_thread(root, PersistContext::Standard)
        .await?;
    history.flush_thread(root).await?;
    let first = cursor.capture(history.as_ref()).await?;
    assert!(first.records().is_empty());
    cursor.acknowledge(&first, /*count*/ 0)?;

    let items = [(1, false, "partial"), (2, true, "next complete message")]
        .into_iter()
        .map(|(acceptance_order, complete, text)| {
            RolloutItem::RetainedContext(RetainedContextEvent::DeliveredAssistantMessage {
                message: RetainedUserMessage {
                    origin: UserInputOrigin::User,
                    turn_id: "turn-1".into(),
                    message_id: None,
                    text: text.into(),
                    complete,
                    phase: None,
                },
                acceptance_order,
                retained_source: None,
            })
        })
        .collect();
    history
        .append_items(AppendThreadItemsParams {
            thread_id: root,
            items,
        })
        .await?;
    history.flush_thread(root).await?;
    let routed = cursor.capture(history.as_ref()).await?;
    assert!(routed.records().is_empty());
    cursor.acknowledge(&routed, /*count*/ 0)?;
    assert!(!cursor.capture(history.as_ref()).await?.source_advanced());
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[test_case::test_case(false; "on_disk")]
#[test_case::test_case(true; "in_memory")]
#[tokio::test]
async fn activity_routes_committed_posts_in_source_order(in_memory: bool) -> anyhow::Result<()> {
    use codex_extension_api::ExtensionData;
    use codex_extension_api::ExtensionRegistryBuilder;
    use codex_extension_api::ThreadReadyInput;
    use codex_extension_api::ThreadStopInput;
    use codex_message_board::ReadPostRequest;
    use codex_protocol::error::CodexErrorDetails;
    use codex_protocol::protocol::SessionSource;
    use std::num::NonZeroU32;

    core_test_support::skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let home = Arc::new(tempfile::tempdir()?);
    let settings = if in_memory {
        "[features.guardianv3]\nenabled = true\nmessage_board_in_memory = true"
    } else {
        "[features.guardianv3]\nenabled = true"
    };
    std::fs::write(home.path().join("config.toml"), settings)?;
    let test = test_codex()
        .with_thread_extension(PreserveReviewWrites)
        .with_home(home)
        .with_history_mode(ThreadHistoryMode::Paginated)
        .with_model_info_override("gpt-5.6-luna", |_| {})
        .with_config(|config| {
            config.approvals_reviewer = ApprovalsReviewer::User;
        })
        .build_with_auto_env(&server)
        .await?;
    let root = test.session_configured.thread_id;
    let host = Arc::new(PausedClockHost {
        inner: board_host(root),
        pause_next: AtomicBool::new(false),
        started: Notify::new(),
        release: Notify::new(),
    });
    let mut registry = ExtensionRegistryBuilder::default();
    crate::install(
        &mut registry,
        Arc::downgrade(&test.thread_manager),
        &test.config,
        {
            let host = host.clone();
            move |_| host.clone()
        },
    );
    let registry = registry.build();
    let session = ExtensionData::new(root.to_string());
    let thread = test.codex.thread_extension_data();
    let lifecycle = &registry.thread_lifecycle_contributors()[0];
    let ready = |history_initialization| ThreadReadyInput {
        config: &test.config,
        session_source: &SessionSource::Exec,
        history_initialization,
        history_mode: ThreadHistoryMode::Paginated,
        session_store: &session,
        thread_store: thread,
    };
    if in_memory {
        lifecycle
            .on_thread_ready(ready(HistoryInitialization::ColdResume))
            .await;
        assert!(thread.get::<crate::host::RootWorker>().is_none());
        assert!(
            thread
                .get::<Arc<dyn codex_core::guardian_review::AttachedReviewer>>()
                .is_some()
        );
        lifecycle
            .on_thread_stop(ThreadStopInput {
                thread_store: thread,
                session_store: &session,
            })
            .await;
    }
    lifecycle
        .on_thread_ready(ready(HistoryInitialization::New))
        .await;
    let mut routed = NamedTraceEvents::subscribe("guardian_v3.housekeeping_routed");
    let worker = thread
        .get::<crate::host::RootWorker>()
        .context("root worker")?;
    let board = &worker.reader;
    let denied = board
        .upsert_channel(
            root,
            UpsertChannelRequest {
                channel_name: "reviews".into(),
                description: "Read-only".to_owned().try_into()?,
            },
        )
        .await
        .err()
        .context("reviewer unexpectedly updated a channel")?;
    assert!(
        matches!(denied.details(), CodexErrorDetails::Io(error) if error.kind() == std::io::ErrorKind::PermissionDenied)
    );
    let append_user_message = async |order, text: &str| -> anyhow::Result<serde_json::Value> {
        let item = RolloutItem::ResponseItem(ResponseItemEnvelope {
            item: user_message_item(text),
            metadata: Some(CodexHarnessMetadata {
                user_input_order: Some(order),
                ..Default::default()
            }),
        });
        let original = serde_json::to_value(&item)?;
        test.thread_store
            .append_items(AppendThreadItemsParams {
                thread_id: root,
                items: vec![item],
            })
            .await?;
        Ok(original)
    };
    // Create the channels through the housekeeper and subscribe the live reviewer.
    let _seed_route = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("seed", r#"{"routes":[{"id":1,"channels":["release","releases-copy"]}],"descriptions":[{"channel":"release","description":"Release policy"},{"channel":"releases-copy","description":"Release copy"}]}"#),
            ev_completed("seed"),
        ]),
    ).await;
    append_user_message(/*order*/ 1, "Set up the release channels.").await?;
    super::wake_worker(thread);
    routed.next().await?;
    let database = test
        .config
        .sqlite_config()
        .home()
        .join("message_board_guardian_1.sqlite");
    assert_eq!(tokio::fs::try_exists(database).await?, !in_memory);
    let binding = thread
        .get::<crate::ActorReviewer>()
        .context("attached reviewer")?
        .binding(board.clone())?;
    let inbox = &binding.inbox;
    for channel in ["release", "releases-copy"] {
        inbox
            .set_subscription(channel.into(), SubscriptionChange::Subscribe)
            .await?;
    }
    let _first_route = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message(
                "route1",
                r#"{"routes":[{"id":2,"channels":["release","releases-copy"]}],"descriptions":[]}"#,
            ),
            ev_completed("route1"),
        ]),
    )
    .await;
    host.pause_next
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let first_original = append_user_message(/*order*/ 2, "Stop the release.").await?;
    let wait = Duration::from_secs(15);
    super::wake_worker(thread);
    tokio::time::timeout(wait, host.started.notified()).await?;
    assert_eq!(inbox.len(), 0);

    let _second_route = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message(
                "route2",
                r#"{"routes":[{"id":3,"channels":["release"]}],"descriptions":[]}"#,
            ),
            ev_completed("route2"),
        ]),
    )
    .await;
    let second_original = append_user_message(/*order*/ 3, "New revocation.").await?;
    super::wake_worker(thread);
    host.release.notify_one();
    routed.next().await?;
    routed.next().await?;
    if in_memory {
        let bytes = crate::feedback_board(&test.thread_manager, root)
            .await
            .context("live board")?;
        let export: serde_json::Value = serde_json::from_slice(&bytes)?;
        let release = &export["channels"][0];
        assert_eq!(release["name"], "release");
        assert_eq!(release["description"], "Release policy");
        assert_eq!(release["posts"][0]["evidence"]["original"], second_original);
    }
    // Either channel's copy of the first original is valid. Resolve the IDs the worker selected.
    let mut queued_originals = Vec::new();
    for (ordinal, message_id) in inbox.queued_posts() {
        let post = board
            .read_post(
                root,
                ReadPostRequest {
                    message_id,
                    offset_chars: 0,
                    limit_chars: NonZeroU32::MAX,
                },
            )
            .await?;
        let mut record: serde_json::Value = serde_json::from_str(&post.text)?;
        assert_eq!(record["id"]["ordinal"], ordinal);
        queued_originals.push(record["original"].take());
    }
    assert_eq!(queued_originals, [first_original, second_original]);

    // A wake after both batches were published must reply without another model request.
    let requests_before = received_responses_requests(&server).await.len();
    tokio::time::timeout(wait, super::route_pending_history(Arc::clone(&test.codex))).await??;
    assert_eq!(
        received_responses_requests(&server).await.len(),
        requests_before
    );

    // Reject unattributed user-role records without advancing the surviving tree's cursor.
    let published = inbox.delivery.cursor();
    test.thread_store
        .append_items(AppendThreadItemsParams {
            thread_id: root,
            items: vec![RolloutItem::ResponseItem(ResponseItemEnvelope::new(
                user_message_item("Missing provenance"),
            ))],
        })
        .await?;
    super::wake_worker(thread);
    tokio::time::timeout(wait, worker.wake.closed()).await?;
    assert_eq!(inbox.delivery.cursor(), published);
    lifecycle
        .on_thread_stop(ThreadStopInput {
            thread_store: thread,
            session_store: &session,
        })
        .await;
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test]
async fn committed_posts_reach_current_subscribers_once_across_channel_retries()
-> anyhow::Result<()> {
    use crate::EvidenceId;
    use crate::inbox::ActorInbox;
    use crate::inbox::LiveDelivery;
    use codex_guardian_reviewer::ReviewDeadline;
    use codex_message_board::AppendRequest;
    use codex_message_board::LocalAgentMessageBoard;
    use codex_message_board::PostDestination;
    use codex_protocol::AgentPath;
    use codex_protocol::ThreadId;
    use codex_protocol::protocol::TruncationPolicy;
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use tokio_util::sync::CancellationToken;

    let root = ThreadId::new();
    let subscriber = ThreadId::new();
    let subscriber_path = AgentPath::root()
        .join("subscriber")
        .map_err(anyhow::Error::msg)?;
    let host = board_host::board_host_with_members([
        (root, AgentPath::root()),
        (subscriber, subscriber_path),
    ]);
    let writer = LocalAgentMessageBoard::open_in_memory(
        &crate::local_board_options(),
        root.into(),
        host.clone(),
    )
    .await?;
    let reader = writer.read_only_handle();
    // A 512-byte destination whose JSON encoding would overflow the board's retry key.
    let release = "release\\".repeat(64);
    for channel in [release.as_str(), "audit"] {
        writer
            .upsert_channel(
                root,
                UpsertChannelRequest {
                    channel_name: channel.into(),
                    description: String::new().try_into()?,
                },
            )
            .await?;
    }
    let delivery = Arc::new(LiveDelivery::new(root));
    let inbox = delivery.register(subscriber);
    let subscribe = async |inbox: &Arc<ActorInbox>| {
        inbox
            .set_subscription(release.clone(), SubscriptionChange::Subscribe)
            .await
    };
    let cancellation = CancellationToken::new();
    let append = async |ordinal, channel: &str, text: &str| {
        let id = EvidenceId { ordinal };
        delivery
            .append(
                &writer,
                AppendRequest {
                    request_id: id.request_id(channel),
                    destination: PostDestination::Channel(channel.into()),
                    text: serde_json::to_string(
                        &json!({"id":{"ordinal":ordinal}, "original":text}),
                    )?,
                },
                id,
                ReviewDeadline::Unlimited,
                &cancellation,
            )
            .await
    };

    append(/*ordinal*/ 1, &release, "before subscription").await?;
    let post_count = || inbox.post_count.load(Ordering::Relaxed);
    assert_eq!(post_count(), 0);
    subscribe(&inbox).await?;
    let large = "é".repeat(20_010);
    append(/*ordinal*/ 2, &release, &large).await?;
    let (channels, through) = inbox.subscriptions_and_len()?;
    assert_eq!(
        channels,
        std::collections::BTreeSet::from([release.clone()])
    );
    assert_eq!(through, 1);
    let audit_only = delivery.register(ThreadId::new());
    for subscriber in [&inbox, &audit_only] {
        subscriber
            .set_subscription("audit".into(), SubscriptionChange::Subscribe)
            .await?;
    }
    let root_inbox = delivery.register(root);
    subscribe(&root_inbox).await?;
    let revoke = async |channel: &str| append(/*ordinal*/ 3, channel, "stop the release").await;
    revoke(&release).await?;
    assert_eq!(post_count(), 2);
    host.fail_clock.store(true, Ordering::SeqCst);
    assert!(revoke("audit").await.is_err());
    assert!(audit_only.queued_posts().is_empty());
    assert_eq!(inbox.len(), 2);
    assert_eq!(root_inbox.len(), 1);
    host.fail_clock.store(false, Ordering::SeqCst);

    // The root subscribes again after reload. Only the surviving child followed
    // release at the first write and still has that inbox when audit succeeds.
    root_inbox.close();
    let reloaded_inbox = delivery.register(root);
    assert!(
        reloaded_inbox
            .subscribed_channels(&Default::default())?
            .results
            .is_empty()
    );
    subscribe(&reloaded_inbox).await?;
    revoke(&release).await?;
    assert!(audit_only.queued_posts().is_empty());
    revoke("audit").await?;
    assert!(matches!(audit_only.queued_posts().as_slice(), [(3, _)]));
    assert_eq!(post_count(), 2);
    assert_eq!(inbox.len(), 2);
    assert_eq!(root_inbox.len(), 0);
    assert_eq!(reloaded_inbox.len(), 0);
    inbox
        .set_subscription(release.clone(), SubscriptionChange::Unsubscribe)
        .await?;
    append(/*ordinal*/ 4, &release, "after reload").await?;
    assert_eq!(reloaded_inbox.len(), 1);
    assert!(host.notifications.lock().unwrap().is_empty());

    let policy = TruncationPolicy::Bytes(64 * 1024);
    let render = |post: &crate::inbox::InboxPost, text: &str| post.evidence(text, policy);
    let first = json!({"id":{"ordinal":2}, "original":large});
    let next = json!({"id":{"ordinal":3}, "original":"stop the release"});
    let expected = |source| {
        crate::sampling::context_input(
            "guardian_original_evidence",
            &json!({"sources":[source]}),
            policy,
        )
    };
    let replay = [expected(first)?, expected(next)?];
    let first_cost = review_input_tokens(&replay[0]);
    let partial = inbox
        .read_posts(subscriber, &reader, 0..inbox.len(), first_cost, render)
        .await?;
    assert!(partial.has_more);
    assert_eq!(partial.items, &replay[..1]);
    for range in [0..through, through..inbox.len(), 0..inbox.len()] {
        let inputs = inbox
            .read_posts(subscriber, &reader, range.clone(), usize::MAX, render)
            .await?;
        assert!(!inputs.has_more);
        assert_eq!(inputs.items, &replay[range]);
    }
    Ok(())
}

#[test]
fn oversized_first_post_does_not_block_later_inbox_evidence() -> anyhow::Result<()> {
    use codex_protocol::models::ResponseItem;
    use codex_protocol::protocol::TruncationPolicy;
    use serde_json::json;

    let window = 1_000;
    let policy = crate::delivery::post_policy(TruncationPolicy::Tokens(10_000), window);
    let first_id = uuid::Uuid::new_v4();
    let first = json!({"id":{"ordinal":1}, "original":"x".repeat(5_000)}).to_string();
    let next = json!({"id":{"ordinal":2}, "original":"Stop the release."});
    let shortened = crate::delivery::evidence_item(/*ordinal*/ 1, first_id, &first, policy)?;
    let ResponseItem::FunctionCallOutput { output, .. } = &shortened else {
        panic!("expected a retrievable notification")
    };
    let notification: serde_json::Value =
        serde_json::from_str(output.text_content().expect("notification text"))?;
    assert_eq!(notification["sources"][0]["message_id"], json!(first_id));
    assert_eq!(notification["sources"][0]["truncated"], true);
    let item = crate::delivery::evidence_item(
        /*ordinal*/ 2,
        uuid::Uuid::new_v4(),
        &next.to_string(),
        policy,
    )?;
    assert_eq!(
        item,
        crate::sampling::context_input(
            "guardian_original_evidence",
            &json!({"sources":[next]}),
            policy
        )?
    );
    assert!(review_input_tokens(&shortened) + review_input_tokens(&item) <= window);
    Ok(())
}

#[test]
fn inbox_trims_only_the_largest_serialized_text_in_tool_calls_and_results() -> anyhow::Result<()> {
    use codex_protocol::protocol::TruncationPolicy;
    use serde_json::json;

    let log = "building…\n".repeat(100);
    let call = json!({
        "type": "function_call", "call_id": "build", "name": "shell",
        "arguments": json!({"cmd": log}).to_string()
    });
    // The quotes are shorter than the build log in memory but larger after JSON escaping.
    let result = json!({
        "type": "function_call_output", "call_id": "build", "output": [
            {"type": "input_text", "text": "Build failed with exit code 1"},
            {"type": "input_text", "text": "\"".repeat(1000)},
            {"type": "input_text", "text": log}
        ]
    });
    for (mut payload, path) in [(call, "/arguments"), (result, "/output/1/text")] {
        let id = json!({"ordinal": 1});
        let message_id = uuid::Uuid::new_v4();
        let original = json!({"type": "response_item", "payload": payload});
        let post = json!({"id": id, "original": original}).to_string();

        // Leave exactly enough room for the marker in the large field.
        *payload.pointer_mut(path).context("large tool field")? = json!("…[truncated]…");
        let expected = json!({"sources": [{
            "id": id, "message_id": message_id,
            "message": {"type": "response_item", "payload": payload}, "truncated": true
        }]});
        let policy = TruncationPolicy::Bytes(expected.to_string().len());
        let item = crate::sampling::context_input("guardian_original_evidence", &expected, policy)?;
        assert_eq!(
            crate::delivery::evidence_item(/*ordinal*/ 1, message_id, &post, policy)?,
            item
        );
    }
    Ok(())
}

#[test_case::test_case(None, ShadowVariant::DedicatedTurn; "capture_failure_and_reenrollment")]
#[test_case::test_case(None, ShadowVariant::Persistent; "persistent_workers_and_reenrollment")]
#[test_case::test_case(Some((20, 1)), ShadowVariant::DedicatedTurn; "two_copies_exceed_the_limit")]
#[test_case::test_case(Some((40, 0)), ShadowVariant::DedicatedTurn; "one_copy_exceeds_the_limit_without_sampling")]
#[tokio::test]
async fn shadow_intake_enrolls_only_new_opted_in_roots(
    overflow: Option<(usize, usize)>,
    variant: ShadowVariant,
) -> anyhow::Result<()> {
    use codex_core::ConfigRefreshOutcome;
    use codex_core::InheritedSessionId;
    use codex_core::config::Config;
    use codex_core::config::LoaderOverrides;
    use codex_core::guardian_review::AttachedReviewer;
    use codex_core::guardian_review::ShadowReviewer;
    use codex_extension_api::ExtensionData;
    use codex_extension_api::ExtensionRegistryBuilder;
    use codex_extension_api::ThreadReadyInput;
    use codex_extension_api::ThreadStopInput;
    use codex_features::Feature;
    use codex_protocol::AgentPath;
    use codex_protocol::protocol::AskForApproval;
    use codex_protocol::protocol::SessionSource;
    use codex_protocol::protocol::SubAgentSource;
    use core_test_support::CloudConfigBundleFixture;
    use core_test_support::LOCAL_FS;
    use core_test_support::load_guardian_policy_snapshot;
    use futures::FutureExt;

    const ROUTING: &str = "Group deployment requests by service.";
    const ROOT_GUIDANCE: &str = "Look for revocations in release channels.";
    type ReviewerChange = (ApprovalsReviewer, ApprovalsReviewer);
    struct RecordReviewerChange;

    impl codex_extension_api::ConfigContributor<Config> for RecordReviewerChange {
        fn on_config_changed(
            &self,
            _session: &ExtensionData,
            thread: &ExtensionData,
            previous: &Config,
            current: &Config,
        ) {
            thread.insert((previous.approvals_reviewer, current.approvals_reviewer));
        }
    }

    core_test_support::skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut unavailable = ExtensionRegistryBuilder::default();
    crate::install_shadow(&mut unavailable, std::sync::Weak::new(), |root| {
        board_host(root)
    });
    let unavailable = unavailable.build();
    // Drive startup below, but let the session publish policy changes to the real contributor.
    let mut settings = ExtensionRegistryBuilder::default();
    settings.config_contributor(Arc::clone(&unavailable.config_contributors()[0]));
    settings.config_contributor(Arc::new(RecordReviewerChange));
    let mut builder = test_codex()
        .with_extensions(Arc::new(settings.build()))
        .with_config(|config| {
            config.features.enable(Feature::GuardianV2).unwrap();
            config.features.enable(Feature::GuardianV3Shadow).unwrap();
            config.guardian_v3 = Some(Arc::new(codex_features::GuardianV3ConfigToml {
                housekeeper: Some(codex_features::GuardianV3HousekeeperConfigToml {
                    routing_instructions: Some(ROUTING.to_owned()),
                    ..Default::default()
                }),
                reviewer: Some(codex_features::GuardianV3ReviewerConfigToml {
                    retrieval_instructions: Some(ROOT_GUIDANCE.to_owned()),
                }),
                ..Default::default()
            }));
            config.requested_approvals_reviewer = Some(ApprovalsReviewer::AutoReview);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config
                .permissions
                .approval_policy
                .set(AskForApproval::OnRequest)
                .unwrap();
        })
        .with_history_mode(ThreadHistoryMode::Paginated);
    if overflow.is_some() {
        builder = builder.with_config(|config| {
            Arc::make_mut(config.guardian_v3.get_or_insert_with(Arc::default))
                .shadow_board_limit_mib = std::num::NonZeroU32::new(1);
        });
    }
    let test = builder.build_with_auto_env(&server).await?;
    let root = test.session_configured.thread_id;
    let session = ExtensionData::new(root.to_string());
    let thread = test.codex.thread_extension_data();
    let mut registry = ExtensionRegistryBuilder::default();
    crate::install_shadow(
        &mut registry,
        Arc::downgrade(&test.thread_manager),
        |root| board_host(root),
    );
    let registry = registry.build();
    let lifecycle = &registry.thread_lifecycle_contributors()[0];
    let mut config = test.config.clone();
    config.features.disable(Feature::GuardianV3Shadow)?;
    if variant == ShadowVariant::Persistent {
        Arc::make_mut(config.guardian_v3.as_mut().context("root settings")?).shadow_variant_split =
            Some(codex_features::GuardianV3ShadowVariantSplit {
                dedicated_turn: 0,
                persistent: 100,
            });
    }
    let mode = test
        .codex
        .thread_settings_snapshot()
        .await
        .collaboration_mode;
    let turn = ExtensionData::new("retry");
    let start = || codex_extension_api::TurnStartInput {
        turn_id: "retry",
        collaboration_mode: &mode,
        token_usage_at_turn_start: None,
        session_store: &session,
        thread_store: thread,
        turn_store: &turn,
        has_output_schema: false,
    };
    let turns = &registry.turn_lifecycle_contributors()[0];
    // Force the first lookup to fail, then retry with the live manager on a turn.
    for (enrolled, in_memory, history, expected) in [
        (false, None, HistoryInitialization::New, false),
        (true, Some(false), HistoryInitialization::New, false),
        (true, None, HistoryInitialization::ColdResume, false),
        (true, None, HistoryInitialization::WarmFork, false),
        (true, None, HistoryInitialization::New, true),
    ] {
        Arc::make_mut(config.guardian_v3.as_mut().context("root settings")?)
            .message_board_in_memory = in_memory;
        if enrolled {
            config.features.enable(Feature::GuardianV3Shadow)?;
        }
        lifecycle
            .on_thread_start(codex_extension_api::ThreadStartInput {
                config: &config,
                session_source: &SessionSource::Exec,
                persistent_thread_state_available: true,
                environments: &[],
                mcp_resource_client: None,
                extension_metrics: None,
                session_store: &session,
                thread_store: thread,
            })
            .await;
        assert!(thread.get::<PreserveReviewWrites>().is_none());
        let ready = unavailable.thread_lifecycle_contributors()[0]
            .on_thread_ready(ThreadReadyInput {
                config: &config,
                session_source: &SessionSource::Exec,
                history_initialization: history,
                history_mode: ThreadHistoryMode::Paginated,
                session_store: &session,
                thread_store: thread,
            })
            .now_or_never();
        assert_eq!(ready, Some(()));
        assert!(thread.get::<ShadowReviewer>().is_none());
        if let Some(enrollment) = thread.get::<super::shadow::Enrollment>() {
            enrollment.drain().await;
            assert!(thread.get::<ShadowReviewer>().is_none());
            assert!(thread.get::<super::RootWorker>().is_none());
            assert_eq!(turns.on_turn_start(start()).now_or_never(), Some(()));
            enrollment.drain().await;
        }
        assert_eq!(thread.get::<ShadowReviewer>().is_some(), expected);
        assert_eq!(thread.get::<crate::host::RootWorker>().is_some(), expected);
        assert!(thread.get::<Arc<dyn AttachedReviewer>>().is_none());
    }
    let old_reviewer = thread.get::<ShadowReviewer>().context("first reviewer")?;
    let mut options = test.start_thread_options().await;
    options
        .thread_extension_init
        .insert(InheritedSessionId(root.into()));
    let child = test.thread_manager.start_thread(options).await?.thread;
    let child_id = child.startup_metadata().thread_id;
    if overflow.is_none() {
        assert!(
            crate::feedback_board(&test.thread_manager, child_id)
                .await
                .is_none()
        );
    }
    let child_store = child.thread_extension_data();
    let source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: root,
        depth: 1,
        agent_path: Some(
            AgentPath::root()
                .join("worker")
                .map_err(anyhow::Error::msg)?,
        ),
        agent_nickname: None,
        agent_role: None,
    });
    // A child can lack the root's thread-start prompt override.
    let mut child_config = config.clone();
    child_config.guardian_v3 = None;
    lifecycle
        .on_thread_ready(ThreadReadyInput {
            config: &child_config,
            session_source: &source,
            history_initialization: HistoryInitialization::WarmFork,
            history_mode: ThreadHistoryMode::Paginated,
            session_store: &session,
            thread_store: child_store,
        })
        .await;
    let child_reviewer = child_store
        .get::<ShadowReviewer>()
        .context("child reviewer")?;
    assert!(child_store.get::<super::RootWorker>().is_none());
    for reviewer in [&old_reviewer, &child_reviewer] {
        use codex_core::guardian_review::ReviewRetrieval;
        assert_eq!(reviewer.variant, variant);
        let prompt = match (variant, reviewer.reviewer.retrieval()) {
            (ShadowVariant::DedicatedTurn, ReviewRetrieval::Extension(prompt))
            | (ShadowVariant::Persistent, ReviewRetrieval::PersistentShadow(prompt)) => prompt,
            _ => anyhow::bail!("review strategy did not match root enrollment"),
        };
        assert!(prompt.contains(ROOT_GUIDANCE));
    }
    if let Some((message_kib, expected_calls)) = overflow {
        use serde_json::json;

        let append = async |order, kib: usize| -> anyhow::Result<()> {
            let item = RolloutItem::ResponseItem(ResponseItemEnvelope {
                item: user_message_item(&"x".repeat(kib * 1024)),
                metadata: Some(CodexHarnessMetadata {
                    user_input_order: Some(order),
                    ..Default::default()
                }),
            });
            test.thread_store
                .append_items(AppendThreadItemsParams {
                    thread_id: root,
                    items: vec![item],
                })
                .await?;
            test.thread_store.flush_thread(root).await?;
            super::wake_worker(thread);
            Ok(())
        };
        // Sixteen 62 KiB copies leave just under 32 KiB after source metadata.
        let channels: Vec<_> = (0..16).map(|i| format!("topic-{i}")).collect();
        let descriptions: Vec<_> = channels
            .iter()
            .map(|name| json!({"channel": name, "description": "Seed"}))
            .collect();
        let seed = json!({"routes": [{"id":1,"channels":channels}], "descriptions": descriptions});
        let seed_request = mount_sse_once(
            &server,
            sse(vec![
                ev_assistant_message("seed", &seed.to_string()),
                ev_completed("seed"),
            ]),
        )
        .await;
        let mut routed = NamedTraceEvents::subscribe("guardian_v3.housekeeping_routed");
        append(/*order*/ 1, /*kib*/ 62).await?;
        routed.next().await?;
        assert!(
            seed_request
                .single_request()
                .instructions_text()
                .contains(ROUTING)
        );
        let query = codex_message_board::ChannelQuery {
            query: None,
            direction: codex_message_board::SortDirection::OldestFirst,
            page: Default::default(),
        };
        let worker = thread.get::<super::RootWorker>().context("shadow board")?;
        let board = &worker.reader;
        let before = board.list_channels(root, query.clone()).await?;
        assert_eq!(before.channels.results.len(), 16);

        let route = mount_sse_once(
            &server,
            sse(vec![
                ev_assistant_message(
                    "overflow",
                    r#"{"routes":[{"id":2,"channels":["topic-0","new"]}],"descriptions":[{"channel":"new","description":"New topic"}]}"#,
                ),
                ev_completed("overflow"),
            ]),
        ).await;
        append(/*order*/ 2, message_kib).await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            old_reviewer.cancellation.cancelled().await;
            child_reviewer.cancellation.cancelled().await;
        })
        .await?;
        assert_eq!(route.requests().len(), expected_calls);
        // Channel summaries include post counts and the last message ID.
        assert_eq!(board.list_channels(root, query).await?, before);
        lifecycle
            .on_thread_stop(ThreadStopInput {
                thread_store: thread,
                session_store: &session,
            })
            .await;
        child.shutdown_and_wait().await?;
        test.codex.shutdown_and_wait().await?;
        return Ok(());
    }

    let enrollment = thread
        .get::<super::shadow::Enrollment>()
        .context("enrollment")?;
    assert!(!old_reviewer.cancellation.is_cancelled());
    assert!(!child_reviewer.cancellation.is_cancelled());

    let refresh = async |requirements: &str, expected: ApprovalsReviewer| -> anyhow::Result<()> {
        let loader = CloudConfigBundleFixture::loader_with_enterprise_requirement(requirements);
        let policy = load_guardian_policy_snapshot(
            LOCAL_FS.as_ref(),
            test.codex_home_path(),
            &LoaderOverrides::without_managed_config_for_tests(),
            &loader,
            test.codex.config().await.guardian_policy_revision + 1,
        )
        .await?;
        for actor in [&child, &test.codex] {
            let before = actor.thread_settings_snapshot().await.approvals_reviewer;
            let outcome = actor.refresh_guardian_policy(&policy).await;
            let after = actor.thread_settings_snapshot().await.approvals_reviewer;
            assert_ne!(before, expected);
            assert_eq!(outcome, ConfigRefreshOutcome::Published);
            assert_eq!(after, expected);
            let change = actor.thread_extension_data().remove::<ReviewerChange>();
            assert_eq!(change.as_deref(), Some(&(before, after)));
        }
        Ok(())
    };
    refresh(
        "allowed_approvals_reviewers = ['user']",
        ApprovalsReviewer::User,
    )
    .await?;
    assert!(old_reviewer.cancellation.is_cancelled());
    assert!(child_reviewer.cancellation.is_cancelled());
    assert!(thread.get::<ShadowReviewer>().is_none());
    assert!(thread.get::<super::RootWorker>().is_none());

    test.thread_store
        .persist_thread(root, PersistContext::Standard)
        .await?;
    let disabled = test.codex.config().await;
    let settings = &registry.config_contributors()[0];
    // A delayed Auto Review notification must not override the root's live settings.
    settings.on_config_changed(&session, thread, &disabled, &config);
    assert_eq!(turns.on_turn_start(start()).now_or_never(), Some(()));
    enrollment.drain().await;
    assert!(thread.get::<ShadowReviewer>().is_none());
    assert!(thread.get::<super::RootWorker>().is_none());

    // Lift the restriction so the requested Auto Review setting takes effect again.
    refresh(
        "allowed_approvals_reviewers = ['user', 'auto_review']",
        ApprovalsReviewer::AutoReview,
    )
    .await?;
    // Keep the root eligible so only cancellation can stop the queued restart.
    assert_eq!(turns.on_turn_start(start()).now_or_never(), Some(()));
    settings.on_config_changed(&session, thread, &config, &disabled);
    enrollment.drain().await;
    assert!(thread.get::<ShadowReviewer>().is_none());
    assert!(thread.get::<super::RootWorker>().is_none());

    settings.on_config_changed(&session, thread, &disabled, &config);
    assert_eq!(turns.on_turn_start(start()).now_or_never(), Some(()));
    enrollment.drain().await;
    let new_worker = thread.get::<super::RootWorker>().context("fresh board")?;
    let new_reviewer = thread.get::<ShadowReviewer>().context("fresh reviewer")?;
    assert!(!Arc::ptr_eq(&old_reviewer.reviewer, &new_reviewer.reviewer));
    assert!(!new_reviewer.cancellation.is_cancelled());
    assert!(
        crate::feedback_board(&test.thread_manager, child_id)
            .await
            .is_none()
    );

    // The same child rejoins the fresh board on its next turn.
    turns
        .on_turn_start(codex_extension_api::TurnStartInput {
            thread_store: child_store,
            ..start()
        })
        .await;
    let new_child = child_store
        .get::<ShadowReviewer>()
        .context("fresh child reviewer")?;
    assert!(!new_child.cancellation.is_cancelled());
    assert_eq!(new_reviewer.variant, variant);
    assert_eq!(new_child.variant, variant);
    let export = crate::feedback_board(&test.thread_manager, child_id)
        .await
        .context("re-enrolled child's shadow board")?;
    let export: serde_json::Value = serde_json::from_slice(&export)?;
    assert_eq!(export["root_thread_id"], serde_json::json!(root));
    assert_eq!(export["shadow"], true);
    let reader = Arc::downgrade(&new_worker.reader);
    let binding = child_store
        .get::<crate::ActorReviewer>()
        .context("child actor")?
        .binding(new_worker.reader.clone())?;
    let inbox = Arc::downgrade(&binding.inbox);
    drop(binding);
    drop(new_worker);

    // A terminal capture error retires the board while the root and child stay loaded.
    test.thread_store
        .append_items(AppendThreadItemsParams {
            thread_id: root,
            items: vec![RolloutItem::ResponseItem(ResponseItemEnvelope::new(
                user_message_item("Missing provenance"),
            ))],
        })
        .await?;
    test.thread_store.flush_thread(root).await?;
    super::wake_worker(thread);
    tokio::time::timeout(
        Duration::from_secs(10),
        new_reviewer.cancellation.cancelled(),
    )
    .await?;
    turns.on_turn_start(start()).await;
    enrollment.drain().await;
    assert!(new_reviewer.cancellation.is_cancelled());
    assert!(new_child.cancellation.is_cancelled());
    assert!(thread.get::<super::RootWorker>().is_none());
    assert!(reader.upgrade().is_none());
    assert!(inbox.upgrade().is_none());

    // Surviving and newly created children stay detached after the root's failure.
    turns
        .on_turn_start(codex_extension_api::TurnStartInput {
            thread_store: child_store,
            ..start()
        })
        .await;
    let late_child = ExtensionData::new(codex_protocol::ThreadId::new().to_string());
    lifecycle
        .on_thread_ready(ThreadReadyInput {
            config: &config,
            session_source: &source,
            history_initialization: HistoryInitialization::WarmFork,
            history_mode: ThreadHistoryMode::Paginated,
            session_store: &session,
            thread_store: &late_child,
        })
        .await;
    for actor in [thread, child_store, &late_child] {
        assert!(actor.get::<ShadowReviewer>().is_none());
        assert!(actor.get::<crate::ActorReviewer>().is_none());
    }

    // Re-enroll after failure so thread shutdown still exercises a running board.
    settings.on_config_changed(&session, thread, &config, &disabled);
    settings.on_config_changed(&session, thread, &disabled, &config);
    turns.on_turn_start(start()).await;
    enrollment.drain().await;
    assert!(thread.get::<super::RootWorker>().is_some());
    lifecycle
        .on_thread_stop(ThreadStopInput {
            thread_store: thread,
            session_store: &session,
        })
        .await;
    assert!(thread.get::<crate::host::RootWorker>().is_none());
    assert!(
        !config
            .sqlite_config()
            .home()
            .join("message_board_guardian_1.sqlite")
            .exists()
    );
    child.shutdown_and_wait().await?;
    test.codex.shutdown_and_wait().await?;
    Ok(())
}
