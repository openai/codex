//! Host metadata and HTTP headers for outbound MCP requests and notifications.

use crate::rmcp_client::READ_ONLY_TOOLS_META_KEY;
use anyhow::Context;
use codex_api::X_CODEX_TURN_METADATA_HEADER;
use codex_http_client::RUNTIME_AUTH_HEADERS;
use futures::future::BoxFuture;
use http::HeaderMap;
use rmcp::model::RequestMetaObject;
use serde_json::Value;
use std::sync::Arc;

/// An ordered change to request metadata.
#[derive(Clone, PartialEq, Eq)]
pub enum MetadataEdit {
    Set { path: Vec<String>, value: Value },
    Remove { path: Vec<String> },
}

impl MetadataEdit {
    fn path(&self) -> &[String] {
        match self {
            Self::Set { path, .. } | Self::Remove { path } => path,
        }
    }
}

#[derive(Default)]
pub struct McpRequestEdits {
    /// Paths are literal object keys relative to params._meta.
    pub meta: Vec<MetadataEdit>,
    /// Single-valued additions to the authenticated outgoing HTTP headers.
    pub headers: HeaderMap,
}

pub struct McpRequestLike<'a> {
    pub method: &'a str,
    pub tool_name: Option<&'a str>,
    pub meta: Option<&'a RequestMetaObject>,
}

/// Prepare outbound MCP requests and notifications, including protocol negotiation.
/// Tool retries replay the same edits against fresh metadata. Other messages are
/// prepared when the HTTP transport sends them. Authentication is separate.
pub trait McpRequestHook: Send + Sync {
    fn prepare<'a>(
        &'a self,
        request: McpRequestLike<'a>,
    ) -> BoxFuture<'a, anyhow::Result<McpRequestEdits>>;
}

/// A shared hook on a server registration. Clones compare equal, allowing
/// connection reuse. A different hook may carry another thread's context,
/// so replacing it requires a new connection.
#[derive(Clone)]
pub struct McpRequestHookProvider(Arc<dyn McpRequestHook>);

impl std::fmt::Debug for McpRequestHookProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("McpRequestHookProvider")
    }
}

impl PartialEq for McpRequestHookProvider {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for McpRequestHookProvider {}

impl McpRequestHookProvider {
    pub fn new(hook: Arc<dyn McpRequestHook>) -> Self {
        Self(hook)
    }

    pub(crate) async fn prepare_message(
        &self,
        body: &mut Value,
    ) -> anyhow::Result<Option<Arc<McpRequestEdits>>> {
        // Replies to server-initiated requests have no method.
        let Some(method) = body["method"].as_str() else {
            return Ok(None);
        };
        let mut meta: Option<RequestMetaObject> =
            serde_json::from_value(body["params"]["_meta"].clone())?;
        let edits = self
            .prepare(method, /*tool_name*/ None, meta.as_ref())
            .await?;
        if !edits.meta.is_empty() {
            anyhow::ensure!(
                body["params"].is_null() || body["params"].is_object(),
                "Invalid MCP parameters"
            );
            edits.apply_meta(&mut meta)?;
            body["params"]["_meta"] = serde_json::to_value(meta)?;
        }
        Ok(Some(edits))
    }

    pub(crate) async fn prepare(
        &self,
        method: &str,
        tool_name: Option<&str>,
        meta: Option<&RequestMetaObject>,
    ) -> anyhow::Result<Arc<McpRequestEdits>> {
        self.0
            .prepare(McpRequestLike {
                method,
                tool_name,
                meta,
            })
            .await
            .map(Arc::new)
    }
}

const RESERVED_NAMES: &[&str] = &[
    "x-codex-agent-scope",
    "x-openai-product-sku",
    "x-openai-internal-caller",
    "x-openai-connectors-authorization-schema",
    "x-api-key",
    "x-real-ip",
    "x-original-forwarded-for",
    "x-original-url",
    "x-original-uri",
    "x-rewrite-url",
    "x-http-method",
    "x-http-method-override",
    "x-method-override",
];
const RESERVED_PREFIXES: &[&str] = &["x-openai-trusted-", "x-forwarded-", "x-envoy-"];
const RESERVED_SUFFIXES: &[&str] = &["-authorization", "-token"];

impl McpRequestEdits {
    pub(crate) fn apply_meta(&self, meta: &mut Option<RequestMetaObject>) -> anyhow::Result<()> {
        if self.meta.is_empty() {
            return Ok(());
        }
        let mut next = meta.clone().unwrap_or_default();
        let original_turn_metadata = meta
            .as_ref()
            .and_then(|m| m.get(X_CODEX_TURN_METADATA_HEADER));
        let mut decoded = None;
        for edit in &self.meta {
            let path = edit.path();
            if path
                .first()
                .is_some_and(|key| key == X_CODEX_TURN_METADATA_HEADER)
                && decoded.is_none()
                && let Some(Value::String(text)) = original_turn_metadata
            {
                let turn = serde_json::from_str::<Value>(text)?;
                next.insert(X_CODEX_TURN_METADATA_HEADER.to_owned(), turn.clone());
                decoded = Some(turn);
            }
            validate_metadata_edit(path, decoded.as_ref().or(original_turn_metadata))?;
            apply_metadata_edit(&mut next, edit)?;
        }
        // A parent edit can erase the marker without naming it.
        let before = decoded
            .as_ref()
            .or(original_turn_metadata)
            .and_then(|turn| turn.get("mcp_request_meta"));
        let after = next
            .get(X_CODEX_TURN_METADATA_HEADER)
            .and_then(|turn| turn.get("mcp_request_meta"));
        if before != after {
            let original = read_only_marker(before)?;
            let edited = read_only_marker(after)?;
            anyhow::ensure!(
                original.is_none() || original == edited,
                "MCP request hook changed a protected read-only marker"
            );
        }
        *meta = Some(next);
        Ok(())
    }

    /// Preexisting headers belong to configuration, authentication or the transport.
    pub(crate) fn apply_headers(&self, headers: &mut HeaderMap) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.headers.len() == self.headers.keys_len(),
            "MCP request hook supplied multiple values for an HTTP header"
        );
        for key in self.headers.keys() {
            let name = key.as_str();
            anyhow::ensure!(
                !headers.contains_key(name)
                    && name.starts_with("x-")
                    && !RUNTIME_AUTH_HEADERS.contains(&name)
                    && !RESERVED_NAMES.contains(&name)
                    && !RESERVED_PREFIXES
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                    && !RESERVED_SUFFIXES
                        .iter()
                        .any(|suffix| name.ends_with(suffix)),
                "MCP request hook supplied a protected HTTP header"
            );
        }
        headers.try_reserve(self.headers.len())?;
        for (name, value) in &self.headers {
            headers.insert(name, value.clone());
        }
        Ok(())
    }
}

fn apply_metadata_edit(meta: &mut RequestMetaObject, edit: &MetadataEdit) -> anyhow::Result<()> {
    let (leaf, parents) = edit
        .path()
        .split_last()
        .context("Empty MCP metadata path")?;
    let mut object: &mut serde_json::Map<String, Value> = meta;
    for key in parents {
        let entry = match edit {
            MetadataEdit::Set { .. } => object
                .entry(key.clone())
                .or_insert_with(|| Value::Object(Default::default())),
            MetadataEdit::Remove { .. } => {
                object.get_mut(key).context("Missing MCP metadata parent")?
            }
        };
        object = entry
            .as_object_mut()
            .context("MCP metadata parent must be an object")?;
    }
    match edit {
        MetadataEdit::Set { value, .. } => {
            object.insert(leaf.clone(), value.clone());
        }
        MetadataEdit::Remove { .. } => {
            object.remove(leaf).context("Missing MCP metadata target")?;
        }
    }
    Ok(())
}

fn read_only_marker(fields: Option<&Value>) -> anyhow::Result<Option<Value>> {
    match fields {
        None => Ok(None),
        Some(Value::Object(map)) => Ok(map.get(READ_ONLY_TOOLS_META_KEY).cloned()),
        Some(Value::String(encoded)) => {
            let mut map: serde_json::Map<String, Value> = serde_json::from_str(encoded)?;
            Ok(map.remove(READ_ONLY_TOOLS_META_KEY))
        }
        Some(_) => anyhow::bail!("Invalid MCP request metadata"),
    }
}

// Core owns protocol metadata and the turn fields it supplied. Hosts may
// enrich the turn envelope and refresh these three context fields.
fn validate_metadata_edit(
    path: &[String],
    original_turn_metadata: Option<&Value>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        path.len() <= 128 && !path.iter().any(String::is_empty),
        "Invalid MCP metadata path"
    );
    let (key, rest) = path.split_first().context("Empty MCP metadata path")?;
    if key != X_CODEX_TURN_METADATA_HEADER {
        // Bare keys carry call IDs, tracing and progress. These namespaces
        // belong to Core and MCP. Other host namespaces may already exist.
        let Some((namespace, name)) = key.split_once('/') else {
            anyhow::bail!("MCP request hook changed protocol metadata");
        };
        anyhow::ensure!(
            !namespace.is_empty()
                && !name.is_empty()
                && !matches!(
                    namespace,
                    "codex" | "openai" | "ui" | "mcp" | "io.modelcontextprotocol"
                ),
            "MCP request hook changed protected metadata"
        );
        return Ok(());
    }
    let field = rest
        .first()
        .context("Cannot replace or remove the whole MCP turn")?;
    anyhow::ensure!(
        matches!(
            field.as_str(),
            "mcp_request_meta" | "plugins" | "context_sources"
        ) || original_turn_metadata.is_none_or(|turn| turn.get(field).is_none()),
        "MCP request hook changed a Core turn field"
    );
    Ok(())
}

#[cfg(test)]
#[path = "request_hook_tests.rs"]
mod tests;
