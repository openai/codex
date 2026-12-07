//! Serial routing and description updates over the existing board operations.
//! Batches keep whole originals within the configured batch limit and model context window.
//! Unusable replies consume only the originals in that request. Progress is process-local.

use crate::EvidenceCursor;
use crate::EvidenceSnapshot;
use crate::OriginalEvidence;
use crate::TRUNCATION_MARKER;
use crate::housekeeper_sampler::HousekeeperSampler;
use crate::housekeeper_sampler::SampleOutcome;
use crate::inbox::LiveDelivery;
use crate::sampling::context_input;
use anyhow::ensure;
use codex_core::CodexThread;
use codex_features::GuardianV3HousekeeperBatchLimit;
use codex_features::GuardianV3HousekeeperConfigToml;
use codex_guardian_reviewer::GuardianReviewSessionOutcome;
use codex_guardian_reviewer::ReviewDeadline;
use codex_guardian_reviewer::run_before_review_deadline;
use codex_message_board::AgentMessageBoard;
use codex_message_board::AppendRequest;
use codex_message_board::ChannelDescription;
use codex_message_board::ChannelQuery;
use codex_message_board::PageRequest;
use codex_message_board::PostDestination;
use codex_message_board::SortDirection;
use codex_message_board::UpsertChannelRequest;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::protocol::TruncationPolicy;
use codex_utils_string::to_json_string_bounded;
use codex_utils_string::truncate_middle_with_marker;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) const NEW_CHANNEL_NAME_GUIDANCE: &str = "For a new channel, choose a concise name that identifies the topic and its project or target. Aim for 256 UTF-8 bytes or fewer.";
pub(super) const SUMMARY_LENGTH_GUIDANCE: &str =
    "Use brief clauses and aim for 800 UTF-8 bytes or fewer (roughly 130 English words).";

#[derive(Serialize)]
struct RoutingInput<'a> {
    source_count: usize,
    catalog: &'a BTreeMap<String, Option<String>>,
    sources: &'a [OriginalEvidence],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoutingOutput {
    routes: Vec<Route>,
    descriptions: Vec<DescriptionUpdate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    id: u64,
    channels: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DescriptionUpdate {
    channel: String,
    description: String,
}

/// One serial housekeeper for an append-only root history and its private board.
/// The worker owns the model conversation. Its tree retains progress across worker replacement.
pub struct Housekeeper {
    board: Arc<dyn AgentMessageBoard>,
    owner: ThreadId,
    sampler: HousekeeperSampler,
    batch_limit: Option<GuardianV3HousekeeperBatchLimit>,
    batch_timeout: Duration,
    stopped: bool,
    pub(super) shadow_size: Option<crate::shadow_metrics::BoardSize>,
    delivery: Arc<LiveDelivery>,
}

impl Housekeeper {
    /// Opens a separate model conversation for this board and its root's evidence cursor.
    pub async fn new(
        board: Arc<dyn AgentMessageBoard>,
        delivery: Arc<LiveDelivery>,
        parent: &Arc<CodexThread>,
        manager: &codex_core::ThreadManager,
        settings: &GuardianV3HousekeeperConfigToml,
    ) -> anyhow::Result<Self> {
        let owner = delivery.root;
        ensure!(
            board.identity() == SessionId::from(owner)
                && parent.startup_metadata().thread_id == owner,
            "housekeeper root mismatch"
        );
        Ok(Self {
            board,
            owner,
            sampler: HousekeeperSampler::new(
                parent,
                manager,
                settings.routing_instructions.as_deref(),
            )
            .await?,
            batch_limit: settings.batch_limit,
            batch_timeout: settings
                .batch_timeout_ms
                .map_or(Duration::from_secs(90), |ms| {
                    Duration::from_millis(u64::from(ms.get()))
                }),
            stopped: false,
            shadow_size: None,
            delivery,
        })
    }

    /// Use this position to capture the next unread range. Reads do not advance it.
    pub fn cursor(&self) -> EvidenceCursor {
        self.delivery.cursor()
    }

    /// Route one batch from this fixed capture and refresh its channel descriptions
    /// in the same model call. Returns the number of consumed originals; zero
    /// means this capture is complete. Await completion before using its channel state.
    pub async fn route_next(
        &mut self,
        snapshot: &EvidenceSnapshot,
        cancellation: &CancellationToken,
    ) -> anyhow::Result<usize> {
        // Dropping a routing future can interrupt a batch after its first board write.
        ensure!(!self.stopped, "housekeeper stopped after an earlier error");
        self.stopped = true;
        let deadline = ReviewDeadline::from_timeout(Some(self.batch_timeout));
        let active = cancellation.child_token();
        let account_stop = CancellationToken::new();
        let account_changed = self.sampler.account_changed();
        let cancellation = &active;
        let routing = async {
            check_active(deadline, cancellation)?;
            ensure!(
                snapshot.thread_id() == self.owner,
                "housekeeper snapshot owner mismatch"
            );
            let pending = self.cursor().pending(snapshot)?;
            if pending.is_empty() {
                // Advance past records intentionally excluded from evidence selection.
                self.delivery.acknowledge(snapshot, /*count*/ 0)?;
                return Ok(0);
            }
            let mut catalog = BTreeMap::new();
            let mut cursor = None;
            loop {
                check_active(deadline, cancellation)?;
                let listing = self.board.list_channels(
                    self.owner,
                    ChannelQuery {
                        query: None,
                        direction: SortDirection::OldestFirst,
                        page: PageRequest {
                            cursor,
                            limit: NonZeroU32::new(50).unwrap_or(NonZeroU32::MIN),
                        },
                    },
                );
                let page = run_before_review_deadline(deadline, Some(cancellation), listing)
                    .await
                    .map_err(BatchInterruption::during("listing housekeeper channels"))??;
                for channel in page.channels.results {
                    catalog.insert(channel.channel_name, channel.description);
                }
                cursor = page.channels.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            let (token_limit, max_sources) = match self.batch_limit {
                None => (100_000, pending.len()),
                Some(GuardianV3HousekeeperBatchLimit::Tokens(limit)) => {
                    (limit.get() as usize, pending.len())
                }
                Some(GuardianV3HousekeeperBatchLimit::Messages(limit)) => {
                    (self.sampler.input_limit, limit.get() as usize)
                }
            };
            let policy = TruncationPolicy::Tokens(token_limit.min(self.sampler.input_limit));
            let input_budget = policy.byte_budget();
            let empty_input = RoutingInput {
                source_count: 0,
                catalog: &catalog,
                sources: &[],
            };
            // The empty input includes the catalog and array delimiters. Each original
            // adds its serialized bytes and, after the first, one separating comma.
            let mut input_bytes = to_json_string_bounded(&empty_input, input_budget)?.len();
            let mut texts = Vec::new();
            for source in pending.iter().take(max_sources) {
                // Preserve the existing board's post-size limit, including source metadata.
                let text = to_json_string_bounded(source, 64 * 1024)?;
                // Skip sampling in shadow if even one copy of the first original exceeds capacity.
                if texts.is_empty()
                    && let Some(size) = self.shadow_size
                {
                    size.check_capacity(text.len() as u64)?;
                }
                let count = texts.len() + 1;
                // The empty input already budgets one digit for source_count.
                let added_bytes = text.len() + usize::from(!texts.is_empty());
                if added_bytes + count.ilog10() as usize > input_budget.saturating_sub(input_bytes)
                {
                    break;
                }
                input_bytes += added_bytes;
                texts.push(text);
            }
            ensure!(
                !texts.is_empty(),
                "housekeeper catalog and original exceed the routing input budget of {input_budget} bytes"
            );
            let (source_count, outcome) = run_before_review_deadline(
                deadline,
                Some(cancellation),
                self.sampler.sample(texts.len(), |count| {
                    let input = RoutingInput {
                        source_count: count,
                        catalog: &catalog,
                        sources: &pending[..count],
                    };
                    context_input("guardian_housekeeper_input", &input, policy)
                }),
            )
            .await
            .map_err(BatchInterruption::during("housekeeper sampling"))??;
            let (output, batch) = match outcome {
                SampleOutcome::Reply(output, batch) => (output, batch),
                SampleOutcome::Skipped(reason) => {
                    check_active(deadline, cancellation)?;
                    self.delivery.acknowledge(snapshot, source_count)?;
                    self.sampler.record_skipped(reason, source_count);
                    tracing::warn!(reason, source_count, "Guardian housekeeper skipped batch");
                    return Ok(source_count);
                }
            };
            // Measure each generated description before filtering, deduplication or truncation.
            self.sampler.record_description_bytes(
                output
                    .descriptions
                    .iter()
                    .map(|update| update.description.len()),
            );
            let sources = &pending[..source_count];
            let mut missing: BTreeSet<_> = sources.iter().map(|source| source.id.ordinal).collect();
            let mut assignments = BTreeMap::new();
            for route in output.routes {
                if missing.remove(&route.id) {
                    assignments.insert(route.id, route.channels);
                } else {
                    self.sampler.record_output_violation("unexpected_route_id");
                }
            }
            let mut routes: Vec<_> = sources
                .iter()
                .map(|source| assignments.remove(&source.id.ordinal).unwrap_or_default())
                .collect();
            let destinations: BTreeSet<_> = routes.iter().flatten().collect();
            let mut descriptions = BTreeMap::new();
            for update in output.descriptions {
                if destinations.contains(&update.channel) {
                    if descriptions
                        .insert(update.channel, update.description)
                        .is_some()
                    {
                        self.sampler
                            .record_output_violation("duplicate_description");
                    }
                } else {
                    self.sampler.record_output_violation("unrouted_description");
                }
            }
            let mut invalid = BTreeSet::new();
            for name in destinations {
                let reason = if codex_message_board::validate_channel(name).is_err() {
                    "invalid_channel"
                } else if !catalog.contains_key(name) && !descriptions.contains_key(name) {
                    "missing_description"
                } else {
                    continue;
                };
                self.sampler.record_output_violation(reason);
                descriptions.remove(name);
                invalid.insert(name.clone());
            }
            if !invalid.is_empty() {
                for route in &mut routes {
                    route.retain(|name| !invalid.contains(name));
                }
            }
            let next_size = self
                .shadow_size
                .map(|size| {
                    let added = descriptions
                        .keys()
                        .filter(|name| !catalog.contains_key(*name))
                        .count();
                    size.with_batch(catalog.len() + added, &routes, &texts)
                })
                .transpose()?;
            for (channel_name, mut description) in descriptions {
                if description.len() > ChannelDescription::MAX_BYTES {
                    self.sampler
                        .record_output_violation("description_truncated");
                    description = truncate_middle_with_marker(
                        &description,
                        ChannelDescription::MAX_BYTES,
                        TRUNCATION_MARKER,
                    );
                }
                if catalog.get(&channel_name).and_then(Option::as_deref)
                    == Some(description.as_str())
                {
                    continue;
                }
                check_active(deadline, cancellation)?;
                let upsert = self.board.upsert_channel(
                    self.owner,
                    UpsertChannelRequest {
                        channel_name,
                        description: description.try_into()?,
                    },
                );
                run_before_review_deadline(deadline, Some(cancellation), upsert)
                    .await
                    .map_err(BatchInterruption::during("upserting housekeeper channel"))??;
            }
            for ((source, destinations), mut text) in sources.iter().zip(routes).zip(texts) {
                // Drain this original on graceful unload. Account changes and the batch
                // deadline still apply to each destination.
                check_active(deadline, cancellation)?;
                let mut remaining: BTreeSet<_> = destinations.iter().collect();
                for channel in &destinations {
                    if !remaining.remove(channel) {
                        continue;
                    }
                    let request = AppendRequest {
                        request_id: source.id.request_id(channel),
                        destination: PostDestination::Channel(channel.clone()),
                        // Multiple destinations need copies; the last one can take ownership.
                        text: if remaining.is_empty() {
                            std::mem::take(&mut text)
                        } else {
                            text.clone()
                        },
                    };
                    self.delivery
                        .append(
                            self.board.as_ref(),
                            request,
                            source.id,
                            deadline,
                            &account_stop,
                        )
                        .await?;
                }
                self.delivery.acknowledge(snapshot, /*count*/ 1)?;
                if destinations.is_empty() {
                    let reason = if missing.contains(&source.id.ordinal) {
                        "missing_route"
                    } else {
                        "empty_route"
                    };
                    self.sampler.record_output_violation(reason);
                    self.sampler.record_skipped(reason, /*count*/ 1);
                }
            }
            self.shadow_size = next_size;
            self.sampler.commit(batch);
            Ok(sources.len())
        };
        let result = {
            tokio::pin!(routing);
            tokio::select! {
                biased;
                () = account_changed => {
                    // Let an already accepted append finish after the account changes.
                    active.cancel();
                    account_stop.cancel();
                    routing.await
                }
                result = &mut routing => result,
            }
        };
        self.stopped = result.is_err();
        result
    }
}

pub(super) fn routing_schema() -> serde_json::Value {
    json!({
        "type":"object","additionalProperties":false,"required":["routes","descriptions"],
        "properties":{
            "routes":{"type":"array",
                "items":{"type":"object","additionalProperties":false,"required":["id","channels"],
                    "properties":{"id":{"type":"integer","minimum":0,"description":"Copy id.ordinal from the original."},
                        "channels":{"type":"array","description":"One or more distinct destinations for this original.",
                            "items":{"type":"string","description":format!("Stable channel name without edge whitespace or control characters. {NEW_CHANNEL_NAME_GUIDANCE}")}}}}},
            "descriptions":{"type":"array","description":"New or changed cumulative summaries for channels used in routes.",
                "items":{"type":"object","additionalProperties":false,"required":["channel","description"],
                    "properties":{"channel":{"type":"string"},
                        "description":{"type":"string","description":format!("Cumulative summary of user intent, authorization, scope and relevant activity. {SUMMARY_LENGTH_GUIDANCE}")}}}}
        }
    })
}

#[derive(Debug)]
pub(super) enum BatchInterruption {
    Timeout,
    Cancelled,
}

impl BatchInterruption {
    pub(super) fn during(
        operation: &'static str,
    ) -> impl FnOnce(GuardianReviewSessionOutcome) -> anyhow::Error {
        move |outcome| {
            let message = format!("{operation}: {outcome:?}");
            let failure = match outcome {
                GuardianReviewSessionOutcome::TimedOut => Self::Timeout,
                GuardianReviewSessionOutcome::Aborted => Self::Cancelled,
                _ => return anyhow::Error::msg(message),
            };
            anyhow::Error::new(failure).context(message)
        }
    }
}

impl fmt::Display for BatchInterruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Timeout => "housekeeping deadline expired",
            Self::Cancelled => "housekeeping cancelled",
        })
    }
}

impl std::error::Error for BatchInterruption {}

pub(super) fn check_active(
    deadline: ReviewDeadline,
    cancellation: &CancellationToken,
) -> anyhow::Result<()> {
    ensure!(!cancellation.is_cancelled(), BatchInterruption::Cancelled);
    ensure!(
        !matches!(deadline, ReviewDeadline::At(at) if Instant::now() >= at),
        BatchInterruption::Timeout
    );
    Ok(())
}
