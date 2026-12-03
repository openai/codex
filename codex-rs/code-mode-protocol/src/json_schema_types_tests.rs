use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn renders_recursive_local_refs_with_escaped_pointer_segments() {
    let schema = json!({
        "type": "object",
        "properties": {
            "clauses": {
                "type": "array",
                "items": { "$ref": "#/$defs/Boolean~1Clause~0v1" }
            }
        },
        "$defs": {
            "Boolean/Clause~v1": {
                "type": "object",
                "properties": {
                    "query": { "$ref": "#/$defs/Query" }
                }
            },
            "Query": {
                "oneOf": [
                    { "type": "string" },
                    {
                        "type": "object",
                        "properties": {
                            "clauses": {
                                "type": "array",
                                "items": { "$ref": "#/$defs/Boolean~1Clause~0v1" }
                            }
                        }
                    }
                ]
            }
        }
    });

    let rendered = render_json_schema_to_typescript(&schema);
    assert!(rendered.contains("clauses?: Array<{ query?: string | { clauses?: Array<{"));
    assert!(rendered.contains("query?: string | { clauses?: Array<unknown>; };"));
}

#[test]
fn renders_ref_siblings_uri_fragments_and_all_of_precedence() {
    assert_eq!(
        render_json_schema_to_typescript(&json!({
            "$ref": "#/$defs/Label",
            "enum": ["A"],
            "$defs": { "Label": { "type": "string" } }
        })),
        r#"(string) & ("A")"#
    );
    assert_eq!(
        render_json_schema_to_typescript(&json!({
            "$ref": "#/$defs/Foo%20Bar",
            "$defs": { "Foo Bar": { "type": "string" } }
        })),
        "string"
    );
    assert_eq!(
        render_json_schema_to_typescript(&json!({
            "allOf": [
                { "$ref": "#/$defs/Choice" },
                { "type": "object", "properties": { "value": { "type": "string" } } }
            ],
            "$defs": {
                "Choice": { "oneOf": [{ "type": "string" }, { "type": "number" }] }
            }
        })),
        "(string | number) & { value?: string; }"
    );
}

#[test]
fn intersection_groups_a_union_but_not_an_operator_inside_a_literal() {
    let schema = json!({
        "type": "string",
        "allOf": [{"enum": ["a | b"]}, {"enum": ["a | b", "x"]}]
    });

    assert_eq!(
        render_json_schema_to_typescript_with_budget(
            &schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        ),
        r#"string & "a | b" & ("a | b" | "x")"#,
    );
    // Legacy output includes the unnecessary parentheses around the first literal.
    assert_eq!(
        render_json_schema_to_typescript(&schema),
        r#"("a | b") & ("a | b" | "x")"#,
    );
}

#[test]
fn any_of_preserves_required_properties_and_array_item_types() {
    let schema = json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": { "type": "string" },
            "emails": { "type": "array", "items": { "type": "string" } }
        },
        "anyOf": [
            { "properties": { "emails": { "type": "array" } }, "required": ["emails"] },
            { "properties": { "phone": { "type": "string" } }, "required": ["phone"] }
        ]
    });

    assert_eq!(
        render_json_schema_to_typescript(&schema),
        "{ emails: unknown[]; } | { phone: string; }",
    );
    assert_eq!(
        render_json_schema_to_typescript_with_budget(
            &schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        ),
        concat!(
            "{ emails?: Array<string>; name: string; } & ",
            "({ emails: unknown[]; } | { phone: string; })",
        ),
    );
}

#[test]
fn any_of_applies_object_keywords_only_to_the_object_alternative() {
    let mut schema = json!({
        "properties": {"name": {"type": "string"}},
        "anyOf": [{"type": "null"}, {"type": "object"}]
    });
    let render = |schema: &JsonValue| {
        render_json_schema_to_typescript_with_budget(
            schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        )
    };
    assert_eq!(render(&schema), "null | { name?: string; }");

    schema["type"] = json!("object");
    assert_eq!(
        render(&schema),
        concat!(
            "{ name?: string; } & (null | ",
            "{ [key: string]: unknown } | object & { [Symbol.iterator]?: never })",
        )
    );
}

#[test]
fn nullable_object_keeps_null_when_properties_are_in_all_of() {
    let schema = json!({
        "anyOf": [{"type": "null"}, {"type": "object"}],
        "allOf": [{"properties": {"name": {"type": "string"}}}]
    });

    assert_eq!(
        render_json_schema_to_typescript_with_budget(
            &schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        ),
        concat!(
            "null | ({ [key: string]: unknown } | object & { [Symbol.iterator]?: never })",
            " & { name?: string; }",
        ),
    );
}

#[test]
fn nullable_union_keeps_the_object_type_when_both_branches_describe_its_properties() {
    let properties = json!({"id": {"type": "string"}});
    let schema = json!({
        "anyOf": [{"type": "object", "properties": properties}, {"type": "null"}],
        "allOf": [{"properties": properties}]
    });

    assert_eq!(
        render_json_schema_to_typescript_with_budget(
            &schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        ),
        concat!(
            "({ [key: string]: unknown } | object & { [Symbol.iterator]?: never })",
            " & { id?: string; } | null",
        ),
    );
}

#[test]
fn empty_object_properties_do_not_require_an_index_signature_in_a_composition() {
    // A caller can pass an interface with an `id` field and no index signature.
    let schema = json!({
        "type": "object",
        "properties": {},
        "anyOf": [{
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"]
        }]
    });

    assert_eq!(
        render_json_schema_to_typescript_with_budget(
            &schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        ),
        concat!(
            "({ [key: string]: unknown } | object & { [Symbol.iterator]?: never })",
            " & { id: string; }",
        ),
    );
}

#[test]
fn any_of_and_all_of_can_require_properties_declared_by_a_sibling() {
    let schema = json!({
        "type": "object",
        "properties": {
            "email": {"type": "string"},
            "name": {"type": "string"},
            "phone": {"type": "string"}
        },
        "allOf": [{"required": ["name"]}],
        "anyOf": [{"required": ["email"]}, {"required": ["phone"]}]
    });
    let open = "({ [key: string]: unknown } | object & { [Symbol.iterator]?: never })";
    assert_eq!(
        render_json_schema_to_typescript_with_budget(
            &schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        ),
        format!(
            "{{ email?: string; name?: string; phone?: string; }} & \
             ({{ email: unknown; }} & {open} | {{ phone: unknown; }} & {open}) & \
             {{ name: unknown; }} & {open}"
        )
    );
}

#[test]
fn required_additional_property_uses_its_schema_type() {
    let schema = json!({
        "type": "object",
        "anyOf": [{"required": ["count"], "additionalProperties": {"type": "number"}}],
    });
    assert_eq!(
        render_json_schema_to_typescript_with_budget(
            &schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        ),
        concat!(
            "({ [key: string]: unknown } | object & { [Symbol.iterator]?: never })",
            " & { count: number; [key: string]: number; }",
        ),
    );
}

#[test]
fn closed_empty_object_excludes_primitives_in_an_intersection() {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "anyOf": [{"type": "string"}, {"type": "object"}],
    });
    assert_eq!(
        render_json_schema_to_typescript_with_budget(
            &schema,
            DEFAULT_INPUT_SCHEMA_MAX_BYTES,
            SchemaComposition::IntersectSiblings,
        ),
        concat!(
            "Record<string, never> & (string | { [key: string]: unknown }",
            " | object & { [Symbol.iterator]?: never })",
        ),
    );
}

#[test]
fn leaves_local_refs_under_nested_schema_resources_unresolved() {
    let schema = json!({
        "$defs": {
            "Choice": { "type": "string" }
        },
        "type": "object",
        "properties": {
            "nested": {
                "$id": "urn:nested",
                "$defs": {
                    "Choice": { "type": "number" }
                },
                "type": "object",
                "properties": {
                    "value": { "$ref": "#/$defs/Choice" }
                }
            }
        }
    });

    assert_eq!(
        render_json_schema_to_typescript(&schema),
        "{ nested?: { value?: unknown; }; }"
    );
}

#[test]
fn bounds_expansions_without_charging_dangling_refs() {
    let mut properties = (0..MAX_TOTAL_LOCAL_REF_EXPANSIONS)
        .map(|index| {
            (
                format!("a_missing_{index}"),
                json!({ "$ref": format!("#/$defs/Missing{index}") }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    properties.insert("z_valid".to_string(), json!({ "$ref": "#/$defs/Valid" }));
    let schema = json!({
        "type": "object",
        "properties": properties,
        "$defs": { "Valid": { "type": "string" } }
    });

    let rendered = render_json_schema_to_typescript(&schema);
    assert!(rendered.contains("z_valid?: string;"));

    let properties = (0..MAX_TOTAL_LOCAL_REF_EXPANSIONS + 2)
        .map(|index| {
            (
                format!("property_{index}"),
                json!({ "$ref": "#/$defs/Item" }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let rendered = render_json_schema_to_typescript(&json!({
        "type": "object",
        "properties": properties,
        "$defs": { "Item": { "type": "string" } }
    }));
    assert_eq!(
        rendered.matches("string").count(),
        MAX_TOTAL_LOCAL_REF_EXPANSIONS
    );
    assert_eq!(rendered.matches("unknown").count(), 2);
}

#[test]
fn repeated_large_ref_expansions_exhaust_render_work_budget() {
    let properties = (0..MAX_TOTAL_LOCAL_REF_EXPANSIONS)
        .map(|index| {
            (
                format!("property_{index}"),
                json!({ "$ref": "#/$defs/Item" }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let schema = json!({
        "type": "object",
        "properties": properties,
        "$defs": {
            "Item": {
                "type": "object",
                "properties": {
                    "value": {
                        "type": "string",
                        "description": "x".repeat(DEFAULT_INPUT_SCHEMA_MAX_BYTES / 2)
                    }
                }
            }
        }
    });

    let mut renderer = JsonSchemaTypeRenderer::new(
        &schema,
        DEFAULT_INPUT_SCHEMA_MAX_BYTES,
        SchemaComposition::Legacy,
    );
    assert_eq!(renderer.render(&schema), TypeExpression::unknown());
    assert!(renderer.render_work_budget_exhausted);
}

#[test]
fn oversized_ref_literal_exhausts_render_work_budget() {
    let schema = json!({
        "$ref": "#/$defs/Value",
        "$defs": {
            "Value": {
                "const": "x".repeat(DEFAULT_INPUT_SCHEMA_MAX_BYTES * RENDER_WORK_MULTIPLIER)
            }
        }
    });

    let mut renderer = JsonSchemaTypeRenderer::new(
        &schema,
        DEFAULT_INPUT_SCHEMA_MAX_BYTES,
        SchemaComposition::Legacy,
    );
    assert_eq!(renderer.render(&schema), TypeExpression::unknown());
    assert!(renderer.render_work_budget_exhausted);
}

#[test]
fn rendered_schema_has_a_hard_size_cap() {
    let description = "x".repeat(DEFAULT_INPUT_SCHEMA_MAX_BYTES);
    let schema = json!({
        "type": "object",
        "properties": {
            "value": { "type": "string", "description": description }
        }
    });

    assert_eq!(render_json_schema_to_typescript(&schema), "unknown");
}
