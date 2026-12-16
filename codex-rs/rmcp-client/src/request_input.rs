//! Drives modern request continuations, including the native verification extension.
//! Inputs use the caller's client service; proofs never bypass its validation.
//! Session recovery cannot replay a submitted proof; connection closure drops pending inputs.

use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rmcp::RoleClient;
use rmcp::model::CallToolResult;
use rmcp::model::ClientRequest;
use rmcp::model::CustomResult;
use rmcp::model::DEFAULT_MRTR_MAX_ROUNDS;
use rmcp::model::GetExtensions;
use rmcp::model::GetMeta;
use rmcp::model::InputRequest;
use rmcp::model::ReadResourceRequest;
use rmcp::model::ReadResourceRequestParams;
use rmcp::model::ReadResourceResult;
use rmcp::model::RequestId;
use rmcp::model::ServerRequest;
use rmcp::model::ServerResult;
use rmcp::service::PeerRequestOptions;
use rmcp::service::RequestContext;
use rmcp::service::RunningService;
use rmcp::service::Service;
use rmcp::service::ServiceError;
use rmcp::transport::streamable_http_client::StreamableHttpError;
use serde::Deserialize;
use serde_json::Value;

use crate::elicitation_client_service::ElicitationClientService;
use crate::http_client_adapter::StreamableHttpClientAdapterError;
use crate::request_cancellation::RequestCancellation;
use crate::request_cancellation::RequestScope;
use crate::request_cancellation::TaskCancellation;
use crate::tool_task::TaskOptions;

static NEXT_INPUT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequiredInput {
    input_requests: Option<BTreeMap<String, Value>>,
    request_state: Option<String>,
}

pub(crate) async fn read_resource(
    service: &RunningService<RoleClient, ElicitationClientService>,
    input_service: &ElicitationClientService,
    params: ReadResourceRequestParams,
    cancellation: RequestCancellation,
) -> Result<ReadResourceResult, ServiceError> {
    match request(
        service,
        input_service,
        ClientRequest::ReadResourceRequest(ReadResourceRequest::new(params)),
        cancellation,
        /*tasks*/ None,
    )
    .await?
    {
        (ServerResult::ReadResourceResult(result), _) => Ok(result),
        _ => Err(ServiceError::UnexpectedResponse),
    }
}

pub(crate) async fn request(
    service: &RunningService<RoleClient, ElicitationClientService>,
    input_service: &ElicitationClientService,
    mut request: ClientRequest,
    cancellation: RequestCancellation,
    tasks: Option<TaskOptions>,
) -> Result<(ServerResult, Option<TaskCancellation>), ServiceError> {
    let mut state_only_rounds = 0;
    let mut submitted_verification_proof = false;
    // Even a private peer can return a task ID after the caller's last poll.
    // Only task-capable calls need the response worker outside a shared lease.
    let scope = tasks.is_some().then(RequestScope::for_task);
    for round in 0..DEFAULT_MRTR_MAX_ROUNDS {
        let mut options = PeerRequestOptions::no_options();
        options.meta = tasks.as_ref().map(|tasks| tasks.caps.clone());
        let tasks = tasks.clone();
        let send =
            cancellation.send_with(service.peer(), request.clone(), options, move |response| {
                let guard = match (&response, tasks) {
                    (ServerResult::CreateTaskResult(result), Some(tasks)) => {
                        Some(tasks.cancel_on_drop(&result.task))
                    }
                    _ => None,
                };
                (response, guard)
            });
        let response = match &scope {
            Some(scope) => scope.scope(send).await,
            None => send.await,
        };
        let (result, guard) = response.map_err(|error| {
            if submitted_verification_proof
                && let ServiceError::TransportSend(transport) = &error
                && !matches!(
                    transport
                        .error
                        .downcast_ref::<StreamableHttpError<StreamableHttpClientAdapterError>>(),
                    Some(StreamableHttpError::AuthRequired(_))
                )
            {
                // Session recovery must not replay the original operation after a
                // continuation (which may already have consumed a signed proof).
                // Auth challenges already return without replaying the operation.
                invalid("MCP continuation failed; the operation was not restarted")
            } else {
                error
            }
        })?;
        let input = match result {
            ServerResult::InputRequiredResult(result) => {
                serde_json::to_value(result).map_err(|_| invalid("invalid MCP input request"))?
            }
            // RMCP's InputRequest union intentionally excludes custom methods.
            ServerResult::CustomResult(result)
                if result.0.get("resultType").and_then(Value::as_str) == Some("input_required") =>
            {
                result.0
            }
            // Each method decodes its own final response, including contentless tool replies.
            result => return Ok((result, guard)),
        };
        if round + 1 == DEFAULT_MRTR_MAX_ROUNDS {
            break;
        }
        let input: RequiredInput =
            serde_json::from_value(input).map_err(|_| invalid("invalid MCP input request"))?;
        let requests = input.input_requests.unwrap_or_default();
        if requests.is_empty() && input.request_state.is_none() {
            return Err(ServiceError::UnexpectedResponse);
        }
        if requests.is_empty() {
            let millis = (50_u64 << state_only_rounds.min(/*other*/ 3)).min(/*other*/ 250);
            tokio::time::sleep(Duration::from_millis(millis)).await;
            state_only_rounds += 1;
        } else {
            state_only_rounds = 0;
        }
        let (responses, contains_proof) = respond(service, input_service, requests).await?;
        submitted_verification_proof |= contains_proof;
        let input_responses = (!responses.is_empty()).then_some(responses);
        match &mut request {
            ClientRequest::CallToolRequest(request) => {
                request.params.input_responses = input_responses;
                request.params.request_state = input.request_state;
            }
            ClientRequest::ReadResourceRequest(request) => {
                request.params.input_responses = input_responses;
                request.params.request_state = input.request_state;
            }
            _ => return Err(ServiceError::UnexpectedResponse),
        }
    }
    Err(ServiceError::InputRequiredRoundsExceeded {
        max_rounds: DEFAULT_MRTR_MAX_ROUNDS,
    })
}

// rmcp exposes closure status but no awaitable notification for transport EOF.
pub(crate) async fn wait_for_close(service: &RunningService<RoleClient, ElicitationClientService>) {
    while !service.is_closed() && !service.peer().is_transport_closed() {
        tokio::time::sleep(Duration::from_millis(/*millis*/ 50)).await;
    }
}

async fn respond(
    service: &RunningService<RoleClient, ElicitationClientService>,
    input_service: &ElicitationClientService,
    requests: BTreeMap<String, Value>,
) -> Result<(rmcp::model::InputResponses, bool), ServiceError> {
    // Parse the whole round before presenting any prompts. Only standard MCP
    // inputs and supported OpenAI elicitation modes are accepted.
    let requests = requests
        .into_iter()
        .map(|(key, value)| parse_input(value).map(|request| (key, request)))
        .collect::<Result<Vec<_>, _>>()?;
    let responses =
        futures::future::try_join_all(requests.into_iter().map(|(key, request)| async move {
            let native_verification = matches!(&request, ServerRequest::CustomRequest(request)
                    if request.params.as_ref().and_then(|params| params.get("mode"))
                        .and_then(Value::as_str) == Some(crate::user_verification::MODE));
            let result = respond_one(service, input_service, request).await?;
            let contains_proof = native_verification
                && result.get("action").and_then(Value::as_str) == Some("accept");
            Ok::<_, ServiceError>((key, result, contains_proof))
        }));
    let responses = tokio::select! {
        biased;
        () = wait_for_close(service) => return Err(ServiceError::TransportClosed),
        responses = responses => responses?,
    };
    let contains_proof = responses.iter().any(|(_, _, proof)| *proof);
    let responses = responses
        .into_iter()
        .map(|(key, value, _)| (key, value))
        .collect();
    Ok((responses, contains_proof))
}

pub(crate) async fn respond_one(
    service: &RunningService<RoleClient, ElicitationClientService>,
    input_service: &ElicitationClientService,
    mut request: ServerRequest,
) -> Result<Value, ServiceError> {
    // Prompts outlive individual transport requests, including across
    // session recovery, so their IDs must not reuse a peer's counter.
    let id = NEXT_INPUT_ID.fetch_add(1, Ordering::Relaxed);
    let request_id = RequestId::String(format!("mcp-input/{id}").into());
    let mut context = RequestContext::new(request_id, service.peer().clone());
    context.meta = std::mem::take(request.get_meta_mut());
    context.extensions = std::mem::take(request.extensions_mut());
    let result = input_service
        .handle_request(request, context)
        .await
        .map_err(ServiceError::McpError)?;
    serde_json::to_value(result).map_err(|_| invalid("invalid MCP input response"))
}

pub(crate) fn standard_input(request: InputRequest) -> Result<ServerRequest, ServiceError> {
    match request {
        InputRequest::CreateMessage(request) => Ok(ServerRequest::CreateMessageRequest(request)),
        InputRequest::Elicitation(request) => Ok(ServerRequest::ElicitRequest(request)),
        InputRequest::ListRoots(request) => Ok(ServerRequest::ListRootsRequest(request)),
        _ => Err(ServiceError::UnexpectedResponse),
    }
}

fn parse_input(value: Value) -> Result<ServerRequest, ServiceError> {
    if let Ok(request) = serde_json::from_value::<InputRequest>(value.clone()) {
        return standard_input(request);
    }
    let request: ServerRequest =
        serde_json::from_value(value).map_err(|_| invalid("invalid MCP input request"))?;
    if let ServerRequest::CustomRequest(request) = &request
        && request.method == "openai/elicitation/create"
    {
        match request
            .params
            .as_ref()
            .and_then(|params| params.get("mode"))
            .and_then(Value::as_str)
        {
            Some("form") => {
                crate::elicitation_client_service::openai_elicitation_form(request.clone())
                    .map_err(ServiceError::McpError)?;
            }
            Some(crate::user_verification::MODE) => {
                crate::user_verification::parse_request(request.clone())
                    .map_err(ServiceError::McpError)?;
            }
            _ => return Err(invalid("unsupported OpenAI elicitation mode")),
        }
        return Ok(ServerRequest::CustomRequest(request.clone()));
    }
    Err(invalid("unsupported MCP input request"))
}

/// Raw dispatch preserves request hooks and cancellation, but bypasses rmcp's
/// `call_tool_once` recovery of successful tool replies without `content`.
pub(crate) fn complete_tool_result(result: ServerResult) -> Result<CallToolResult, ServiceError> {
    let (result_type, meta) = match result {
        ServerResult::CallToolResult(result) => return Ok(result),
        ServerResult::EmptyResult(_) => (None, None),
        // rmcp only deserializes an acknowledgement with resultType "complete".
        ServerResult::TaskAckResult(ack) => (Some(ack.result_type), ack.meta),
        ServerResult::CustomResult(CustomResult(Value::Object(mut fields)))
            if fields.get("_meta").is_some_and(Value::is_object) =>
        {
            // Accept extra fields as 3.6 did. Let rmcp validate the
            // discriminator and all known tool fields, including malformed content.
            if fields.get("content").is_none_or(Value::is_null) {
                fields.insert("content".to_string(), Value::Array(Vec::new()));
            }
            return serde_json::from_value(Value::Object(fields))
                .map_err(|_| ServiceError::UnexpectedResponse);
        }
        _ => return Err(ServiceError::UnexpectedResponse),
    };
    let mut result = CallToolResult::default();
    result.result_type = result_type;
    result.meta = meta;
    Ok(result)
}

fn invalid(message: &'static str) -> ServiceError {
    ServiceError::McpError(rmcp::ErrorData::invalid_request(
        message, /*data*/ None,
    ))
}
