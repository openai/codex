//! New Cloud threads share the device's user defaults. Only catalog-confirmed
//! model and effort values may leave the device.

use codex_app_server_protocol::ModelListResponse;
use codex_cloud_client::Client;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ReasoningEffort;
use serde::Deserialize;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Default, Deserialize)]
struct ModelDefaults {
    model: Option<String>,
    #[serde(rename = "model_reasoning_effort")]
    effort: Option<ReasoningEffort>,
}

pub(super) async fn load(
    user_config_files: &[PathBuf],
    client: &Client,
) -> Option<(String, Option<String>)> {
    // Re-read on each start so changes made by Desktop or Local take effect
    // even on a long-lived connection. Selected profile fields override the base.
    let mut saved = ModelDefaults::default();
    for path in user_config_files {
        let contents = match tokio::fs::read_to_string(path).await {
            Ok(contents) => contents,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let layer: ModelDefaults = toml::from_str(&contents).ok()?;
        saved.model = layer.model.or(saved.model);
        saved.effort = layer.effort.or(saved.effort);
    }
    let effort = saved.effort.filter(|e| *e != ReasoningEffort::Ultra);
    if saved.model.is_none() && effort.is_none() {
        return None;
    }

    tokio::time::timeout(Duration::from_secs(2), async {
        let mut cursor = None;
        let include_hidden = Some(false);
        for _ in 0..10 {
            let body = client
                .list_models(cursor.as_deref(), /*limit*/ None, include_hidden)
                .await
                .ok()?;
            let page: ModelListResponse = serde_json::from_slice(&body).ok()?;
            if let Some(model) = page.data.into_iter().find(|m| {
                saved
                    .model
                    .as_ref()
                    .map_or(m.is_default, |id| *id == m.model)
            }) {
                if !client.model_catalog_is_current()
                    || model.hidden
                    || model.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER)
                    || model.model == "gpt-reserve"
                {
                    return None;
                }
                let effort = effort.filter(|e| {
                    *e == model.default_reasoning_effort
                        || model
                            .supported_reasoning_efforts
                            .iter()
                            .any(|option| option.reasoning_effort == *e)
                });
                if effort.is_none()
                    && (saved.model.is_none()
                        || model.default_reasoning_effort == ReasoningEffort::Ultra)
                {
                    return None;
                }
                return Some((model.model, effort.map(|e| e.to_string())));
            }
            cursor = Some(page.next_cursor?);
        }
        None
    })
    .await
    .ok()?
}
