mod type_expression;

use self::type_expression::TypeExpression;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;

use crate::description::normalize_code_mode_identifier;

// Expose one nested recursive shape, then fall back to `unknown` on the next
// occurrence so generated tool declarations remain finite.
const MAX_LOCAL_REF_EXPANSIONS_PER_PATH: usize = 2;
// Bound repeated refs and DAG fan-out separately from cycle depth so one
// compact schema cannot expand into an arbitrarily large model-visible item.
const MAX_TOTAL_LOCAL_REF_EXPANSIONS: usize = 32;
// Bound individual schema rendering before assembling the final declaration.
pub const DEFAULT_INPUT_SCHEMA_MAX_BYTES: usize = 16_000;
// Charge intermediate render strings as they are built so repeated local refs
// cannot allocate unbounded expanded copies before the final schema cap runs.
const RENDER_WORK_MULTIPLIER: usize = 4;

/// Whether composition keywords also constrain their sibling schema.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SchemaComposition {
    #[default]
    Legacy,
    IntersectSiblings,
}

/// Composition branches constrain the same value. Properties and array items
/// start a new value, so they are always rendered in the standalone context.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SchemaContext<'a> {
    Standalone,
    Composition,
    TypedComposition(&'a str),
}

pub fn render_json_schema_to_typescript(schema: &JsonValue) -> String {
    render_json_schema_to_typescript_with_budget(
        schema,
        DEFAULT_INPUT_SCHEMA_MAX_BYTES,
        SchemaComposition::Legacy,
        /*show_numeric_bounds*/ false,
    )
}

pub(crate) fn render_json_schema_to_typescript_with_budget(
    schema: &JsonValue,
    max_bytes: usize,
    composition: SchemaComposition,
    show_numeric_bounds: bool,
) -> String {
    let mut renderer = JsonSchemaTypeRenderer::new(schema, max_bytes, composition);
    renderer.show_numeric_bounds = show_numeric_bounds;
    let rendered = renderer.render(schema);
    if rendered.rendered_len() > max_bytes {
        "unknown".to_string()
    } else {
        rendered.to_string()
    }
}

struct JsonSchemaTypeRenderer<'a> {
    root: &'a JsonValue,
    composition: SchemaComposition,
    nested_schema_resource_depth: usize,
    active_local_ref_expansions: BTreeMap<String, usize>,
    remaining_local_ref_expansions: usize,
    remaining_render_work_bytes: usize,
    render_work_budget_exhausted: bool,
    show_numeric_bounds: bool,
}

impl<'a> JsonSchemaTypeRenderer<'a> {
    fn new(root: &'a JsonValue, max_bytes: usize, composition: SchemaComposition) -> Self {
        Self {
            root,
            composition,
            nested_schema_resource_depth: 0,
            active_local_ref_expansions: BTreeMap::new(),
            remaining_local_ref_expansions: MAX_TOTAL_LOCAL_REF_EXPANSIONS,
            remaining_render_work_bytes: max_bytes.saturating_mul(RENDER_WORK_MULTIPLIER),
            render_work_budget_exhausted: false,
            show_numeric_bounds: false,
        }
    }

    fn render(&mut self, schema: &JsonValue) -> TypeExpression {
        self.render_in_context(schema, SchemaContext::Standalone)
    }

    fn render_in_context(
        &mut self,
        schema: &JsonValue,
        context: SchemaContext<'_>,
    ) -> TypeExpression {
        if self.render_work_budget_exhausted {
            return TypeExpression::unknown();
        }

        // A nested `$id` starts a new schema resource. Fragment-only refs below
        // it are scoped to that resource, not to the outer document root.
        let enters_nested_schema_resource = !std::ptr::eq(schema, self.root)
            && schema
                .as_object()
                .is_some_and(|map| map.contains_key("$id"));
        if enters_nested_schema_resource {
            self.nested_schema_resource_depth += 1;
        }

        let rendered = match schema {
            JsonValue::Bool(true) => TypeExpression::unknown(),
            JsonValue::Bool(false) => TypeExpression::atom("never"),
            JsonValue::Object(map) => self.render_map(map, context),
            _ => TypeExpression::unknown(),
        };
        if enters_nested_schema_resource {
            self.nested_schema_resource_depth -= 1;
        }
        self.finish_render(rendered)
    }

    fn render_map(
        &mut self,
        map: &serde_json::Map<String, JsonValue>,
        context: SchemaContext<'_>,
    ) -> TypeExpression {
        if self.render_work_budget_exhausted {
            return TypeExpression::unknown();
        }

        if map.contains_key("$ref") {
            return self.render_ref(map, context);
        }

        if let Some(value) = map.get("const") {
            return TypeExpression::atom(self.render_literal(value));
        }

        if let Some(values) = map.get("enum").and_then(JsonValue::as_array) {
            let mut rendered = Vec::new();
            for value in values {
                let literal = self.render_literal(value);
                if self.render_work_budget_exhausted {
                    return TypeExpression::unknown();
                }
                if !self.consume_render_work(literal.len()) {
                    return TypeExpression::unknown();
                }
                rendered.push(TypeExpression::atom(literal));
            }
            if !rendered.is_empty() {
                return TypeExpression::union(rendered);
            }
        }

        if self.composition == SchemaComposition::IntersectSiblings
            && !map.contains_key("type")
            && !matches!(context, SchemaContext::TypedComposition(_))
        {
            // For a union like (null | object), apply every sibling at each
            // type. Object constraints inside a sibling allOf still allow null.
            for key in ["anyOf", "oneOf"] {
                let Some(variants) = map.get(key).and_then(JsonValue::as_array) else {
                    continue;
                };
                if !variants.is_empty() && variants.iter().all(|v| v["type"].is_string()) {
                    let mut parts = Vec::new();
                    for variant in variants {
                        if self.render_work_budget_exhausted {
                            return TypeExpression::unknown();
                        }
                        if let Some(ty) = variant["type"].as_str() {
                            let part = self.render_composition(
                                map,
                                SchemaContext::TypedComposition(ty),
                                Some((key, variant)),
                            );
                            parts.push(self.finish_render(part));
                        }
                    }
                    return TypeExpression::union(parts);
                }
            }
        }
        self.render_composition(map, context, /*distributed_union*/ None)
    }

    fn render_composition(
        &mut self,
        map: &serde_json::Map<String, JsonValue>,
        context: SchemaContext<'_>,
        distributed_union: Option<(&str, &JsonValue)>,
    ) -> TypeExpression {
        let branch_context = match self.composition {
            SchemaComposition::Legacy => SchemaContext::Standalone,
            SchemaComposition::IntersectSiblings => {
                match map.get("type").and_then(JsonValue::as_str) {
                    Some(ty) => SchemaContext::TypedComposition(ty),
                    None if context == SchemaContext::Standalone => SchemaContext::Composition,
                    None => context,
                }
            }
        };
        let mut intersections = Vec::new();
        for key in ["anyOf", "oneOf", "allOf"] {
            let variants = if let Some((_, variant)) = distributed_union.filter(|(k, _)| *k == key)
            {
                // The type is already in branch_context. Keep any constraints
                // on this alternative, and leave the other alternatives out.
                if is_plain_schema_type(variant) {
                    continue;
                }
                std::slice::from_ref(variant)
            } else if let Some(variants) = map.get(key).and_then(JsonValue::as_array) {
                variants.as_slice()
            } else {
                continue;
            };
            if variants.is_empty() {
                continue;
            }

            let mut parts = Vec::new();
            for variant in variants {
                if self.render_work_budget_exhausted {
                    return TypeExpression::unknown();
                }
                let part = self.render_in_context(variant, branch_context);
                parts.push(part);
            }
            if branch_context == SchemaContext::Standalone {
                return if key == "allOf" {
                    legacy_all_of(parts)
                } else {
                    TypeExpression::union(parts)
                };
            }
            if key == "allOf" {
                intersections.extend(parts);
            } else {
                intersections.push(TypeExpression::union(parts));
            }
        }

        if intersections.is_empty() {
            return self.render_base_type(map, context);
        }
        intersections.dedup();
        let base = self.render_base_type(map, branch_context);
        if !base.is_unknown() && !intersections.iter().any(|term| term.includes(&base)) {
            intersections.insert(0, base);
        }
        TypeExpression::intersection(intersections)
    }

    fn render_base_type(
        &mut self,
        map: &serde_json::Map<String, JsonValue>,
        context: SchemaContext<'_>,
    ) -> TypeExpression {
        if let Some(schema_type) = map.get("type") {
            if let Some(types) = schema_type.as_array() {
                let mut rendered = Vec::new();
                for schema_type in types.iter().filter_map(JsonValue::as_str) {
                    if self.render_work_budget_exhausted {
                        return TypeExpression::unknown();
                    }
                    rendered.push(self.render_type_keyword(map, schema_type, context));
                }
                if !rendered.is_empty() {
                    return TypeExpression::union(rendered);
                }
            }

            if let Some(schema_type) = schema_type.as_str() {
                return self.render_type_keyword(map, schema_type, context);
            }
        }
        if let SchemaContext::TypedComposition(ty) = context {
            return self.render_type_keyword(map, ty, context);
        }

        let object = ["properties", "additionalProperties", "required"]
            .iter()
            .any(|key| map.contains_key(*key));
        let array = map.contains_key("items") || map.contains_key("prefixItems");
        if (object || array) && context == SchemaContext::Composition {
            // Object and array keywords do not exclude other JSON types. This
            // matters when a union branch's type isn't explicit (e.g. a $ref).
            let object = self.render_object(map, context);
            let array = self.render_array(map);
            let mut types =
                Vec::from(["null", "boolean", "number", "string"].map(TypeExpression::atom));
            types.extend([array, object]);
            return TypeExpression::union(types);
        }
        if object {
            return self.render_object(map, context);
        }
        if array {
            return self.render_array(map);
        }

        TypeExpression::unknown()
    }

    fn render_ref(
        &mut self,
        map: &serde_json::Map<String, JsonValue>,
        context: SchemaContext<'_>,
    ) -> TypeExpression {
        let referenced_type = if self.nested_schema_resource_depth > 0 {
            None
        } else {
            map.get("$ref")
                .and_then(JsonValue::as_str)
                .and_then(local_json_pointer)
                .and_then(|pointer| {
                    let active_expansions = self
                        .active_local_ref_expansions
                        .get(&pointer)
                        .copied()
                        .unwrap_or_default();
                    if active_expansions >= MAX_LOCAL_REF_EXPANSIONS_PER_PATH {
                        return Some(TypeExpression::unknown());
                    }
                    if self.remaining_local_ref_expansions == 0 {
                        return Some(TypeExpression::unknown());
                    }

                    let root = self.root;
                    let target = if pointer.is_empty() {
                        Some(root)
                    } else {
                        root.pointer(&pointer)
                    }?;
                    self.remaining_local_ref_expansions -= 1;
                    self.active_local_ref_expansions
                        .insert(pointer.clone(), active_expansions + 1);

                    let rendered = self.render_in_context(target, context);
                    if active_expansions == 0 {
                        self.active_local_ref_expansions.remove(&pointer);
                    } else {
                        self.active_local_ref_expansions
                            .insert(pointer, active_expansions);
                    }
                    Some(rendered)
                })
        }
        .unwrap_or_else(TypeExpression::unknown);
        if self.render_work_budget_exhausted {
            return TypeExpression::unknown();
        }

        let siblings = map
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "$ref" | "$defs" | "definitions"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !has_renderable_schema_keywords(&siblings) {
            return referenced_type;
        }

        let sibling_type = self.render_map(&siblings, context);
        if referenced_type.is_unknown() {
            sibling_type
        } else if sibling_type.is_unknown() {
            referenced_type
        } else if self.composition == SchemaComposition::Legacy {
            TypeExpression::atom(format!("({referenced_type}) & ({sibling_type})"))
        } else {
            TypeExpression::intersection(vec![referenced_type, sibling_type])
        }
    }

    fn render_type_keyword(
        &mut self,
        map: &serde_json::Map<String, JsonValue>,
        schema_type: &str,
        context: SchemaContext<'_>,
    ) -> TypeExpression {
        match schema_type {
            "string" => TypeExpression::atom("string"),
            "number" | "integer" if self.show_numeric_bounds => {
                let minimum = map.get("minimum").and_then(JsonValue::as_number);
                let maximum = map.get("maximum").and_then(JsonValue::as_number);
                let bounds = match (minimum, maximum) {
                    (Some(min), Some(max)) => format!("minimum: {min}, maximum: {max}"),
                    (Some(min), None) => format!("minimum: {min}"),
                    (None, Some(max)) => format!("maximum: {max}"),
                    (None, None) => return TypeExpression::atom("number"),
                };
                TypeExpression::AnnotatedAtom {
                    ty: "number",
                    annotation: bounds,
                }
            }
            "number" | "integer" => TypeExpression::atom("number"),
            "boolean" => TypeExpression::atom("boolean"),
            "null" => TypeExpression::atom("null"),
            "array" => self.render_array(map),
            "object" => self.render_object(map, context),
            _ => TypeExpression::unknown(),
        }
    }

    fn render_array(&mut self, map: &serde_json::Map<String, JsonValue>) -> TypeExpression {
        if let Some(items) = map.get("items") {
            let item_type = self.render(items);
            if self.render_work_budget_exhausted {
                return TypeExpression::unknown();
            }
            return TypeExpression::atom(format!("Array<{item_type}>"));
        }

        if let Some(items) = map.get("prefixItems").and_then(JsonValue::as_array) {
            let mut item_types = Vec::new();
            for item in items {
                if self.render_work_budget_exhausted {
                    return TypeExpression::unknown();
                }
                item_types.push(self.render(item).to_string());
            }
            if !item_types.is_empty() {
                return TypeExpression::atom(format!("[{}]", item_types.join(", ")));
            }
        }

        TypeExpression::atom("unknown[]")
    }

    fn append_additional_properties_line(
        &mut self,
        lines: &mut Vec<String>,
        map: &serde_json::Map<String, JsonValue>,
        properties: &serde_json::Map<String, JsonValue>,
        line_prefix: &str,
    ) -> bool {
        if let Some(additional_properties) = map.get("additionalProperties") {
            let property_type = match additional_properties {
                JsonValue::Bool(true) => Some(TypeExpression::unknown()),
                JsonValue::Bool(false) => None,
                value => Some(self.render(value)),
            };

            if let Some(property_type) = property_type {
                return self.push_render_line(
                    lines,
                    format!("{line_prefix}[key: string]: {property_type};"),
                );
            }
        } else if properties.is_empty() {
            return self.push_render_line(lines, format!("{line_prefix}[key: string]: unknown;"));
        }
        true
    }

    fn render_object_property(
        &mut self,
        name: &str,
        value: &JsonValue,
        required: &[&str],
    ) -> String {
        if name.len() > self.remaining_render_work_bytes {
            self.render_work_budget_exhausted = true;
            return "unknown".to_string();
        }
        let optional = if required.iter().any(|required_name| required_name == &name) {
            ""
        } else {
            "?"
        };
        let property_name = render_json_schema_property_name(name);
        let property_type = self.render(value);
        if self.render_work_budget_exhausted {
            return "unknown".to_string();
        }
        format!("{property_name}{optional}: {property_type};")
    }

    fn render_object(
        &mut self,
        map: &serde_json::Map<String, JsonValue>,
        context: SchemaContext<'_>,
    ) -> TypeExpression {
        let required = map
            .get("required")
            .and_then(JsonValue::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let empty_properties = serde_json::Map::new();
        let properties = map
            .get("properties")
            .and_then(JsonValue::as_object)
            .unwrap_or(&empty_properties);

        let mut sorted_properties: BTreeMap<_, _> = properties
            .iter()
            .map(|(name, value)| (name.as_str(), value))
            .collect();
        if self.composition == SchemaComposition::IntersectSiblings {
            // A required name absent from `properties` can be constrained by
            // `additionalProperties` here or by a property schema in another branch.
            let additional_property = map
                .get("additionalProperties")
                .filter(|schema| schema.is_object())
                .unwrap_or(&JsonValue::Bool(true));
            for &name in &required {
                sorted_properties.entry(name).or_insert(additional_property);
            }
        }
        if sorted_properties
            .iter()
            .any(|(_, value)| has_property_description(value))
        {
            let mut lines = Vec::new();
            if !self.push_render_line(&mut lines, "{".to_string()) {
                return TypeExpression::unknown();
            }
            for (name, value) in sorted_properties {
                if let Some(description) = value.get("description").and_then(JsonValue::as_str) {
                    for description_line in description
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                    {
                        if description_line.len().saturating_add(5)
                            > self.remaining_render_work_bytes
                            || !self
                                .push_render_line(&mut lines, format!("  // {description_line}"))
                        {
                            return TypeExpression::unknown();
                        }
                    }
                }

                let property = self.render_object_property(name, value, &required);
                if self.render_work_budget_exhausted
                    || !self.push_render_line(&mut lines, format!("  {property}"))
                {
                    return TypeExpression::unknown();
                }
            }

            if !self.append_additional_properties_line(&mut lines, map, properties, "  ")
                || !self.push_render_line(&mut lines, "}".to_string())
            {
                return TypeExpression::unknown();
            }
            return TypeExpression::atom(lines.join("\n"));
        }

        let mut lines = Vec::new();
        for (name, value) in sorted_properties {
            let property = self.render_object_property(name, value, &required);
            if self.render_work_budget_exhausted || !self.push_render_line(&mut lines, property) {
                return TypeExpression::unknown();
            }
        }

        if context != SchemaContext::Standalone
            && properties.is_empty()
            && map
                .get("additionalProperties")
                .is_none_or(|value| value.as_bool() == Some(true))
        {
            // Keep extra keys on object literals and also accept named interfaces,
            // which need not have an index signature. JSON objects exclude arrays;
            // checking Symbol.iterator avoids reserving any JSON property name.
            let open_object = TypeExpression::union(vec![
                TypeExpression::atom("{ [key: string]: unknown }"),
                TypeExpression::intersection(vec![
                    TypeExpression::atom("object"),
                    TypeExpression::atom("{ [Symbol.iterator]?: never }"),
                ]),
            ]);
            return if lines.is_empty() {
                open_object
            } else {
                // A required property can be declared in another branch.
                let properties = TypeExpression::atom(format!("{{ {} }}", lines.join(" ")));
                TypeExpression::intersection(vec![properties, open_object])
            };
        }
        if !self.append_additional_properties_line(&mut lines, map, properties, "") {
            return TypeExpression::unknown();
        }

        if lines.is_empty() {
            return TypeExpression::atom(
                if context != SchemaContext::Standalone
                    && map.get("additionalProperties") == Some(&JsonValue::Bool(false))
                    && !map.contains_key("patternProperties")
                {
                    "Record<string, never>"
                } else {
                    "{}"
                },
            );
        }

        TypeExpression::atom(format!("{{ {} }}", lines.join(" ")))
    }

    fn finish_render(&mut self, rendered: TypeExpression) -> TypeExpression {
        if self.consume_render_work(rendered.rendered_len()) {
            rendered
        } else {
            TypeExpression::unknown()
        }
    }

    fn render_literal(&mut self, value: &JsonValue) -> String {
        if json_literal_serialization_upper_bound(value) > self.remaining_render_work_bytes {
            self.render_work_budget_exhausted = true;
            "unknown".to_string()
        } else {
            render_json_schema_literal(value)
        }
    }

    fn consume_render_work(&mut self, rendered_bytes: usize) -> bool {
        if rendered_bytes > self.remaining_render_work_bytes {
            self.render_work_budget_exhausted = true;
            false
        } else {
            self.remaining_render_work_bytes -= rendered_bytes;
            true
        }
    }

    fn push_render_line(&mut self, lines: &mut Vec<String>, line: String) -> bool {
        if !self.consume_render_work(line.len()) {
            return false;
        }
        lines.push(line);
        true
    }
}

// MCP schema normalization can add an empty `properties` to a bare object type.
fn is_plain_schema_type(schema: &JsonValue) -> bool {
    schema.as_object().is_some_and(|map| {
        map.iter().all(|(key, value)| {
            key == "type"
                || (key == "properties" && value.as_object().is_some_and(serde_json::Map::is_empty))
        })
    })
}

/// Preserve the flag-off spelling, including redundant parentheses around an object
/// or a string literal containing " | ". New composition never inspects rendered text.
fn legacy_all_of(parts: Vec<TypeExpression>) -> TypeExpression {
    let parts: Vec<_> = parts
        .into_iter()
        .map(|part| {
            let source = part.to_string();
            if source.contains(" | ") {
                format!("({source})")
            } else {
                source
            }
        })
        .collect();
    TypeExpression::atom(parts.join(" & "))
}

fn local_json_pointer(reference: &str) -> Option<String> {
    let fragment = reference.strip_prefix('#')?;
    let pointer = percent_decode_uri_fragment(fragment)?;
    if pointer.is_empty() || pointer.starts_with('/') {
        Some(pointer)
    } else {
        None
    }
}

fn percent_decode_uri_fragment(fragment: &str) -> Option<String> {
    let bytes = fragment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = decode_hex_digit(*bytes.get(index + 1)?)?;
            let low = decode_hex_digit(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn decode_hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

fn has_renderable_schema_keywords(map: &serde_json::Map<String, JsonValue>) -> bool {
    [
        "const",
        "enum",
        "anyOf",
        "oneOf",
        "allOf",
        "type",
        "properties",
        "additionalProperties",
        "required",
        "items",
        "prefixItems",
    ]
    .iter()
    .any(|key| map.contains_key(*key))
}

fn has_property_description(value: &JsonValue) -> bool {
    value
        .get("description")
        .and_then(JsonValue::as_str)
        .is_some_and(|description| !description.is_empty())
}

fn render_json_schema_property_name(name: &str) -> String {
    if normalize_code_mode_identifier(name) == name {
        name.to_string()
    } else {
        serde_json::to_string(name).unwrap_or_else(|_| format!("\"{}\"", name.replace('"', "\\\"")))
    }
}

fn render_json_schema_literal(value: &JsonValue) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "unknown".to_string())
}

fn json_literal_serialization_upper_bound(value: &JsonValue) -> usize {
    match value {
        JsonValue::Null => 4,
        JsonValue::Bool(false) => 5,
        JsonValue::Bool(true) => 4,
        JsonValue::Number(number) => number.to_string().len(),
        // JSON escaping can expand one UTF-8 byte to at most one six-byte
        // Unicode escape, so this bounds allocation before serialization.
        JsonValue::String(string) => string.len().saturating_mul(6).saturating_add(2),
        JsonValue::Array(values) => values.iter().fold(2, |size, value| {
            size.saturating_add(1)
                .saturating_add(json_literal_serialization_upper_bound(value))
        }),
        JsonValue::Object(map) => map.iter().fold(2, |size, (key, value)| {
            size.saturating_add(4)
                .saturating_add(key.len().saturating_mul(6))
                .saturating_add(json_literal_serialization_upper_bound(value))
        }),
    }
}

#[cfg(test)]
#[path = "json_schema_types_tests.rs"]
mod tests;
