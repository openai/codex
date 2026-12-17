#![cfg(test)]

//! Layer precedence, packaged defaults and the local projection of a config stack.

use super::LocalConfigLayers;
use super::LocalTomlLayer;
use super::LocalTomlLayerStack;
use super::local;
use super::project_trust_key;
use super::resolve_relative_paths_in_config_toml;
use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::LoaderOverrides;
use crate::SessionThreadConfig;
use crate::StaticThreadConfigLoader;
use crate::ThreadConfigSource;
use crate::config_requirements::RequirementSource;
use crate::loader::load_config_layers_state;
use crate::loader::test_support::TestFileSystem;
use crate::loader::test_support::load_layers;
use crate::merge::merge_toml_values;
use crate::state::ConfigLoadOptions;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::io;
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
    let state = load_layers(tmp.path(), cwd, overrides)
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

    let state = load_layers(
        tmp.path(),
        AbsolutePathBuf::try_from(tmp.path())?,
        LoaderOverrides::with_managed_config_path_for_tests(managed_path),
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
    let layers = load_layers(tmp.path(), cwd, overrides)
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
    let layers = load_layers(tmp.path(), cwd, overrides)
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
    let layers = load_layers(
        tmp.path(),
        cwd,
        LoaderOverrides::without_managed_config_for_tests(),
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
    let layers = load_layers(
        tmp.path(),
        cwd,
        LoaderOverrides::without_managed_config_for_tests(),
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

#[tokio::test]
async fn packaged_status_line_provider_is_ignored_but_strictly_validated() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let path = AbsolutePathBuf::resolve_path_against_base("defaults.toml", dir.path());
    std::fs::write(&path, "[tui]\nstatus_line_provider = 42\n")?;
    let load = |strict_config| {
        load_config_layers_state(
            &TestFileSystem,
            dir.path(),
            /*cwd*/ None,
            &[],
            ConfigLoadOptions {
                loader_overrides: LoaderOverrides {
                    packaged_defaults_path: Some(path.clone()),
                    ..LoaderOverrides::without_managed_config_for_tests()
                },
                strict_config,
                ..Default::default()
            },
            &crate::NoopThreadConfigLoader,
        )
    };
    let stack = load(/*strict_config*/ false).await?;
    assert_eq!(stack.effective_config().get("tui"), None);
    let error = load(/*strict_config*/ true)
        .await
        .expect_err("malformed packaged provider");
    let diagnostic = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<crate::ConfigLoadError>())
        .expect("packaged config diagnostic")
        .config_error();
    assert_eq!(
        (diagnostic.path.as_path(), diagnostic.range.start.line),
        (path.as_path(), 2)
    );
    Ok(())
}

#[tokio::test]
async fn packaged_defaults_have_lower_precedence_than_existing_config_layers() {
    let tmp = tempdir().expect("tempdir");
    let packaged_defaults_path =
        AbsolutePathBuf::resolve_path_against_base("packaged-defaults.toml", tmp.path());
    let system_config_path = tmp.path().join("system.toml");
    let user_config_path = tmp.path().join(CONFIG_TOML_FILE);

    std::fs::write(
        packaged_defaults_path.as_path(),
        r#"
model = "packaged-model"
model_provider = "packaged-provider"
model_context_window = 120000
"#,
    )
    .expect("write packaged defaults");
    std::fs::write(
        &system_config_path,
        r#"
model = "system-model"
model_provider = "system-provider"
"#,
    )
    .expect("write system config");
    std::fs::write(&user_config_path, r#"model = "user-model""#).expect("write user config");

    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.packaged_defaults_path = Some(packaged_defaults_path.clone());
    overrides.system_config_path = Some(system_config_path.clone());

    let stack = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        /*cwd*/ None,
        &[(
            "model".to_string(),
            TomlValue::String("session-model".to_string()),
        )],
        overrides,
        &crate::NoopThreadConfigLoader,
    )
    .await
    .expect("load config layers");

    assert_eq!(
        stack
            .all_layers_low_to_high()
            .map(|layer| layer.name.clone())
            .collect::<Vec<_>>(),
        vec![
            ConfigLayerSource::PackagedDefaults {
                file: packaged_defaults_path,
            },
            ConfigLayerSource::System {
                file: AbsolutePathBuf::from_absolute_path(system_config_path)
                    .expect("absolute system config path"),
            },
            ConfigLayerSource::User {
                file: AbsolutePathBuf::from_absolute_path(user_config_path)
                    .expect("absolute user config path"),
                profile: None,
            },
            ConfigLayerSource::SessionFlags,
        ]
    );
    assert_eq!(
        stack.effective_config(),
        toml::toml! {
            model = "session-model"
            model_provider = "system-provider"
            model_context_window = 120000
        }
        .into()
    );
}

#[tokio::test]
async fn missing_packaged_defaults_file_returns_an_error() {
    let tmp = tempdir().expect("tempdir");
    let packaged_defaults_path =
        AbsolutePathBuf::resolve_path_against_base("packaged-defaults.toml", tmp.path());
    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.packaged_defaults_path = Some(packaged_defaults_path.clone());

    let err = load_config_layers_state(
        &TestFileSystem,
        tmp.path(),
        /*cwd*/ None,
        &[],
        overrides,
        &crate::NoopThreadConfigLoader,
    )
    .await
    .expect_err("an explicitly configured packaged defaults file must exist");

    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert_eq!(
        err.to_string(),
        format!(
            "packaged defaults config file {} not found",
            packaged_defaults_path.display()
        )
    );
}

#[test]
fn local_layer_projection_preserves_override_blockers_and_cloud_position() {
    let tmp = tempdir().expect("tempdir");
    let base_dir = AbsolutePathBuf::from_absolute_path(tmp.path()).expect("absolute base");
    let layer = |source, contents| LocalTomlLayer {
        source,
        base_dir: base_dir.clone(),
        toml: toml::from_str(contents).expect("valid TOML"),
    };
    let layers = LocalConfigLayers {
        config: LocalTomlLayerStack {
            layers: vec![
                layer(
                    ConfigLayerSource::System {
                        file: base_dir.join("system.toml"),
                    },
                    r#"ignored=true
                    "literal.key"="literal"
                    array=[1,2]
                    [a]
                    b=1
                    c=2
                    "#,
                ),
                layer(
                    ConfigLayerSource::SessionFlags,
                    "a=2\nignored=false\nonly_user=true",
                ),
                layer(
                    ConfigLayerSource::LegacyManagedConfigTomlFromMdm,
                    "[a]\nunrequested=true",
                ),
            ],
            cloud_insertion_index: 1,
        },
        requirements: LocalTomlLayerStack {
            layers: Vec::<LocalTomlLayer<RequirementSource>>::new(),
            cloud_insertion_index: 0,
        },
    };

    let only_user = layers.clone().project(&[vec!["only_user".into()]], &[]);
    assert_eq!(only_user.config.layers.len(), 1);
    assert_eq!(only_user.config.cloud_insertion_index, 0);

    let projected = layers.project(
        &[
            vec!["a".into(), "b".into()],
            vec!["array".into(), "unused".into()],
            vec!["literal.key".into()],
        ],
        &[],
    );

    assert_eq!(
        projected.config,
        LocalTomlLayerStack {
            layers: vec![
                layer(
                    ConfigLayerSource::System {
                        file: base_dir.join("system.toml"),
                    },
                    r#""literal.key"="literal"
                    array=[1,2]
                    [a]
                    b=1"#,
                ),
                layer(ConfigLayerSource::SessionFlags, "a=2"),
                layer(ConfigLayerSource::LegacyManagedConfigTomlFromMdm, "[a]"),
            ],
            cloud_insertion_index: 1,
        }
    );

    let mut merged = TomlValue::Table(toml::map::Map::new());
    for layer in projected.config.layers {
        merge_toml_values(&mut merged, &layer.toml);
    }
    assert_eq!(
        merged.get("a"),
        Some(&TomlValue::Table(toml::map::Map::new()))
    );
}

#[tokio::test]
async fn local_layers_keep_raw_paths_order_and_legacy_requirements() {
    let tmp = tempdir().expect("tempdir");
    let codex_home = tmp.path().join("codex-home");
    let project = tmp.path().join("project");
    let dot_codex = project.join(".codex");
    let system_dir = tmp.path().join("system");
    let managed_dir = tmp.path().join("managed");
    for dir in [&codex_home, &dot_codex, &system_dir, &managed_dir] {
        std::fs::create_dir_all(dir).expect("create fixture directory");
    }
    std::fs::write(project.join(".project-root"), "").expect("write project marker");

    let project_key = project_trust_key(&project);
    let project_key = TomlValue::String(project_key).to_string();
    let user_config = |trust_level| {
        format!(
            "project_root_markers=[\".project-root\"]\nmodel_instructions_file=\"./user.md\"\n[projects.{project_key}]\ntrust_level=\"{trust_level}\""
        )
    };
    let user_file = codex_home.join(CONFIG_TOML_FILE);
    std::fs::write(
        &user_file,
        format!(
            "{}\n[features.network_proxy]\nenabled=true\ncredential_broker=true\n",
            user_config("trusted")
        ),
    )
    .expect("write user config");
    let system_file = system_dir.join(CONFIG_TOML_FILE);
    std::fs::write(&system_file, "model_instructions_file = \"./system.md\"")
        .expect("write system config");
    std::fs::write(
        dot_codex.join(CONFIG_TOML_FILE),
        "model_instructions_file = \"./project.md\"\nopenai_base_url = \"https://ignored\"",
    )
    .expect("write project config");
    let managed_file = managed_dir.join("managed_config.toml");
    std::fs::write(
        &managed_file,
        "approval_policy = \"never\"\nsandbox_mode = \"workspace-write\"\nmodel_instructions_file = \"./managed.md\"",
    )
    .expect("write legacy managed config");
    let requirements_file = managed_dir.join("requirements.toml");
    std::fs::write(
        &requirements_file,
        "allowed_sandbox_modes = [\"future-mode\"]\nlog_dir = \"./logs\"",
    )
    .expect("write system requirements");

    let mut overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_file.clone());
    overrides.system_config_path = Some(system_file.clone());
    overrides.system_requirements_path = Some(requirements_file.clone());
    let cwd = AbsolutePathBuf::from_absolute_path(&project).expect("absolute cwd");
    let layers = local::load_local_config_layers_with_overrides(
        &TestFileSystem,
        &codex_home,
        &cwd,
        &overrides,
    )
    .await
    .expect("load local layers");

    assert_eq!(
        layers
            .config
            .layers
            .iter()
            .map(|layer| layer.base_dir.to_path_buf())
            .collect::<Vec<_>>(),
        vec![
            system_dir.clone(),
            codex_home.clone(),
            dot_codex.clone(),
            managed_dir.clone(),
        ]
    );
    assert_eq!(layers.config.cloud_insertion_index, 1);
    assert_eq!(layers.requirements.cloud_insertion_index, 1);
    assert_eq!(
        (
            layers.config.layers[2].toml.clone(),
            layers.config.layers[3]
                .toml
                .get("model_instructions_file")
                .cloned(),
            layers.requirements.layers[0]
                .toml
                .get("log_dir")
                .cloned(),
            layers.requirements.layers[1].toml.clone(),
        ),
        (
            toml::from_str("model_instructions_file = \"./project.md\"")
                .expect("project TOML"),
            Some(TomlValue::String("./managed.md".into())),
            Some(TomlValue::String("./logs".into())),
            toml::from_str(
                "allowed_approval_policies=[\"never\"]\nallowed_sandbox_modes=[\"read-only\",\"workspace-write\"]"
            )
            .expect("legacy requirements TOML"),
        )
    );

    {
        std::fs::write(
            &system_file,
            "model_instructions_file='./system.md'\n\
             [shell_environment_policy.set]\nGH_HOST='github.stale.example'\n\
             GH_ENTERPRISE_TOKEN='ghp_stale'\n",
        )
        .expect("write stale system GitHub host");
        std::fs::write(
            &user_file,
            format!(
                "{}\n[features.network_proxy]\nenabled=true\ncredential_broker=true\n\
                 [shell_environment_policy.set]\ngh_host='github.trusted.example'\n\
                 gh_enterprise_token='ghp_trusted'\nOPENAI_BASE_URL=''\n",
                user_config("trusted")
            ),
        )
        .expect("write lowercase trusted GitHub host");
        std::fs::write(
            dot_codex.join(CONFIG_TOML_FILE),
            "[shell_environment_policy]\ninherit='none'\n",
        )
        .expect("write project environment policy");
        let layers = local::load_local_config_layers_with_overrides(
            &TestFileSystem,
            &codex_home,
            &cwd,
            &overrides,
        )
        .await
        .expect("load lowercase trusted GitHub host");
        assert_eq!(
            layers.config.layers[2].toml,
            toml::from_str::<TomlValue>("[shell_environment_policy]\ninherit='none'")
                .expect("project policy")
        );
    }

    std::fs::write(&user_file, user_config("untrusted")).expect("write user config");
    let layers = local::load_local_config_layers_with_overrides(
        &TestFileSystem,
        &codex_home,
        &cwd,
        &overrides,
    )
    .await
    .expect("load local layers");
    assert_eq!(
        layers
            .config
            .layers
            .iter()
            .filter(|layer| matches!(layer.source, ConfigLayerSource::Project { .. }))
            .count(),
        0
    );
}

#[test]
fn ensure_resolve_relative_paths_in_config_toml_preserves_all_fields() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let base_dir = tmp.path();
    let contents = r#"
# This is a field recognized by config.toml that is an AbsolutePathBuf in
# the ConfigToml struct.
model_instructions_file = "./some_file.md"

# This is a field recognized by config.toml.
model = "gpt-1000"

# This is a field not recognized by config.toml.
foo = "xyzzy"
"#;
    let user_config: TomlValue = toml::from_str(contents)?;

    let normalized_toml_value = resolve_relative_paths_in_config_toml(user_config, base_dir)?;
    let mut expected_toml_value = toml::map::Map::new();
    expected_toml_value.insert(
        "model_instructions_file".to_string(),
        TomlValue::String(
            AbsolutePathBuf::resolve_path_against_base("./some_file.md", base_dir)
                .as_path()
                .to_string_lossy()
                .to_string(),
        ),
    );
    expected_toml_value.insert(
        "model".to_string(),
        TomlValue::String("gpt-1000".to_string()),
    );
    expected_toml_value.insert("foo".to_string(), TomlValue::String("xyzzy".to_string()));
    assert_eq!(normalized_toml_value, TomlValue::Table(expected_toml_value));
    Ok(())
}

#[tokio::test]
async fn memory_preference_preserves_siblings_and_checks_policy_on_reload() -> anyhow::Result<()> {
    let home = tempdir()?;
    let cwd = AbsolutePathBuf::try_from(home.path())?;
    let managed = home.path().join("managed_config.toml");
    let options = LoaderOverrides {
        use_memories: Some(false),
        user_config_path: Some(cwd.join("work.config.toml")),
        user_config_profile: Some("work".parse().expect("profile-v2 name")),
        ..LoaderOverrides::with_managed_config_path_for_tests(managed.clone())
    };
    std::fs::write(
        home.path().join(CONFIG_TOML_FILE),
        "[mcp_servers.demo]\ncommand='echo'\n",
    )?;
    std::fs::write(
        home.path().join("work.config.toml"),
        r#"memories=["v1", false, false, false, true, true, 20, 20, 20, 20, 20, 10, "extract", "consolidate", "default"]
[mcp_servers.demo]
enabled=false
"#,
    )?;
    std::fs::write(&managed, "sandbox_mode = 'workspace-write'")?;
    let stack = load_config_layers_state(
        &TestFileSystem,
        home.path(),
        Some(cwd.clone()),
        &[("default_permissions".to_string(), ":read-only".into())],
        options.clone(),
        &crate::NoopThreadConfigLoader,
    )
    .await?;
    let config = stack.effective_config();
    let typed_config = crate::config_toml::ConfigToml::try_from(config.clone())?;
    assert!(matches!(
        crate::resolve_permission_config(
            &stack,
            &typed_config,
            /*sandbox_mode_override*/ None
        ),
        Some(crate::PermissionConfig::Named { id: ":read-only" })
    ));
    assert_eq!(
        config["memories"]["generate_memories"].as_bool(),
        Some(false)
    );
    assert_eq!(config["memories"]["use_memories"].as_bool(), Some(false));

    std::fs::write(managed, "[memories]\nuse_memories=true\n")?;
    let error = load_layers(home.path(), cwd, options).await.unwrap_err();
    assert!(error.to_string().contains("--no-read-memories"));
    Ok(())
}
