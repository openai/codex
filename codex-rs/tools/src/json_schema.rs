//! Parse catalog overrides and normalize external tool schemas with their size policy.

mod compaction;
mod traversal;
mod types;

pub use types::AdditionalProperties;
pub(crate) use types::CodeModeSchemaHint;
pub use types::JsonSchema;
pub use types::JsonSchemaPrimitiveType;
pub use types::JsonSchemaType;

use compaction::DEFAULT_COMPACT_TOOL_SCHEMA_BYTES;
use compaction::compact_large_tool_schema;
use traversal::DefinitionTraversal;
use traversal::for_each_schema_child;

use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeSet;

const DEFINITION_TABLE_KEYS: [&str; 2] = ["$defs", "definitions"];
const SCHEMA_CHILD_KEYS: [&str; 4] = ["items", "anyOf", "oneOf", "allOf"];
const COMPOSITION_SCHEMA_KEYS: [&str; 3] = ["anyOf", "oneOf", "allOf"];

/// Responses only follows properties and items when selecting values to encrypt.
pub fn has_encrypted_arguments(schema: &serde_json::Map<String, JsonValue>) -> bool {
    let encrypted = |value: &JsonValue| value.as_object().is_some_and(has_encrypted_arguments);
    schema.get("encrypted").and_then(JsonValue::as_bool) == Some(true)
        || schema.get("items").is_some_and(encrypted)
        || schema
            .get("properties")
            .and_then(JsonValue::as_object)
            .is_some_and(|properties| properties.values().any(encrypted))
}

/// Reject encryption markers lost during normalization or compaction.
fn preserves_encryption(original: &JsonValue, normalized: &JsonValue) -> bool {
    let Some(schema) = original.as_object() else {
        return true;
    };
    if schema.get("encrypted").and_then(JsonValue::as_bool) == Some(true) {
        return normalized.get("encrypted").and_then(JsonValue::as_bool) == Some(true);
    }
    schema
        .iter()
        .all(|(key, value)| match (key.as_str(), value) {
            ("properties", JsonValue::Object(properties)) => properties
                .iter()
                .all(|(name, child)| preserves_encryption(child, &normalized["properties"][name])),
            ("items", JsonValue::Object(_)) => preserves_encryption(value, &normalized["items"]),
            _ => true,
        })
}

/// Parse catalog parameters without normalization or compaction.
/// Consumers own fallback and transport-specific requirements.
pub fn parse_catalog_tool_parameters(parameters: &str) -> Result<JsonSchema, &'static str> {
    let parameters: JsonValue =
        serde_json::from_str(parameters).map_err(|_| "schema is not valid JSON")?;
    if !parameters.is_object() || parameters["type"] != "object" {
        return Err("schema must declare an object type");
    }
    serde_json::from_value(parameters).map_err(|_| "schema uses unsupported JSON Schema structures")
}

/// Parse the tool `input_schema` or return an error for invalid schema.
pub fn parse_tool_input_schema(input_schema: &JsonValue) -> Result<JsonSchema, serde_json::Error> {
    let (mut value, _) = prepare_tool_input_schema(input_schema);
    let schema = compact_large_tool_schema(&mut value, DEFAULT_COMPACT_TOOL_SCHEMA_BYTES)?;
    validate_tool_input_schema(
        input_schema,
        schema,
        Some(DEFAULT_COMPACT_TOOL_SCHEMA_BYTES),
    )
}

/// Keep provider constraints for Code Mode alongside the normalized Responses schema.
pub(crate) fn parse_external_tool_input_schema(
    input_schema: &JsonValue,
    max_bytes: Option<usize>,
) -> Result<JsonSchema, serde_json::Error> {
    let budget = max_bytes.unwrap_or(DEFAULT_COMPACT_TOOL_SCHEMA_BYTES);
    let (mut value, mut hints) = prepare_tool_input_schema(input_schema);
    let mut schema = compact_large_tool_schema(&mut value, budget)?;
    // Compaction and definition pruning can discard a whole subtree, but never move one.
    hints.retain(|hint| {
        value
            .pointer(hint.path.as_str())
            .and_then(JsonValue::as_object)
            .is_some_and(|node| !node.is_empty())
    });
    schema.code_mode_hints = hints.into_boxed_slice();
    validate_tool_input_schema(input_schema, schema, Some(budget))
}

/// Parse a trusted tool `input_schema` without running large-schema compaction.
pub fn parse_tool_input_schema_without_compaction(
    input_schema: &JsonValue,
) -> Result<JsonSchema, serde_json::Error> {
    let (schema, _) = prepare_tool_input_schema(input_schema);
    validate_tool_input_schema(
        input_schema,
        serde_json::from_value(schema)?,
        /*max_bytes*/ None,
    )
}

fn prepare_tool_input_schema(input_schema: &JsonValue) -> (JsonValue, Vec<CodeModeSchemaHint>) {
    let mut schema = input_schema.clone();
    let hints = sanitize_json_schema(&mut schema);
    prune_unreachable_definitions(&mut schema);
    (schema, hints)
}

fn validate_tool_input_schema(
    original: &JsonValue,
    schema: JsonSchema,
    max_bytes: Option<usize>,
) -> Result<JsonSchema, serde_json::Error> {
    if matches!(
        schema.schema_type,
        Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::Null))
    ) {
        return Err(singleton_null_schema_error());
    }
    if original.as_object().is_some_and(has_encrypted_arguments) {
        if !preserves_encryption(original, &serde_json::to_value(&schema)?) {
            return Err(serde::de::Error::custom(
                "tool schema discarded encryption markers",
            ));
        }
        if let Some(max_bytes) = max_bytes
            && codex_utils_string::serialized_json_bytes(&schema)? > max_bytes
        {
            return Err(serde::de::Error::custom(format!(
                "encrypted tool parameters exceed the {max_bytes}-byte schema budget"
            )));
        }
    }
    Ok(schema)
}

fn has_composition_keyword(map: &serde_json::Map<String, JsonValue>) -> bool {
    COMPOSITION_SCHEMA_KEYS
        .into_iter()
        .any(|key| map.contains_key(key))
}

/// Sanitize a JSON Schema (as serde_json::Value) so it can fit our limited
/// schema representation. This function:
/// - Ensures every typed schema object has a `"type"` when required.
/// - Preserves explicit `anyOf`, `oneOf`, and `allOf`.
/// - Preserves `$ref` and reachable local `$defs` / `definitions`.
/// - Collapses `const` into single-value `enum`.
/// - Fills required child fields for object/array schema types, including
///   nullable unions, with permissive defaults when absent.
/// - Coerces object schemas with no recognized schema hints into `{}`.
fn sanitize_json_schema(value: &mut JsonValue) -> Vec<CodeModeSchemaHint> {
    // Build pointers on the way out, allocating paths only for nodes with hints.
    let mut hints = Vec::new();
    match value {
        JsonValue::Bool(_) => {
            // JSON Schema boolean form: true/false. Coerce to an accept-all string.
            *value = json!({ "type": "string" });
        }
        JsonValue::Array(values) => {
            for (index, value) in values.iter_mut().enumerate() {
                for mut hint in sanitize_json_schema(value) {
                    hint.path.push_front(index);
                    hints.push(hint);
                }
            }
        }
        JsonValue::Object(map) => {
            for key in ["properties"].into_iter().chain(DEFINITION_TABLE_KEYS) {
                let Some(table) = map.get_mut(key) else {
                    continue;
                };
                let Some(table) = table.as_object_mut() else {
                    if key != "properties" {
                        map.remove(key);
                    }
                    continue;
                };
                for (name, value) in table {
                    for mut hint in sanitize_json_schema(value) {
                        hint.path.push_front(name.as_str());
                        hint.path.push_front(key);
                        hints.push(hint);
                    }
                }
            }
            for key in SCHEMA_CHILD_KEYS
                .into_iter()
                .chain(["prefixItems", "additionalProperties"])
            {
                if let Some(value) = map.get_mut(key)
                    && !(key == "additionalProperties" && value.is_boolean())
                {
                    for mut hint in sanitize_json_schema(value) {
                        hint.path.push_front(key);
                        hints.push(hint);
                    }
                }
            }

            if let Some(const_value) = map.remove("const") {
                map.insert("enum".to_string(), JsonValue::Array(vec![const_value]));
            }

            let mut schema_types = normalized_schema_types(map);

            let inferred_type = schema_types.is_empty();
            if inferred_type && (map.contains_key("$ref") || has_composition_keyword(map)) {
                return hints;
            }

            if inferred_type {
                if map.contains_key("properties")
                    || map.contains_key("required")
                    || map.contains_key("additionalProperties")
                {
                    schema_types.push(JsonSchemaPrimitiveType::Object);
                } else if map.contains_key("items") || map.contains_key("prefixItems") {
                    schema_types.push(JsonSchemaPrimitiveType::Array);
                } else if map.contains_key("enum") || map.contains_key("format") {
                    schema_types.push(JsonSchemaPrimitiveType::String);
                } else if map.contains_key("minimum")
                    || map.contains_key("maximum")
                    || map.contains_key("exclusiveMinimum")
                    || map.contains_key("exclusiveMaximum")
                    || map.contains_key("multipleOf")
                {
                    schema_types.push(JsonSchemaPrimitiveType::Number);
                } else {
                    map.retain(|key, value| key == "encrypted" && value.as_bool() == Some(true));
                    return hints;
                }
            }

            let minimum = map.get("minimum").and_then(JsonValue::as_number);
            let maximum = map.get("maximum").and_then(JsonValue::as_number);
            if inferred_type || minimum.is_some() || maximum.is_some() {
                hints.push(CodeModeSchemaHint {
                    inferred_type,
                    minimum: minimum.cloned(),
                    maximum: maximum.cloned(),
                    ..Default::default()
                });
            }

            write_schema_types(map, &schema_types);
            ensure_default_children_for_schema_types(map, &schema_types);
        }
        _ => {}
    }
    hints
}

fn ensure_default_children_for_schema_types(
    map: &mut serde_json::Map<String, JsonValue>,
    schema_types: &[JsonSchemaPrimitiveType],
) {
    if schema_types.contains(&JsonSchemaPrimitiveType::Object) && !map.contains_key("properties") {
        map.insert(
            "properties".to_string(),
            JsonValue::Object(serde_json::Map::new()),
        );
    }

    if schema_types.contains(&JsonSchemaPrimitiveType::Array) && !map.contains_key("items") {
        map.insert("items".to_string(), json!({ "type": "string" }));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct DefinitionPointer {
    table: &'static str,
    name: String,
}

/// Prune unused root definition entries to avoid sending tokens for definitions
/// the tool schema never references.
fn prune_unreachable_definitions(value: &mut JsonValue) {
    let reachable = collect_reachable_definitions(value);
    let JsonValue::Object(map) = value else {
        return;
    };

    for table in DEFINITION_TABLE_KEYS {
        prune_schema_table(map, table, &reachable);
    }
}

fn prune_schema_table(
    map: &mut serde_json::Map<String, JsonValue>,
    table: &'static str,
    reachable: &BTreeSet<DefinitionPointer>,
) {
    let Some(JsonValue::Object(definitions)) = map.get_mut(table) else {
        return;
    };

    definitions.retain(|name, _| {
        reachable.contains(&DefinitionPointer {
            table,
            name: name.clone(),
        })
    });

    if definitions.is_empty() {
        map.remove(table);
    }
}

fn collect_reachable_definitions(value: &JsonValue) -> BTreeSet<DefinitionPointer> {
    let mut reachable = BTreeSet::new();
    let mut pending = Vec::new();

    collect_refs_outside_definitions(value, &mut pending);

    while let Some(pointer) = pending.pop() {
        if !reachable.insert(pointer.clone()) {
            continue;
        }

        if let Some(definition) = definition_for_pointer(value, &pointer) {
            collect_refs(definition, &mut pending);
        }
    }

    reachable
}

fn collect_refs_outside_definitions(value: &JsonValue, refs: &mut Vec<DefinitionPointer>) {
    match value {
        JsonValue::Array(values) => {
            for value in values {
                collect_refs_outside_definitions(value, refs);
            }
        }
        JsonValue::Object(map) => {
            collect_ref_from_map(map, refs);
            for_each_schema_child(map, DefinitionTraversal::Skip, &mut |value| {
                collect_refs_outside_definitions(value, refs);
            });
        }
        _ => {}
    }
}

fn collect_refs(value: &JsonValue, refs: &mut Vec<DefinitionPointer>) {
    match value {
        JsonValue::Array(values) => {
            for value in values {
                collect_refs(value, refs);
            }
        }
        JsonValue::Object(map) => {
            collect_ref_from_map(map, refs);
            for value in map.values() {
                collect_refs(value, refs);
            }
        }
        _ => {}
    }
}

fn collect_ref_from_map(
    map: &serde_json::Map<String, JsonValue>,
    refs: &mut Vec<DefinitionPointer>,
) {
    if let Some(JsonValue::String(schema_ref)) = map.get("$ref")
        && let Some(pointer) = parse_local_definition_ref(schema_ref)
    {
        refs.push(pointer);
    }
}

fn definition_for_pointer<'a>(
    value: &'a JsonValue,
    pointer: &DefinitionPointer,
) -> Option<&'a JsonValue> {
    let JsonValue::Object(map) = value else {
        return None;
    };

    map.get(pointer.table)
        .and_then(JsonValue::as_object)
        .and_then(|definitions| definitions.get(&pointer.name))
}

fn parse_local_definition_ref(schema_ref: &str) -> Option<DefinitionPointer> {
    let fragment = schema_ref.strip_prefix('#')?;
    let pointer = urlencoding::decode(fragment).ok()?;
    let pointer = jsonptr::Pointer::parse(pointer.as_ref()).ok()?;

    let (table_token, pointer) = pointer.split_front()?;
    let table = table_token.decoded();
    let table = DEFINITION_TABLE_KEYS
        .into_iter()
        .find(|candidate| table.as_ref() == *candidate)?;

    // Responses API non-strict mode accepts nested local refs such as
    // `#/$defs/User/properties/name`, so keep the parent definition reachable.
    let (name, _) = pointer.split_front()?;
    Some(DefinitionPointer {
        table,
        name: name.decoded().into_owned(),
    })
}

fn normalized_schema_types(
    map: &serde_json::Map<String, JsonValue>,
) -> Vec<JsonSchemaPrimitiveType> {
    let Some(schema_type) = map.get("type") else {
        return Vec::new();
    };

    match schema_type {
        JsonValue::String(schema_type) => schema_type_from_str(schema_type).into_iter().collect(),
        JsonValue::Array(schema_types) => schema_types
            .iter()
            .filter_map(JsonValue::as_str)
            .filter_map(schema_type_from_str)
            .collect(),
        _ => Vec::new(),
    }
}

fn write_schema_types(
    map: &mut serde_json::Map<String, JsonValue>,
    schema_types: &[JsonSchemaPrimitiveType],
) {
    match schema_types {
        [] => {
            map.remove("type");
        }
        [schema_type] => {
            map.insert(
                "type".to_string(),
                JsonValue::String(schema_type_name(*schema_type).to_string()),
            );
        }
        _ => {
            map.insert(
                "type".to_string(),
                JsonValue::Array(
                    schema_types
                        .iter()
                        .map(|schema_type| {
                            JsonValue::String(schema_type_name(*schema_type).to_string())
                        })
                        .collect(),
                ),
            );
        }
    }
}

fn schema_type_from_str(schema_type: &str) -> Option<JsonSchemaPrimitiveType> {
    match schema_type {
        "string" => Some(JsonSchemaPrimitiveType::String),
        "number" => Some(JsonSchemaPrimitiveType::Number),
        "boolean" => Some(JsonSchemaPrimitiveType::Boolean),
        "integer" => Some(JsonSchemaPrimitiveType::Integer),
        "object" => Some(JsonSchemaPrimitiveType::Object),
        "array" => Some(JsonSchemaPrimitiveType::Array),
        "null" => Some(JsonSchemaPrimitiveType::Null),
        _ => None,
    }
}

fn schema_type_name(schema_type: JsonSchemaPrimitiveType) -> &'static str {
    match schema_type {
        JsonSchemaPrimitiveType::String => "string",
        JsonSchemaPrimitiveType::Number => "number",
        JsonSchemaPrimitiveType::Boolean => "boolean",
        JsonSchemaPrimitiveType::Integer => "integer",
        JsonSchemaPrimitiveType::Object => "object",
        JsonSchemaPrimitiveType::Array => "array",
        JsonSchemaPrimitiveType::Null => "null",
    }
}

fn singleton_null_schema_error() -> serde_json::Error {
    serde_json::Error::io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "tool input schema must not be a singleton null type",
    ))
}

#[cfg(test)]
#[path = "json_schema_tests.rs"]
mod tests;
