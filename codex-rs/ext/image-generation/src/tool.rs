use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_api::GifOptions;
use codex_api::ImageBackground;
use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageOutput;
use codex_api::ImageQuality;
use codex_attachment_store::UploadContent;
use codex_attachment_store::UploadRequest;
use codex_attachment_store::UploadResult;
use codex_config::types::ImageGenerationPromptGuidance;
use codex_config::types::ImageGenerationSettings;
use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
use codex_exec_server::LOCAL_FS;
use codex_extension_api::ConversationHistory;
use codex_extension_api::ExtensionMetrics;
use codex_extension_api::ExtensionTurnItem;
use codex_extension_api::FunctionCallError;
use codex_extension_api::LocalEnvironmentName;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolEnvironment;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolName;
use codex_extension_api::ToolOutput;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolSpec;
use codex_extension_api::parse_tool_input_schema;
use codex_extension_items::ExtensionItem;
use codex_extension_items::image_generation::GeneratedImageRef;
use codex_extension_items::image_generation::ImageGenerationFailure;
use codex_extension_items::image_generation::ImageGenerationInputImage;
use codex_extension_items::image_generation::ImageGenerationItem;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ContentItem;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ImageGenerationBeginEvent;
use codex_protocol::protocol::ImageGenerationEndEvent;
use codex_tools::CodeModeToolResult;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolExposure;
use codex_tools::default_namespace_description;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_image::PromptImageMode;
use codex_utils_image::load_for_prompt_bytes;
use codex_utils_path_uri::EnvironmentPathUri;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use schemars::JsonSchema;
use schemars::r#gen::SchemaSettings;
use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::IMAGE_GEN_NAMESPACE;
use crate::IMAGEGEN_TOOL_NAME;
use crate::artifact::GeneratedImageFormat;
use crate::artifact::IMAGE_DISPLAY_HINT;
use crate::artifact::image_generation_artifact_path;
use crate::artifact::image_generation_output_hint;
use crate::backend::CodexImagesBackend;

const IMAGE_MODEL: &str = "gpt-image-2";
const MAX_EDIT_IMAGES: usize = 5;
const MAX_EXECUTOR_GENERATED_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_EXECUTOR_GENERATED_IMAGE_BASE64_BYTES: usize =
    MAX_EXECUTOR_GENERATED_IMAGE_BYTES.div_ceil(3) * 4;
const IMAGEGEN_DESCRIPTION: &str = include_str!("../imagegen_description.md");
const CONTEXTUAL_PROMPT_GUIDANCE: &str = concat!(
    "ImageGen sees only the prompt and images you send. Preserve the user's request in their own ",
    "words. If it depends on earlier context, include just enough to make the request ",
    "self-contained, including what to change or keep. Leave unspecified creative choices to ",
    "ImageGen."
);
const MINIMAL_REWRITE_PROMPT_GUIDANCE: &str = concat!(
    "ImageGen sees only the prompt and images you send. Start with the user's own words. When ",
    "the request is already self-contained, keep it close to the original. Add only the context ",
    "needed to understand the request, including what to change or preserve. Describe the ",
    "intended effect and leave the visual solution open. Avoid prescribing composition, ",
    "typography, colors, or other creative details the user hasn't specified."
);
const REAL_WORLD_DETAILS_GUIDANCE: &str = concat!(
    "When the design could introduce real-world details or claims the user hasn't provided, give ",
    "ImageGen brief, context-specific guidance to avoid inventing them. Use placeholders where ",
    "missing information would help complete the layout. Leave room for creative copy, fictional ",
    "details, and other additions that serve the user's intent."
);
const IMAGEGEN_GIF_DESCRIPTION: &str = include_str!("../imagegen_gif_description.md");

#[derive(Clone)]
pub(crate) struct ImageGenerationTool {
    backend: CodexImagesBackend,
    save_root: Option<AbsolutePathBuf>,
    thread_id: String,
    gif_enabled: bool,
    prompt_guidance: ImageGenerationPromptGuidance,
    exposure: ToolExposure,
    per_environment_context: bool,
    local_name: Option<Arc<LocalEnvironmentName>>,
    metrics: Option<Arc<dyn ExtensionMetrics>>,
}

impl ImageGenerationTool {
    /// Creates an image-generation tool backed by an image API executor.
    pub(crate) fn new(
        backend: CodexImagesBackend,
        save_root: Option<AbsolutePathBuf>,
        thread_id: String,
        settings: &ImageGenerationSettings,
        exposure: ToolExposure,
        local_name: Option<Arc<LocalEnvironmentName>>,
        metrics: Option<Arc<dyn ExtensionMetrics>>,
    ) -> Self {
        Self {
            backend,
            save_root,
            thread_id,
            gif_enabled: settings.gif_enabled,
            prompt_guidance: settings.prompt_guidance,
            exposure,
            per_environment_context: settings.per_environment_context,
            local_name,
            metrics,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ImagegenArgs<P = LegacyAppPathString> {
    prompt: String,
    /// Set this to create a simple looping GIF with 2–16 frames. Use {} for defaults.
    gif: Option<GifOptions>,
    /// Whether the output should have a transparent background. Defaults to false.
    #[serde(default)]
    transparent_background: bool,
    #[schemars(length(max = 5))]
    referenced_image_paths: Option<Vec<P>>,
    #[schemars(range(min = 1, max = 5))]
    num_last_images_to_include: Option<usize>,
}

impl<P: serde::de::DeserializeOwned> ImagegenArgs<P> {
    fn parse(arguments: &str) -> Result<Self, FunctionCallError> {
        let args: Self = serde_json::from_str(arguments)
            .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))?;
        if args
            .referenced_image_paths
            .as_ref()
            .is_some_and(|paths| paths.len() > MAX_EDIT_IMAGES)
        {
            return Err(FunctionCallError::RespondToModel(format!(
                "`referenced_image_paths` must contain at most {MAX_EDIT_IMAGES} paths"
            )));
        }
        Ok(args)
    }

    fn edit_reference_source(&self) -> Option<&'static str> {
        let paths = self.referenced_image_paths.as_deref().unwrap_or_default();
        match (paths.is_empty(), self.num_last_images_to_include) {
            (false, None) => Some("referenced_image_paths"),
            (true, Some(_)) => Some("num_last_images_to_include"),
            (true, None) | (false, Some(_)) => None,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QualifiedImagePath {
    /// ID from <environment_context>. Required when more than one environment is attached.
    environment_id: Option<String>,
    /// Absolute path to the image on that environment.
    path: LegacyAppPathString,
}

fn legacy_end_event(item: &ImageGenerationItem) -> EventMsg {
    EventMsg::ImageGenerationEnd(ImageGenerationEndEvent {
        call_id: item.id.clone(),
        status: item.status.clone(),
        revised_prompt: item.revised_prompt.clone(),
        image: item.image.clone(),
        transparent_background: item.transparent_background,
        failure: item.failure.clone(),
        saved_path: item.saved_path.clone(),
        saved_path_uri: item.saved_path_uri.clone(),
        input_images: item.input_images.clone(),
        generation_id: item.generation_id.clone(),
        image_metadata: item.image_metadata.clone(),
    })
}

fn extension_turn_item(item: ImageGenerationItem, legacy_event: EventMsg) -> ExtensionTurnItem {
    ExtensionTurnItem {
        item: ExtensionItem::ImageGeneration(item),
        legacy_events: vec![legacy_event],
    }
}

impl ToolExecutor for ImageGenerationTool {
    /// Keeps the tool in the existing image-generation Responses namespace.
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(IMAGE_GEN_NAMESPACE, IMAGEGEN_TOOL_NAME)
    }

    /// Advertises a rewritten prompt, background choice, and optional edit references.
    fn spec(&self) -> ToolSpec {
        imagegen_tool_spec(
            self.gif_enabled,
            self.per_environment_context,
            self.exposure,
            self.prompt_guidance,
        )
    }

    // TODO(sayan): Allow choosing an environment for workspace saves.
    fn uses_only_default_environment(&self) -> bool {
        true
    }

    fn environment_arguments(
        &self,
        payload: &ToolPayload,
    ) -> Result<Vec<(&'static str, Option<String>)>, FunctionCallError> {
        if !self.per_environment_context {
            return Ok(Vec::new());
        }
        let ToolPayload::Function { arguments } = payload else {
            return Err(FunctionCallError::Fatal(
                "expected imagegen arguments".into(),
            ));
        };
        let args = ImagegenArgs::<QualifiedImagePath>::parse(arguments)?;
        Ok(args
            .referenced_image_paths
            .into_iter()
            .flatten()
            .map(|image| ("referenced_image_paths", image.environment_id))
            .collect())
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    /// Executes the selected image operation and returns the completed image result.
    fn handle<'a>(&'a self, call: ToolCall<'a>) -> codex_extension_api::ToolExecutorFuture<'a> {
        Box::pin(self.handle_call(call))
    }
}

impl ImageGenerationTool {
    async fn handle_call(
        &self,
        call: ToolCall<'_>,
    ) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
        let args = if self.per_environment_context {
            let args = ImagegenArgs::<QualifiedImagePath>::parse(call.function_arguments()?)?;
            // Core resolves one filesystem per image, in input order.
            ImagegenArgs {
                prompt: args.prompt,
                gif: args.gif,
                transparent_background: args.transparent_background,
                num_last_images_to_include: args.num_last_images_to_include,
                referenced_image_paths: args
                    .referenced_image_paths
                    .map(|images| images.into_iter().map(|image| image.path).collect()),
            }
        } else {
            ImagegenArgs::parse(call.function_arguments()?)?
        };
        // Count the model's choice even when the requested images can't be resolved.
        if let Some(metrics) = &self.metrics
            && let Some(source) = args.edit_reference_source()
        {
            metrics.counter(
                "codex.image_gen.edit.call",
                /*inc*/ 1,
                &[("reference_source", source)],
            );
        }
        if args.gif.is_some() && !self.gif_enabled {
            return Err(FunctionCallError::RespondToModel(
                "GIF output is unavailable in this session.".to_string(),
            ));
        }
        let PreparedImageRequest {
            request,
            input_images,
        } = request_for_call_args(&args, call.conversation_history, &call.environments).await?;
        call.turn_item_emitter
            .emit_started(extension_turn_item(
                ImageGenerationItem {
                    id: call.call_id.clone(),
                    status: "in_progress".to_string(),
                    revised_prompt: None,
                    image: GeneratedImageRef::Inline {
                        result: Arc::default(),
                    },
                    transparent_background: None,
                    failure: None,
                    saved_path: None,
                    saved_path_display: None,
                    saved_path_uri: None,
                    input_images: Vec::new(),
                    imagegen_request_id: None,
                    generation_id: None,
                    image_metadata: Default::default(),
                },
                EventMsg::ImageGenerationBegin(ImageGenerationBeginEvent {
                    call_id: call.call_id.clone(),
                }),
            ))
            .await;
        let result = match request {
            ImageRequest::Generate(request) => {
                self.backend
                    .generate(request, &call.turn_id, call.codex_turn_metadata.as_deref())
                    .await
            }
            ImageRequest::Edit(request) => {
                self.backend
                    .edit(request, &call.turn_id, call.codex_turn_metadata.as_deref())
                    .await
            }
        }
        .map_err(|error| {
            (
                format!("image generation failed: {}", error.message()),
                usage_limit_failure(error.codex_error()),
                error.imagegen_request_id().map(str::to_string),
            )
        })
        .and_then(|(response, imagegen_request_id)| {
            let transparent_background = match response.background {
                Some(ImageBackground::Transparent) => Some(true),
                Some(ImageBackground::Opaque) => Some(false),
                Some(ImageBackground::Auto) | None => None,
            };
            match response.data.into_iter().next() {
                Some(data) => Ok((data, transparent_background, imagegen_request_id)),
                None => Err((
                    "image generation returned no image data".to_string(),
                    None,
                    imagegen_request_id,
                )),
            }
        });
        let (data, transparent_background, imagegen_request_id) = match result {
            Ok(result) => result,
            Err((message, failure, imagegen_request_id)) => {
                let item = ImageGenerationItem {
                    id: call.call_id.clone(),
                    status: "failed".to_string(),
                    revised_prompt: Some(args.prompt),
                    image: GeneratedImageRef::Inline {
                        result: Arc::default(),
                    },
                    transparent_background: None,
                    failure,
                    saved_path: None,
                    saved_path_display: None,
                    saved_path_uri: None,
                    input_images: Vec::new(),
                    imagegen_request_id,
                    generation_id: None,
                    image_metadata: Default::default(),
                };
                let legacy_event = legacy_end_event(&item);
                call.turn_item_emitter
                    .emit_completed(extension_turn_item(item, legacy_event))
                    .await;
                return Err(FunctionCallError::RespondToModel(message));
            }
        };
        let result = Arc::<str>::from(data.b64_json);
        // TODO(anp): Support workspace saves when the environment uses foreign paths.
        let default_environment = call.environments.first().filter(|env| env.is_default);
        let saved = save_image_generation_result(
            self.save_root.as_ref(),
            default_environment,
            &self.thread_id,
            &call.call_id,
            &result,
        )
        .await;
        let (saved_path, saved_path_uri) =
            saved.as_ref().map(SavedImage::paths).unwrap_or_default();
        let output_hint = saved.as_ref().map(|file| {
            file.output_hint(
                default_environment.map(|env| env.environment_id.as_str()),
                self.local_name.as_ref().map(|name| name.0.as_str()),
            )
        });
        // The UI item retains its attachment-store reference, while the model-facing output keeps
        // the original image so Core can prepare and upload it separately.
        let encoded = result.trim();
        let image = match BASE64_STANDARD.decode(encoded) {
            Ok(data) => {
                let request = UploadRequest {
                    thread_id: self.thread_id.clone(),
                    ephemeral: call.ephemeral,
                    content: UploadContent::Image {
                        file_name: None,
                        tags: HashMap::from([("usage".to_string(), "image_gen".to_string())]),
                        data,
                    },
                };
                match call.attachment_store.upload(request).await {
                    Ok(UploadResult::File { file_id }) => GeneratedImageRef::File { file_id },
                    Ok(UploadResult::Inline { .. }) => GeneratedImageRef::Inline {
                        // Inline uploads return the original bytes. Preserve the normalized base64.
                        result: if encoded.len() == result.len() {
                            Arc::clone(&result)
                        } else {
                            Arc::from(encoded)
                        },
                    },
                    Err(error) => {
                        tracing::warn!(
                            kind = ?error.kind(),
                            "failed to upload generated image"
                        );
                        GeneratedImageRef::Inline {
                            result: Arc::clone(&result),
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!("failed to decode generated image for upload: {error}");
                GeneratedImageRef::Inline {
                    result: Arc::clone(&result),
                }
            }
        };
        let item = ImageGenerationItem {
            id: call.call_id.clone(),
            status: "completed".to_string(),
            revised_prompt: Some(args.prompt),
            image,
            transparent_background,
            failure: None,
            saved_path_display: None,
            saved_path,
            saved_path_uri: saved_path_uri.map(Box::new),
            input_images,
            imagegen_request_id,
            generation_id: data.generation_id,
            image_metadata: data.image_metadata,
        };
        let legacy_event = legacy_end_event(&item);
        call.turn_item_emitter
            .emit_completed(extension_turn_item(item, legacy_event))
            .await;
        Ok(Box::new(GeneratedImageOutput {
            result,
            output_hint,
        }))
    }
}

fn usage_limit_failure(error: &CodexErr) -> Option<ImageGenerationFailure> {
    let CodexErrorDetails::UsageLimitReached(usage_limit) = error.details() else {
        return None;
    };
    let rate_limits = usage_limit.rate_limits.as_deref()?;
    let limit_id = rate_limits.limit_id.as_deref()?;
    if !matches!(limit_id, "image_gen" | "imagegen_premium") {
        return None;
    }

    let resets_at = if let Some(reset_at) = usage_limit.resets_at.as_ref() {
        Some(reset_at.timestamp())
    } else {
        [rate_limits.primary.as_ref(), rate_limits.secondary.as_ref()]
            .into_iter()
            .flatten()
            .filter(|window| window.used_percent >= 100.0)
            .filter_map(|window| window.resets_at)
            .max()
    };

    Some(ImageGenerationFailure::UsageLimitExceeded {
        limit_id: limit_id.to_string(),
        resets_at,
    })
}

/// Carry the owner from the write itself. A reference image may have been
/// read somewhere entirely different from the generated artifact.
struct SavedImage {
    owner: String,
    path: AbsolutePathBuf,
}

impl SavedImage {
    fn paths(&self) -> (Option<LegacyAppPathString>, Option<EnvironmentPathUri>) {
        let uri = PathUri::for_file_link(self.path.as_path())
            .and_then(|path| EnvironmentPathUri::new(self.owner.clone(), path).ok());
        (
            self.path.to_str().map(LegacyAppPathString::from_string),
            uri,
        )
    }

    fn output_hint(&self, default_owner: Option<&str>, local_name: Option<&str>) -> String {
        let hint = match self.path.to_str() {
            Some(path) if default_owner == Some(&self.owner) => {
                self.path.parent().and_then(|dir| {
                    image_generation_output_hint(format_args!(
                        "{} as {path} by default.",
                        dir.to_str()?
                    ))
                })
            }
            Some(path) if self.owner == LOCAL_ENVIRONMENT_ID => local_name.and_then(|name| {
                image_generation_output_hint(format_args!("{path} on environment {name}."))
            }),
            _ => None,
        };
        hint.unwrap_or_else(|| IMAGE_DISPLAY_HINT.to_owned())
    }
}

async fn save_image_generation_result(
    save_root: Option<&AbsolutePathBuf>,
    environment: Option<&ToolEnvironment<'_>>,
    session_id: &str,
    call_id: &str,
    result: &str,
) -> Option<SavedImage> {
    let (owner, output_dir, save_result) = match save_root {
        Some(save_root) => {
            let path = image_generation_artifact_path(
                save_root,
                session_id,
                call_id,
                GeneratedImageFormat::from_base64(result),
            );
            let output_dir = path.parent().unwrap_or_else(|| save_root.clone());
            let save_result: io::Result<AbsolutePathBuf> = async {
                let bytes = BASE64_STANDARD
                    .decode(result.trim().as_bytes())
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if let Some(parent) = path.parent() {
                    LOCAL_FS
                        .create_directory(
                            &PathUri::from_abs_path(&parent),
                            CreateDirectoryOptions {
                                recursive: true,
                                follow_symlinks: true,
                            },
                            /*sandbox*/ None,
                        )
                        .await?;
                }
                LOCAL_FS
                    .write_file(
                        &PathUri::from_abs_path(&path),
                        bytes,
                        Default::default(),
                        /*sandbox*/ None,
                    )
                    .await?;
                Ok(path)
            }
            .await;
            (LOCAL_ENVIRONMENT_ID, output_dir, save_result)
        }
        None => {
            let environment = environment?;
            let cwd = environment.cwd.to_abs_path().ok()?;
            let fs = environment.fs();
            let output_dir = cwd.join("generated_images");
            let save_result: io::Result<AbsolutePathBuf> = async {
                let result = result.trim();
                if result.len() > MAX_EXECUTOR_GENERATED_IMAGE_BASE64_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "generated image exceeds the executor file size limit",
                    ));
                }
                let bytes = BASE64_STANDARD
                    .decode(result.as_bytes())
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if bytes.len() > MAX_EXECUTOR_GENERATED_IMAGE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "generated image exceeds the executor file size limit",
                    ));
                }

                let artifact_path = image_generation_artifact_path(
                    &cwd,
                    session_id,
                    call_id,
                    GeneratedImageFormat::from_base64(result),
                );
                let path = output_dir.join(artifact_path.as_path().file_name().unwrap_or_default());
                if let Some(parent) = path.parent() {
                    let parent_uri = PathUri::from_abs_path(&parent);
                    fs.create_directory(
                        &parent_uri,
                        CreateDirectoryOptions {
                            recursive: true,
                            follow_symlinks: true,
                        },
                    )
                    .await?;

                    // Full-access executor contexts do not prevent symlinked output directories.
                    let metadata = fs.get_metadata(&parent_uri, Default::default()).await?;
                    if metadata.is_symlink || !metadata.is_directory {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "generated image directory is not a real directory",
                        ));
                    }
                }

                // Existing destination hardlinks could otherwise overwrite files outside the workspace.
                let path_uri = PathUri::from_abs_path(&path);
                match fs.get_metadata(&path_uri, Default::default()).await {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "generated image destination already exists",
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }

                fs.write_file(&path_uri, bytes, Default::default()).await?;
                Ok(path)
            }
            .await;
            (environment.environment_id.as_str(), output_dir, save_result)
        }
    };

    match save_result {
        Ok(path) => Some(SavedImage {
            owner: owner.to_owned(),
            path,
        }),
        Err(error) => {
            tracing::warn!(
                call_id = %call_id,
                output_dir = %output_dir.display(),
                "failed to save generated image: {error}"
            );
            None
        }
    }
}

#[derive(Debug, PartialEq)]
enum ImageRequest {
    Generate(ImageGenerationRequest),
    Edit(ImageEditRequest),
}

#[derive(Debug, PartialEq)]
struct PreparedImageRequest {
    request: ImageRequest,
    input_images: Vec<ImageGenerationInputImage>,
}

struct LoadedInputImage {
    image: ImageReference,
    identity: ImageGenerationInputImage,
}

async fn request_for_call_args(
    args: &ImagegenArgs,
    history: ConversationHistory,
    environments: &[ToolEnvironment<'_>],
) -> Result<PreparedImageRequest, FunctionCallError> {
    let background = if args.transparent_background {
        ImageBackground::Transparent
    } else {
        ImageBackground::Opaque
    };
    let paths = args.referenced_image_paths.as_deref().unwrap_or_default();
    let mut input_images = Vec::with_capacity(paths.len());
    let images = match (paths.is_empty(), args.num_last_images_to_include) {
        (true, None) => {
            return Ok(PreparedImageRequest {
                request: ImageRequest::Generate(ImageGenerationRequest {
                    prompt: args.prompt.clone(),
                    output: args.gif.map(ImageOutput::Gif),
                    background: Some(background),
                    model: IMAGE_MODEL.to_string(),
                    n: None,
                    quality: Some(ImageQuality::Auto),
                    size: Some("auto".to_string()),
                }),
                input_images,
            });
        }
        (false, None) => {
            // Don't pin the snapshot while reading files from the executor.
            drop(history);
            let mut images = Vec::with_capacity(paths.len());
            for (index, path) in paths.iter().enumerate() {
                // Core supplies the default computer or one per named image, in input order.
                let environment = match environments {
                    [only] => Some(only),
                    targets => targets.get(index),
                };
                let Some(environment) = environment else {
                    return Err(FunctionCallError::RespondToModel(
                        "referenced image paths are unavailable. Select a ready environment."
                            .into(),
                    ));
                };
                let input = load_input_image(path, environment).await?;
                images.push(input.image);
                input_images.push(input.identity);
            }
            images
        }
        (true, Some(count)) => {
            if !(1..=MAX_EDIT_IMAGES).contains(&count) {
                return Err(FunctionCallError::RespondToModel(format!(
                    "`num_last_images_to_include` must be between 1 and {MAX_EDIT_IMAGES}"
                )));
            }
            // Pathless images have no stable reference, so this bounded window may include newer
            // unrelated images. This remains best-effort until the harness provides stable refs.
            recent_images(history.items(), count)?
        }
        (false, Some(_)) => {
            return Err(FunctionCallError::RespondToModel(
                "provide only one of `referenced_image_paths` or \
                 `num_last_images_to_include`"
                    .to_string(),
            ));
        }
    };

    Ok(PreparedImageRequest {
        request: ImageRequest::Edit(ImageEditRequest {
            images,
            prompt: args.prompt.clone(),
            output: args.gif.map(ImageOutput::Gif),
            background: Some(background),
            model: IMAGE_MODEL.to_string(),
            n: None,
            quality: Some(ImageQuality::Auto),
            size: Some("auto".to_string()),
        }),
        input_images,
    })
}

fn recent_images(
    history: &[ResponseItem],
    count: usize,
) -> Result<Vec<ImageReference>, FunctionCallError> {
    let mut images = Vec::with_capacity(count);
    'history: for item in history.iter().rev() {
        let mut image_references = Vec::new();
        match item {
            ResponseItem::Message { content, .. } => {
                image_references.extend(content.iter().rev().filter_map(|item| match item {
                    ContentItem::InputImage { image, .. } => Some(image.clone()),
                    ContentItem::InputText { .. }
                    | ContentItem::InputAudio { .. }
                    | ContentItem::OutputText { .. } => None,
                }));
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                image_references.extend(output_images(output).cloned());
            }
            ResponseItem::ImageGenerationCall { result, .. } if !result.is_empty() => {
                image_references.push(ImageReference::Inline {
                    image_url: Arc::from(format!("data:image/png;base64,{result}")),
                });
            }
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => {}
        }
        for image in image_references {
            images.push(image);
            if images.len() == count {
                break 'history;
            }
        }
    }
    if images.len() != count {
        return Err(FunctionCallError::RespondToModel(format!(
            "requested the last {count} conversation images, but only {} were available",
            images.len()
        )));
    }
    images.reverse();
    Ok(images)
}

/// Extracts image references from a tool output in newest-first order.
fn output_images(output: &FunctionCallOutputPayload) -> impl Iterator<Item = &ImageReference> + '_ {
    output
        .content_items()
        .into_iter()
        .flatten()
        .rev()
        .filter_map(|item| match item {
            FunctionCallOutputContentItem::InputImage { image, .. } => Some(image),
            FunctionCallOutputContentItem::InputText { .. }
            | FunctionCallOutputContentItem::InputAudio { .. }
            | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
        })
}

async fn load_input_image(
    path: &LegacyAppPathString,
    environment: &ToolEnvironment<'_>,
) -> Result<LoadedInputImage, FunctionCallError> {
    let path_uri = environment.resolve_absolute_path(path)?;
    let bytes = environment
        .fs()
        .read_file(&path_uri, Default::default())
        .await
        .map_err(|_| {
            FunctionCallError::RespondToModel(format!(
                "unable to read referenced image at `{path}`: check that the file exists and the selected environment has read access"
            ))
        })?;
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    // The decoder uses this name for errors; the bytes came from the selected computer.
    let image = load_for_prompt_bytes(path.as_path(), bytes, PromptImageMode::Original).map_err(
        |error| {
            FunctionCallError::RespondToModel(format!(
                "unable to process referenced image at `{path}`: {error}"
            ))
        },
    )?;
    Ok(LoadedInputImage {
        image: ImageReference::Inline {
            image_url: Arc::from(image.into_data_url()),
        },
        identity: ImageGenerationInputImage {
            path_uri: EnvironmentPathUri::new(environment.environment_id.clone(), path_uri.clone())
                .ok(),
            path: path_uri.into(),
            sha256,
        },
    })
}

/// Builds the namespace function schema exposed to the model.
fn imagegen_tool_spec(
    gif_enabled: bool,
    per_environment_context: bool,
    exposure: ToolExposure,
    prompt_guidance: ImageGenerationPromptGuidance,
) -> ToolSpec {
    let mut description = IMAGEGEN_DESCRIPTION.to_string();
    let guidance = match prompt_guidance {
        ImageGenerationPromptGuidance::Control => None,
        ImageGenerationPromptGuidance::Contextual => Some(CONTEXTUAL_PROMPT_GUIDANCE),
        ImageGenerationPromptGuidance::MinimalRewrite => Some(MINIMAL_REWRITE_PROMPT_GUIDANCE),
    };
    if matches!(exposure, ToolExposure::Deferred)
        && let Some(guidance) = guidance
    {
        description.push_str("- ");
        description.push_str(guidance);
        description.push_str("\n\n");
        description.push_str(REAL_WORLD_DETAILS_GUIDANCE);
        description.push('\n');
    }
    if gif_enabled {
        description.push('\n');
        description.push_str(IMAGEGEN_GIF_DESCRIPTION);
    }
    let generator = SchemaSettings::draft2019_09()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator();
    let mut schema_value = serde_json::to_value(if per_environment_context {
        generator.into_root_schema_for::<ImagegenArgs<QualifiedImagePath>>()
    } else {
        // Preserve the original model-facing path schema, not host-native parsing.
        generator.into_root_schema_for::<ImagegenArgs<AbsolutePathBuf>>()
    })
    .unwrap_or_else(|err| panic!("imagegen schema should serialize: {err}"));
    let Value::Object(ref mut schema) = schema_value else {
        unreachable!("imagegen root schema must be an object");
    };
    if !gif_enabled && let Some(Value::Object(properties)) = schema.get_mut("properties") {
        properties.remove("gif");
    }
    let mut input_schema = Map::new();
    for key in ["properties", "required", "type", "additionalProperties"] {
        if let Some(value) = schema.remove(key) {
            input_schema.insert(key.to_string(), value);
        }
    }
    ToolSpec::Namespace(ResponsesApiNamespace {
        name: IMAGE_GEN_NAMESPACE.to_string(),
        description: default_namespace_description(IMAGE_GEN_NAMESPACE),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: IMAGEGEN_TOOL_NAME.to_string(),
            description,
            strict: false,
            parameters: parse_tool_input_schema(&Value::Object(input_schema))
                .unwrap_or_else(|err| panic!("imagegen input schema should parse: {err}")),
            output_schema: Some(
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "image_url": { "type": "string" },
                        "output_hint": { "type": "string" }
                    },
                    "required": ["image_url"],
                    "additionalProperties": false
                })
                .into(),
            ),
            defer_loading: None,
        })],
    })
}

struct GeneratedImageOutput {
    result: Arc<str>,
    output_hint: Option<String>,
}

impl ToolOutput for GeneratedImageOutput {
    /// Avoids copying image bytes into tool-call telemetry.
    fn log_output(&self) -> String {
        "[generated image]".to_string()
    }

    /// Reports a completed images request as successful tool execution.
    fn success_for_logging(&self) -> bool {
        true
    }

    /// Returns the object consumed by the code-mode `generatedImage()` helper.
    fn code_mode_result(&self, _payload: &ToolPayload) -> CodeModeToolResult {
        let mut result = Map::from_iter([(
            "image_url".to_string(),
            Value::String(format!(
                "data:{};base64,{}",
                GeneratedImageFormat::from_base64(&self.result).mime_type(),
                self.result
            )),
        )]);
        if let Some(output_hint) = &self.output_hint {
            result.insert(
                "output_hint".to_string(),
                Value::String(output_hint.clone()),
            );
        }
        CodeModeToolResult::from(Value::Object(result))
    }

    /// Returns generated bytes and persisted-artifact context for model follow-up.
    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let mut content = vec![FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: Arc::from(format!(
                    "data:{};base64,{}",
                    GeneratedImageFormat::from_base64(&self.result).mime_type(),
                    self.result
                )),
            },
            detail: Some(DEFAULT_IMAGE_DETAIL),
        }];
        if let Some(output_hint) = &self.output_hint {
            content.push(FunctionCallOutputContentItem::InputText {
                text: output_hint.clone(),
            });
        }
        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output: FunctionCallOutputPayload {
                body: FunctionCallOutputBody::ContentItems(content),
                success: Some(true),
            },
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
