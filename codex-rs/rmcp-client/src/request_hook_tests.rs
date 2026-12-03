#![cfg(test)]

use super::*;
use http::HeaderValue;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

#[test]
fn hook_cannot_remove_existing_metadata() {
    let mut meta: Option<RequestMetaObject> =
        serde_json::from_value(json!({"progressToken":1})).expect("metadata");
    let original = meta.clone();
    let edits = McpRequestEdits {
        meta: vec![MetadataEdit::Remove {
            path: vec!["progressToken".into()],
        }],
        ..Default::default()
    };
    assert!(edits.apply_meta(&mut meta).is_err());
    assert_eq!(meta, original);
}

#[derive(Default)]
struct PrepareOnce(AtomicUsize);

impl McpRequestHook for PrepareOnce {
    fn prepare<'a>(
        &'a self,
        request: McpRequestLike<'a>,
    ) -> BoxFuture<'a, anyhow::Result<McpRequestEdits>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::Relaxed);
            let mut headers = HeaderMap::new();
            headers.insert("x-test", request.method.parse()?);
            Ok(McpRequestEdits {
                meta: vec![MetadataEdit::Set {
                    path: vec![X_CODEX_TURN_METADATA_HEADER.into(), "extra".into()],
                    value: json!({"test":true}),
                }],
                headers,
            })
        })
    }
}

#[test]
fn paths_are_ordered_literal_keys_and_fail_atomically() -> anyhow::Result<()> {
    let path = vec!["example/context".to_owned(), "a/b".to_owned()];
    let mut edits = McpRequestEdits::default();
    let mut meta = None;
    edits.meta.push(MetadataEdit::Set {
        path: path.clone(),
        value: json!(1),
    });
    edits.meta.push(MetadataEdit::Set {
        path: path.clone(),
        value: json!(2),
    });
    edits.apply_meta(&mut meta)?;
    assert_eq!(
        meta.as_ref().expect("example/context")["example/context"]["a/b"],
        2
    );
    for path in [
        vec![],
        vec!["".into()],
        vec!["example/context".into(), "a/b".into(), "child".into()],
    ] {
        edits.meta.push(MetadataEdit::Set {
            path,
            value: json!(false),
        });
        let mut empty = None;
        assert!(edits.apply_meta(&mut empty).is_err());
        assert!(empty.is_none());
        edits.meta.pop();
    }
    edits.meta = vec![MetadataEdit::Remove { path }];
    edits.apply_meta(&mut meta)?;
    assert_eq!(
        meta.as_ref().expect("example/context")["example/context"],
        json!({})
    );
    assert!(edits.apply_meta(&mut meta).is_err());
    Ok(())
}

#[tokio::test]
async fn retries_reuse_preparation_but_keep_fresh_session_metadata() -> anyhow::Result<()> {
    let hook = Arc::new(PrepareOnce::default());
    let provider = McpRequestHookProvider::new(hook.clone());
    let prepared = tokio::sync::OnceCell::new();
    for attempt in 1..=2 {
        let mut meta: Option<RequestMetaObject> = serde_json::from_value(
            json!({"progressToken":attempt,"x-codex-turn-metadata":{"turn_id":"one"}}),
        )?;
        let edits = prepared
            .get_or_try_init(|| provider.prepare("tools/call", Some("test"), meta.as_ref()))
            .await?;
        edits.apply_meta(&mut meta)?;
        let mut headers = HeaderMap::new();
        edits.apply_headers(&mut headers)?;
        assert_eq!(headers["x-test"], "tools/call");
        assert!(edits.apply_headers(&mut headers).is_err());
        let meta = meta.expect("prepared metadata");
        assert_eq!(meta["progressToken"], json!(attempt));
        assert_eq!(meta["x-codex-turn-metadata"]["extra"], json!({"test":true}));
    }
    let mut conflicting = serde_json::from_value(
        json!({"x-codex-turn-metadata":{"turn_id":"one","extra":"core-owned"}}),
    )?;
    assert!(
        prepared
            .get()
            .expect("cached edits")
            .apply_meta(&mut conflicting)
            .is_err()
    );
    assert_eq!(hook.0.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn nested_read_only_marker_survives_context_refresh() -> anyhow::Result<()> {
    let turn = X_CODEX_TURN_METADATA_HEADER;
    let path = vec![turn.to_owned(), "mcp_request_meta".into()];
    let mut edits = McpRequestEdits::default();
    for marker in [json!(true), json!(false), Value::Null] {
        let fields = json!({"openai/readOnly": marker});
        let original = json!({"mcp_request_meta": fields.to_string()});
        let mut meta = serde_json::from_value(json!({(turn):original.to_string()}))?;
        let enriched = json!({"openai/readOnly":marker, "openai/library_access_restricted":true});
        edits.meta = vec![MetadataEdit::Set {
            path: path.clone(),
            value: enriched.clone(),
        }];
        edits.apply_meta(&mut meta)?;
        let expected = serde_json::from_value(json!({(turn):{"mcp_request_meta":enriched}}))?;
        assert_eq!(meta, expected);

        let mut leaf = path.clone();
        leaf.push("openai/readOnly".into());
        for edit in [
            MetadataEdit::Set {
                path: leaf.clone(),
                value: json!(marker != true),
            },
            MetadataEdit::Remove { path: leaf },
        ] {
            edits.meta = vec![edit];
            assert!(edits.apply_meta(&mut meta).is_err());
            assert_eq!(meta, expected);
        }
    }
    edits.meta = vec![MetadataEdit::Remove { path }];
    for invalid in [json!("broken"), json!("[]"), Value::Null] {
        let original = serde_json::from_value::<Option<RequestMetaObject>>(
            json!({(turn):{"mcp_request_meta":invalid}}),
        )?;
        let mut meta = original.clone();
        assert!(edits.apply_meta(&mut meta).is_err());
        assert_eq!(meta, original);
    }
    Ok(())
}

#[test]
fn hook_headers_cannot_change_credentials_or_transport_controls() {
    let mut headers = HeaderMap::new();
    headers.insert("x-configured", HeaderValue::from_static("keep"));
    headers.insert("x-credential", HeaderValue::from_static("secret"));
    let original = headers.clone();
    for name in [
        "authorization",
        "cookie",
        "host",
        "mcp-session-id",
        "x-openai-actor-authorization",
        "x-openai-agent-assertion",
        "x-openai-fedramp",
        "x-forwarded-host",
        "x-api-key",
        "x-envoy-retry-on",
        "x-configured",
        "x-credential",
        "x-codex-agent-scope",
        "x-openai-trusted-request-country",
        "x-openai-internal-caller",
        "chatgpt-account-id",
        "x-openai-product-sku",
        "x-openai-connectors-authorization-schema",
        "x-real-ip",
        "x-original-forwarded-for",
        "x-original-url",
        "x-original-uri",
        "x-rewrite-url",
        "x-http-method",
        "x-http-method-override",
        "x-method-override",
        "x-auth-token",
        "x-pagination-token",
    ] {
        let mut edits = McpRequestEdits::default();
        edits
            .headers
            .insert("x-example", HeaderValue::from_static("valid"));
        edits.headers.insert(name, HeaderValue::from_static("root"));
        assert!(edits.apply_headers(&mut headers).is_err());
        assert_eq!(headers, original);
    }
    let mut edits = McpRequestEdits::default();
    edits.headers.insert(
        "x-openai-external-mcp-route",
        HeaderValue::from_static("example"),
    );
    edits
        .headers
        .append("x-example", HeaderValue::from_static("one"));
    edits
        .headers
        .append("x-example", HeaderValue::from_static("two"));
    assert!(edits.apply_headers(&mut headers).is_err());
    assert_eq!(headers, original);
    edits.headers.remove("x-example");
    edits.apply_headers(&mut headers).expect("custom header");
    assert_eq!(headers["x-openai-external-mcp-route"], "example");
    assert_eq!(headers["x-credential"], "secret");
}

#[test]
fn custom_headers_outside_reserved_names_are_add_only() -> anyhow::Result<()> {
    let mut edits = McpRequestEdits::default();
    for name in [
        "x-credential",
        "x-auth-user",
        "x-original-label",
        "x-rewrite-note",
        "x-http-trace",
    ] {
        edits
            .headers
            .insert(name, HeaderValue::from_static("value"));
    }
    let mut headers = HeaderMap::new();
    edits.apply_headers(&mut headers)?;
    assert_eq!(headers, edits.headers);
    assert!(edits.apply_headers(&mut headers).is_err());
    Ok(())
}

#[test]
fn preserves_protocol_metadata_and_core_turn_fields() {
    for key in [
        "openai/readOnly",
        "traceparent",
        "progressToken",
        "codex/connectionLease",
        "io.modelcontextprotocol/clientInfo",
    ] {
        assert!(validate_metadata_edit(&[key.into()], /*original_turn_metadata*/ None).is_err());
    }
    let turn = X_CODEX_TURN_METADATA_HEADER;
    let mut edits = McpRequestEdits::default();
    for original in [json!({"turn_id":"one"}), json!(r#"{"turn_id":"one"}"#)] {
        let mut meta = serde_json::from_value(json!({(turn): original})).unwrap();
        for path in [
            vec![turn.into()],
            vec![turn.into(), "turn_id".into()],
            vec![turn.into(), "turn_id".into(), "nested".into()],
        ] {
            for edit in [
                MetadataEdit::Set {
                    path: path.clone(),
                    value: json!("one"),
                },
                MetadataEdit::Remove { path: path.clone() },
            ] {
                edits.meta = vec![edit];
                assert!(edits.apply_meta(&mut meta).is_err());
                assert_eq!(meta.as_ref().unwrap()[turn], original);
            }
        }
        edits.meta = vec![MetadataEdit::Set {
            path: vec![turn.into(), "plugins".into()],
            value: json!([]),
        }];
        edits.apply_meta(&mut meta).unwrap();
        assert_eq!(meta.unwrap()[turn], json!({"turn_id":"one","plugins":[]}));
    }
    for invalid in [json!("broken"), json!("[]"), json!(42)] {
        let mut meta = serde_json::from_value(json!({(turn): invalid})).unwrap();
        assert!(edits.apply_meta(&mut meta).is_err());
    }
}
