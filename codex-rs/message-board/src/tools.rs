//! Model tools over a caller-bound board. Results stay valid, bounded JSON.

mod arguments;
pub(crate) mod selection;
mod spec;

use self::selection::MessageBoardTool;
use crate::AgentMessageBoard;
use crate::AppendRequest;
use crate::ChannelQuery;
use crate::CreateChannelRequest;
use crate::Page;
use crate::PageRequest;
use crate::PermissionDenied;
use crate::PostDestination;
use crate::PostQuery;
use crate::PostRequest;
use crate::ReadPostRequest;
use crate::ReadThreadRequest;
use crate::SortDirection;
use crate::SubscriptionChange;
use crate::SubscriptionRequest;
use crate::SubscriptionTarget;
use crate::ThreadQuery;
use crate::ThreadSort;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::openai_models::MultiAgentToolMessages;
use codex_tools::FunctionCallError;
use codex_tools::JsonToolOutput;
use codex_tools::ToolCall;
use codex_tools::ToolCallSource;
use codex_tools::ToolExecutor;
use codex_tools::ToolExecutorFuture;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_utils_cached_str::CodexCachedStr;
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::num::NonZeroU32;
use std::sync::Arc;

/// Maximum size of a message-board tool's raw JSON arguments, in KiB.
pub const MAX_TOOL_ARGUMENT_KIB: usize = 128;
/// Maximum response size including JSON escaping and metadata, for direct and Code Mode calls.
pub const MAX_TOOL_RESPONSE_BYTES: usize = 11_900;

/// Creates only the selected tools, in the supplied order, without registering them.
/// The caller and its path must come from the host's authoritative tree metadata.
/// Namespace metadata must match the consumer's other tools. Optional model-catalog
/// descriptions override the bundled descriptions without changing tool parameters.
pub fn message_board_tools(
    tools: &[MessageBoardTool],
    board: Arc<dyn AgentMessageBoard>,
    caller: ThreadId,
    caller_path: AgentPath,
    namespace: Option<&str>,
    namespace_description: &str,
    tool_messages: Option<&MultiAgentToolMessages>,
) -> Vec<Arc<dyn ToolExecutor>> {
    tools
        .iter()
        .map(|&tool| {
            let name = tool.name();
            let tool_message = tool_messages.and_then(|tools| tools.by_name(name));
            if tool_message.is_some_and(|tool| tool.parameters.is_some()) {
                tracing::warn!(
                    tool = name,
                    "Channel tool parameters cannot be overridden; using bundled parameters"
                );
            }
            Arc::new(BoardTool {
                caller,
                caller_path: caller_path.clone(),
                tool,
                board: Arc::clone(&board),
                namespace: namespace.map(str::to_owned),
                namespace_description: namespace_description.to_owned(),
                description: tool_message.and_then(|tool| tool.description.clone()),
            }) as Arc<dyn ToolExecutor>
        })
        .collect()
}

struct BoardTool {
    caller: ThreadId,
    caller_path: AgentPath,
    tool: MessageBoardTool,
    board: Arc<dyn AgentMessageBoard>,
    namespace: Option<String>,
    namespace_description: String,
    description: Option<CodexCachedStr>,
}

impl ToolExecutor for BoardTool {
    fn tool_name(&self) -> ToolName {
        ToolName::new(self.namespace.clone(), self.tool.name())
    }
    fn spec(&self) -> ToolSpec {
        spec::tool(
            self.tool,
            self.namespace.as_deref(),
            &self.namespace_description,
            self.description.as_deref(),
        )
    }
    fn supports_parallel_tool_calls(&self) -> bool {
        MessageBoardTool::READ_ONLY.contains(&self.tool)
    }

    fn handle<'a>(&'a self, call: ToolCall<'a>) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let raw = call.function_arguments()?;
            if raw.len() > MAX_TOOL_ARGUMENT_KIB * 1024 {
                return Err(model_error(format!(
                    "message-board arguments exceed {MAX_TOOL_ARGUMENT_KIB} KiB"
                )));
            }
            let budget = call.response_byte_budget(MAX_TOOL_RESPONSE_BYTES);
            let (result, success) = match self.execute(raw, &call, budget).await {
                Ok(result) => (result, true),
                Err(BoardToolError::Model(error)) => return Err(error),
                Err(BoardToolError::PermissionDenied(denied)) => {
                    (denied.model_response(budget)?, false)
                }
            };
            if result.to_string().len() > budget {
                return Err(model_error(
                    "Result exceeds the output budget. Reduce limit or max_chars_per_post; use read_post with a smaller limit_chars for long posts.",
                ));
            }
            Ok(
                Box::new(
                    JsonToolOutput::with_success(result, Some(success)).with_external_context(),
                ) as Box<dyn codex_tools::ToolOutput>,
            )
        })
    }
}

impl BoardTool {
    async fn execute(
        &self,
        raw: &str,
        call: &ToolCall<'_>,
        budget: usize,
    ) -> Result<Value, BoardToolError> {
        let caller = self.caller;
        let page_limit = |limit: Option<NonZeroU32>| limit.map_or(20, NonZeroU32::get).min(50);
        let preview_limit =
            |limit: Option<NonZeroU32>| limit.map_or(1000, NonZeroU32::get).min(20_000);
        let page = |limit, cursor, scale| PageRequest {
            limit: nonzero(limit / scale),
            cursor,
        };
        let direction = |recent_first: Option<bool>| {
            if recent_first.unwrap_or(true) {
                SortDirection::NewestFirst
            } else {
                SortDirection::OldestFirst
            }
        };
        let board = &self.board;
        match self.tool {
            MessageBoardTool::UpsertChannel => {
                let request = serde_json::from_str(raw).map_err(model_error)?;
                self.check_mutation_budget(budget, /*target_path_bytes*/ 0)?;
                encode(board.upsert_channel(caller, request).await)
            }
            MessageBoardTool::CreateChannel => {
                let arguments::CreateChannel {
                    channel_name,
                    description,
                    subscribe,
                } = serde_json::from_str(raw).map_err(model_error)?;
                // JSON can escape each description byte into six output bytes.
                let description_budget = description
                    .as_ref()
                    .map_or(0, |text| text.as_str().len() * 6);
                self.check_mutation_budget(
                    budget.saturating_sub(description_budget),
                    /*target_path_bytes*/ 0,
                )?;
                encode(
                    board
                        .create_channel(
                            caller,
                            CreateChannelRequest {
                                channel_name,
                                description,
                                subscription: if subscribe.unwrap_or(true) {
                                    SubscriptionChange::Subscribe
                                } else {
                                    SubscriptionChange::Unsubscribe
                                },
                            },
                        )
                        .await,
                )
            }
            MessageBoardTool::GetChannels | MessageBoardTool::GetChannelNames => {
                let arguments::GetChannels {
                    query,
                    recent_first,
                    limit,
                    cursor,
                } = serde_json::from_str(raw).map_err(model_error)?;
                let limit = page_limit(limit);
                let list = |scale| {
                    let request = ChannelQuery {
                        query: query.clone(),
                        direction: direction(recent_first),
                        page: page(limit, cursor.clone(), scale),
                    };
                    board.list_channels(caller, request)
                };
                if self.tool == MessageBoardTool::GetChannelNames {
                    bounded_read(budget, limit, |scale| {
                        let listing = list(scale);
                        Box::pin(async move {
                            let page = listing.await?.channels;
                            Ok(Page {
                                results: page
                                    .results
                                    .into_iter()
                                    .map(|channel| json!({ "channel_name": channel.channel_name }))
                                    .collect(),
                                next_cursor: page.next_cursor,
                            })
                        })
                    })
                    .await
                } else {
                    bounded_read(budget, limit, list).await
                }
            }
            MessageBoardTool::ListThreads => {
                let arguments::ListThreads {
                    channel_name,
                    sort,
                    recent_first,
                    limit,
                    cursor,
                    max_chars_per_post,
                } = serde_json::from_str(raw).map_err(model_error)?;
                let limit = page_limit(limit);
                let max_chars_per_post = preview_limit(max_chars_per_post);
                bounded_read(budget, limit.max(max_chars_per_post), |scale| {
                    let request = ThreadQuery {
                        channel_name: channel_name.clone(),
                        sort: sort.unwrap_or(ThreadSort::Created),
                        direction: direction(recent_first),
                        max_chars_per_post: nonzero(max_chars_per_post / scale),
                        page: page(limit, cursor.clone(), scale),
                    };
                    board.list_threads(caller, request)
                })
                .await
            }
            MessageBoardTool::SearchPosts => {
                let arguments::SearchPosts {
                    channel_name,
                    query,
                    after_message_id,
                    author,
                    limit,
                    cursor,
                    max_chars_per_post,
                } = serde_json::from_str(raw).map_err(model_error)?;
                let author = author
                    .map(|path| self.caller_path.resolve(&path))
                    .transpose()
                    .map_err(model_error)?;
                let limit = page_limit(limit);
                let max_chars_per_post = preview_limit(max_chars_per_post);
                bounded_read(budget, limit.max(max_chars_per_post), |scale| {
                    let request = PostQuery {
                        channel_name: channel_name.clone(),
                        query: query.clone(),
                        after_message_id,
                        author: author.clone(),
                        max_chars_per_post: nonzero(max_chars_per_post / scale),
                        page: page(limit, cursor.clone(), scale),
                    };
                    board.search_posts(caller, request)
                })
                .await
            }
            MessageBoardTool::ReadThread => {
                let arguments::ReadThread {
                    thread_id,
                    limit,
                    cursor,
                    max_chars_per_post,
                } = serde_json::from_str(raw).map_err(model_error)?;
                let limit = page_limit(limit);
                let max_chars_per_post = preview_limit(max_chars_per_post);
                bounded_read(budget, limit.max(max_chars_per_post), |scale| {
                    let request = ReadThreadRequest {
                        thread_id,
                        max_chars_per_post: nonzero(max_chars_per_post / scale),
                        page: page(limit, cursor.clone(), scale),
                    };
                    board.read_thread(caller, request)
                })
                .await
            }
            MessageBoardTool::ReadPost => {
                let arguments::ReadPost {
                    message_id,
                    offset_chars,
                    limit_chars,
                } = serde_json::from_str(raw).map_err(model_error)?;
                let limit_chars = limit_chars.map_or(20_000, NonZeroU32::get).min(20_000);
                bounded_read(budget, limit_chars, |scale| {
                    let request = ReadPostRequest {
                        message_id,
                        offset_chars: offset_chars.unwrap_or_default(),
                        limit_chars: nonzero(limit_chars / scale),
                    };
                    board.read_post(caller, request)
                })
                .await
            }
            MessageBoardTool::Subscribe | MessageBoardTool::Unsubscribe => {
                let arguments::Subscription {
                    channel_name,
                    thread_id,
                    target_agent,
                } = serde_json::from_str(raw).map_err(model_error)?;
                self.check_mutation_budget(budget, target_agent.as_ref().map_or(0, String::len))?;
                let target = match (channel_name, thread_id) {
                    (Some(channel), None) => SubscriptionTarget::Channel(channel),
                    (None, Some(thread)) => SubscriptionTarget::Thread(thread),
                    _ => {
                        return Err(
                            model_error("Supply exactly one of channel_name or thread_id").into(),
                        );
                    }
                };
                encode(
                    board
                        .set_subscription(
                            caller,
                            SubscriptionRequest {
                                target,
                                target_agent: target_agent
                                    .map(|path| self.caller_path.resolve(&path))
                                    .transpose()
                                    .map_err(model_error)?,
                                change: if self.tool == MessageBoardTool::Subscribe {
                                    SubscriptionChange::Subscribe
                                } else {
                                    SubscriptionChange::Unsubscribe
                                },
                            },
                        )
                        .await,
                )
            }
            MessageBoardTool::Post | MessageBoardTool::Append => {
                let arguments::Post {
                    text,
                    channel_name,
                    new_channel_name,
                    thread_id,
                    agents_to_notify,
                } = if self.tool == MessageBoardTool::Append {
                    let args: arguments::Append = serde_json::from_str(raw).map_err(model_error)?;
                    arguments::Post {
                        text: args.text,
                        channel_name: args.channel_name,
                        new_channel_name: args.new_channel_name,
                        thread_id: args.thread_id,
                        agents_to_notify: None,
                    }
                } else {
                    serde_json::from_str(raw).map_err(model_error)?
                };
                self.check_mutation_budget(budget, /*target_path_bytes*/ 0)?;
                let destination = match (channel_name, new_channel_name, thread_id) {
                    (Some(channel), None, None) => PostDestination::Channel(channel),
                    (None, Some(channel), None) => PostDestination::NewChannel(channel),
                    (None, None, Some(thread)) => PostDestination::Thread(thread),
                    _ => {
                        return Err(model_error(
                            "Supply exactly one of channel_name, new_channel_name or thread_id",
                        )
                        .into());
                    }
                };
                let invocation = match &call.source {
                    ToolCallSource::Direct => call.call_id.clone(),
                    ToolCallSource::CodeMode {
                        cell_id,
                        runtime_tool_call_id,
                    } => format!("{cell_id}:{runtime_tool_call_id}"),
                };
                let request_id = format!("{}:{invocation}", call.turn_id);
                encode(if self.tool == MessageBoardTool::Append {
                    board
                        .append(
                            caller,
                            AppendRequest {
                                request_id,
                                destination,
                                text,
                            },
                        )
                        .await
                } else {
                    board
                        .post(
                            caller,
                            PostRequest {
                                request_id,
                                destination,
                                text,
                                agents_to_notify: agents_to_notify
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|path| self.caller_path.resolve(&path))
                                    .collect::<Result<_, _>>()
                                    .map_err(model_error)?,
                            },
                        )
                        .await
                })
            }
        }
    }

    fn check_mutation_budget(
        &self,
        budget: usize,
        target_path_bytes: usize,
    ) -> Result<(), FunctionCallError> {
        // Reserve metadata, escaped channel names and agent paths before any write.
        if budget < 2048 + self.caller_path.len() + target_path_bytes {
            return Err(model_error(
                "Output budget is too small to acknowledge a message-board mutation; no change was made.",
            ));
        }
        Ok(())
    }
}

/// Try the requested read first. Halve limits only when its serialized output is too large.
/// Reissuing the read lets each backend generate a cursor for exactly the returned page.
/// Stop once every limit has reached one; another read would repeat the same request.
async fn bounded_read<'a, T: Serialize>(
    budget: usize,
    largest_limit: u32,
    fetch: impl Fn(u32) -> BoxFuture<'a, codex_protocol::error::Result<T>>,
) -> Result<Value, BoardToolError> {
    let mut scale = 1;
    loop {
        let result = encode(fetch(scale).await)?;
        if result.to_string().len() <= budget {
            return Ok(result);
        }
        if largest_limit / scale <= 1 {
            break;
        }
        scale *= 2;
    }
    Err(model_error("The output budget is too small for this result's metadata.").into())
}

fn nonzero(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).unwrap_or(NonZeroU32::MIN)
}
fn model_error(error: impl std::fmt::Display) -> FunctionCallError {
    FunctionCallError::RespondToModel(error.to_string().chars().take(512).collect())
}

enum BoardToolError {
    Model(FunctionCallError),
    PermissionDenied(PermissionDenied),
}

impl From<FunctionCallError> for BoardToolError {
    fn from(error: FunctionCallError) -> Self {
        Self::Model(error)
    }
}

fn encode<T: Serialize>(value: codex_protocol::error::Result<T>) -> Result<Value, BoardToolError> {
    let value = value.map_err(|error| {
        if let CodexErrorDetails::Io(io) = error.details()
            && let Some(denied) = io
                .get_ref()
                .and_then(|source| source.downcast_ref::<PermissionDenied>())
        {
            BoardToolError::PermissionDenied(denied.clone())
        } else {
            BoardToolError::Model(model_error(error))
        }
    })?;
    serde_json::to_value(value).map_err(|error| model_error(error).into())
}
