//! Prepares nested tool definitions for execution and search.
//! Cached definitions stay borrowed; rendered schemas are dropped after augmentation.

use crate::config::Config;
use crate::tools::registry::CoreToolRuntime;
use codex_code_mode::SchemaComposition;
use codex_code_mode::ToolDefinition;
use codex_features::Feature;
use codex_tools::CodeModeSchemaOptions;
use codex_tools::ToolSpec;
use std::borrow::Cow;

pub(crate) fn code_mode_schema_options(config: &Config) -> CodeModeSchemaOptions {
    CodeModeSchemaOptions {
        input_schema_max_bytes: config.code_mode.tool_input_schema_max_bytes,
        composition: if config.features.enabled(Feature::CodeModeSchemaComposition) {
            SchemaComposition::IntersectSiblings
        } else {
            SchemaComposition::Legacy
        },
    }
}

pub(crate) fn prepare_code_mode_tool_definitions<'a>(
    runtime: Option<&'a dyn CoreToolRuntime>,
    spec: impl FnOnce() -> Cow<'a, ToolSpec>,
    schema_options: CodeModeSchemaOptions,
    catalog_format: codex_code_mode::ToolCatalogFormat,
) -> Cow<'a, [ToolDefinition]> {
    if let Some(definitions) = runtime
        .and_then(|runtime| runtime.cached_code_mode_definitions(schema_options, catalog_format))
    {
        return Cow::Borrowed(definitions);
    }

    let spec = spec();
    let mut definitions = codex_tools::collect_code_mode_tool_definitions(
        std::iter::once(spec.as_ref()),
        schema_options,
        catalog_format,
    );
    for definition in &mut definitions {
        definition.input_schema = None;
        definition.output_schema = None;
    }
    Cow::Owned(definitions)
}
