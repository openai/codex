//! Merges configured OTLP resource metadata without replacing SDK detection or Codex identity.

use opentelemetry::KeyValue;
use std::collections::HashMap;

#[cfg(test)]
#[path = "resource_attributes_tests.rs"]
mod tests;

/// Validates resource metadata before provider setup can mutate process-global state.
pub fn validate_resource_attributes(attributes: &HashMap<String, String>) -> std::io::Result<()> {
    if attributes.keys().any(String::is_empty) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "configured resource attribute key must not be empty",
        ));
    }
    Ok(())
}

pub(crate) fn merge_resource_attributes(
    mut builtins: Vec<KeyValue>,
    configured: &HashMap<String, String>,
) -> Vec<KeyValue> {
    // Reserve identity keys even when a signal does not emit them (e.g. host.name
    // on traces). Also protect any signal-specific built-ins supplied by the caller.
    let custom = configured
        .iter()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "service.name" | "service.version" | "env" | "host.name"
            ) && !builtins
                .iter()
                .any(|attribute| attribute.key.as_str() == key.as_str())
        })
        .map(|(key, value)| KeyValue::new(key.clone(), value.clone()))
        .collect::<Vec<_>>();
    builtins.extend(custom);
    builtins
}
