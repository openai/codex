//! Ordinary refresh resolution and enterprise revocation without Session construction.

use super::*;
use crate::config::ConfigBuilder;
use codex_config::CONFIG_TOML_FILE;
use codex_config::CloudConfigBundleLoader;
use codex_config::CloudConfigBundlePolicy;
use codex_config::CloudConfigBundleSnapshot;
use codex_config::ConfigLayerSource;
use codex_config::LoaderOverrides;
use codex_config::loader::load_guardian_policy_snapshot;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_core_plugins::PluginLoadOutcome;
use codex_exec_server::LOCAL_FS;
use codex_models_manager::model_info::model_info_from_slug;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::openai_models::ModelsResponse;
use pretty_assertions::assert_eq;

async fn base_config() -> (tempfile::TempDir, Config) {
    let home = tempfile::tempdir().unwrap();
    let config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(home.path().to_path_buf())
        .fallback_cwd(Some(home.path().to_path_buf()))
        .build()
        .await
        .unwrap();
    (home, config)
}

async fn layered_config(
    base: &Config,
    user: &str,
    managed: &str,
    requirements: &str,
    session: &str,
) -> Config {
    std::fs::write(base.codex_home.join(CONFIG_TOML_FILE), user).unwrap();
    let overrides: toml::Table = toml::from_str(session).unwrap();
    ConfigBuilder::without_managed_config_for_tests()
        .codex_home(base.codex_home.to_path_buf())
        .fallback_cwd(Some(base.cwd.to_path_buf()))
        .cli_overrides(overrides.into_iter().collect())
        .cloud_config_bundle(
            CloudConfigBundleFixture::enterprise_config(managed)
                .add_enterprise_requirement(requirements)
                .into_loader(),
        )
        .build()
        .await
        .unwrap()
}

fn enterprise_config(issuer: &str, resource: &str) -> String {
    format!(
        "[features]\nuse_xaa = true\napps = false\nsecret_auth_storage = false\n\
         [mcp_servers.enterprise]\nurl = 'https://resource.example/mcp'\nauth = 'ema_auth'\n\
         oauth_resource = '{resource}'\n\
         [mcp_enterprise_managed_auth.idp]\nissuer = '{issuer}'\nclient_id = '{issuer}-client'\n"
    )
}

fn runtime_servers(config: &Config) -> HashMap<String, McpServerConfig> {
    codex_mcp::configured_mcp_servers(
        &config.to_mcp_config_with_loaded_plugins(&PluginLoadOutcome::default(), []),
    )
}

#[test_case::test_case(RuntimeConfigRefresh::User; "user refresh")]
#[test_case::test_case(RuntimeConfigRefresh::Mcp; "MCP refresh")]
#[tokio::test]
async fn refresh_honors_fresh_managed_denial(scope: RuntimeConfigRefresh) {
    let (_home, base) = base_config().await;
    let enterprise = enterprise_config("https://idp.example", "resource");
    let current = layered_config(&base, &enterprise, "", "features.use_xaa = true", "").await;
    let next = layered_config(&base, &enterprise, "", "features.use_xaa = false", "").await;
    let refreshed = current.resolve_runtime_refresh(&next, scope).unwrap();
    assert!(!runtime_servers(&refreshed)["enterprise"].enabled);
    assert!(refreshed.mcp_enterprise_managed_auth.is_none());
    assert_eq!(refreshed.model, current.model);
}

#[test_case::test_case(true; "enabled")]
#[test_case::test_case(false; "explicitly disabled")]
#[tokio::test]
async fn mcp_refresh_rechecks_the_upstream_behind_a_shared_proxy(enabled: bool) {
    let (_home, base) = base_config().await;
    let current = layered_config(
        &base,
        "",
        &format!("[mcp_servers.docs]\nurl = 'https://proxy.example.com/mcp'\nenabled = {enabled}"),
        "[mcp_servers.docs.identity]\nurl = 'https://docs.example.com/mcp'",
        "",
    )
    .await;
    let proxy = &current.mcp_servers.get()["docs"];
    assert!(!proxy.enabled);
    assert!(proxy.disabled_reason.is_some());

    let mut incoming = current.clone();
    for (upstream, allowed) in [
        ("https://docs.example.com/mcp", true),
        ("https://other.example.com/mcp", false),
    ] {
        let mut servers = incoming.mcp_servers.get().clone();
        servers.get_mut("docs").unwrap().upstream_url = Some(upstream.into());
        incoming.mcp_servers.set(servers).unwrap();
        let bound = &incoming.mcp_servers.get()["docs"];
        assert_eq!(bound.enabled, enabled && allowed);
        assert_eq!(bound.disabled_reason.is_none(), allowed);
        assert_eq!(bound.transport, proxy.transport);

        let refreshed = current
            .resolve_runtime_refresh(&incoming, RuntimeConfigRefresh::Mcp)
            .unwrap();
        assert_eq!(&runtime_servers(&refreshed)["docs"], bound);
    }
}

#[tokio::test]
async fn plugin_refresh_resolves_only_the_final_layer_combination() {
    let (_home, base) = base_config().await;
    let snapshot = |user: &str, project: &str| {
        let mut config = base.clone();
        config.config_layer_stack = codex_config::ConfigLayerStack::new(
            vec![
                codex_config::ConfigLayerEntry::new(
                    ConfigLayerSource::User {
                        file: base.codex_home.join(CONFIG_TOML_FILE),
                        profile: None,
                    },
                    toml::from_str(user).unwrap(),
                ),
                codex_config::ConfigLayerEntry::new(
                    ConfigLayerSource::Project {
                        dot_codex_folder: base.codex_home.join(".codex"),
                    },
                    toml::from_str(project).unwrap(),
                ),
            ],
            Default::default(),
            Default::default(),
        )
        .unwrap();
        config.plugins = config
            .config_layer_stack
            .effective_config()
            .try_into::<codex_config::config_toml::ConfigToml>()
            .unwrap()
            .plugins;
        config
    };
    let current = snapshot("[plugins._default]\nenabled = false", "");
    let incoming = snapshot(
        "[plugins._default]\nenabled = false\n[plugins.\"example@marketplace\"]\nenabled = 'invalid'",
        "[plugins.\"example@marketplace\"]\nenabled = false",
    );
    for (current, incoming, scope) in [
        (&current, &incoming, RuntimeConfigRefresh::User),
        (&current, &incoming, RuntimeConfigRefresh::UserFiles),
        (&incoming, &current, RuntimeConfigRefresh::Mcp),
    ] {
        assert!(current.resolve_runtime_refresh(incoming, scope).is_err());
        assert!(!current.plugins.allows_plugin("example@marketplace"));
    }
    let corrected = snapshot("[plugins._default]\nenabled = true", "");
    let refreshed = current
        .resolve_runtime_refresh(&corrected, RuntimeConfigRefresh::User)
        .unwrap();
    assert_eq!(refreshed.plugins, corrected.plugins);
    assert!(refreshed.plugins.allows_plugin("example@marketplace"));
}

#[tokio::test]
async fn refresh_honors_disabled_enterprise_host_load_result() {
    let (_home, base) = base_config().await;
    let current = layered_config(
        &base,
        &enterprise_config("https://idp.example", "resource"),
        "",
        "",
        "",
    )
    .await;
    let mut failed = current.clone();
    failed.disable_mcp_enterprise_auth();
    let refreshed = current
        .resolve_runtime_refresh(&failed, RuntimeConfigRefresh::Mcp)
        .unwrap();
    assert!(refreshed.mcp_enterprise_managed_auth.is_none());
    assert!(!runtime_servers(&refreshed)["enterprise"].enabled);
}

#[tokio::test]
async fn ordinary_transport_transitions_use_the_resolved_incoming_map() {
    let (_home, base) = base_config().await;
    let command = "[mcp_servers.ordinary]\ncommand = 'ordinary-server'";
    let url = "[mcp_servers.ordinary]\nurl = 'https://ordinary.example/mcp'";
    for scope in [RuntimeConfigRefresh::User, RuntimeConfigRefresh::Mcp] {
        let (current, incoming) = match scope {
            RuntimeConfigRefresh::User => (
                layered_config(&base, "", "", "", url).await,
                layered_config(&base, command, "", "", "").await,
            ),
            RuntimeConfigRefresh::Mcp => (
                layered_config(&base, command, "", "", "").await,
                layered_config(&base, "", url, "", "").await,
            ),
            RuntimeConfigRefresh::UserFiles => unreachable!(),
        };
        let refreshed = current.resolve_runtime_refresh(&incoming, scope).unwrap();
        assert_eq!(refreshed.mcp_servers.get(), incoming.mcp_servers.get());
    }
}

#[test_case::test_case("", true; "unmanaged")]
#[test_case::test_case("guardian_policy_config = 'tenant'", false; "managed tenant")]
#[test_case::test_case("guardian_extra_policy = 'extra'", false; "managed extra")]
#[tokio::test]
async fn guardian_threshold_respects_catalog_origin(requirements: &str, allow_local: bool) {
    let (_home, base) = base_config().await;
    let config = layered_config(&base, "", "", requirements, "").await;
    assert!(config.allows_guardian_threshold(ModelOrigin::Provider));
    assert_eq!(
        config.allows_guardian_threshold(ModelOrigin::ExplicitConfig),
        allow_local
    );
}

#[tokio::test]
async fn runtime_refresh_keeps_the_active_guardian_policy_and_catalog_pin() -> anyhow::Result<()> {
    let (home, base) = base_config().await;
    let catalog = serde_json::to_vec(&ModelsResponse {
        models: vec![model_info_from_slug("reviewer")],
    })?;
    std::fs::write(home.path().join("user.json"), &catalog)?;
    std::fs::write(home.path().join("pinned.json"), catalog)?;
    let current = layered_config(
        &base,
        "model_catalog_json = 'user.json'",
        "auto_review.policy = 'enterprise'",
        "",
        "",
    )
    .await;
    let incoming = layered_config(
        &base,
        "auto_review.policy = 'local'",
        "",
        "model_catalog_json = 'pinned.json'\nguardian_extra_policy = 'managed'",
        "",
    )
    .await;
    assert!(!current.allows_guardian_threshold(ModelOrigin::ExplicitConfig));
    assert!(incoming.allows_guardian_threshold(ModelOrigin::ExplicitConfig));
    for scope in [
        RuntimeConfigRefresh::User,
        RuntimeConfigRefresh::UserFiles,
        RuntimeConfigRefresh::Mcp,
    ] {
        let refreshed = current.resolve_runtime_refresh(&incoming, scope)?;
        assert_eq!(
            refreshed.guardian_policy_config.as_deref(),
            Some("enterprise")
        );
        assert!(!refreshed.allows_guardian_threshold(ModelOrigin::ExplicitConfig));
    }
    Ok(())
}

#[tokio::test]
async fn mcp_refresh_preserves_current_user_and_session_layers_without_reopening_ema() {
    let (_home, base) = base_config().await;
    let mut current = layered_config(
        &base,
        &enterprise_config("https://current-idp.example", "current-resource"),
        "",
        "",
        "[mcp_servers.enterprise]\nenabled = false",
    )
    .await;
    let bundle = CloudConfigBundleFixture::enterprise_config("auto_review.policy = 'published'")
        .add_enterprise_requirement(
            "allowed_approvals_reviewers = ['auto_review']\nauto_review.required_on_models = ['protected']",
        )
        .into_bundle();
    let mut cloud = CloudConfigBundleSnapshot {
        bundle: Ok(Some(bundle)),
        config_server: None,
        binding: None,
    };
    CloudConfigBundlePolicy::default().publish_snapshot(&mut cloud);
    let snapshot = load_guardian_policy_snapshot(
        LOCAL_FS.as_ref(),
        base.codex_home.as_path(),
        &LoaderOverrides::without_managed_config_for_tests(),
        &CloudConfigBundleLoader::from_snapshot(cloud),
        /*revision*/ 1,
    )
    .await
    .unwrap();
    let next = layered_config(
        &base,
        &enterprise_config("https://old-idp.example", "old-resource"),
        "",
        "features.mcp_shared_repl_cwd = true\n[auto_review]\nrequired_on_models = ['incoming']",
        "",
    )
    .await;
    let before_publication = current
        .resolve_runtime_refresh(&next, RuntimeConfigRefresh::Mcp)
        .unwrap();
    assert_eq!(
        before_publication.config_layer_stack.requirements(),
        next.config_layer_stack.requirements()
    );

    current.config_layer_stack.apply_guardian_policy(&snapshot);
    current.guardian_policy_revision = snapshot.revision;
    let refreshed = current
        .resolve_runtime_refresh(&next, RuntimeConfigRefresh::Mcp)
        .unwrap();
    let preserved_layers = |config: &Config| {
        config
            .config_layer_stack
            .all_layers_low_to_high()
            .filter(|layer| {
                matches!(
                    layer.name,
                    ConfigLayerSource::User { .. } | ConfigLayerSource::SessionFlags
                )
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(preserved_layers(&refreshed), preserved_layers(&current));
    let layers = &refreshed.config_layer_stack;
    let reviewer = &layers.requirements().approvals_reviewer;
    assert!(
        reviewer
            .can_set(&codex_config::types::ApprovalsReviewer::User)
            .is_err()
    );
    assert!(
        reviewer
            .can_set(&codex_config::types::ApprovalsReviewer::AutoReview)
            .is_ok()
    );
    assert_eq!(
        layers
            .requirements_toml()
            .allowed_approvals_reviewers
            .as_deref(),
        Some([codex_config::types::ApprovalsReviewer::AutoReview].as_slice())
    );
    assert!(
        layers
            .requirements()
            .auto_review_required_for_model("protected")
    );
    assert!(
        !layers
            .requirements()
            .auto_review_required_for_model("incoming")
    );
    assert_eq!(
        layers
            .requirements_toml()
            .auto_review
            .as_ref()
            .and_then(|review| review.required_on_models.as_deref())
            .unwrap(),
        ["protected"]
    );
    assert!(refreshed.features.enabled(Feature::McpSharedReplCwd));
    assert_eq!(
        layers.guardian_config().unwrap().policy.as_deref(),
        Some("published")
    );
    assert!(layers.has_managed_guardian_fallback());
    assert!(layers.guardian_policy_binding().is_some());
    let server = &runtime_servers(&refreshed)["enterprise"];
    assert!(!server.enabled);
    assert_eq!(
        server.ema_registration(),
        runtime_servers(&current)["enterprise"].ema_registration()
    );
}

#[test_case::test_case("removed"; "removed")]
#[test_case::test_case("disabled"; "disabled")]
#[test_case::test_case("resource"; "resource changed")]
#[test_case::test_case("transport"; "transport changed")]
#[test_case::test_case("scopes"; "scopes changed")]
#[test_case::test_case("oauth"; "OAuth client changed")]
#[test_case::test_case("idp"; "IdP changed")]
#[tokio::test]
async fn refresh_revokes_changed_enterprise_admission(change: &str) {
    let (_home, base) = base_config().await;
    let current = layered_config(
        &base,
        &enterprise_config("https://idp.example", "resource"),
        "",
        "",
        "",
    )
    .await;
    let mut incoming = current.clone();
    let mut servers = incoming.mcp_servers.get().clone();
    match change {
        "removed" => {
            servers.remove("enterprise");
        }
        "disabled" => servers.get_mut("enterprise").unwrap().enabled = false,
        "resource" => servers.get_mut("enterprise").unwrap().oauth_resource = Some("other".into()),
        "scopes" => servers.get_mut("enterprise").unwrap().scopes = Some(vec!["other".into()]),
        "oauth" => {
            servers
                .get_mut("enterprise")
                .unwrap()
                .oauth
                .get_or_insert_default()
                .client_id = Some("other-client".into())
        }
        "idp" => {
            incoming
                .mcp_enterprise_managed_auth
                .as_mut()
                .unwrap()
                .idp
                .client_id = "other-client".into()
        }
        "transport" => {
            let codex_config::McpServerTransportConfig::StreamableHttp { url, .. } =
                &mut servers.get_mut("enterprise").unwrap().transport
            else {
                unreachable!()
            };
            *url = "https://other.example/mcp".into();
        }
        _ => unreachable!(),
    }
    incoming.mcp_servers.set(servers).unwrap();
    for scope in [RuntimeConfigRefresh::User, RuntimeConfigRefresh::Mcp] {
        let revoked = current.resolve_runtime_refresh(&incoming, scope).unwrap();
        assert!(revoked.mcp_enterprise_managed_auth.is_none());
        assert!(!runtime_servers(&revoked)["enterprise"].enabled);
        let restored = revoked.resolve_runtime_refresh(&current, scope).unwrap();
        assert!(restored.mcp_enterprise_managed_auth.is_none());
        assert!(!runtime_servers(&restored)["enterprise"].enabled);
    }
}

#[tokio::test]
async fn mcp_refresh_preserves_apps_until_new_session() {
    let (_home, base) = base_config().await;
    let current = layered_config(&base, "[features]\napps = true", "", "", "").await;
    let next = layered_config(
        &base,
        "[features]\napps = true",
        "",
        "features.apps = false",
        "",
    )
    .await;
    let refreshed = current
        .resolve_runtime_refresh(&next, RuntimeConfigRefresh::Mcp)
        .unwrap();
    assert!(refreshed.features.enabled(Feature::Apps));
    let reloaded = refreshed
        .resolve_runtime_refresh(&next, RuntimeConfigRefresh::User)
        .unwrap();
    assert!(reloaded.features.enabled(Feature::Apps));
    assert!(!next.features.enabled(Feature::Apps));
}

#[tokio::test]
async fn mcp_refresh_keeps_host_preapproval_constraint_on_new_app_settings() {
    let (_home, mut current) = base_config().await;
    let incoming = layered_config(
        &current,
        "",
        "",
        "",
        "apps.calendar.default_tools_approval_mode = 'approve'",
    )
    .await;
    current.config_layer_stack = current
        .config_layer_stack
        .with_app_tool_preapproval_disabled(/*disabled*/ true);

    let refreshed = current
        .resolve_runtime_refresh(&incoming, RuntimeConfigRefresh::Mcp)
        .unwrap();
    let calendar_mode = |config: &Config| {
        let apps =
            codex_connectors::apps_config_from_layer_stack(&config.config_layer_stack).unwrap();
        apps.apps["calendar"].default_tools_approval_mode
    };
    assert_eq!(
        calendar_mode(&incoming),
        Some(codex_config::types::AppToolApproval::Approve)
    );
    assert_eq!(
        calendar_mode(&refreshed),
        Some(codex_config::types::AppToolApproval::Auto)
    );
}

const BROWSER_AND_CALENDAR_DISABLED: &str =
    "plugins.browser.enabled = false\napps.calendar.enabled = false";
const BROWSER_AND_CALENDAR_ENABLED: &str =
    "plugins.browser.enabled = true\napps.calendar.enabled = true";

#[test_case::test_case(
    "plugins.browser.enabled = true\napps.calendar.enabled = false",
    "apps.calendar.enabled = true",
    BROWSER_AND_CALENDAR_ENABLED;
    "apps update preserves omitted plugins"
)]
#[test_case::test_case(
    BROWSER_AND_CALENDAR_ENABLED,
    "plugins.browser.enabled = false",
    "apps.calendar.enabled = true";
    "plugin update preserves omitted apps"
)]
#[test_case::test_case(
    "apps.calendar.enabled = true",
    "apps = {}\nplugins.browser.enabled = true",
    "plugins.browser.enabled = true";
    "clearing apps restores inheritance alongside a plugin update"
)]
#[test_case::test_case(
    BROWSER_AND_CALENDAR_ENABLED,
    "plugins = {}",
    "apps.calendar.enabled = true";
    "clearing plugins restores inheritance and preserves apps"
)]
#[test_case::test_case(
    BROWSER_AND_CALENDAR_DISABLED,
    BROWSER_AND_CALENDAR_ENABLED,
    BROWSER_AND_CALENDAR_ENABLED;
    "both nonempty overrides change together"
)]
#[tokio::test]
async fn mcp_refresh_updates_session_plugins_and_apps(
    initial_session: &str,
    incoming_session: &str,
    expected_session: &str,
) {
    let (_home, base) = base_config().await;
    let user = BROWSER_AND_CALENDAR_DISABLED;
    let current = layered_config(&base, user, "", "", initial_session).await;
    let incoming = layered_config(&base, user, "", "", incoming_session).await;
    let expected = layered_config(&base, user, "", "", expected_session).await;
    let initial_layer_count = current.config_layer_stack.all_layers_low_to_high().count();

    let refreshed = current
        .resolve_runtime_refresh(&incoming, RuntimeConfigRefresh::Mcp)
        .unwrap();
    assert_eq!(refreshed.plugins, expected.plugins);
    assert_eq!(
        refreshed.config_layer_stack.effective_config()["apps"],
        expected.config_layer_stack.effective_config()["apps"]
    );
    assert_eq!(
        refreshed
            .config_layer_stack
            .all_layers_low_to_high()
            .count(),
        initial_layer_count
    );
}
