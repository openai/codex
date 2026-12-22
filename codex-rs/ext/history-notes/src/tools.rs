//! Registers each typed request with its backend and preserves model-only media in tool outputs.

use crate::backend::Handle;
use crate::backend::Request;
use crate::requests::HISTORY;
use crate::requests::HistoryListItems;
use crate::requests::HistoryListWindows;
use crate::requests::HistoryReadItem;
use crate::requests::HistorySearchContents;
use crate::requests::NOTES;
use crate::requests::Namespace;
use crate::requests::NotesAppendToFile;
use crate::requests::NotesListFilesByPrefix;
use crate::requests::NotesReadFile;
use crate::requests::NotesSearchContents;
use crate::requests::NotesWriteFile;
use crate::responses;
use codex_core::config::HistoryNotesConfig;
use codex_extension_api::ExtensionData;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ResponsesApiTool;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolExecutorFuture;
use codex_extension_api::ToolName;
use codex_extension_api::ToolOutput;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolSpec;
use codex_extension_api::parse_tool_input_schema;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::openai_models::HistoryToolMessages;
use codex_protocol::openai_models::NotesToolMessages;
use codex_protocol::openai_models::ToolMessage;
use codex_tools::CodeModeToolResult;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolCallSource;
use codex_tools::ToolExposure;
use codex_tools::ToolOutputSchema;
use codex_tools::with_catalog_tool_message;
use codex_utils_output_truncation::TruncationPolicy;
use schemars::JsonSchema;
use schemars::r#gen::SchemaSettings;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;
use std::marker::PhantomData;
use std::sync::Arc;

pub(crate) type Executor = Arc<dyn ToolExecutor>;

// Keep the catalog key, tool name, request type and HTTP route in one registration.
macro_rules! register_tools {
    ($( $catalog:ident: $messages:ty => $namespace:ident {
        $( $name:ident: $request:ty => $response:ty $( [parallel = $parallel:literal] )? ),+ $(,)?
    } ),+ $(,)?) => {
        $($(impl Request for $request {
            type Response = $response;
            const NAMESPACE: Namespace = $namespace;
            const NAME: &'static str = stringify!($name);
            $(const PARALLEL: bool = $parallel;)?
        })+)+

        pub(crate) fn history_notes_tools<B>(
            backend: &B,
            selection: HistoryNotesConfig,
            step: &ExtensionData,
        ) -> Vec<Executor>
        where
            $($(B: Handle<$request>,)+)+
        {
            let mut executors: Vec<Executor> = Vec::new();
            $(if selection.$catalog {
                let $catalog = step.get::<$messages>();
                $(executors.push(Arc::new(HistoryNotesTool::<$request, B> {
                    request: PhantomData,
                    backend: backend.clone(),
                    spec: tool_spec::<$request, <B as Handle<$request>>::Output>(
                        $catalog.as_deref().and_then(|messages| messages.namespace_description.as_deref()),
                        $catalog.as_deref().and_then(|messages| messages.$name.as_ref()),
                    ),
                }));)+
            })+
            executors
        }
    };
}

register_tools! {
    history: HistoryToolMessages => HISTORY {
        list_windows: HistoryListWindows => responses::HistoryListWindowsResult,
        list_items: HistoryListItems => responses::HistoryListItemsResult,
        read_item: HistoryReadItem => responses::HistoryReadItemResult,
        search_contents: HistorySearchContents => responses::HistorySearchContentsResult,
    },
    notes: NotesToolMessages => NOTES {
        list_files_by_prefix: NotesListFilesByPrefix => responses::NotesListFilesByPrefixResponse,
        read_file: NotesReadFile => responses::NotesReadFileResponse,
        search_contents: NotesSearchContents => responses::NotesSearchContentsResponse,
        append_to_file: NotesAppendToFile => responses::WriteResult [parallel = false],
        write_file: NotesWriteFile => responses::WriteResult [parallel = false],
    },
}

pub(crate) fn schema<T: JsonSchema>(option_add_null_type: bool) -> Value {
    let schema = SchemaSettings::draft2019_09()
        .with(|settings| {
            settings.inline_subschemas = true;
            settings.option_add_null_type = option_add_null_type;
        })
        .into_generator()
        .into_root_schema_for::<T>()
        .schema;
    json!(schema)
}

#[expect(
    clippy::expect_used,
    reason = "the bundled request schemas are derived from fixed, documented types"
)]
fn tool_spec<R: Request, S: ToolResponse>(
    namespace_description: Option<&str>,
    message: Option<&ToolMessage>,
) -> ToolSpec {
    let mut parameters = parse_tool_input_schema(&schema::<R>(/*option_add_null_type*/ false))
        .expect("valid history and notes request schema");
    // Schemars sorts required keys. The published note write schemas put text before path.
    if let Some(required) = &mut parameters.required {
        required.sort_by_key(|name| name != "text");
    }
    let description = parameters
        .description
        .take()
        .expect("history and notes requests have descriptions")
        .into_string();
    let tool = ResponsesApiTool {
        name: R::NAME.to_string(),
        description,
        strict: false,
        parameters,
        output_schema: S::output_schema(),
        defer_loading: None,
    };
    let tool = S::with_catalog_message(tool, message);
    ToolSpec::Namespace(ResponsesApiNamespace {
        name: R::NAMESPACE.name.to_string(),
        description: namespace_description
            .unwrap_or(R::NAMESPACE.description)
            .to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(tool)],
    })
}

pub(crate) fn add_note_offset(tool: &mut ResponsesApiTool) {
    tool.parameters.properties.get_or_insert_default().insert(
        "offset_chars".into(),
        codex_tools::JsonSchema::integer(Some(
            "Zero-based character offset within the selected lines. Pass next_offset_chars with the same path and line range until absent. Concatenate text exactly. Restart if the file changes.".into(),
        )),
    );
}

struct HistoryNotesTool<R, B> {
    request: PhantomData<R>,
    backend: B,
    spec: ToolSpec,
}

impl<R: Request, B: Handle<R>> ToolExecutor for HistoryNotesTool<R, B> {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(R::NAMESPACE.name, R::NAME)
    }

    fn spec(&self) -> ToolSpec {
        let mut spec = self.spec.clone();
        if self.backend.uses_harness_contract()
            && let ToolSpec::Namespace(namespace) = &mut spec
            && let Some(ResponsesApiNamespaceTool::Function(tool)) = namespace.tools.first_mut()
        {
            if self.backend.exposure() == ToolExposure::CodeModeOnly {
                tool.output_schema =
                    Some(schema::<R::Response>(/*option_add_null_type*/ true).into());
            }
            // Catalog parameter overrides may predate hosted pagination.
            let properties = tool.parameters.properties.get_or_insert_default();
            match R::NAME {
                "read_item" => {
                    if let Some(id) = properties.get_mut("item_id") {
                        id.description = Some(
                            "Item ID from History or the value after id= in the message header."
                                .into(),
                        );
                    }
                }
                "read_file" => add_note_offset(tool),
                "list_windows" | "list_items" | "list_files_by_prefix" | "search_contents" => {
                    properties.entry("cursor".into()).or_insert_with(|| {
                        codex_tools::JsonSchema::string(Some(
                            "Repeat this request with next_cursor until absent.".into(),
                        ))
                    });
                    tool.description.push_str(" Read the results array and n_returned. Pass next_cursor as cursor to continue.");
                }
                _ => {}
            }
        }
        spec
    }

    fn exposure(&self) -> ToolExposure {
        self.backend.exposure()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        R::PARALLEL
    }

    fn handle<'a>(&'a self, call: ToolCall<'a>) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            // A cell can outlive the step that advertised these tools.
            let available = match call.source {
                ToolCallSource::Direct => self.exposure().is_direct(),
                ToolCallSource::CodeMode { .. } => self.exposure().is_available_in_code_mode(),
            };
            if !available {
                return Err(FunctionCallError::RespondToModel(
                    "This tool is unavailable in the current tool mode.".into(),
                ));
            }
            let input = parse_arguments(call.function_arguments()?)?;
            let response = self
                .backend
                .handle(call.truncation_policy, input)
                .await
                .map_err(FunctionCallError::RespondToModel)?;
            response.into_tool_output(call.truncation_policy)
        })
    }
}

fn parse_arguments<T: DeserializeOwned>(arguments: &str) -> Result<T, FunctionCallError> {
    serde_json::from_str(if arguments.trim().is_empty() {
        "{}"
    } else {
        arguments
    })
    .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))
}

/// Supplies the advertised output schema and renders a backend response for the model.
pub(crate) trait ToolResponse {
    fn output_schema() -> Option<ToolOutputSchema> {
        None
    }

    fn with_catalog_message(
        tool: ResponsesApiTool,
        message: Option<&ToolMessage>,
    ) -> ResponsesApiTool {
        with_catalog_tool_message(tool, message)
    }

    fn into_tool_output(
        self,
        budget: TruncationPolicy,
    ) -> Result<Box<dyn ToolOutput>, FunctionCallError>;
}

impl ToolResponse for HistoryNotesToolOutput {
    fn into_tool_output(
        self,
        _budget: TruncationPolicy,
    ) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
        Ok(Box::new(self))
    }
}

pub(crate) struct HistoryNotesToolOutput {
    log_result: Value,
    output: FunctionCallOutputPayload,
    code_mode_result: Value,
}

impl HistoryNotesToolOutput {
    pub(crate) fn new(mut result: Value) -> Result<Self, FunctionCallError> {
        let images = Self::take_images(&mut result)?;
        let encrypted = result.get("encrypted_output").and_then(Value::as_str);
        let output = if encrypted.is_none() && images.is_none() {
            FunctionCallOutputPayload::from_text(result.to_string())
        } else {
            let mut content = vec![match encrypted {
                Some(text) => FunctionCallOutputContentItem::EncryptedContent {
                    encrypted_content: text.to_string(),
                },
                None => FunctionCallOutputContentItem::InputText {
                    text: result.to_string(),
                },
            }];
            if let Some(images) = images {
                content.extend(images);
            }
            FunctionCallOutputPayload::from_content_items(content)
        };
        // Only the model receives plaintext. Logs and hooks may retain ciphertext.
        let log_result = encrypted.map_or(
            Value::Null,
            |encrypted| json!({"encrypted_output": encrypted}),
        );
        Ok(Self {
            log_result,
            output,
            code_mode_result: Value::Null,
        })
    }

    pub(crate) fn for_code_mode(mut result: Value) -> Result<Self, FunctionCallError> {
        if !result.is_object() || !result["encrypted_output"].is_null() {
            return Err(FunctionCallError::RespondToModel(
                "History backend did not return a readable result for Code Mode.".into(),
            ));
        }
        // Memento returns operation errors as HTTP 200 with a model-facing message.
        if let Some(message) = result.get("error").and_then(Value::as_str) {
            return Err(FunctionCallError::RespondToModel(message.to_owned()));
        }
        if let Some(images) = Self::take_images(&mut result)?
            && !images.is_empty()
        {
            result["attachments"] = json!(images);
        }
        Ok(Self {
            log_result: Value::Null,
            output: FunctionCallOutputPayload::from_text("[history result]".into()),
            code_mode_result: result,
        })
    }

    fn take_images(
        result: &mut Value,
    ) -> Result<Option<Vec<FunctionCallOutputContentItem>>, FunctionCallError> {
        let Some(images) = result.as_object_mut().and_then(|map| map.remove("images")) else {
            return Ok(None);
        };
        let invalid_image = || {
            FunctionCallError::RespondToModel(
                "History backend returned invalid image content.".to_string(),
            )
        };
        let images = images.as_array().ok_or_else(invalid_image)?;
        let mut content = Vec::with_capacity(images.len());
        for image in images {
            let data = image
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(invalid_image)?;
            let mime_type = image
                .get("mime_type")
                .and_then(Value::as_str)
                .ok_or_else(invalid_image)?;
            let detail =
                serde_json::from_value(image.get("detail").cloned().unwrap_or(Value::Null))
                    .map_err(|_| invalid_image())?;
            content.push(FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: Arc::from(format!("data:{mime_type};base64,{data}")),
                },
                detail,
            });
        }
        Ok(Some(content))
    }
}

impl ToolOutput for HistoryNotesToolOutput {
    fn log_output(&self) -> String {
        self.log_result.to_string()
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn post_tool_use_response(&self, _call_id: &str, _payload: &ToolPayload) -> Option<Value> {
        // Hooks must not receive model-only image attachments.
        Some(self.log_result.clone())
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output: self.output.clone(),
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        CodeModeToolResult::from(self.code_mode_result.clone())
    }
}

#[cfg(test)]
#[path = "tools_tests.rs"]
mod tests;
