use crate::ConfigLayerMetadata;
use crate::merge::structured_feature_toggle_field;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use toml::Value as TomlValue;

pub(super) fn record_origins(
    value: &TomlValue,
    meta: &ConfigLayerMetadata,
    path: &mut Vec<String>,
    origins: &mut HashMap<String, ConfigLayerMetadata>,
    include: &impl Fn(&[String]) -> bool,
) {
    match value {
        TomlValue::Table(table) => {
            for (key, val) in table {
                path.push(key.clone());
                record_origins(val, meta, path, origins, include);
                path.pop();
            }
        }
        TomlValue::Array(items) => {
            for (idx, item) in (0_i32..).zip(items.iter()) {
                path.push(idx.to_string());
                record_origins(item, meta, path, origins, include);
                path.pop();
            }
        }
        _ => {
            if !path.is_empty() {
                if !include(path) {
                    return;
                }
                if matches!(value, TomlValue::Boolean(_))
                    && let Some(toggle_field) = structured_feature_toggle_field(path)
                {
                    if matches!(
                        path.last().map(String::as_str),
                        Some("guardianv2" | "network_proxy" | "send_message_to_user_async")
                    ) {
                        origins.insert(path.join("."), meta.clone());
                    }
                    path.push(toggle_field.to_string());
                    origins.insert(path.join("."), meta.clone());
                    path.pop();
                    return;
                }
                origins.insert(path.join("."), meta.clone());
            }
        }
    }
}

pub fn version_for_toml(value: &TomlValue) -> String {
    let mut json = serde_json::to_value(value).unwrap_or(JsonValue::Null);
    json.sort_all_objects();
    let serialized = serde_json::to_vec(&json).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(serialized);
    let hash = hasher.finalize();
    let hex = hash
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("sha256:{hex}")
}

#[cfg(test)]
#[path = "fingerprint_tests.rs"]
mod tests;
