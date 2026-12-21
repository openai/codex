//! Test-only helpers shared across the TUI crate.

use std::sync::LazyLock;

use codex_models_manager::bundled_models_response;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::turn_input::CyberAccessProgram;
pub(crate) use codex_utils_absolute_path::test_support::PathBufExt;
pub(crate) use codex_utils_absolute_path::test_support::test_path_buf;
use serde::Serialize;
use serde::de::DeserializeOwned;

tokio::task_local! {
    pub(crate) static HIDE_MEMBER_USAGE: ();
    pub(crate) static HIDE_USAGE_LIMIT_WARNINGS: ();
}

pub(crate) static TEST_MODEL_PRESETS: LazyLock<Vec<ModelPreset>> = LazyLock::new(|| {
    let mut response = bundled_models_response()
        .unwrap_or_else(|err| panic!("bundled models.json should parse: {err}"));
    response.models.sort_by_key(|model| model.priority);
    let mut presets: Vec<ModelPreset> = response.models.into_iter().map(Into::into).collect();
    ModelPreset::mark_default_by_picker_visibility(&mut presets);
    presets
});

pub(crate) fn provider_catalog(
    slug: &str,
) -> color_eyre::Result<codex_protocol::openai_models::ModelsResponse> {
    let mut catalog = bundled_models_response()?;
    catalog.models.truncate(1);
    let model = &mut catalog.models[0];
    model.slug = slug.into();
    model.default_reasoning_level = Some(codex_protocol::openai_models::ReasoningEffort::Medium);
    model.supported_in_api = true;
    Ok(catalog)
}

pub(crate) const COMMAND_AUTH_PROXY: &str =
    "name = 'Proxy'\ncapabilities.cyber_access_programs = true\nauth.command = 'proxy-token'\n";

pub(crate) static DAYBREAK_PROGRAMS: LazyLock<ModelAccessPrograms> =
    LazyLock::new(|| ModelAccessPrograms {
        daybreak_availability: Default::default(),
        has_unknown_cyber_programs: false,
        cyber: vec![
            CyberAccessProgram::Standard,
            CyberAccessProgram::DaybreakBlue,
        ],
    });

/// Read client preferences from the fixture's layers, ignoring its resolved session fields.
pub(crate) fn client_settings(
    fixture: &crate::legacy_core::config::Config,
) -> crate::local_settings::LocalSettings {
    crate::local_settings::LocalSettings::from_layers(
        &fixture.codex_home,
        &fixture.config_layer_stack,
    )
    .expect("valid client settings in test fixture")
}

pub(crate) fn test_path_display(path: &str) -> String {
    test_path_buf(path).display().to_string()
}

pub(crate) fn session_source_cli<T>() -> T
where
    T: DeserializeOwned,
{
    from_app_server_wire(codex_app_server_protocol::SessionSource::Cli)
}

pub(crate) fn skill_scope_user<T>() -> T
where
    T: DeserializeOwned,
{
    from_app_server_wire(codex_app_server_protocol::SkillScope::User)
}

pub(crate) fn skill_scope_repo<T>() -> T
where
    T: DeserializeOwned,
{
    from_app_server_wire(codex_app_server_protocol::SkillScope::Repo)
}

fn from_app_server_wire<T>(value: impl Serialize) -> T
where
    T: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .unwrap_or_else(|err| {
            panic!("app-server wire value should map to legacy helper type: {err}")
        })
}

pub(crate) use crate::boxed_future;

pub(crate) fn local_image_uri(path: &std::path::Path) -> codex_utils_path_uri::EnvironmentPathUri {
    let uri = codex_utils_path_uri::PathUri::from_host_native_path(path).unwrap();
    codex_utils_path_uri::EnvironmentPathUri::new("local".into(), uri).unwrap()
}

pub(crate) fn image_generation_cell(
    id: String,
    status: &str,
    revised_prompt: Option<String>,
    saved_path: Option<codex_utils_absolute_path::AbsolutePathBuf>,
) -> crate::history_cell::ImageGenerationHistoryCell {
    let item = serde_json::from_value(serde_json::json!({
        "id": id, "status": status, "result": "",
        "revisedPrompt": revised_prompt, "savedPath": saved_path,
        "savedPathUri": saved_path.as_ref().map(|p| local_image_uri(p.as_path())),
    }))
    .unwrap();
    crate::history_cell::new_image_generation_call(
        item,
        Some(codex_utils_path_uri::PathConvention::native()),
    )
}
