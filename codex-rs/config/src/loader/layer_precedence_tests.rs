#![cfg(test)]

//! Precedence of local, managed and thread layers, including settings reserved for requirements.

use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::LoaderOverrides;
use crate::NoopThreadConfigLoader;
use crate::SessionThreadConfig;
use crate::StaticThreadConfigLoader;
use crate::ThreadConfigSource;
use crate::loader::load_config_layers_state;
use crate::loader::test_support::TestFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use tempfile::tempdir;
use toml::Value as TomlValue;

#[tokio::test]
async fn merges_managed_config_layer_on_top() {
    let tmp = tempdir().expect("tempdir");
    let managed_path = tmp.path().join("managed_config.toml");

    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"foo = 1

[nested]
value = "base"
"#,
    )
    .expect("write base");
    std::fs::write(
        &managed_path,
        r#"foo = 2

[nested]
value = "managed_config"
extra = true
"#,
    )
    .expect("write managed config");

    let overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path);

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let state = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[] as &[(String, TomlValue)],
        overrides,
        &NoopThreadConfigLoader,
    )
    .await
    .expect("load config");
    let loaded = state.effective_config();
    let table = loaded.as_table().expect("top-level table expected");

    assert_eq!(table.get("foo"), Some(&TomlValue::Integer(2)));
    let nested = table
        .get("nested")
        .and_then(|v| v.as_table())
        .expect("nested");
    assert_eq!(
        nested.get("value"),
        Some(&TomlValue::String("managed_config".to_string()))
    );
    assert_eq!(nested.get("extra"), Some(&TomlValue::Boolean(true)));
}

#[tokio::test]
async fn managed_goal_token_budget_overrides_user_config() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let managed_path = tmp.path().join("managed_config.toml");
    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        "[goals]\nmax_goal_token_budget = 20000\n",
    )?;
    std::fs::write(&managed_path, "[goals]\nmax_goal_token_budget = 5000\n")?;

    let state = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(AbsolutePathBuf::try_from(tmp.path())?),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::with_managed_config_path_for_tests(managed_path),
        &NoopThreadConfigLoader,
    )
    .await?;

    assert_eq!(
        state
            .effective_config()
            .get("goals")
            .and_then(|goals| goals.get("max_goal_token_budget")),
        Some(&TomlValue::Integer(5_000))
    );
    Ok(())
}

#[tokio::test]
async fn returns_packaged_defaults_when_other_layers_are_missing() {
    let tmp = tempdir().expect("tempdir");
    let managed_path = tmp.path().join("managed_config.toml");

    let overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path);

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let layers = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[] as &[(String, TomlValue)],
        overrides,
        &NoopThreadConfigLoader,
    )
    .await
    .expect("load layers");
    let user_layer = layers
        .get_active_user_layer()
        .expect("expected a user layer even when CODEX_HOME/config.toml does not exist");
    let expected_user_layer = ConfigLayerEntry::new(
        ConfigLayerSource::User {
            file: AbsolutePathBuf::resolve_path_against_base(CONFIG_TOML_FILE, tmp.path()),
            profile: None,
        },
        TomlValue::Table(toml::map::Map::new()),
    );
    assert_eq!(&expected_user_layer, user_layer);

    let packaged_defaults = layers
        .layers_low_to_high()
        .find(|layer| matches!(layer.name, ConfigLayerSource::PackagedDefaults { .. }))
        .expect("packaged defaults layer should always be present");
    assert_eq!(layers.effective_config(), packaged_defaults.config);
    let num_system_layers = layers
        .layers_high_to_low()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::System { .. }))
        .count();
    assert_eq!(
        num_system_layers, 1,
        "system layer should always be present"
    );
}

#[tokio::test]
async fn selected_user_config_file_layers_over_base_user_config() {
    let tmp = tempdir().expect("tempdir");
    let managed_path = tmp.path().join("managed_config.toml");
    let selected_config = tmp.path().join("work.config.toml");

    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"
model = "gpt-main"
approval_policy = "on-request"
"#,
    )
    .expect("write default user config");
    std::fs::write(&selected_config, r#"model = "gpt-work""#).expect("write selected user config");

    let mut overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path);
    overrides.user_config_path =
        Some(AbsolutePathBuf::from_absolute_path(&selected_config).expect("selected config path"));
    overrides.user_config_profile = Some("work".parse().expect("profile-v2 name"));

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let layers = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[] as &[(String, TomlValue)],
        overrides,
        &NoopThreadConfigLoader,
    )
    .await
    .expect("load layers");

    let user_layers = layers
        .layers_low_to_high()
        .filter(|layer| matches!(layer.name, ConfigLayerSource::User { .. }))
        .collect::<Vec<_>>();
    assert_eq!(user_layers.len(), 2);
    assert_eq!(
        user_layers[0].name,
        ConfigLayerSource::User {
            file: AbsolutePathBuf::from_absolute_path(tmp.path().join(CONFIG_TOML_FILE))
                .expect("base user config path"),
            profile: None,
        }
    );
    let user_layer = layers.get_active_user_layer().expect("selected user layer");
    assert_eq!(
        user_layer.name,
        ConfigLayerSource::User {
            file: AbsolutePathBuf::from_absolute_path(&selected_config)
                .expect("selected user config path"),
            profile: Some("work".to_string()),
        }
    );
    assert_eq!(
        layers
            .effective_config()
            .get("model")
            .and_then(TomlValue::as_str),
        Some("gpt-work")
    );
    assert_eq!(
        layers
            .effective_config()
            .get("approval_policy")
            .and_then(TomlValue::as_str),
        Some("on-request")
    );
}

#[tokio::test]
async fn includes_thread_config_layers_in_stack() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let cwd_dir = tmp.path().join("project");
    tokio::fs::create_dir_all(&cwd_dir).await?;
    let cwd = AbsolutePathBuf::from_absolute_path(&cwd_dir)?;
    let overrides = LoaderOverrides::without_managed_config_for_tests();
    let expected_system_config = AbsolutePathBuf::from_absolute_path(
        overrides
            .system_config_path
            .as_ref()
            .expect("test overrides should include a system config path"),
    )?;
    let layers = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[("features.plugins".to_string(), TomlValue::Boolean(true))],
        overrides,
        &StaticThreadConfigLoader::new(vec![ThreadConfigSource::Session(SessionThreadConfig {
            features: BTreeMap::from([("plugins".to_string(), false)]),
            ..Default::default()
        })]),
    )
    .await?;

    let layer_sources = layers
        .layers_high_to_low()
        .map(|layer| layer.name.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        layer_sources,
        vec![
            ConfigLayerSource::SessionFlags,
            ConfigLayerSource::SessionFlags,
            ConfigLayerSource::User {
                file: AbsolutePathBuf::resolve_path_against_base(CONFIG_TOML_FILE, tmp.path()),
                profile: None,
            },
            ConfigLayerSource::System {
                file: expected_system_config,
            },
            ConfigLayerSource::PackagedDefaults {
                file: AbsolutePathBuf::from_absolute_path(std::env::current_exe()?)?,
            },
        ]
    );
    assert_eq!(
        layers
            .effective_config()
            .get("features")
            .and_then(TomlValue::as_table)
            .and_then(|features| features.get("plugins")),
        Some(&TomlValue::Boolean(false))
    );

    Ok(())
}

#[tokio::test]
async fn top_level_allow_managed_hooks_only_in_user_config_does_not_enable_requirements_policy()
-> std::io::Result<()> {
    let tmp = tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        "allow_managed_hooks_only = true",
    )
    .expect("write config");

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let layers = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::without_managed_config_for_tests(),
        &NoopThreadConfigLoader,
    )
    .await?;

    assert_eq!(layers.requirements_toml().allow_managed_hooks_only, None);
    assert!(layers.requirements().allow_managed_hooks_only.is_none());

    Ok(())
}

#[tokio::test]
async fn hooks_allow_managed_hooks_only_in_user_config_does_not_enable_requirements_policy()
-> std::io::Result<()> {
    let tmp = tempdir().expect("tempdir");
    let contents = r#"
[hooks]
allow_managed_hooks_only = true

[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "python3 /tmp/user-hook.py"
"#;
    std::fs::write(tmp.path().join(CONFIG_TOML_FILE), contents).expect("write config");

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let layers = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        Some(cwd),
        &[] as &[(String, TomlValue)],
        LoaderOverrides::without_managed_config_for_tests(),
        &NoopThreadConfigLoader,
    )
    .await?;

    assert!(
        layers
            .get_active_user_layer()
            .and_then(|layer| layer.config.get("hooks"))
            .is_some(),
        "hooks should still deserialize from config.toml"
    );
    assert_eq!(layers.requirements_toml().allow_managed_hooks_only, None);
    assert!(layers.requirements().allow_managed_hooks_only.is_none());

    Ok(())
}
