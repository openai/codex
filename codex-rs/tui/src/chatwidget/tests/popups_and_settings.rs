use super::*;
use crate::app_event::ConnectorsSnapshot;
use crate::bottom_pane::ExperimentalFeatureItem;
use crate::chatwidget::connectors::ConnectorsCacheState;
use crate::hooks_rpc::HooksListTarget;
use codex_app_server_protocol::HookErrorInfo;
use codex_app_server_protocol::HooksListEntry;
use codex_app_server_protocol::MarketplaceLoadErrorInfo;
use codex_app_server_protocol::MarketplaceRemoveResponse;
use codex_app_server_protocol::PluginAvailability;
use codex_app_server_protocol::PluginShareContext;
use codex_app_server_protocol::PluginShareDiscoverability;
use codex_app_server_protocol::PluginSource;
use codex_connectors::AppInfo;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn experimental_mode_plan_is_ignored_on_startup() {
    let codex_home = tempdir().expect("tempdir");
    let cfg = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .cli_overrides(vec![
            (
                "features.collaboration_modes".to_string(),
                TomlValue::Boolean(true),
            ),
            (
                "tui.experimental_mode".to_string(),
                TomlValue::String("plan".to_string()),
            ),
        ])
        .build()
        .await
        .expect("config");
    let resolved_model = get_model_offline_for_tests(cfg.model.as_deref());
    let session_telemetry = test_session_telemetry(&cfg, resolved_model.as_str());
    let init = ChatWidgetInit {
        requires_openai_auth: true,
        local_settings: crate::test_support::client_settings(&cfg),
        config: cfg.clone(),
        frame_requester: FrameRequester::test_dummy(),
        app_event_tx: AppEventSender::new(unbounded_channel::<AppEvent>().0),
        workspace_command_runner: None,
        initial_user_message: None,
        enhanced_keys_supported: false,
        has_chatgpt_account: false,
        has_codex_backend_auth: false,
        model_catalog: test_model_catalog(&cfg),
        feedback: codex_feedback::CodexFeedback::new(),
        is_first_run: true,
        status_account_display: None,
        initial_plan_type: None,
        model: Some(resolved_model.clone()),
        startup_tooltip_override: None,
        status_line_invalid_items_warned: Arc::new(AtomicBool::new(false)),
        terminal_title_invalid_items_warned: Arc::new(AtomicBool::new(false)),
        session_telemetry,
    };

    let chat = ChatWidget::new_with_app_event(init);
    assert_eq!(chat.active_collaboration_mode_kind(), ModeKind::Default);
    assert_eq!(chat.current_model(), resolved_model);
}

#[tokio::test]
async fn plugins_popup_loading_state_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.add_plugins_output();
    let request_id =
        assert_matches!(rx.try_recv(), Ok(AppEvent::CheckPlugins { request_id, .. }) => request_id);

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Loading available plugins..."),
        "expected /plugins to open in a loading state before the marketplace arrives, got:\n{popup}"
    );
    assert_chatwidget_snapshot!("plugins_popup_loading_state", popup);

    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    chat.add_plugins_output();
    assert!(rx.try_recv().is_err());
    chat.on_plugins_checked(request_id, Ok(false));
    assert!(!chat.has_active_view());
    let cell = assert_matches!(rx.try_recv(), Ok(AppEvent::InsertHistoryCell(cell)) => cell);
    assert!(
        lines_to_single_string(&cell.display_lines(/*width*/ 80)).contains("Plugins are disabled.")
    );

    chat.add_plugins_output();
    let request_id =
        assert_matches!(rx.try_recv(), Ok(AppEvent::CheckPlugins { request_id, .. }) => request_id);
    chat.defer_input_until_settings_applied();
    chat.on_plugins_checked(request_id, Err("timed out".into()));
    let cell = assert_matches!(rx.try_recv(), Ok(AppEvent::InsertHistoryCell(cell)) => cell);
    insta::assert_snapshot!(
        "plugins_check_failed",
        lines_to_single_string(&cell.display_lines(/*width*/ 80))
    );
    assert_matches!(rx.try_recv(), Ok(AppEvent::SettingsSelectionClosed));

    chat.add_plugins_output();
    let request_id =
        assert_matches!(rx.try_recv(), Ok(AppEvent::CheckPlugins { request_id, .. }) => request_id);
    chat.invalidate_plugin_inventory();
    chat.on_plugins_checked(request_id, Ok(true));
    assert!(!chat.has_active_view());
    assert_matches!(rx.try_recv(), Ok(AppEvent::SettingsSelectionClosed));
}

#[tokio::test]
async fn marketplace_upgrade_loading_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    chat.open_marketplace_upgrade_loading_popup(Some("debug"));

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let upgrade_lines = popup
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("Upgrading"))
        .collect::<Vec<_>>()
        .join(" | ");
    insta::assert_snapshot!(
        upgrade_lines,
        @"Upgrading debug marketplace... | ›    Upgrading debug marketplace...  This updates when marketplace upgrade completes"
    );
}

#[tokio::test]
async fn marketplace_upgrade_failure_includes_backend_messages_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    let cwd = chat.config.cwd.clone();

    chat.on_marketplace_upgrade_loaded(
        cwd.to_path_buf(),
        Ok(MarketplaceUpgradeResponse {
            selected_marketplaces: vec!["debug".to_string(), "tools".to_string()],
            upgraded_roots: Vec::new(),
            errors: vec![
                MarketplaceUpgradeErrorInfo {
                    marketplace_name: "debug".to_string(),
                    message: "git ls-remote marketplace source failed with status 128: authentication failed".to_string(),
                },
                MarketplaceUpgradeErrorInfo {
                    marketplace_name: "tools".to_string(),
                    message: "failed to validate upgraded marketplace root: marketplace root does not contain a supported manifest".to_string(),
                },
            ],
        }),
    );

    let rendered = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(
        rendered.trim(),
        @"■ Failed to upgrade 2 marketplaces: debug: git ls-remote marketplace source failed with status 128: authentication failed; tools: failed to validate upgraded marketplace root: marketplace root does not contain a supported manifest"
    );
}

#[tokio::test]
async fn hooks_popup_shows_list_diagnostics() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let cwd = chat.config.cwd.clone();
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);

    chat.on_hooks_loaded(
        HooksListTarget::Thread(thread_id),
        Ok(HooksListEntry {
            cwd: cwd.to_path_buf(),
            hooks: Vec::new(),
            warnings: vec!["skipped invalid matcher for PreToolUse".to_string()],
            errors: vec![HookErrorInfo {
                path: test_path_buf("/tmp/hooks.json"),
                message: "failed to parse hooks config".to_string(),
            }],
        }),
    );

    let popup = normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 112));
    assert_chatwidget_snapshot!("hooks_popup_shows_list_diagnostics", popup);
}

#[tokio::test]
async fn plugins_popup_snapshot_shows_all_marketplaces_and_sorts_installed_then_name() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let response = plugins_test_response(vec![
        plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-bravo",
                "bravo",
                Some("Bravo Search"),
                Some("Search docs and tickets."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-alpha",
                "alpha",
                Some("Alpha Sync"),
                Some("Already installed but disabled."),
                /*installed*/ true,
                /*enabled*/ false,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-starter",
                "starter",
                Some("Starter"),
                Some("Included by default."),
                /*installed*/ false,
                /*enabled*/ false,
                PluginInstallPolicy::InstalledByDefault,
            ),
        ]),
        plugins_test_repo_marketplace(vec![plugins_test_summary(
            "plugin-hidden",
            "hidden",
            Some("Hidden Repo Plugin"),
            Some("Should not be shown in /plugins."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        )]),
    ]);
    render_loaded_plugins_popup(&mut chat, response);
    let popup = render_bottom_popup(&chat, /*width*/ 320);
    assert_chatwidget_snapshot!("plugins_popup_curated_marketplace", popup);
    assert!(
        popup.contains("Hidden Repo Plugin"),
        "expected /plugins to include non-curated marketplaces, got:\n{popup}"
    );
    assert!(
        plugins_test_popup_row_position(&popup, "Alpha Sync")
            < plugins_test_popup_row_position(&popup, "Bravo Search")
            && plugins_test_popup_row_position(&popup, "Bravo Search")
                < plugins_test_popup_row_position(&popup, "Hidden Repo Plugin")
            && plugins_test_popup_row_position(&popup, "Hidden Repo Plugin")
                < plugins_test_popup_row_position(&popup, "Starter"),
        "expected /plugins rows to sort installed plugins first, then alphabetically, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_keeps_loaded_marketplace_state_with_load_errors() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let mut response = plugins_test_response(vec![plugins_test_curated_marketplace(Vec::new())]);
    response
        .marketplace_load_errors
        .push(MarketplaceLoadErrorInfo {
            marketplace_path: plugins_test_absolute_path("marketplaces/broken"),
            message: "failed to load marketplace manifest".to_string(),
        });

    let popup = render_loaded_plugins_popup(&mut chat, response);
    assert!(
        popup.contains("No marketplace plugins available")
            && !popup.contains("Marketplace unavailable"),
        "expected /plugins to keep the loaded marketplace state, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_truncates_long_descriptions_in_list_rows() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let response = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        plugins_test_summary(
            "plugin-alpha",
            "alpha",
            Some("Alpha"),
            Some("Short description."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
        plugins_test_summary(
            "plugin-verbose",
            "verbose",
            Some("Verbose Plugin"),
            Some("This description keeps going and going until the row would normally wrap."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
    ])]);

    let cwd = chat.config.cwd.to_path_buf();
    chat.on_plugins_loaded(cwd, Ok(response));
    chat.add_plugins_output();

    let popup = render_bottom_popup(&chat, /*width*/ 70);
    let verbose_row = popup
        .lines()
        .find(|line| line.contains("Verbose Plugin"))
        .expect("expected verbose plugin row in popup");
    insta::assert_snapshot!(
        verbose_row,
        @"  [-] Verbose Plugin  Available · OpenAI Curated · This description k…"
    );
    assert!(
        !popup
            .contains("This description keeps going and going until the row would normally wrap."),
        "expected the long plugin description to truncate instead of wrapping, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_add_marketplace_tab_opens_prompt_and_submits_source() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let cwd = chat.config.cwd.to_path_buf();
    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(Vec::new())]),
    );

    while rx.try_recv().is_ok() {}
    let popup = select_plugins_tab_containing(
        &mut chat,
        /*width*/ 100,
        "Add a marketplace from a Git repo or local root.",
    );
    assert!(
        popup.contains("Add a marketplace from a Git repo or local root."),
        "expected Add marketplace tab, got:\n{popup}"
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    match rx.try_recv() {
        Ok(AppEvent::OpenMarketplaceAddPrompt) => {}
        other => panic!("expected OpenMarketplaceAddPrompt event, got {other:?}"),
    }

    chat.open_marketplace_add_prompt();
    let prompt = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        prompt.contains("owner/repo, git URL, or local marketplace path"),
        "expected marketplace source prompt, got:\n{prompt}"
    );

    chat.handle_paste("owner/repo".to_string());
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    match rx.try_recv() {
        Ok(AppEvent::OpenMarketplaceAddLoading { source }) => {
            assert_eq!(source, "owner/repo");
        }
        other => panic!("expected OpenMarketplaceAddLoading event, got {other:?}"),
    }
    match rx.try_recv() {
        Ok(AppEvent::FetchMarketplaceAdd {
            cwd: event_cwd,
            source,
        }) => {
            assert_eq!(event_cwd, cwd);
            assert_eq!(source, "owner/repo");
        }
        other => panic!("expected FetchMarketplaceAdd event, got {other:?}"),
    }
}

#[tokio::test]
async fn plugins_popup_upgrades_user_configured_git_marketplace_from_marketplace_tab() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let cwd = chat.config.cwd.to_path_buf();
    let temp = tempdir().expect("tempdir");
    let config_toml_path = temp.path().join("config.toml").abs();
    chat.config.config_layer_stack = ConfigLayerStack::default().with_user_config(
        &config_toml_path,
        toml::from_str::<TomlValue>(
            "[marketplaces.repo]\nsource_type = \"git\"\nsource = \"https://github.com/owner/repo.git\"\n",
        )
        .expect("marketplace config"),
    )
    .expect("marketplace user config should be valid");

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![
            plugins_test_curated_marketplace(Vec::new()),
            plugins_test_repo_marketplace(vec![plugins_test_summary(
                "plugin-debug",
                "debug",
                Some("Debug Plugin"),
                Some("Debug marketplace plugin."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            )]),
        ]),
    );

    while rx.try_recv().is_ok() {}
    let popup = select_plugins_tab_containing(&mut chat, /*width*/ 100, "Repo Marketplace.");
    assert!(
        popup.contains("Repo Marketplace.")
            && popup.contains("⌃u upgrade")
            && popup.contains("⌃r remove")
            && popup.contains("Debug Plugin"),
        "expected upgradeable user-configured marketplace tab, got:\n{popup}"
    );

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));

    match rx.try_recv() {
        Ok(AppEvent::OpenMarketplaceUpgradeLoading { marketplace_name }) => {
            assert_eq!(marketplace_name, Some("repo".to_string()));
        }
        other => panic!("expected OpenMarketplaceUpgradeLoading event, got {other:?}"),
    }
    match rx.try_recv() {
        Ok(AppEvent::FetchMarketplaceUpgrade {
            cwd: event_cwd,
            marketplace_name,
        }) => {
            assert_eq!(event_cwd, cwd);
            assert_eq!(marketplace_name, Some("repo".to_string()));
        }
        other => panic!("expected FetchMarketplaceUpgrade event, got {other:?}"),
    }
    let no_more_events = rx.try_recv();
    assert!(
        no_more_events.is_err(),
        "expected no duplicate marketplace upgrade events, got {no_more_events:?}"
    );
}

#[tokio::test]
async fn marketplace_add_success_refreshes_to_new_marketplace_tab() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let cwd = chat.config.cwd.to_path_buf();
    let marketplace_root = plugins_test_absolute_path("marketplaces/debug");
    let marketplace_path =
        plugins_test_absolute_path("marketplaces/debug/.agents/plugins/marketplace.json");
    let temp = tempdir().expect("tempdir");
    let config_toml_path = temp.path().join("config.toml").abs();
    chat.config.config_layer_stack = ConfigLayerStack::default().with_user_config(
        &config_toml_path,
        toml::from_str::<TomlValue>(
            "[marketplaces.debug]\nsource_type = \"git\"\nsource = \"https://github.com/owner/debug.git\"\n",
        )
        .expect("marketplace config"),
    )
    .expect("marketplace user config should be valid");
    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(Vec::new())]),
    );
    chat.open_marketplace_add_loading_popup("owner/repo");
    let loading_popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        !loading_popup.contains("owner/repo"),
        "expected marketplace loading popup to avoid echoing the source, got:\n{loading_popup}"
    );
    chat.on_marketplace_add_loaded(
        cwd.clone(),
        "owner/repo".to_string(),
        Ok(MarketplaceAddResponse {
            marketplace_name: "debug".to_string(),
            installed_root: marketplace_root,
            already_added: false,
        }),
    );
    chat.on_plugins_loaded(
        cwd,
        Ok(plugins_test_response(vec![
            plugins_test_curated_marketplace(Vec::new()),
            PluginMarketplaceEntry {
                name: "debug".to_string(),
                path: Some(marketplace_path),
                interface: Some(MarketplaceInterface {
                    display_name: Some("Debug Marketplace".to_string()),
                }),
                plugins: vec![plugins_test_summary(
                    "plugin-debug",
                    "debug",
                    Some("Debug Plugin"),
                    Some("Debug marketplace plugin."),
                    /*installed*/ false,
                    /*enabled*/ true,
                    PluginInstallPolicy::Available,
                )],
            },
        ])),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert_chatwidget_snapshot!("plugins_popup_newly_installed_marketplace", popup);
    assert!(
        popup.contains("Debug Marketplace installed successfully.")
            && popup.contains("⌃u upgrade")
            && popup.contains("⌃r remove")
            && popup.contains("Debug Plugin"),
        "expected marketplace add refresh to switch to the new marketplace tab, got:\n{popup}"
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    chat.add_plugins_output();
    let reopened_popup = (0..8)
        .find_map(|_| {
            let popup = render_bottom_popup(&chat, /*width*/ 100);
            if popup.contains("Installed 0 of 1 Debug Marketplace plugins.") {
                Some(popup)
            } else {
                chat.handle_key_event(KeyEvent::from(KeyCode::Right));
                None
            }
        })
        .unwrap_or_else(|| {
            let popup = render_bottom_popup(&chat, /*width*/ 100);
            panic!("expected Debug Marketplace tab after reopening, got:\n{popup}");
        });
    assert!(
        reopened_popup.contains("Installed 0 of 1 Debug Marketplace plugins.")
            && !reopened_popup.contains("installed successfully"),
        "expected reopening the marketplace tab later to use the normal header, got:\n{reopened_popup}"
    );
}

#[tokio::test]
async fn plugins_popup_removes_user_configured_marketplace_flow() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    let cwd = chat.config.cwd.to_path_buf();
    let temp = tempdir().expect("tempdir");
    let config_toml_path = temp.path().join("config.toml").abs();
    chat.config.config_layer_stack = ConfigLayerStack::default().with_user_config(
        &config_toml_path,
        toml::from_str::<TomlValue>(
            "[marketplaces.repo]\nsource_type = \"git\"\nsource = \"https://github.com/owner/repo.git\"\n",
        )
        .expect("marketplace config"),
    )
    .expect("marketplace user config should be valid");

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![
            plugins_test_curated_marketplace(Vec::new()),
            plugins_test_repo_marketplace(vec![plugins_test_summary(
                "plugin-debug",
                "debug",
                Some("Debug Plugin"),
                Some("Debug marketplace plugin."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            )]),
        ]),
    );
    while rx.try_recv().is_ok() {}

    let repo_tab =
        select_plugins_tab_containing(&mut chat, /*width*/ 100, "Repo Marketplace.");
    assert!(
        repo_tab.contains("Repo Marketplace.")
            && repo_tab.contains("⌃u upgrade")
            && repo_tab.contains("⌃r remove")
            && repo_tab.contains("Debug Plugin"),
        "expected removable user-configured marketplace tab, got:\n{repo_tab}"
    );

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    let confirmation = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        confirmation.contains("Remove Repo Marketplace marketplace?")
            && confirmation.contains("Remove marketplace")
            && confirmation.contains("Back to plugins"),
        "expected marketplace removal confirmation, got:\n{confirmation}"
    );
    assert_chatwidget_snapshot!(
        "plugins_popup_marketplace_remove_confirmation",
        confirmation
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let marketplace_display_name = match rx.try_recv() {
        Ok(AppEvent::OpenMarketplaceRemoveLoading {
            marketplace_display_name,
        }) => marketplace_display_name,
        other => panic!("expected OpenMarketplaceRemoveLoading event, got {other:?}"),
    };
    assert_eq!(marketplace_display_name, "Repo Marketplace");
    match rx.try_recv() {
        Ok(AppEvent::FetchMarketplaceRemove {
            cwd: event_cwd,
            marketplace_name,
            marketplace_display_name,
        }) => {
            assert_eq!(event_cwd, cwd);
            assert_eq!(marketplace_name, "repo");
            assert_eq!(marketplace_display_name, "Repo Marketplace");
        }
        other => panic!("expected FetchMarketplaceRemove event, got {other:?}"),
    }

    chat.open_marketplace_remove_loading_popup(&marketplace_display_name);
    let loading = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        loading.contains("Removing Repo Marketplace...")
            && loading.contains("Removing marketplace..."),
        "expected marketplace removal loading state, got:\n{loading}"
    );

    chat.on_marketplace_remove_loaded(
        cwd.clone(),
        "repo".to_string(),
        marketplace_display_name,
        Ok(MarketplaceRemoveResponse {
            marketplace_name: "repo".to_string(),
            installed_root: Some(plugins_test_absolute_path("marketplaces/repo")),
        }),
    );
    chat.on_plugins_loaded(
        cwd,
        Ok(plugins_test_response(vec![
            plugins_test_curated_marketplace(Vec::new()),
        ])),
    );

    let refreshed = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        refreshed.contains("Browse plugins from available marketplaces.")
            && !refreshed.contains("Repo Marketplace")
            && !refreshed.contains("Debug Plugin")
            && !refreshed.contains("⌃r remove"),
        "expected refreshed plugin list without removed marketplace, got:\n{refreshed}"
    );
}

#[tokio::test]
async fn plugin_detail_popup_snapshot_labels_personal_marketplace_as_local() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let marketplace_name = "personal-marketplace";
    let personal_marketplace_path = AbsolutePathBuf::try_from(
        dirs::home_dir()
            .expect("home directory")
            .join(".agents/plugins/marketplace.json"),
    )
    .expect("absolute personal marketplace path");
    let summary = plugins_test_summary(
        "plugin-figma",
        "figma",
        Some("Figma"),
        Some("Design handoff."),
        /*installed*/ false,
        /*enabled*/ true,
        PluginInstallPolicy::Available,
    );
    let response = plugins_test_response(vec![PluginMarketplaceEntry {
        name: marketplace_name.to_string(),
        path: Some(personal_marketplace_path.clone()),
        interface: None,
        plugins: vec![summary.clone()],
    }]);
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(cwd.to_path_buf(), Ok(response));
    chat.add_plugins_output();
    let mut plugin = plugins_test_detail(
        summary,
        Some("Turn Figma files into implementation context."),
        &["design-review", "extract-copy"],
        &[
            (codex_app_server_protocol::HookEventName::PreToolUse, 1),
            (codex_app_server_protocol::HookEventName::Stop, 2),
        ],
        &["Figma", "Slack"],
        &["figma-mcp", "docs-mcp"],
    );
    plugin.marketplace_name = marketplace_name.to_string();
    plugin.marketplace_path = Some(personal_marketplace_path);
    chat.on_plugin_detail_loaded(cwd.to_path_buf(), Ok(PluginReadResponse { plugin }));

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert_chatwidget_snapshot!(
        "plugin_detail_popup_installable",
        strip_osc8_for_snapshot(&popup)
    );
}

#[tokio::test]
async fn plugins_popup_stays_disabled_when_feature_is_disabled() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ false);
    chat.add_plugins_output();
    assert!(!chat.has_active_view());
    let rendered = drain_insert_history(&mut rx)
        .iter()
        .map(|lines| lines_to_single_string(lines))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Plugins are disabled."), "{rendered}");
}

#[tokio::test]
async fn plugin_detail_popup_collapses_blank_lines_and_preserves_wrapping() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    let summary = plugins_test_summary(
        "plugin-paragraphs",
        "paragraphs",
        Some("Paragraphs"),
        Some("Description rendering."),
        /*installed*/ true,
        /*enabled*/ true,
        PluginInstallPolicy::InstalledByDefault,
    );
    let cwd = chat.config.cwd.to_path_buf();
    chat.on_plugins_loaded(
        cwd.clone(),
        Ok(plugins_test_response(vec![
            plugins_test_curated_marketplace(vec![summary.clone()]),
        ])),
    );
    chat.add_plugins_output();
    let mut plugin = plugins_test_detail(
        summary,
        Some(
            "Work from your conversation.\n\nFind and summarize Jira issues with full context.\n\nSupporting both read and write actions.",
        ),
        &[],
        &[],
        &[],
        &[],
    );
    let mut expected_heights = None;
    for separator in [
        "\n".to_string(),
        "\n\n".to_string(),
        "\r\n\r\n\r\n".to_string(),
        "\n\r\n\n\r\n".to_string(),
        "\n \t\r\n  \n\r\n".to_string(),
        "\r\n".repeat(/*n*/ 1000),
    ] {
        plugin.description = Some(format!(
            "Work from your conversation.{separator}Find and summarize Jira issues with full context.{separator}Supporting both read and write actions."
        ));
        chat.on_plugin_detail_loaded(
            cwd.clone(),
            Ok(PluginReadResponse {
                plugin: plugin.clone(),
            }),
        );
        let mut heights = Vec::new();
        for width in [100, 40] {
            let popup = render_bottom_popup(&chat, width);
            let description = popup
                .lines()
                .skip_while(|line| !line.contains("Work from your conversation."))
                .take_while(|line| !line.contains("Back to plugins"))
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n");
            let description = description.trim();
            assert!(description.lines().all(|line| !line.is_empty()), "{popup}");
            assert_eq!(
                description.lines().collect::<Vec<_>>().join(" "),
                "Work from your conversation. Find and summarize Jira issues with full context. Supporting both read and write actions.",
                "width {width}:\n{popup}"
            );
            if width == 100 {
                assert_eq!(description.lines().count(), 3, "{popup}");
            } else {
                assert!(description.contains("Find and summarize Jira issues with\nfull context."));
            }
            heights.push(chat.desired_height(width));
            if separator != "\n" {
                assert_chatwidget_snapshot!(
                    format!("plugin_detail_popup_description_line_breaks_{width}"),
                    strip_osc8_for_snapshot(&popup)
                );
            }
        }
        if let Some(expected) = &expected_heights {
            assert_eq!(
                &heights, expected,
                "blank lines must not increase popup height"
            );
        } else {
            expected_heights = Some(heights);
        }
    }

    let single_paragraph = "Work from your conversation. Find and summarize Jira issues with full context. Supporting both read and write actions.";
    plugin.description = Some(single_paragraph.to_string());
    chat.on_plugin_detail_loaded(cwd, Ok(PluginReadResponse { plugin }));
    for width in [40, 100] {
        let popup = render_bottom_popup(&chat, width);
        let mut lines = popup
            .lines()
            .skip_while(|line| !line.contains("Work from your conversation."))
            .take_while(|line| !line.contains("Back to plugins"))
            .map(str::trim)
            .collect::<Vec<_>>();
        while lines.last() == Some(&"") {
            lines.pop();
        }
        assert!(lines.iter().all(|line| !line.is_empty()), "{popup}");
        assert_eq!(lines.join(" "), single_paragraph, "{popup}");
    }
}

#[tokio::test]
async fn plugin_detail_popup_preserves_plain_text_and_dim_style() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    let summary = plugins_test_summary(
        "plugin-text",
        "text",
        Some("Text"),
        /*description*/ None,
        /*installed*/ false,
        /*enabled*/ true,
        PluginInstallPolicy::Available,
    );
    let cwd = chat.config.cwd.to_path_buf();
    chat.on_plugins_loaded(
        cwd.clone(),
        Ok(plugins_test_response(vec![
            plugins_test_curated_marketplace(vec![summary.clone()]),
        ])),
    );
    chat.add_plugins_output();
    for newline in ["\n", "\r\n"] {
        let description = format!(
            "Literal **bold**  *italic* `code`.{newline}café 日本語.{newline}{newline}[link](https://example.com)."
        );
        let plugin = plugins_test_detail(summary.clone(), Some(&description), &[], &[], &[], &[]);
        chat.on_plugin_detail_loaded(cwd.clone(), Ok(PluginReadResponse { plugin }));
        for width in [40, 100] {
            let popup = render_bottom_popup(&chat, width);
            assert!(
                popup.contains("Literal **bold**  *italic* `code`."),
                "{popup}"
            );
            assert!(popup.contains("[link](https://example.com)."), "{popup}");
            let area = Rect::new(
                /*x*/ 0,
                /*y*/ 0,
                width,
                chat.desired_height(width),
            );
            let mut buf = Buffer::empty(area);
            chat.render(area, &mut buf);
            let text_row = (0..area.height)
                .find(|y| {
                    (0..width)
                        .map(|x| buf[(x, *y)].symbol())
                        .collect::<String>()
                        .contains("Literal")
                })
                .expect("plain text row");
            let next_row = (0..width)
                .map(|x| buf[(x, text_row + 1)].symbol())
                .collect::<String>();
            assert_eq!(
                next_row.split_whitespace().collect::<String>(),
                "café日本語."
            );
            let link_row = (0..width)
                .map(|x| buf[(x, text_row + 2)].symbol())
                .collect::<String>();
            assert!(link_row.contains("[link](https://example.com)."), "{popup}");
            for y in [text_row, text_row + 1, text_row + 2] {
                for x in 0..width {
                    let cell = &buf[(x, y)];
                    if !cell.symbol().trim().is_empty() {
                        assert!(cell.modifier.contains(ratatui::style::Modifier::DIM));
                        assert!(!cell.modifier.intersects(
                            ratatui::style::Modifier::BOLD | ratatui::style::Modifier::ITALIC
                        ));
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn plugin_detail_popup_preserves_description_fallbacks() {
    for (detail, long, short, expected) in [
        (
            Some("  Detail text.  "),
            Some("Long fallback."),
            Some("Short fallback."),
            Some("Detail text."),
        ),
        (
            None,
            Some("Long fallback."),
            Some("Short fallback."),
            Some("Long fallback."),
        ),
        (None, None, Some("Short fallback."), Some("Short fallback.")),
        (None, None, None, None),
        (
            Some(" \r\n "),
            Some("Long fallback."),
            Some("Short fallback."),
            None,
        ),
        (None, Some(""), Some("Short fallback."), None),
    ] {
        for installed in [false, true] {
            let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
            chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
            let mut summary = plugins_test_summary(
                "plugin-fallback",
                "fallback",
                Some("Fallback"),
                short,
                installed,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            );
            summary
                .interface
                .as_mut()
                .expect("interface")
                .long_description = long.map(str::to_string);
            let cwd = chat.config.cwd.to_path_buf();
            chat.on_plugins_loaded(
                cwd.clone(),
                Ok(plugins_test_response(vec![
                    plugins_test_curated_marketplace(vec![summary.clone()]),
                ])),
            );
            chat.add_plugins_output();
            let plugin = plugins_test_detail(summary, detail, &[], &[], &[], &[]);
            chat.on_plugin_detail_loaded(cwd, Ok(PluginReadResponse { plugin }));
            for width in [40, 100] {
                let popup = render_bottom_popup(&chat, width);
                for candidate in ["Detail text.", "Long fallback.", "Short fallback."] {
                    assert_eq!(
                        popup.contains(candidate),
                        expected == Some(candidate),
                        "{popup}"
                    );
                }
                assert!(popup.contains("Back to plugins"), "{popup}");
                assert_eq!(popup.contains("Data shared"), !installed, "{popup}");
            }
        }
    }
}

#[tokio::test]
async fn plugin_detail_popup_long_description_keeps_actions_in_short_viewport() {
    for width in [40, 100] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
        let summary = plugins_test_summary(
            "plugin-long",
            "long",
            Some("Long"),
            /*description*/ None,
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        );
        let cwd = chat.config.cwd.to_path_buf();
        chat.on_plugins_loaded(
            cwd.clone(),
            Ok(plugins_test_response(vec![
                plugins_test_curated_marketplace(vec![summary.clone()]),
            ])),
        );
        chat.add_plugins_output();
        let description = "Long description with ordinary wrapping and multiple paragraphs.\n\n"
            .repeat(/*n*/ 30);
        let plugin = plugins_test_detail(summary, Some(&description), &[], &[], &[], &[]);
        chat.on_plugin_detail_loaded(cwd, Ok(PluginReadResponse { plugin }));
        let area = Rect::new(/*x*/ 0, /*y*/ 0, width, /*height*/ 12);
        let mut buf = Buffer::empty(area);
        chat.render(area, &mut buf);
        let popup = (0..area.height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(popup.contains("Back to plugins"), "{popup}");
        while rx.try_recv().is_ok() {}
        chat.handle_key_event(KeyEvent::from(KeyCode::Down));
        chat.render(area, &mut buf);
        let popup = (0..area.height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(popup.contains("Install plugin"), "{popup}");
        chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
        assert_matches!(rx.try_recv(), Ok(AppEvent::OpenPluginInstallLoading { .. }));
        assert_matches!(rx.try_recv(), Ok(AppEvent::FetchPluginInstall { .. }));
    }
}

#[tokio::test]
async fn plugin_detail_popup_snapshot_shows_npm_source() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let mut summary = plugins_test_summary(
        "plugin-figma",
        "figma",
        Some("Figma"),
        Some("Design handoff."),
        /*installed*/ false,
        /*enabled*/ true,
        PluginInstallPolicy::Available,
    );
    summary.source = PluginSource::Npm {
        package: "@acme/figma-plugin".to_string(),
        version: Some("^1.2.0".to_string()),
        registry: Some("https://npm.example.com".to_string()),
    };
    let response = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        summary.clone(),
    ])]);
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(cwd.to_path_buf(), Ok(response));
    chat.add_plugins_output();
    let plugin = plugins_test_detail(
        summary,
        Some("Turn Figma files into implementation context."),
        &["design-review", "extract-copy"],
        &[
            (codex_app_server_protocol::HookEventName::PreToolUse, 1),
            (codex_app_server_protocol::HookEventName::Stop, 2),
        ],
        &["Figma", "Slack"],
        &["figma-mcp", "docs-mcp"],
    );
    chat.on_plugin_detail_loaded(cwd.to_path_buf(), Ok(PluginReadResponse { plugin }));

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert_chatwidget_snapshot!(
        "plugin_detail_popup_npm_source",
        strip_osc8_for_snapshot(&popup)
    );
}

#[tokio::test]
async fn plugin_detail_popup_distinguishes_admin_installed_from_enabled() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    let summary = plugins_test_summary(
        "plugin-figma",
        "figma",
        Some("Figma"),
        Some("Design handoff."),
        /*installed*/ true,
        /*enabled*/ true,
        PluginInstallPolicy::InstalledByDefault,
    );
    let response = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        summary.clone(),
    ])]);
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(cwd.to_path_buf(), Ok(response));
    chat.add_plugins_output();
    let mut plugin = plugins_test_detail(
        summary,
        Some("Turn Figma files into implementation context."),
        &["design-review", "extract-copy"],
        &[
            (codex_app_server_protocol::HookEventName::PreToolUse, 1),
            (codex_app_server_protocol::HookEventName::Stop, 2),
        ],
        &["Figma", "Slack"],
        &["figma-mcp", "docs-mcp"],
    );
    chat.on_plugin_detail_loaded(
        cwd.to_path_buf(),
        Ok(PluginReadResponse {
            plugin: plugin.clone(),
        }),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Installed by admin")
            && !popup.contains("Uninstall plugin")
            && !popup.contains("Data shared with this app is subject to the app's"),
        "expected admin-installed plugin details to block uninstall and hide the disclosure line, got:\n{popup}"
    );
    assert_chatwidget_snapshot!(
        "plugin_detail_popup_installed",
        strip_osc8_for_snapshot(&popup)
    );

    plugin.summary.installed = false;
    plugin.summary.enabled = false;
    chat.on_plugin_detail_loaded(cwd.to_path_buf(), Ok(PluginReadResponse { plugin }));
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Enabled by Admin")
            && popup.contains("Install plugin")
            && !popup.contains("Installed by admin"),
        "expected an unmaterialized default plugin to show its admin assignment and remain installable, got:\n{popup}"
    );
    insta::assert_snapshot!(
        popup
            .lines()
            .find(|line| line.contains("Figma ·"))
            .expect("expected plugin detail header")
            .trim(),
        @"Figma · Enabled by Admin · ChatGPT Marketplace"
    );
}

#[tokio::test]
async fn plugins_popup_remote_row_opens_remote_detail() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let popup = render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![PluginMarketplaceEntry {
            name: "workspace-directory".to_string(),
            path: None,
            interface: Some(MarketplaceInterface {
                display_name: Some("Workspace".to_string()),
            }),
            plugins: vec![plugins_test_remote_summary(
                "plugins~Plugin_calendar",
                "calendar",
                Some("Calendar"),
                Some("Workspace schedules."),
                /*installed*/ false,
            )],
        }]),
    );
    let remote_row = popup
        .lines()
        .find(|line| line.contains("Calendar"))
        .expect("expected remote plugin row");
    assert!(
        remote_row.contains("Available")
            && remote_row.contains("Press Enter to install or view plugin details"),
        "expected remote plugin row to be viewable, got:\n{remote_row}"
    );

    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    match rx.try_recv() {
        Ok(AppEvent::OpenPluginDetailLoading {
            plugin_display_name,
        }) => {
            assert_eq!(plugin_display_name, "Calendar");
        }
        other => panic!("expected OpenPluginDetailLoading event, got {other:?}"),
    }
    match rx.try_recv() {
        Ok(AppEvent::FetchPluginDetail { cwd: _, params }) => {
            assert_eq!(params.marketplace_path, None);
            assert_eq!(
                params.remote_marketplace_name,
                Some("workspace-directory".to_string())
            );
            assert_eq!(params.plugin_name, "plugins~Plugin_calendar");
        }
        other => panic!("expected FetchPluginDetail event, got {other:?}"),
    }
}

#[tokio::test]
async fn plugin_detail_unmaterialized_default_uses_remote_install_path() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let summary = PluginSummary {
        install_policy: PluginInstallPolicy::InstalledByDefault,
        ..plugins_test_remote_summary(
            "plugins~Plugin_linear",
            "linear",
            Some("Linear"),
            Some("Issue tracking."),
            /*installed*/ false,
        )
    };
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(
        cwd.to_path_buf(),
        Ok(plugins_test_response(vec![PluginMarketplaceEntry {
            name: "workspace-shared-with-me-private".to_string(),
            path: None,
            interface: Some(MarketplaceInterface {
                display_name: Some("Shared with me".to_string()),
            }),
            plugins: vec![summary.clone()],
        }])),
    );
    chat.add_plugins_output();
    chat.on_plugin_detail_loaded(
        cwd.to_path_buf(),
        Ok(PluginReadResponse {
            plugin: PluginDetail {
                onboarding_skill: None,
                marketplace_name: "workspace-shared-with-me-private".to_string(),
                marketplace_path: None,
                summary,
                share_url: None,
                description: Some("Install shared Linear plugin.".to_string()),
                skills: Vec::new(),
                hooks: Vec::new(),
                apps: Vec::new(),
                app_templates: Vec::new(),
                mcp_servers: Vec::new(),
                scheduled_tasks: None,
            },
        }),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Install plugin") && popup.contains("Install this plugin now"),
        "expected remote detail to offer install, got:\n{popup}"
    );

    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    match rx.try_recv() {
        Ok(AppEvent::OpenPluginInstallLoading {
            plugin_display_name,
        }) => {
            assert_eq!(plugin_display_name, "Linear");
        }
        other => panic!("expected OpenPluginInstallLoading event, got {other:?}"),
    }
    match rx.try_recv() {
        Ok(AppEvent::FetchPluginInstall {
            cwd: _,
            location: crate::app_event::PluginLocation::Remote { marketplace_name },
            plugin_name,
            plugin_display_name,
        }) => {
            assert_eq!(marketplace_name, "workspace-shared-with-me-private");
            assert_eq!(plugin_name, "plugins~Plugin_linear");
            assert_eq!(plugin_display_name, "Linear");
        }
        other => panic!("expected remote FetchPluginInstall event, got {other:?}"),
    }
}

#[tokio::test]
async fn plugin_detail_remote_uninstall_uses_remote_plugin_id() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let summary = plugins_test_remote_summary(
        "plugins~Plugin_linear",
        "linear",
        Some("Linear"),
        Some("Issue tracking."),
        /*installed*/ true,
    );
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(
        cwd.to_path_buf(),
        Ok(plugins_test_response(vec![
            plugins_test_remote_marketplace(
                "workspace-shared-with-me-private",
                "Shared with me",
                vec![summary.clone()],
            ),
        ])),
    );
    chat.add_plugins_output();
    chat.on_plugin_detail_loaded(
        cwd.to_path_buf(),
        Ok(PluginReadResponse {
            plugin: plugins_test_remote_detail(
                "workspace-shared-with-me-private",
                summary,
                Some("Installed shared Linear plugin."),
            ),
        }),
    );

    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    match rx.try_recv() {
        Ok(AppEvent::OpenPluginUninstallLoading {
            plugin_display_name,
        }) => {
            assert_eq!(plugin_display_name, "Linear");
        }
        other => panic!("expected OpenPluginUninstallLoading event, got {other:?}"),
    }
    match rx.try_recv() {
        Ok(AppEvent::FetchPluginUninstall {
            plugin_id,
            plugin_display_name,
            ..
        }) => {
            assert_eq!(plugin_id, "plugins~Plugin_linear");
            assert_eq!(plugin_display_name, "Linear");
        }
        other => panic!("expected remote FetchPluginUninstall event, got {other:?}"),
    }
}

#[tokio::test]
async fn plugin_detail_remote_without_remote_id_disables_uninstall_action() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let summary = PluginSummary {
        source: PluginSource::Remote,
        ..plugins_test_summary(
            "linear@workspace-shared-with-me-private",
            "linear",
            Some("Linear"),
            Some("Issue tracking."),
            /*installed*/ true,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        )
    };
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(
        cwd.to_path_buf(),
        Ok(plugins_test_response(vec![
            plugins_test_remote_marketplace(
                "workspace-shared-with-me-private",
                "Shared with me",
                vec![summary.clone()],
            ),
        ])),
    );
    chat.add_plugins_output();
    chat.on_plugin_detail_loaded(
        cwd.to_path_buf(),
        Ok(PluginReadResponse {
            plugin: plugins_test_remote_detail(
                "workspace-shared-with-me-private",
                summary,
                Some("Installed shared Linear plugin."),
            ),
        }),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        popup.contains("This remote plugin did not provide an uninstall identity")
            && !popup.contains("Remove this plugin now"),
        "expected missing remote ID to disable uninstall, got:\n{popup}"
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    assert_eq!(
        render_bottom_popup(&chat, /*width*/ 120),
        popup,
        "expected navigation to skip the disabled uninstall row"
    );
}

#[tokio::test]
async fn plugin_detail_popup_shows_local_share_context_as_read_only_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let summary = PluginSummary {
        share_context: Some(PluginShareContext {
            remote_plugin_id: "plugins~Plugin_docs".to_string(),
            remote_version: Some("7".to_string()),
            discoverability: Some(PluginShareDiscoverability::Private),
            share_url: Some("https://chatgpt.com/codex/plugins/share/docs".to_string()),
            creator_account_user_id: None,
            creator_name: Some("Test User".to_string()),
            share_principals: None,
            can_publish_to_workspace: None,
        }),
        ..plugins_test_summary(
            "plugin-docs",
            "docs",
            Some("Docs"),
            Some("Workspace docs."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        )
    };
    let response = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        summary.clone(),
    ])]);
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(cwd.to_path_buf(), Ok(response));
    chat.add_plugins_output();
    let mut detail = plugins_test_detail(summary, Some("Workspace docs."), &[], &[], &[], &[]);
    detail.marketplace_path = Some(plugins_test_personal_marketplace_path());
    chat.on_plugin_detail_loaded(cwd.to_path_buf(), Ok(PluginReadResponse { plugin: detail }));

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert_chatwidget_snapshot!(
        "plugin_detail_popup_local_share_read_only",
        strip_osc8_for_snapshot(&popup)
    );
}

#[tokio::test]
async fn plugin_detail_popup_shows_admin_disabled_status_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let summary = PluginSummary {
        availability: PluginAvailability::DisabledByAdmin,
        ..plugins_test_summary(
            "plugin-admin-blocked",
            "admin-blocked",
            Some("Admin Blocked"),
            Some("Blocked by policy."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        )
    };
    let response = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        summary.clone(),
    ])]);
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(cwd.to_path_buf(), Ok(response));
    chat.add_plugins_output();
    chat.on_plugin_detail_loaded(
        cwd.to_path_buf(),
        Ok(PluginReadResponse {
            plugin: plugins_test_detail(summary, Some("Blocked by policy."), &[], &[], &[], &[]),
        }),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    let status_row = popup
        .lines()
        .find(|line| line.contains("Disabled by admin"))
        .expect("expected admin-disabled status row");
    insta::assert_snapshot!(
        status_row,
        @"  Admin Blocked · Disabled by admin · ChatGPT Marketplace"
    );
    assert!(
        popup.contains("This plugin is disabled by your workspace admin")
            && !popup.contains("Install this plugin now"),
        "expected admin-disabled detail to block install, got:\n{popup}"
    );

    while rx.try_recv().is_ok() {}
    assert!(
        rx.try_recv().is_err(),
        "expected no action after rendering disabled install state"
    );
}

#[tokio::test]
async fn plugins_popup_admin_disabled_installed_plugin_has_no_toggle_hint() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let summary = PluginSummary {
        availability: PluginAvailability::DisabledByAdmin,
        ..plugins_test_summary(
            "plugin-admin-blocked",
            "admin-blocked",
            Some("Admin Blocked"),
            Some("Blocked by policy."),
            /*installed*/ true,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        )
    };
    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![summary])]),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert_chatwidget_snapshot!("plugins_popup_admin_disabled_installed", popup);
    assert!(
        popup.contains("[!] Admin Blocked")
            && popup.contains("Disabled")
            && popup.contains("Press Enter to view plugin details")
            && !popup.contains("Disabled by admin")
            && !popup.contains("Tab to disable"),
        "expected admin-disabled installed row to omit toggle hint, got:\n{popup}"
    );

    while rx.try_recv().is_ok() {}
    let before = render_bottom_popup(&chat, /*width*/ 120);
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    let after = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        rx.try_recv().is_err(),
        "tab should not toggle admin-disabled installed plugins"
    );
    assert_eq!(after, before);
}

#[tokio::test]
async fn plugins_popup_admin_disabled_available_plugin_has_view_only_hint() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let summary = PluginSummary {
        availability: PluginAvailability::DisabledByAdmin,
        ..plugins_test_summary(
            "plugin-admin-blocked",
            "admin-blocked",
            Some("Admin Blocked"),
            Some("Blocked by policy."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        )
    };
    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![summary])]),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let admin_blocked_row = popup
        .lines()
        .find(|line| line.contains("Admin Blocked"))
        .expect("expected admin-disabled plugin row");
    assert!(
        admin_blocked_row.contains("Press Enter to view plugin details")
            && !admin_blocked_row.contains("install or view"),
        "expected admin-disabled available plugin to stay view-only, got:\n{admin_blocked_row}"
    );
}

#[tokio::test]
async fn plugins_popup_remote_section_fallback_states_when_remote_plugin_disabled_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    chat.set_feature_enabled(Feature::RemotePlugin, /*enabled*/ false);

    let select_tab_containing = |chat: &mut ChatWidget, visible_text: &str| -> String {
        for _ in 0..8 {
            let popup = render_bottom_popup(chat, /*width*/ 100);
            if popup.contains(visible_text) {
                return popup;
            }
            chat.handle_key_event(KeyEvent::from(KeyCode::Right));
        }

        let popup = render_bottom_popup(chat, /*width*/ 100);
        panic!("expected plugins tab containing {visible_text:?}, got:\n{popup}");
    };
    let remote_section_state = |popup: &str| -> String {
        let header = popup
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .nth(1)
            .expect("expected remote section header");
        let item = popup
            .lines()
            .find_map(|line| line.trim_start().strip_prefix('›'))
            .expect("expected selected remote section item")
            .trim();
        format!("{header}\n{item}")
    };

    chat.add_plugins_output();
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(
        cwd.to_path_buf(),
        Ok(plugins_test_response(vec![
            plugins_test_curated_marketplace(Vec::new()),
        ])),
    );
    let curated_loading_popup =
        select_tab_containing(&mut chat, "Loading OpenAI Curated plugins...");
    let workspace_loading_popup = select_tab_containing(&mut chat, "Loading Workspace plugins.");
    let shared_loading_popup = select_tab_containing(&mut chat, "Loading Shared with me plugins.");
    let _ = select_tab_containing(&mut chat, "Loading Workspace plugins.");

    chat.on_plugin_remote_sections_loaded(cwd.to_path_buf(), Vec::new(), Vec::new());
    let loaded_popup = render_bottom_popup(&chat, /*width*/ 100);
    assert_chatwidget_snapshot!("plugins_popup_empty_shared_section_hidden", loaded_popup);
    assert!(
        !loaded_popup.contains("Shared with me"),
        "expected empty shared section to stay hidden, got:\n{loaded_popup}"
    );

    chat.on_plugin_remote_sections_loaded(
        cwd.to_path_buf(),
        Vec::new(),
        vec![crate::app_event::PluginRemoteSectionError {
            section_id: "workspace".to_string(),
            label: "Workspace".to_string(),
            message: "Sign in to ChatGPT to load workspace plugins.".to_string(),
        }],
    );
    let workspace_error_popup = select_tab_containing(&mut chat, "Workspace unavailable.");

    let (mut remote_chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    remote_chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    remote_chat.add_plugins_output();
    let remote_cwd = remote_chat.config.cwd.clone();
    remote_chat.on_plugins_loaded(
        remote_cwd.to_path_buf(),
        Ok(plugins_test_response(vec![
            plugins_test_curated_marketplace(Vec::new()),
        ])),
    );
    let remote_curated_empty_popup =
        select_tab_containing(&mut remote_chat, "No OpenAI Curated plugins available");

    insta::assert_snapshot!(
        [
            remote_section_state(&curated_loading_popup),
            remote_section_state(&workspace_loading_popup),
            remote_section_state(&shared_loading_popup),
            remote_section_state(&workspace_error_popup),
            remote_section_state(&remote_curated_empty_popup),
        ]
        .join("\n\n"),
        @r"
    OpenAI Curated marketplace.
    Loading OpenAI Curated plugins...  This updates when OpenAI Curated plugins finish loading

    Loading Workspace plugins.
    Loading Workspace plugins...  This updates when workspace plugins finish loading

    Loading Shared with me plugins.
    Loading Shared with me plugins...  This updates when shared plugins finish loading

    Workspace unavailable.
    Workspace unavailable  Sign in to ChatGPT to load workspace plugins.

    OpenAI Curated marketplace.
    No OpenAI Curated plugins available  No OpenAI Curated plugins available
    "
    );
}

#[tokio::test]
async fn plugins_popup_remote_detail_tracks_physical_and_policy_install_state() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let remote_plugin_id = "plugins~Plugin_docs";
    let remote_marketplace_name = "workspace-shared-with-me-private";
    let mut local_summary = PluginSummary {
        share_context: Some(PluginShareContext {
            remote_plugin_id: remote_plugin_id.to_string(),
            remote_version: None,
            discoverability: None,
            share_url: None,
            creator_account_user_id: None,
            creator_name: None,
            share_principals: None,
            can_publish_to_workspace: None,
        }),
        ..plugins_test_summary(
            "plugin-docs",
            "docs",
            Some("Docs"),
            Some("Local editable docs plugin."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::InstalledByDefault,
        )
    };
    let popup = render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![
            plugins_test_curated_marketplace(vec![local_summary.clone()]),
            PluginMarketplaceEntry {
                name: remote_marketplace_name.to_string(),
                path: None,
                interface: Some(MarketplaceInterface {
                    display_name: Some("Shared with me".to_string()),
                }),
                plugins: vec![plugins_test_remote_summary(
                    remote_plugin_id,
                    "docs",
                    Some("Docs"),
                    Some("Shared docs plugin."),
                    /*installed*/ true,
                )],
            },
        ]),
    );
    let all_plugins_row = popup
        .lines()
        .find(|line| line.contains("Docs"))
        .expect("expected all-plugins row");
    assert!(
        popup.contains("Installed 1 of 1 available plugins.")
            && all_plugins_row.contains("Installed")
            && !all_plugins_row.contains("Available"),
        "expected installed remote duplicate to win over local mapped share, got:\n{popup}"
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Right));
    let installed_popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        installed_popup.contains("Showing 1 installed plugins.")
            && installed_popup.contains("Docs"),
        "expected installed remote duplicate in the Installed tab, got:\n{installed_popup}"
    );

    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    match rx.try_recv() {
        Ok(AppEvent::OpenPluginDetailLoading {
            plugin_display_name,
        }) => {
            assert_eq!(plugin_display_name, "Docs");
        }
        other => panic!("expected OpenPluginDetailLoading event, got {other:?}"),
    }
    match rx.try_recv() {
        Ok(AppEvent::FetchPluginDetail { params, .. }) => {
            assert_eq!(params.marketplace_path, None);
            assert_eq!(
                params.remote_marketplace_name,
                Some(remote_marketplace_name.to_string())
            );
            assert_eq!(params.plugin_name, remote_plugin_id);
        }
        other => panic!("expected FetchPluginDetail event, got {other:?}"),
    }

    local_summary.install_policy = PluginInstallPolicy::Available;
    let mut remote_summary = plugins_test_remote_summary(
        remote_plugin_id,
        "docs",
        Some("Docs"),
        Some("Shared docs plugin."),
        /*installed*/ false,
    );
    remote_summary.install_policy = PluginInstallPolicy::InstalledByDefault;
    let popup = render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![
            plugins_test_curated_marketplace(vec![local_summary]),
            PluginMarketplaceEntry {
                name: remote_marketplace_name.to_string(),
                path: None,
                interface: Some(MarketplaceInterface {
                    display_name: Some("Shared with me".to_string()),
                }),
                plugins: vec![remote_summary],
            },
        ]),
    );
    assert!(
        popup.contains("Installed 0 of 1 available plugins.") && popup.contains("Admin assigned"),
        "expected the unmaterialized admin-assigned remote duplicate to win without counting as installed, got:\n{popup}"
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Right));
    let installed_popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        installed_popup.contains("Showing 0 installed plugins.")
            && installed_popup.contains("No installed plugins")
            && !installed_popup.contains("Docs"),
        "expected the unmaterialized admin-assigned plugin to stay out of the Installed tab, got:\n{installed_popup}"
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Left));

    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert!(matches!(
        rx.try_recv(),
        Ok(AppEvent::OpenPluginDetailLoading { .. })
    ));
    match rx.try_recv() {
        Ok(AppEvent::FetchPluginDetail { params, .. }) => {
            assert_eq!(params.marketplace_path, None);
            assert_eq!(
                params.remote_marketplace_name,
                Some(remote_marketplace_name.to_string())
            );
            assert_eq!(params.plugin_name, remote_plugin_id);
        }
        other => panic!("expected FetchPluginDetail event, got {other:?}"),
    }
}

#[tokio::test]
async fn plugin_detail_error_popup_skips_disabled_row_numbering() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let response = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        plugins_test_summary(
            "plugin-figma",
            "figma",
            Some("Figma"),
            Some("Design handoff."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
    ])]);
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(cwd.to_path_buf(), Ok(response));
    chat.add_plugins_output();
    chat.on_plugin_detail_loaded(
        cwd.to_path_buf(),
        Err("Failed to load plugin details.".to_string()),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert_chatwidget_snapshot!("plugin_detail_error_popup", popup);
}

#[tokio::test]
async fn plugins_popup_refresh_preserves_selected_row_position() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let initial = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        plugins_test_summary(
            "plugin-notion",
            "notion",
            Some("Notion"),
            Some("Workspace docs."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
        plugins_test_summary(
            "plugin-slack",
            "slack",
            Some("Slack"),
            Some("Team chat."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
    ])]);
    render_loaded_plugins_popup(&mut chat, initial);
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));

    let before = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        before.contains("› [-] Slack"),
        "expected Slack to be selected before refresh, got:\n{before}"
    );

    let refreshed = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        plugins_test_summary(
            "plugin-airtable",
            "airtable",
            Some("Airtable"),
            Some("Structured records."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
        plugins_test_summary(
            "plugin-notion",
            "notion",
            Some("Notion"),
            Some("Workspace docs."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
        plugins_test_summary(
            "plugin-slack",
            "slack",
            Some("Slack"),
            Some("Team chat."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
    ])]);
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(cwd.to_path_buf(), Ok(refreshed));

    let after = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        after.contains("› [-] Notion"),
        "expected refresh to preserve the selected row position, got:\n{after}"
    );
    assert!(
        after.contains("Airtable"),
        "expected refreshed popup to include the updated plugin list, got:\n{after}"
    );
    assert!(
        after.contains("Slack"),
        "expected refreshed popup to include the updated plugin list, got:\n{after}"
    );
}

#[tokio::test]
async fn plugins_popup_refreshes_installed_counts_after_install() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let initial = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        plugins_test_summary(
            "plugin-calendar",
            "calendar",
            Some("Calendar"),
            Some("Schedule management."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
        plugins_test_summary(
            "plugin-drive",
            "drive",
            Some("Drive"),
            Some("Document access."),
            /*installed*/ true,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
    ])]);
    let before = render_loaded_plugins_popup(&mut chat, initial);
    assert!(
        before.contains("Installed 1 of 2 available plugins."),
        "expected initial installed count before refresh, got:\n{before}"
    );
    assert!(
        before.contains("Available"),
        "expected pre-install popup copy before refresh, got:\n{before}"
    );

    let refreshed = plugins_test_response(vec![plugins_test_curated_marketplace(vec![
        plugins_test_summary(
            "plugin-calendar",
            "calendar",
            Some("Calendar"),
            Some("Schedule management."),
            /*installed*/ true,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
        plugins_test_summary(
            "plugin-drive",
            "drive",
            Some("Drive"),
            Some("Document access."),
            /*installed*/ true,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        ),
    ])]);
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(cwd.to_path_buf(), Ok(refreshed));

    let after = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        after.contains("Installed 2 of 2 available plugins."),
        "expected /plugins to refresh installed counts after install, got:\n{after}"
    );
    assert!(
        after.contains("Installed   Tab to disable; Enter view details"),
        "expected refreshed selected row copy to reflect the installed plugin state, got:\n{after}"
    );
}

#[tokio::test]
async fn plugins_popup_toggle_keys_preserve_search_and_selection() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let cwd = chat.config.cwd.to_path_buf();
    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-calendar",
                "calendar",
                Some("Calendar"),
                Some("Schedule management."),
                /*installed*/ true,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-drive",
                "drive",
                Some("Drive"),
                Some("Document access."),
                /*installed*/ true,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
        ])]),
    );

    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));

    match rx.try_recv() {
        Ok(AppEvent::SetPluginEnabled {
            cwd: event_cwd,
            plugin_id,
            enabled,
        }) => {
            assert_eq!(event_cwd, cwd);
            assert_eq!(plugin_id, "plugin-drive");
            assert!(!enabled);
        }
        other => panic!("expected SetPluginEnabled event, got {other:?}"),
    }

    type_plugins_search_query(&mut chat, "dr");
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));

    match rx.try_recv() {
        Ok(AppEvent::SetPluginEnabled {
            cwd: event_cwd,
            plugin_id,
            enabled,
        }) => {
            assert_eq!(event_cwd, cwd);
            assert_eq!(plugin_id, "plugin-drive");
            assert!(enabled);
        }
        other => panic!("expected SetPluginEnabled event, got {other:?}"),
    }

    // A second row finishes while Drive's re-enable is still pending.
    let pending =
        chat.track_plugin_toggle(cwd.clone(), "plugin-drive".into(), /*enabled*/ true);
    chat.on_plugin_enabled_set(cwd.clone(), "plugin-drive", Ok(Some(false)));
    chat.on_plugin_enabled_set(cwd.clone(), "plugin-calendar", Ok(Some(false)));

    // Remote sections can arrive between the two saves, rebuilding the list from the cache.
    let before_refresh = render_bottom_popup(&chat, /*width*/ 100);
    chat.on_plugin_remote_sections_loaded(cwd.clone(), Vec::new(), Vec::new());

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert_eq!(popup, before_refresh);
    assert_chatwidget_snapshot!("plugins_popup_toggle_refresh_preserves_search", popup);
    assert!(
        popup.lines().any(|line| line.trim() == "dr")
            && popup.contains("› [*] Drive")
            && popup.contains("Tab to disable"),
        "expected the filtered plugin and search query to survive refresh, got:\n{popup}"
    );

    // The disable was acknowledged, but the queued re-enable failed.
    drop(pending);
    chat.on_plugin_enabled_set(cwd.clone(), "plugin-drive", Err("write failed".into()));
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(popup.contains("Tab to enable"), "{popup}");

    chat.open_plugin_detail_loading_popup("Drive");
    let loading = render_bottom_popup(&chat, /*width*/ 100);
    chat.on_plugin_enabled_set(cwd, "plugin-calendar", Ok(Some(true)));
    assert_eq!(render_bottom_popup(&chat, /*width*/ 100), loading);
}

#[tokio::test]
async fn plugins_popup_hides_tab_toggle_hint_when_tab_is_configured() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    let mut keymap = crate::keymap::RuntimeKeymap::defaults();
    keymap.list.move_down = vec![crate::key_hint::plain(KeyCode::Tab)];
    chat.bottom_pane.set_keymap_bindings(&keymap);

    let popup = render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-drive",
                "drive",
                Some("Drive"),
                Some("Document access."),
                /*installed*/ true,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
        ])]),
    );

    assert_chatwidget_snapshot!("plugins_popup_custom_tab_binding_hides_toggle_hint", popup);
    assert!(
        popup.contains("Installed   Press Enter to view plugin details")
            && !popup.contains("Tab to disable")
            && !popup.contains("tab toggle"),
        "expected configured Tab binding to hide unavailable toggle hints, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_space_on_uninstalled_row_does_not_start_search() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-calendar",
                "calendar",
                Some("Calendar"),
                Some("Schedule management."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-drive",
                "drive",
                Some("Drive"),
                Some("Document access."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
        ])]),
    );

    while rx.try_recv().is_ok() {}
    let before = render_bottom_popup(&chat, /*width*/ 100);
    chat.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
    let after = render_bottom_popup(&chat, /*width*/ 100);

    assert!(
        rx.try_recv().is_err(),
        "did not expect Space on an uninstalled plugin to emit an event"
    );
    assert_eq!(after, before);
}

#[tokio::test]
async fn plugins_popup_space_with_active_search_does_not_toggle_installed_plugin() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-calendar",
                "calendar",
                Some("Calendar"),
                Some("Schedule management."),
                /*installed*/ true,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-drive",
                "drive",
                Some("Drive"),
                Some("Document access."),
                /*installed*/ true,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
        ])]),
    );

    while rx.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    type_plugins_search_query(&mut chat, "dr");
    chat.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));

    assert!(
        rx.try_recv().is_err(),
        "did not expect Space with an active plugin search to emit a toggle event"
    );
}

#[tokio::test]
async fn plugins_popup_search_filters_visible_rows_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-calendar",
                "calendar",
                Some("Calendar"),
                Some("Schedule management."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-slack",
                "slack",
                Some("Slack"),
                Some("Team chat."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-drive",
                "drive",
                Some("Drive"),
                Some("Document access."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
        ])]),
    );

    type_plugins_search_query(&mut chat, "sla");

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert_chatwidget_snapshot!("plugins_popup_search_filtered", popup);
    assert!(
        !popup.contains("Calendar") && !popup.contains("Drive"),
        "expected search to leave only matching rows visible, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_search_matches_plugin_descriptions() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-calendar",
                "calendar",
                Some("Calendar"),
                Some("Schedule management."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-drive",
                "drive",
                Some("Drive"),
                Some("Document access."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
        ])]),
    );

    type_plugins_search_query(&mut chat, "document");

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Drive") && !popup.contains("Calendar"),
        "expected plugin search to match descriptions, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_installed_tab_filters_rows_and_clears_search() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-calendar",
                "calendar",
                Some("Calendar"),
                Some("Schedule management."),
                /*installed*/ true,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-slack",
                "slack",
                Some("Slack"),
                Some("Team chat."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
        ])]),
    );

    type_plugins_search_query(&mut chat, "sla");
    chat.handle_key_event(KeyEvent::from(KeyCode::Right));

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Installed plugins.") && popup.contains("Showing 1 installed plugins."),
        "expected Installed tab header, got:\n{popup}"
    );
    assert!(
        popup.contains("Calendar") && !popup.contains("Slack"),
        "expected Installed tab to show only installed plugins, got:\n{popup}"
    );
    assert!(
        !popup.contains("sla"),
        "expected tab switch to clear search query, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_openai_curated_tab_omits_marketplace_in_rows() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![
            plugins_test_curated_marketplace(vec![plugins_test_summary(
                "plugin-calendar",
                "calendar",
                Some("Calendar"),
                Some("Schedule management."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            )]),
            plugins_test_repo_marketplace(vec![plugins_test_summary(
                "plugin-repo",
                "repo",
                Some("Repo Plugin"),
                Some("Repo-only plugin."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            )]),
        ]),
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Right));
    chat.handle_key_event(KeyEvent::from(KeyCode::Right));

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("OpenAI Curated marketplace."),
        "expected OpenAI Curated tab header, got:\n{popup}"
    );
    assert!(
        popup.contains("Calendar") && !popup.contains("Repo Plugin"),
        "expected OpenAI Curated tab to show only official marketplace plugins, got:\n{popup}"
    );
    assert!(
        !popup.contains("ChatGPT Marketplace ·"),
        "expected marketplace-specific rows to omit marketplace labels, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_refresh_preserves_duplicate_marketplace_tab_by_path() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let response = plugins_test_response(vec![
        PluginMarketplaceEntry {
            name: "duplicate".to_string(),
            path: Some(plugins_test_absolute_path(
                "marketplaces/home/marketplace.json",
            )),
            interface: Some(MarketplaceInterface {
                display_name: Some("Duplicate Marketplace".to_string()),
            }),
            plugins: vec![plugins_test_summary(
                "plugin-home",
                "home",
                Some("Home Plugin"),
                Some("Home marketplace plugin."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            )],
        },
        PluginMarketplaceEntry {
            name: "duplicate".to_string(),
            path: Some(plugins_test_absolute_path(
                "marketplaces/repo/marketplace.json",
            )),
            interface: Some(MarketplaceInterface {
                display_name: Some("Duplicate Marketplace".to_string()),
            }),
            plugins: vec![plugins_test_summary(
                "plugin-repo",
                "repo",
                Some("Repo Plugin"),
                Some("Repo marketplace plugin."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            )],
        },
    ]);
    let cwd = chat.config.cwd.to_path_buf();
    chat.on_plugins_loaded(cwd.clone(), Ok(response.clone()));
    chat.add_plugins_output();

    for _ in 0..10 {
        let popup = render_bottom_popup(&chat, /*width*/ 100);
        if popup.contains("Duplicate Marketplace (2/2).")
            && popup.contains("Repo Plugin")
            && !popup.contains("Home Plugin")
        {
            break;
        }
        chat.handle_key_event(KeyEvent::from(KeyCode::Right));
    }

    chat.on_plugins_loaded(cwd, Ok(response));

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        popup.contains("Duplicate Marketplace (2/2)."),
        "expected refresh to preserve the second duplicate marketplace tab, got:\n{popup}"
    );
    assert!(
        popup.contains("Repo Plugin") && !popup.contains("Home Plugin"),
        "expected second duplicate marketplace rows after refresh, got:\n{popup}"
    );
}

#[tokio::test]
async fn plugins_popup_search_no_matches_and_backspace_restores_results() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![
            plugins_test_summary(
                "plugin-calendar",
                "calendar",
                Some("Calendar"),
                Some("Schedule management."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
            plugins_test_summary(
                "plugin-slack",
                "slack",
                Some("Slack"),
                Some("Team chat."),
                /*installed*/ false,
                /*enabled*/ true,
                PluginInstallPolicy::Available,
            ),
        ])]),
    );

    type_plugins_search_query(&mut chat, "zzz");

    let no_matches = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        no_matches.contains("zzz"),
        "expected popup to show the typed search query, got:\n{no_matches}"
    );
    assert!(
        no_matches.contains("no matches"),
        "expected popup to render the no-matches UX, got:\n{no_matches}"
    );

    for _ in 0..3 {
        chat.handle_key_event(KeyEvent::from(KeyCode::Backspace));
    }

    let restored = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        restored.contains("Calendar") && restored.contains("Slack"),
        "expected clearing the query to restore the plugin rows, got:\n{restored}"
    );
    assert!(
        !restored.contains("no matches"),
        "did not expect the no-matches state after clearing the query, got:\n{restored}"
    );
}

#[tokio::test]
async fn apps_popup_stays_loading_until_final_snapshot_updates() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);
    let notion_id = "unit_test_apps_popup_refresh_connector_1";
    let linear_id = "unit_test_apps_popup_refresh_connector_2";

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![AppInfo {
                id: notion_id.to_string(),
                name: "Notion".to_string(),
                description: Some("Workspace docs".to_string()),
                logo_url: None,
                logo_url_dark: None,
                icon_assets: None,
                icon_dark_assets: None,
                distribution_channel: None,
                branding: None,
                app_metadata: None,
                labels: None,
                install_url: Some("https://example.test/notion".to_string()),
                is_accessible: true,
                is_enabled: true,
                plugin_display_names: Vec::new(),
            }],
        }),
        /*is_final*/ false,
    );
    chat.add_connectors_output();
    assert!(
        chat.connectors.prefetch_in_flight,
        "expected /apps to trigger a forced connectors refresh"
    );
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::FetchConnectorsList { force_refetch, .. }) if force_refetch
    );
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::FetchInstalledConnectorMentions { force_refresh, .. }) if force_refresh
    );

    let before = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        before.contains("Loading installed and available apps..."),
        "expected /apps to stay in the loading state until the full list arrives, got:\n{before}"
    );
    assert_chatwidget_snapshot!("apps_popup_loading_state", before);

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![
                AppInfo {
                    id: notion_id.to_string(),
                    name: "Notion".to_string(),
                    description: Some("Workspace docs".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/notion".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
                AppInfo {
                    id: linear_id.to_string(),
                    name: "Linear".to_string(),
                    description: Some("Project tracking".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/linear".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
            ],
        }),
        /*is_final*/ true,
    );

    let after = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        after.contains("Installed 2 of 2 available apps."),
        "expected refreshed apps popup snapshot, got:\n{after}"
    );
    assert!(
        after.contains("Linear"),
        "expected refreshed popup to include new connector, got:\n{after}"
    );
}

#[tokio::test]
async fn apps_notification_update_excludes_inaccessible_apps_from_mentions() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);
    chat.bottom_pane
        .set_composer_text("$".to_string(), Vec::new(), Vec::new());

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![
                AppInfo {
                    id: "google_drive".to_string(),
                    name: "Google Drive".to_string(),
                    description: Some("Connected files".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/google-drive".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
                AppInfo {
                    id: "arabica_uae".to_string(),
                    name: "% Arabica UAE".to_string(),
                    description: Some("Directory-only app".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/arabica".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
            ],
        }),
        /*is_final*/ false,
    );

    assert!(chat.connectors_for_mentions().is_none());

    let mut installed = chat
        .connectors
        .partial_snapshot
        .as_ref()
        .expect("directory notification should remain available to /apps")
        .connectors
        .clone();
    installed[1].is_enabled = false;
    chat.on_connector_mentions_loaded(
        chat.connector_scope_generation(),
        Ok(ConnectorsSnapshot {
            connectors: installed,
        }),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Google Drive"),
        "expected callable installed apps to appear in the mention popup, got:\n{popup}"
    );
    assert!(
        !popup.contains("% Arabica UAE"),
        "directory accessibility must not make an app callable, got:\n{popup}"
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    chat.insert_str("$arabica-uae ");
    chat.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_matches!(
        next_submit_op(&mut op_rx),
        Op::UserTurn { items, .. }
            if matches!(items.as_slice(), [
                UserInput::Text { .. },
                UserInput::Mention { name, path },
            ] if name == "Google Drive" && path == "app://google_drive")
    );

    chat.connectors.partial_snapshot = None;
    assert_matches!(&chat.connectors.cache, ConnectorsCacheState::Uninitialized);
    for (app_id, app_name) in [
        ("arabica_uae", "% Arabica UAE"),
        ("google_drive", "Google Drive"),
    ] {
        chat.on_plugin_install_loaded(
            chat.config.cwd.to_path_buf(),
            crate::app_event::PluginLocation::Remote {
                marketplace_name: "marketplace".to_string(),
            },
            "plugin".to_string(),
            "Plugin".to_string(),
            Ok(serde_json::from_value(serde_json::json!({
                "authPolicy": "ON_INSTALL",
                "appsNeedingAuth": [{ "id": app_id, "name": app_name }],
            }))
            .expect("valid plugin installation response")),
        );
        let auth_popup = render_bottom_popup(&chat, /*width*/ 80);
        assert!(auth_popup.contains("Already installed") && auth_popup.contains("Continue"));
        if app_id == "arabica_uae" {
            let snapshot = normalize_snapshot_paths(format!(
                "{popup}\n\n--- plugin authentication ---\n{auth_popup}"
            ));
            assert_chatwidget_snapshot!("apps_mentions_only_callable_installed", snapshot);
        }
    }
}

#[tokio::test]
async fn apps_installed_mentions_revoke_access_and_reject_stale_account_results() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    set_chatgpt_auth(&mut chat);
    chat.set_feature_enabled(Feature::Apps, /*enabled*/ true);
    let generation = chat.connector_scope_generation();
    let connector_id = "account-app";
    let connector =
        serde_json::from_str(r#"{"id":"account-app","name":"Account app","isAccessible":true}"#)
            .expect("valid installed app");
    let snapshot = ConnectorsSnapshot {
        connectors: vec![connector],
    };
    chat.on_connector_mentions_loaded(generation, Ok(snapshot.clone()));
    assert!(chat.connectors.installed_app_ids.contains(connector_id));

    chat.refresh_connector_mentions(/*force_refresh*/ false);
    rx.try_recv().expect("pre-disable mention refresh");
    chat.update_connector_enabled(connector_id, /*enabled*/ false);
    chat.on_connector_mentions_loaded(generation, Ok(snapshot.clone()));
    assert_eq!(chat.connectors_for_mentions(), Some([].as_slice()));
    rx.try_recv().expect("post-disable mention refresh");
    chat.on_connector_mentions_loaded(generation, Ok(snapshot.clone()));
    assert_eq!(
        chat.connectors_for_mentions(),
        Some(snapshot.connectors.as_slice())
    );

    chat.on_connectors_loaded(Ok(snapshot.clone()), /*is_final*/ true);
    for enabled in [false, true] {
        chat.update_connector_enabled(connector_id, enabled);
        assert_eq!(chat.connectors_for_mentions(), Some([].as_slice()));
        assert_matches!(
            rx.try_recv(),
            Ok(AppEvent::FetchInstalledConnectorMentions { force_refresh, .. })
                if force_refresh == enabled
        );
        let mut refreshed = snapshot.clone();
        refreshed.connectors[0].is_enabled = enabled;
        chat.on_connector_mentions_loaded(generation, Ok(refreshed));
    }

    chat.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );

    assert_ne!(chat.connector_scope_generation(), generation);
    assert_matches!(&chat.connectors.cache, ConnectorsCacheState::Uninitialized);
    assert!(chat.connectors_for_mentions().is_none());
    assert!(chat.connectors.mention_refresh_in_flight);

    chat.on_connector_mentions_loaded(generation, Ok(snapshot));
    assert!(chat.connectors_for_mentions().is_none());
    assert!(chat.connectors.mention_refresh_in_flight);
    assert!(chat.connectors.installed_app_ids.is_empty());

    let (mut replacement, _, _) = make_chatwidget_manual(/*model_override*/ None).await;
    replacement.invalidate_connector_scope();
    assert_ne!(
        chat.connector_scope_generation(),
        replacement.connector_scope_generation()
    );
}

#[tokio::test]
async fn apps_refresh_failure_keeps_existing_full_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);
    let notion_id = "unit_test_apps_refresh_failure_connector_1";
    let linear_id = "unit_test_apps_refresh_failure_connector_2";

    let full_connectors = vec![
        AppInfo {
            id: notion_id.to_string(),
            name: "Notion".to_string(),
            description: Some("Workspace docs".to_string()),
            logo_url: None,
            logo_url_dark: None,
            icon_assets: None,
            icon_dark_assets: None,
            distribution_channel: None,
            branding: None,
            app_metadata: None,
            labels: None,
            install_url: Some("https://example.test/notion".to_string()),
            is_accessible: true,
            is_enabled: true,
            plugin_display_names: Vec::new(),
        },
        AppInfo {
            id: linear_id.to_string(),
            name: "Linear".to_string(),
            description: Some("Project tracking".to_string()),
            logo_url: None,
            logo_url_dark: None,
            icon_assets: None,
            icon_dark_assets: None,
            distribution_channel: None,
            branding: None,
            app_metadata: None,
            labels: None,
            install_url: Some("https://example.test/linear".to_string()),
            is_accessible: false,
            is_enabled: true,
            plugin_display_names: Vec::new(),
        },
    ];
    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: full_connectors.clone(),
        }),
        /*is_final*/ true,
    );

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![AppInfo {
                id: notion_id.to_string(),
                name: "Notion".to_string(),
                description: Some("Workspace docs".to_string()),
                logo_url: None,
                logo_url_dark: None,
                icon_assets: None,
                icon_dark_assets: None,
                distribution_channel: None,
                branding: None,
                app_metadata: None,
                labels: None,
                install_url: Some("https://example.test/notion".to_string()),
                is_accessible: true,
                is_enabled: true,
                plugin_display_names: Vec::new(),
            }],
        }),
        /*is_final*/ false,
    );
    chat.on_connectors_loaded(
        Err("failed to load apps".to_string()),
        /*is_final*/ true,
    );

    assert_matches!(
        &chat.connectors.cache,
        ConnectorsCacheState::Ready(snapshot) if snapshot.connectors == full_connectors
    );

    chat.add_connectors_output();
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Installed 1 of 2 available apps."),
        "expected previous full snapshot to be preserved, got:\n{popup}"
    );
}

#[tokio::test]
async fn apps_popup_preserves_selected_app_across_refresh() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![
                AppInfo {
                    id: "notion".to_string(),
                    name: "Notion".to_string(),
                    description: Some("Workspace docs".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/notion".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
                AppInfo {
                    id: "slack".to_string(),
                    name: "Slack".to_string(),
                    description: Some("Team chat".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/slack".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
            ],
        }),
        /*is_final*/ true,
    );
    chat.add_connectors_output();
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));

    let before = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        before.contains("› Slack"),
        "expected Slack to be selected before refresh, got:\n{before}"
    );

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![
                AppInfo {
                    id: "airtable".to_string(),
                    name: "Airtable".to_string(),
                    description: Some("Spreadsheets".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/airtable".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
                AppInfo {
                    id: "notion".to_string(),
                    name: "Notion".to_string(),
                    description: Some("Workspace docs".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/notion".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
                AppInfo {
                    id: "slack".to_string(),
                    name: "Slack".to_string(),
                    description: Some("Team chat".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/slack".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
            ],
        }),
        /*is_final*/ true,
    );

    let after = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        after.contains("› Slack"),
        "expected Slack to stay selected after refresh, got:\n{after}"
    );
    assert!(
        !after.contains("› Notion"),
        "did not expect selection to reset to Notion after refresh, got:\n{after}"
    );
}

#[tokio::test]
async fn apps_refresh_failure_with_cached_snapshot_triggers_pending_force_refetch() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);
    chat.connectors.prefetch_in_flight = true;
    chat.connectors.force_refetch_pending = true;

    let full_connectors = vec![AppInfo {
        id: "unit_test_apps_refresh_failure_pending_connector".to_string(),
        name: "Notion".to_string(),
        description: Some("Workspace docs".to_string()),
        logo_url: None,
        logo_url_dark: None,
        icon_assets: None,
        icon_dark_assets: None,
        distribution_channel: None,
        branding: None,
        app_metadata: None,
        labels: None,
        install_url: Some("https://example.test/notion".to_string()),
        is_accessible: true,
        is_enabled: true,
        plugin_display_names: Vec::new(),
    }];
    chat.connectors.cache = ConnectorsCacheState::Ready(ConnectorsSnapshot {
        connectors: full_connectors.clone(),
    });

    chat.on_connectors_loaded(
        Err("failed to load apps".to_string()),
        /*is_final*/ true,
    );

    assert!(chat.connectors.prefetch_in_flight);
    assert!(!chat.connectors.force_refetch_pending);
    assert_matches!(
        &chat.connectors.cache,
        ConnectorsCacheState::Ready(snapshot) if snapshot.connectors == full_connectors
    );
}

#[tokio::test]
async fn apps_popup_keeps_existing_full_snapshot_while_partial_refresh_loads() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);

    let full_connectors = vec![
        AppInfo {
            id: "unit_test_connector_1".to_string(),
            name: "Notion".to_string(),
            description: Some("Workspace docs".to_string()),
            logo_url: None,
            logo_url_dark: None,
            icon_assets: None,
            icon_dark_assets: None,
            distribution_channel: None,
            branding: None,
            app_metadata: None,
            labels: None,
            install_url: Some("https://example.test/notion".to_string()),
            is_accessible: true,
            is_enabled: true,
            plugin_display_names: Vec::new(),
        },
        AppInfo {
            id: "unit_test_connector_2".to_string(),
            name: "Linear".to_string(),
            description: Some("Project tracking".to_string()),
            logo_url: None,
            logo_url_dark: None,
            icon_assets: None,
            icon_dark_assets: None,
            distribution_channel: None,
            branding: None,
            app_metadata: None,
            labels: None,
            install_url: Some("https://example.test/linear".to_string()),
            is_accessible: false,
            is_enabled: true,
            plugin_display_names: Vec::new(),
        },
    ];
    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: full_connectors.clone(),
        }),
        /*is_final*/ true,
    );
    chat.add_connectors_output();

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![
                AppInfo {
                    id: "unit_test_connector_1".to_string(),
                    name: "Notion".to_string(),
                    description: Some("Workspace docs".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/notion".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
                AppInfo {
                    id: "connector_openai_hidden".to_string(),
                    name: "Hidden OpenAI".to_string(),
                    description: Some("Should be filtered".to_string()),
                    logo_url: None,
                    logo_url_dark: None,
                    icon_assets: None,
                    icon_dark_assets: None,
                    distribution_channel: None,
                    branding: None,
                    app_metadata: None,
                    labels: None,
                    install_url: Some("https://example.test/hidden-openai".to_string()),
                    is_accessible: true,
                    is_enabled: true,
                    plugin_display_names: Vec::new(),
                },
            ],
        }),
        /*is_final*/ false,
    );

    assert_matches!(
        &chat.connectors.cache,
        ConnectorsCacheState::Ready(snapshot) if snapshot.connectors == full_connectors
    );

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Installed 1 of 2 available apps."),
        "expected popup to keep the last full snapshot while partial refresh loads, got:\n{popup}"
    );
    assert!(
        !popup.contains("Hidden OpenAI"),
        "expected popup to ignore partial refresh rows until the full list arrives, got:\n{popup}"
    );
}

#[tokio::test]
async fn apps_popup_replaces_loading_state_after_initial_refresh_failure() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);

    chat.add_connectors_output();
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("Loading apps..."));
    assert_matches!(rx.try_recv(), Ok(AppEvent::FetchConnectorsList { .. }));
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::FetchInstalledConnectorMentions { .. })
    );

    chat.on_connectors_loaded(
        Err("app/list failed: 403 Forbidden".to_string()),
        /*is_final*/ true,
    );

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(!popup.contains("Loading apps..."), "{popup}");
    assert!(!popup.contains("403 Forbidden"), "{popup}");
    assert!(popup.contains("Failed to load apps."), "{popup}");
    assert_chatwidget_snapshot!("apps_popup_error_state", popup);

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::RefreshConnectors {
            force_refetch: true
        })
    );
    chat.refresh_connectors(/*force_refetch*/ true);
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("Loading apps..."));
}

#[tokio::test]
async fn apps_refresh_failure_without_full_snapshot_falls_back_to_installed_apps() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![AppInfo {
                id: "unit_test_apps_refresh_failure_fallback_connector".to_string(),
                name: "Notion".to_string(),
                description: Some("Workspace docs".to_string()),
                logo_url: None,
                logo_url_dark: None,
                icon_assets: None,
                icon_dark_assets: None,
                distribution_channel: None,
                branding: None,
                app_metadata: None,
                labels: None,
                install_url: Some("https://example.test/notion".to_string()),
                is_accessible: true,
                is_enabled: true,
                plugin_display_names: Vec::new(),
            }],
        }),
        /*is_final*/ false,
    );

    chat.add_connectors_output();
    let loading_popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        loading_popup.contains("Loading installed and available apps..."),
        "expected /apps to keep showing loading before the final result, got:\n{loading_popup}"
    );

    chat.on_connectors_loaded(
        Err("failed to load apps".to_string()),
        /*is_final*/ true,
    );

    assert_matches!(
        &chat.connectors.cache,
        ConnectorsCacheState::Ready(snapshot) if snapshot.connectors.len() == 1
    );

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Installed 1 of 1 available apps."),
        "expected /apps to fall back to the installed apps snapshot, got:\n{popup}"
    );
    assert!(
        popup.contains("Installed · Press Enter to open the app page"),
        "expected the fallback popup to behave like the installed apps view, got:\n{popup}"
    );
}

#[tokio::test]
async fn apps_popup_shows_disabled_status_for_installed_but_disabled_apps() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![AppInfo {
                id: "connector_1".to_string(),
                name: "Notion".to_string(),
                description: Some("Workspace docs".to_string()),
                logo_url: None,
                logo_url_dark: None,
                icon_assets: None,
                icon_dark_assets: None,
                distribution_channel: None,
                branding: None,
                app_metadata: None,
                labels: None,
                install_url: Some("https://example.test/notion".to_string()),
                is_accessible: true,
                is_enabled: false,
                plugin_display_names: Vec::new(),
            }],
        }),
        /*is_final*/ true,
    );

    chat.add_connectors_output();
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Installed · Disabled · Press Enter to open the app page"),
        "expected selected app description to include disabled status, got:\n{popup}"
    );
    assert!(
        popup.contains("enable/disable this app"),
        "expected selected app description to mention enable/disable action, got:\n{popup}"
    );
}

#[tokio::test]
async fn apps_refresh_preserves_toggled_enabled_state() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![AppInfo {
                id: "connector_1".to_string(),
                name: "Notion".to_string(),
                description: Some("Workspace docs".to_string()),
                logo_url: None,
                logo_url_dark: None,
                icon_assets: None,
                icon_dark_assets: None,
                distribution_channel: None,
                branding: None,
                app_metadata: None,
                labels: None,
                install_url: Some("https://example.test/notion".to_string()),
                is_accessible: true,
                is_enabled: true,
                plugin_display_names: Vec::new(),
            }],
        }),
        /*is_final*/ true,
    );
    chat.update_connector_enabled("connector_1", /*enabled*/ false);

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![AppInfo {
                id: "connector_1".to_string(),
                name: "Notion".to_string(),
                description: Some("Workspace docs".to_string()),
                logo_url: None,
                logo_url_dark: None,
                icon_assets: None,
                icon_dark_assets: None,
                distribution_channel: None,
                branding: None,
                app_metadata: None,
                labels: None,
                install_url: Some("https://example.test/notion".to_string()),
                is_accessible: true,
                is_enabled: true,
                plugin_display_names: Vec::new(),
            }],
        }),
        /*is_final*/ true,
    );

    assert_matches!(
        &chat.connectors.cache,
        ConnectorsCacheState::Ready(snapshot)
            if snapshot
                .connectors
                .iter()
                .find(|connector| connector.id == "connector_1")
                .is_some_and(|connector| !connector.is_enabled)
    );

    chat.add_connectors_output();
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Installed · Disabled · Press Enter to open the app page"),
        "expected disabled status to persist after reload, got:\n{popup}"
    );
}

#[tokio::test]
async fn apps_popup_for_not_installed_app_uses_install_only_selected_description() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    set_chatgpt_auth(&mut chat);
    chat.config
        .features
        .enable(Feature::Apps)
        .expect("test config should allow feature update");
    chat.bottom_pane.set_connectors_enabled(/*enabled*/ true);

    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![AppInfo {
                id: "connector_2".to_string(),
                name: "Linear".to_string(),
                description: Some("Project tracking".to_string()),
                logo_url: None,
                logo_url_dark: None,
                icon_assets: None,
                icon_dark_assets: None,
                distribution_channel: None,
                branding: None,
                app_metadata: None,
                labels: None,
                install_url: Some("https://example.test/linear".to_string()),
                is_accessible: false,
                is_enabled: true,
                plugin_display_names: Vec::new(),
            }],
        }),
        /*is_final*/ true,
    );

    chat.add_connectors_output();
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        popup.contains("Can be installed · Press Enter to open the app page to install"),
        "expected selected app description to be install-only for not-installed apps, got:\n{popup}"
    );
    assert!(
        !popup.contains("enable/disable this app"),
        "did not expect enable/disable text for not-installed apps, got:\n{popup}"
    );
}

#[tokio::test]
async fn experimental_features_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let features = vec![
        ExperimentalFeatureItem {
            key: Feature::JsRepl.key().to_string(),
            writable: true,
            name: "JavaScript REPL".to_string(),
            description: "Enable a persistent Node-backed JavaScript REPL for interactive website debugging and other inline JavaScript execution capabilities.".to_string(),
            enabled: false,
        },
        ExperimentalFeatureItem {
            key: Feature::ShellTool.key().to_string(),
            writable: true,
            name: "Shell tool".to_string(),
            description: "Allow the model to run shell commands.".to_string(),
            enabled: true,
        },
        ExperimentalFeatureItem {
            key: "voice_conversations".to_string(),
            writable: true,
            name: "Voice conversations".to_string(),
            description: "Talk with Codex using /voice.".to_string(),
            enabled: false,
        },
    ];
    let view = ExperimentalFeaturesView::new(
        features,
        ThreadId::new(),
        /*catalog_rx*/ None,
        chat.app_event_tx.clone(),
        crate::keymap::RuntimeKeymap::default_list(),
    );
    chat.bottom_pane.show_view(Box::new(view));

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("experimental_features_popup", popup);

    let mut config = codex_config::types::TuiKeymap::default();
    config.list.accept = Some(codex_config::types::KeybindingsSpec::One(
        codex_config::types::KeybindingSpec("ctrl-x enter".to_string()),
    ));
    let keymap = crate::keymap::RuntimeKeymap::from_config(&config)
        .expect("valid experimental-feature chord");
    let view = ExperimentalFeaturesView::new(
        vec![ExperimentalFeatureItem {
            key: Feature::ShellTool.key().to_string(),
            writable: true,
            name: "Shell tool".to_string(),
            description: "Allow the model to run shell commands.".to_string(),
            enabled: true,
        }],
        ThreadId::new(),
        /*catalog_rx*/ None,
        chat.app_event_tx.clone(),
        keymap.list.clone(),
    );
    chat.bottom_pane.show_view(Box::new(view));
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("experimental_features_popup_configured_key_chords", popup);
}

#[tokio::test]
async fn experimental_features_cancel_discards_toggle() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let mut keymap = crate::keymap::RuntimeKeymap::default_list();
    keymap.cancel = vec![crate::key_hint::plain(KeyCode::F(2))];
    let expected_feature = Feature::JsRepl;
    let view = ExperimentalFeaturesView::new(
        vec![ExperimentalFeatureItem {
            key: expected_feature.key().to_string(),
            writable: true,
            name: "JavaScript REPL".to_string(),
            description: "Enable a persistent Node-backed JavaScript REPL for interactive website debugging and other inline JavaScript execution capabilities.".to_string(),
            enabled: false,
        }],
        ThreadId::new(),
        /*catalog_rx*/ None,
        chat.app_event_tx.clone(),
        keymap,
    );
    chat.bottom_pane.show_view(Box::new(view));

    chat.handle_key_event(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));

    assert!(
        rx.try_recv().is_err(),
        "expected no updates until saving the popup"
    );

    chat.handle_key_event(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
    assert!(!chat.has_active_view(), "remapped cancel must close");
    assert!(rx.try_recv().is_err(), "cancel must discard the toggle");
}

#[tokio::test]
async fn experimental_popup_loading_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.open_experimental_popup();
    assert!(!chat.has_active_view());
    let cell = assert_matches!(rx.try_recv(), Ok(AppEvent::InsertHistoryCell(cell)) => cell);
    insta::assert_snapshot!(
        "experimental_features_startup",
        lines_to_single_string(&cell.display_lines(/*width*/ 80))
    );
    assert!(rx.try_recv().is_err());
    chat.thread_id = Some(ThreadId::new());
    chat.open_experimental_popup();
    let AppEvent::FetchExperimentalFeatures { response_tx, .. } = rx.try_recv().unwrap() else {
        panic!("expected experimental discovery request");
    };
    assert_chatwidget_snapshot!(
        "experimental_features_loading",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(response_tx.send(Ok(Vec::new())).is_err());
    assert!(!chat.has_active_view());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn experimental_popup_available_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.open_experimental_popup();
    let AppEvent::FetchExperimentalFeatures { response_tx, .. } = rx.try_recv().unwrap() else {
        panic!("expected experimental discovery request");
    };
    let features = [
        ("network_proxy", "Network proxy", "Apply network proxy restrictions to sandboxed sessions that already have network access."),
        ("prevent_idle_sleep", "Prevent sleep while running", "Keep your computer awake while Codex is running a thread."),
    ]
    .into_iter()
    .map(|(name, display_name, description)| codex_app_server_protocol::ExperimentalFeature {
        name: name.to_string(),
        stage: codex_app_server_protocol::ExperimentalFeatureStage::Beta,
        display_name: Some(display_name.to_string()),
        description: Some(description.to_string()),
        announcement: None,
        enabled: false,
        default_enabled: false,
    })
    .collect();
    response_tx.send(Ok(features)).unwrap();
    chat.pre_draw_tick();
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("experimental_features_available_popup", popup);
}

#[tokio::test]
async fn feature_enable_prompts_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::MemoryTool, /*enabled*/ false);

    chat.open_feature_enable_prompt(Feature::Collab);
    assert_chatwidget_snapshot!(
        "multi_agent_enable_prompt",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::EnableFeatureForNewThreads(Feature::Collab))
    );

    chat.open_memories_popup();
    assert_chatwidget_snapshot!(
        "memories_enable_prompt",
        render_bottom_popup(&chat, /*width*/ 80)
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::EnableFeatureForNewThreads(Feature::MemoryTool))
    );
    assert!(rx.try_recv().is_err());
    assert!(!chat.has_active_view());
}

#[tokio::test]
async fn memories_settings_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::MemoryTool, /*enabled*/ true);
    chat.config.memories.use_memories = true;
    chat.config.memories.generate_memories = false;

    chat.open_memories_popup();

    let popup = strip_osc8_for_snapshot(&render_bottom_popup(&chat, /*width*/ 80));
    assert_chatwidget_snapshot!("memories_settings_popup", popup);
}

#[tokio::test]
async fn memories_reset_confirmation_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::MemoryTool, /*enabled*/ true);
    chat.config.memories.use_memories = true;
    chat.config.memories.generate_memories = false;

    chat.open_memories_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("memories_reset_confirmation", popup);

    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    assert!(render_bottom_popup(&chat, /*width*/ 80).contains("Choose how Codex uses"));
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    assert!(chat.no_modal_or_popup_active());
}

#[tokio::test]
async fn memories_settings_toggle_saves_on_enter() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::MemoryTool, /*enabled*/ true);
    chat.config.memories.use_memories = true;
    chat.config.memories.generate_memories = false;

    chat.open_memories_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Char(' ')));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::UpdateMemorySettings {
            use_memories: true,
            generate_memories: true,
        })
    );
}

#[tokio::test]
async fn memories_reset_confirmation_sends_event_on_confirm() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::MemoryTool, /*enabled*/ true);
    chat.config.memories.use_memories = true;
    chat.config.memories.generate_memories = false;

    chat.open_memories_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert_matches!(rx.try_recv(), Ok(AppEvent::ResetMemories));
}

#[tokio::test]
async fn model_selection_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    chat.open_model_popup();

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("model_selection_popup", popup);
}

fn apply_model_list_response(chat: &mut ChatWidget, presets: Vec<ModelPreset>) {
    let request_id = chat.model_popup_request_id.expect("pending model request");
    assert!(chat.on_models_loaded(request_id, Ok(presets)));
}

#[tokio::test]
async fn model_picker_refresh_rejects_obsolete_and_unusable_replies() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    let initial = chat.model_catalog.try_list_models().unwrap();
    let mut refreshed = initial.clone();
    refreshed[0].description = "Updated model details".to_string();
    chat.open_model_popup();
    let old_request = chat.model_popup_request_id.unwrap();
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    chat.open_model_popup();
    let current_request = chat.model_popup_request_id.unwrap();
    assert!(!chat.on_models_loaded(old_request, Ok(refreshed.clone())));
    assert!(chat.model_popup_request_is_current(current_request));
    // Identical visible account fields still mark an account boundary.
    chat.update_account_state(
        chat.status_account_display.clone(),
        chat.plan_type,
        chat.has_chatgpt_account,
        chat.has_codex_backend_auth,
    );
    assert!(!chat.on_models_loaded(current_request, Ok(refreshed.clone())));
    assert_eq!(chat.model_catalog.try_list_models().unwrap(), initial);

    for result in [
        Err("unavailable".to_string()),
        Ok(Vec::new()),
        Ok(initial.clone()),
    ] {
        chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
        chat.open_model_popup();
        let request_id = chat.model_popup_request_id.unwrap();
        let before = render_bottom_popup(&chat, /*width*/ 80);
        assert!(!chat.on_models_loaded(request_id, result));
        assert!(!chat.model_popup_request_is_current(request_id));
        assert_eq!(chat.model_catalog.try_list_models().unwrap(), initial);
        assert_eq!(render_bottom_popup(&chat, /*width*/ 80), before);
    }
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    chat.open_model_popup();
    apply_model_list_response(&mut chat, refreshed.clone());
    assert_eq!(chat.model_catalog.try_list_models().unwrap(), refreshed);
}

#[tokio::test]
async fn model_picker_refreshes_startup_catalog() {
    for (explicit_all_models, hidden_startup) in [(false, false), (true, false), (false, true)] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
        chat.thread_id = Some(ThreadId::new());
        let mut startup = vec![get_available_model(&chat, "gpt-5.5")];
        let mut refreshed = chat.model_catalog.try_list_models().unwrap();
        let mut auto = startup[0].clone();
        auto.model = "codex-auto-test".to_string();
        auto.id = auto.model.clone();
        auto.description = "Auto model".to_string();
        refreshed.push(auto);
        startup[0].show_in_picker = !hidden_startup;
        set_test_model_catalog(&mut chat, startup.clone());
        chat.open_model_popup();
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .any(|event| matches!(event, AppEvent::FetchModels { .. }))
        );
        if explicit_all_models {
            chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
            chat.open_all_models_popup();
        }

        apply_model_list_response(&mut chat, refreshed.clone());
        if hidden_startup {
            assert!(chat.no_modal_or_popup_active());
            chat.open_model_popup();
        }

        assert_eq!(chat.model_catalog.try_list_models().unwrap(), refreshed);
        insta::allow_duplicates! {
            assert_chatwidget_snapshot!(
                if explicit_all_models {
                    "model_selection_popup"
                } else {
                    "model_picker_refreshes_auto_models"
                },
                render_bottom_popup(&chat, /*width*/ 80)
            );
        }
    }
}

#[tokio::test]
async fn model_picker_queued_all_models_uses_refreshed_catalog() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    let refreshed = chat.model_catalog.try_list_models().unwrap();
    let preset = get_available_model(&chat, "gpt-5.5");
    let mut auto = preset.clone();
    auto.model = "codex-auto-test".to_string();
    auto.id = auto.model.clone();
    set_test_model_catalog(&mut chat, vec![auto, preset]);
    chat.open_model_popup();
    assert_matches!(rx.try_recv(), Ok(AppEvent::FetchModels { .. }));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert_eq!(chat.bottom_pane.active_view_id(), None);
    // Apply the model/list reply before the queued All models intent is handled.
    apply_model_list_response(&mut chat, refreshed);
    assert_matches!(rx.try_recv(), Ok(AppEvent::OpenAllModelsPopup));
    chat.open_all_models_popup();
    assert_chatwidget_snapshot!(
        "model_selection_popup",
        render_bottom_popup(&chat, /*width*/ 80)
    );
}

#[tokio::test]
async fn model_picker_refresh_preserves_highlight() {
    for (remove_selected, reasoning_submenu, expected) in [
        (false, false, "gpt-5.6-terra"),
        (true, false, "gpt-5.5"),
        (false, true, "gpt-5.6-terra"),
        (true, true, "gpt-5.5"),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
        chat.thread_id = Some(ThreadId::new());
        let mut presets = vec![
            get_available_model(&chat, "gpt-5.5"),
            get_available_model(&chat, "gpt-5.6-terra"),
        ];
        for preset in &mut presets {
            preset.display_name = "Shared display name".to_string();
        }
        set_test_model_catalog(&mut chat, presets.clone());
        chat.open_model_popup();
        chat.handle_key_event(KeyEvent::from(KeyCode::Down));
        if reasoning_submenu {
            chat.open_reasoning_popup(presets[1].clone());
        }
        let before = render_bottom_popup(&chat, /*width*/ 80);
        presets.reverse();
        presets[0].display_name = "Renamed model".to_string();
        if remove_selected {
            presets.remove(/*index*/ 0);
        }
        apply_model_list_response(&mut chat, presets);
        if reasoning_submenu {
            assert_eq!(render_bottom_popup(&chat, /*width*/ 80), before);
            chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
        }
        if !remove_selected {
            insta::allow_duplicates! {
                assert_chatwidget_snapshot!(
                    "model_picker_refresh_preserves_highlight",
                    render_bottom_popup(&chat, /*width*/ 80)
                );
            }
        }
        while rx.try_recv().is_ok() {}
        chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
        let selected = assert_matches!(rx.try_recv(), Ok(AppEvent::OpenReasoningPopup { model }) => model.model);
        assert_eq!(selected, expected);
    }
}

#[tokio::test]
async fn model_picker_refreshes_service_tier_controls() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.4")).await;
    chat.thread_id = Some(ThreadId::new());
    set_fast_mode_test_catalog(&mut chat);
    chat.set_feature_enabled(Feature::FastMode, /*enabled*/ true);
    chat.set_service_tier(Some(ServiceTier::Fast.request_value().to_string()));
    let mut refreshed = chat.model_catalog.try_list_models().unwrap();
    refreshed
        .iter_mut()
        .for_each(|model| model.service_tiers.clear());
    chat.open_model_popup();
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));

    apply_model_list_response(&mut chat, refreshed);

    assert_eq!(chat.current_service_tier(), None);
    chat.bottom_pane
        .set_composer_text("/fast".to_string(), Vec::new(), Vec::new());
    assert_chatwidget_snapshot!(
        "model_picker_refreshes_service_tier_controls",
        normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
    );
}

#[tokio::test]
async fn model_picker_refresh_preserves_dismissal_and_reasoning_submenu() {
    for (dismiss, explicit_all_models, accept_reasoning) in [
        (true, false, false),
        (false, false, false),
        (false, true, false),
        (false, false, true),
        (false, true, true),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
        chat.thread_id = Some(ThreadId::new());
        let preset = get_available_model(&chat, "gpt-5.5");
        let refreshed = chat.model_catalog.try_list_models().unwrap();
        set_test_model_catalog(&mut chat, vec![preset.clone()]);
        chat.open_model_popup();
        assert_matches!(rx.try_recv(), Ok(AppEvent::FetchModels { .. }));
        if explicit_all_models {
            chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
            chat.open_all_models_popup();
        }
        if dismiss {
            chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
        } else {
            chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
            let model =
                assert_matches!(rx.try_recv(), Ok(AppEvent::OpenReasoningPopup { model }) => model);
            chat.open_reasoning_popup(model);
        }
        let before = render_bottom_popup(&chat, /*width*/ 80);

        apply_model_list_response(&mut chat, refreshed.clone());

        assert_eq!(chat.model_catalog.try_list_models().unwrap(), refreshed);
        assert_eq!(render_bottom_popup(&chat, /*width*/ 80), before);
        if !dismiss {
            chat.handle_key_event(KeyEvent::from(if accept_reasoning {
                KeyCode::Enter
            } else {
                KeyCode::Esc
            }));
        }
        if dismiss || accept_reasoning {
            assert!(chat.no_modal_or_popup_active());
        } else {
            insta::allow_duplicates! {
                assert_chatwidget_snapshot!(
                    "model_selection_popup",
                    render_bottom_popup(&chat, /*width*/ 80)
                );
            }
        }
    }
}

#[tokio::test]
async fn model_picker_refresh_dismisses_empty_choices() {
    for (explicit_all_models, reasoning_submenu, routing_refresh) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
        chat.thread_id = Some(ThreadId::new());
        let mut preset = get_available_model(&chat, "gpt-5.5");
        if routing_refresh {
            chat.clear_account_models(Some("openai"));
            assert!(!chat.model_catalog.models().is_empty());
        }
        chat.open_model_popup();
        if explicit_all_models {
            chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
            chat.open_all_models_popup();
        }
        if reasoning_submenu {
            chat.open_reasoning_popup(preset.clone());
        }
        let before = render_bottom_popup(&chat, /*width*/ 80);
        if explicit_all_models {
            preset.model = "codex-auto-test".to_string();
        } else {
            preset.show_in_picker = false;
        }
        while rx.try_recv().is_ok() {}
        if routing_refresh {
            apply_model_list_response(&mut chat, Vec::new());
            assert!(chat.model_catalog.models().is_empty());
        } else {
            apply_model_list_response(&mut chat, vec![preset]);
        }
        if reasoning_submenu {
            assert_eq!(render_bottom_popup(&chat, /*width*/ 80), before);
            chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
        }
        assert_eq!(chat.bottom_pane.active_view_id(), None);
        let cell = assert_matches!(rx.try_recv(), Ok(AppEvent::InsertHistoryCell(cell)) => cell);
        insta::allow_duplicates! {
            insta::assert_snapshot!(
                lines_to_single_string(&cell.display_lines(/*width*/ 80)),
                @"• No additional models are available right now."
            );
        }
    }
}

#[tokio::test]
async fn skills_menu_default_mentions_shortcut_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.open_skills_menu();

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("skills_menu_default_mentions_shortcut", popup);
}

#[tokio::test]
async fn model_picker_hides_show_in_picker_false_models_from_cache() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("test-visible-model")).await;
    chat.thread_id = Some(ThreadId::new());
    let preset = |slug: &str, show_in_picker: bool| ModelPreset {
        id: slug.to_string(),
        model: slug.to_string(),
        display_name: slug.to_string(),
        description: format!("{slug} description"),
        model_specialty: None,
        default_reasoning_effort: ReasoningEffortConfig::Medium,
        supported_reasoning_efforts: vec![ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Medium,
            description: "medium".to_string(),
        }],
        supports_personality: false,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        is_default: false,
        upgrade: None,
        show_in_picker,
        multi_agent_version: None,
        availability_nux: None,
        supported_in_api: true,
        input_modalities: default_input_modalities(),
    };

    chat.open_model_popup_with_presets(vec![
        preset("test-visible-model", true),
        preset("test-hidden-model", false),
    ]);
    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("model_picker_filters_hidden_models", popup);
    assert!(
        popup.contains("test-visible-model"),
        "expected visible model to appear in picker:\n{popup}"
    );
    assert!(
        !popup.contains("test-hidden-model"),
        "expected hidden model to be excluded from picker:\n{popup}"
    );
}

#[tokio::test]
async fn server_overloaded_error_does_not_switch_models() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(Some("gpt-5.2")).await;
    chat.set_model("gpt-5.2");
    while rx.try_recv().is_ok() {}
    while op_rx.try_recv().is_ok() {}

    handle_error(
        &mut chat,
        "server overloaded",
        Some(CodexErrorInfo::ServerOverloaded),
    );

    while let Ok(event) = rx.try_recv() {
        if let AppEvent::UpdateModel(model) = event {
            assert_eq!(
                model, "gpt-5.2",
                "did not expect model switch on server-overloaded error"
            );
        }
    }

    while let Ok(event) = op_rx.try_recv() {
        if let Op::OverrideTurnContext { model, .. } = event {
            assert!(
                model.is_none(),
                "did not expect OverrideTurnContext model update on server-overloaded error"
            );
        }
    }
}

#[tokio::test]
async fn model_reasoning_selection_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;

    set_chatgpt_auth(&mut chat);
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::High));

    let mut preset = get_available_model(&chat, "gpt-5.5");
    preset.supported_reasoning_efforts.insert(
        2,
        ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Max,
            description: "Maximum available reasoning".to_string(),
        },
    );
    preset
        .supported_reasoning_efforts
        .push(ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Ultra,
            description: "Ultra reasoning".to_string(),
        });
    preset
        .supported_reasoning_efforts
        .push(ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Persistent,
            description: "Continue working until put to sleep".to_string(),
        });
    chat.open_reasoning_popup(preset);

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("model_reasoning_selection_popup", popup);
}

#[tokio::test]
async fn model_advanced_reasoning_selection_popup_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::Ultra));

    let mut preset = get_available_model(&chat, "gpt-5.5");
    preset.supported_reasoning_efforts.extend([
        ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Ultra,
            description: "Ultra reasoning".to_string(),
        },
        ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Max,
            description: "Maximum available reasoning".to_string(),
        },
    ]);
    chat.open_advanced_reasoning_popup(preset);

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("model_advanced_reasoning_selection_popup", popup);
}

#[tokio::test]
async fn model_reasoning_selection_popup_applies_custom_effort() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    let custom_effort = ReasoningEffortConfig::Custom("future".to_string());
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::XHigh));

    let mut preset = get_available_model(&chat, "gpt-5.5");
    preset
        .supported_reasoning_efforts
        .push(ReasoningEffortPreset {
            effort: custom_effort.clone(),
            description: "Maximum available reasoning".to_string(),
        });
    chat.open_reasoning_popup(preset);
    while rx.try_recv().is_ok() {}

    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let selected_effort_events = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::ApplyModelSelection { model, effort } => Some((model, effort)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        selected_effort_events,
        vec![("gpt-5.5".to_string(), Some(custom_effort))]
    );
}

async fn select_ultra_with_multi_agent_thread_limit(max_threads: usize) -> (bool, Vec<String>) {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.config
        .multi_agent_v2
        .max_concurrent_threads_per_session = max_threads;
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::High));

    let mut preset = get_available_model(&chat, "gpt-5.5");
    preset.default_reasoning_effort = ReasoningEffortConfig::High;
    preset.supported_reasoning_efforts = vec![
        ReasoningEffortPreset {
            effort: ReasoningEffortConfig::High,
            description: "High reasoning".to_string(),
        },
        ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Ultra,
            description: "Ultra reasoning".to_string(),
        },
    ];
    chat.open_reasoning_popup(preset);
    while rx.try_recv().is_ok() {}

    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let advanced_preset = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|event| match event {
        AppEvent::OpenAdvancedReasoningPopup { model } => Some(model),
        _ => None,
    });
    chat.open_advanced_reasoning_popup(advanced_preset.expect("advanced reasoning popup"));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let mut selected_ultra = false;
    let mut warnings = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            AppEvent::ApplyAdvancedReasoning {
                effort: ReasoningEffortConfig::Ultra,
                ..
            } => {
                selected_ultra = true;
            }
            AppEvent::InsertHistoryCell(cell) => {
                warnings.push(lines_to_single_string(&cell.transcript_lines(/*width*/ 80)));
            }
            _ => {}
        }
    }

    (selected_ultra, warnings)
}

#[tokio::test]
async fn ultra_reasoning_selection_warns_for_high_multi_agent_concurrency() {
    let (selected_ultra, warnings) =
        select_ultra_with_multi_agent_thread_limit(/*max_threads*/ 8).await;

    assert!(selected_ultra);
    assert_eq!(warnings.len(), 1);
    assert_chatwidget_snapshot!(
        "ultra_reasoning_selection_high_multi_agent_concurrency_warning",
        &warnings[0]
    );
}

#[tokio::test]
async fn ultra_reasoning_selection_skips_warning_below_threshold() {
    let below_threshold = select_ultra_with_multi_agent_thread_limit(/*max_threads*/ 7).await;

    assert_eq!(below_threshold, (true, Vec::new()));
}

#[tokio::test]
async fn max_reasoning_selection_persists_model_selection() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::High));

    let mut preset = get_available_model(&chat, "gpt-5.5");
    preset.supported_reasoning_efforts = vec![ReasoningEffortPreset {
        effort: ReasoningEffortConfig::Max,
        description: "Maximum reasoning".to_string(),
    }];
    chat.open_advanced_reasoning_popup(preset);
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(events.iter().any(|event| matches!(
        event,
        AppEvent::ApplyModelSelection {
            model,
            effort: Some(ReasoningEffortConfig::Max),
        } if model == "gpt-5.5"
    )));
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AppEvent::ApplyAdvancedReasoning { .. }))
    );
}

async fn assert_reasoning_shortcuts_update_effort(
    key_events: [KeyEvent; 2],
    expected_effort: ReasoningEffortConfig,
) {
    for key_event in key_events {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
        chat.thread_id = Some(ThreadId::new());
        chat.set_reasoning_effort(Some(ReasoningEffortConfig::Medium));

        chat.handle_key_event(key_event);

        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, AppEvent::UpdateModel(_))),
            "did not expect model update event for {key_event:?}; events: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                AppEvent::UpdateReasoningEffort(Some(effort)) if effort == &expected_effort
            )),
            "expected reasoning update event for {key_event:?}; events: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, AppEvent::PersistModelSelection { .. })),
            "expected no model persistence event for {key_event:?}; events: {events:?}"
        );
    }
}

#[tokio::test]
async fn reasoning_up_shortcuts_raise_reasoning_effort() {
    assert_reasoning_shortcuts_update_effort(
        [
            KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT),
        ],
        ReasoningEffortConfig::High,
    )
    .await;
}

#[tokio::test]
async fn reasoning_down_shortcuts_lower_reasoning_effort() {
    assert_reasoning_shortcuts_update_effort(
        [
            KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
        ],
        ReasoningEffortConfig::Low,
    )
    .await;
}

#[tokio::test]
async fn reasoning_shortcut_clears_armed_quit_shortcut() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::Medium));
    chat.arm_quit_shortcut(key_hint::ctrl(KeyCode::Char('c')));

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT));

    assert!(!chat.bottom_pane.quit_shortcut_hint_visible());
    assert!(chat.quit_shortcut_expires_at.is_none());
    assert!(chat.quit_shortcut_key.is_none());
    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AppEvent::Exit(_))),
        "did not expect reasoning shortcut to quit; events: {events:?}"
    );
}

#[tokio::test]
async fn reasoning_shortcut_is_ignored_with_model_popup_open() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_reasoning_effort(Some(ReasoningEffortConfig::Medium));
    chat.open_model_popup();

    chat.handle_key_event(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT));

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AppEvent::UpdateReasoningEffort(_))),
        "did not expect reasoning update while popup is active; events: {events:?}"
    );
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AppEvent::PersistModelSelection { .. })),
        "did not expect model persistence while popup is active; events: {events:?}"
    );
}

#[tokio::test]
async fn reasoning_up_shortcuts_reach_max_in_default_and_plan_modes() {
    for plan_mode in [false, true] {
        for key in [
            KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT),
        ] {
            let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
            chat.thread_id = Some(ThreadId::new());
            chat.show_welcome_banner = false;
            chat.local_settings.tui.status_line = Some(vec!["model-with-reasoning".to_string()]);
            let mut preset = get_available_model(&chat, "gpt-5.5");
            preset
                .supported_reasoning_efforts
                .push(ReasoningEffortPreset {
                    effort: ReasoningEffortConfig::Max,
                    description: "Maximum reasoning".to_string(),
                });
            if plan_mode {
                chat.set_feature_enabled(Feature::CollaborationModes, /*enabled*/ true);
                let plan_mask = collaboration_modes::plan_mask(chat.model_catalog.as_ref())
                    .expect("expected plan collaboration mode");
                chat.set_collaboration_mask(plan_mask);
            }
            set_test_model_catalog(&mut chat, vec![preset]);
            if plan_mode {
                chat.set_plan_mode_reasoning_effort(Some(ReasoningEffortConfig::XHigh));
            } else {
                chat.set_reasoning_effort(Some(ReasoningEffortConfig::XHigh));
            }

            chat.handle_key_event(key);

            let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
            let update = events
                .into_iter()
                .find(|event| {
                    matches!(
                        (plan_mode, event),
                        (
                            false,
                            AppEvent::UpdateReasoningEffort(Some(ReasoningEffortConfig::Max))
                        ) | (
                            true,
                            AppEvent::UpdatePlanModeReasoningEffort(Some(
                                ReasoningEffortConfig::Max
                            ))
                        )
                    )
                })
                .expect("expected max reasoning update");
            match update {
                AppEvent::UpdateReasoningEffort(effort) => chat.set_reasoning_effort(effort),
                AppEvent::UpdatePlanModeReasoningEffort(effort) => {
                    chat.set_plan_mode_reasoning_effort(effort)
                }
                _ => unreachable!(),
            }

            if key.code == KeyCode::Char('.') {
                let width = 80;
                let height = chat.desired_height(width);
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                        .expect("create terminal");
                terminal
                    .draw(|frame| chat.render(frame.area(), frame.buffer_mut()))
                    .expect("draw footer");
                let snapshot = normalized_backend_snapshot(terminal.backend());
                if plan_mode {
                    assert_chatwidget_snapshot!("reasoning_shortcut_max_plan_footer", snapshot);
                } else {
                    assert_chatwidget_snapshot!("reasoning_shortcut_max_footer", snapshot);
                }
            }
        }
    }
}

#[tokio::test]
async fn reasoning_up_shortcut_does_not_silently_enter_ultra() {
    for (model, model_path) in [
        ("gpt-5.5", "All models → gpt-5.5"),
        ("codex-auto-test", "codex-auto-test"),
    ] {
        let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
        chat.thread_id = Some(ThreadId::new());
        let mut preset = get_available_model(&chat, "gpt-5.5");
        preset.id = model.to_string();
        preset.model = model.to_string();
        preset.display_name = model.to_string();
        preset.supported_reasoning_efforts.extend([
            ReasoningEffortPreset {
                effort: ReasoningEffortConfig::Max,
                description: "Maximum reasoning".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffortConfig::Ultra,
                description: "Ultra reasoning".to_string(),
            },
        ]);
        set_test_model_catalog(&mut chat, vec![preset]);
        chat.set_model(model);

        chat.set_reasoning_effort(Some(ReasoningEffortConfig::Max));
        chat.handle_key_event(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::ALT));

        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(events.iter().all(|event| !matches!(
            event,
            AppEvent::UpdateReasoningEffort(_) | AppEvent::ApplyAdvancedReasoning { .. }
        )));
        let messages = events
            .into_iter()
            .filter_map(|event| match event {
                AppEvent::InsertHistoryCell(cell) => {
                    Some(lines_to_single_string(&cell.display_lines(/*width*/ 140)))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        insta::allow_duplicates! {
            insta::assert_snapshot!(
                messages.join("").replace(model_path, "<model path>"),
                @"• Ultra is available under /model → <model path> → More reasoning…"
            );
        }
    }
}

#[tokio::test]
async fn reasoning_down_shortcut_can_leave_advanced_effort() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    let mut preset = get_available_model(&chat, "gpt-5.5");
    preset.supported_reasoning_efforts.extend([
        ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Ultra,
            description: "Ultra reasoning".to_string(),
        },
        ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Max,
            description: "Maximum reasoning".to_string(),
        },
    ]);
    set_test_model_catalog(&mut chat, vec![preset]);

    for (current, expected) in [
        (ReasoningEffortConfig::Ultra, ReasoningEffortConfig::Max),
        (ReasoningEffortConfig::Max, ReasoningEffortConfig::XHigh),
    ] {
        chat.set_reasoning_effort(Some(current));
        chat.handle_key_event(KeyEvent::new(KeyCode::Char(','), KeyModifiers::ALT));

        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(events.iter().any(|event| matches!(
            event,
            AppEvent::UpdateReasoningEffort(Some(effort)) if effort == &expected
        )));
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, AppEvent::PersistModelSelection { .. }))
        );
    }
}

#[tokio::test]
async fn reasoning_popup_shows_extra_high_with_space() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;

    set_chatgpt_auth(&mut chat);

    let preset = get_available_model(&chat, "gpt-5.5");
    chat.open_reasoning_popup(preset);

    let popup = render_bottom_popup(&chat, /*width*/ 120);
    assert!(
        popup.contains("Extra high"),
        "expected popup to include 'Extra high'; popup: {popup}"
    );
    assert!(
        !popup.contains("Extrahigh"),
        "expected popup not to include 'Extrahigh'; popup: {popup}"
    );
}

#[tokio::test]
async fn single_reasoning_option_skips_selection() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    let single_effort = vec![ReasoningEffortPreset {
        effort: ReasoningEffortConfig::High,
        description: "Greater reasoning depth for complex or ambiguous problems".to_string(),
    }];
    let preset = ModelPreset {
        id: "model-with-single-reasoning".to_string(),
        model: "model-with-single-reasoning".to_string(),
        display_name: "model-with-single-reasoning".to_string(),
        description: "".to_string(),
        model_specialty: None,
        default_reasoning_effort: ReasoningEffortConfig::High,
        supported_reasoning_efforts: single_effort,
        supports_personality: false,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        is_default: false,
        upgrade: None,
        show_in_picker: true,
        multi_agent_version: None,
        availability_nux: None,
        supported_in_api: true,
        input_modalities: default_input_modalities(),
    };
    chat.open_reasoning_popup(preset);

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert!(
        !popup.contains("Select Reasoning Level"),
        "expected reasoning selection popup to be skipped"
    );

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }

    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, AppEvent::ApplyModelSelection { effort: Some(effort), .. } if *effort == ReasoningEffortConfig::High)),
        "expected reasoning effort to be applied automatically; events: {events:?}"
    );
}

#[tokio::test]
async fn advanced_only_reasoning_option_requires_explicit_selection() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut preset = get_available_model(&chat, "gpt-5.5");
    preset.default_reasoning_effort = ReasoningEffortConfig::Ultra;
    preset.supported_reasoning_efforts = vec![ReasoningEffortPreset {
        effort: ReasoningEffortConfig::Ultra,
        description: "Ultra reasoning".to_string(),
    }];
    chat.open_reasoning_popup(preset);

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("advanced_only_reasoning_selection_popup", popup);
    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(events.iter().all(|event| !matches!(
        event,
        AppEvent::UpdateReasoningEffort(_)
            | AppEvent::ApplyAdvancedReasoning { .. }
            | AppEvent::PersistModelSelection { .. }
    )));
}

#[tokio::test]
async fn auto_model_advertising_advanced_effort_opens_reasoning_picker() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let mut preset = get_available_model(&chat, "gpt-5.6-terra");
    preset.id = "codex-auto-test".to_string();
    preset.model = "codex-auto-test".to_string();
    preset.display_name = "codex-auto-test".to_string();
    preset.default_reasoning_effort = ReasoningEffortConfig::Medium;
    preset
        .supported_reasoning_efforts
        .push(ReasoningEffortPreset {
            effort: ReasoningEffortConfig::Ultra,
            description: "Ultra reasoning".to_string(),
        });
    chat.open_model_popup_with_presets(vec![preset]);

    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(events.iter().all(|event| !matches!(
        event,
        AppEvent::UpdateReasoningEffort(_)
            | AppEvent::ApplyAdvancedReasoning { .. }
            | AppEvent::PersistModelSelection { .. }
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AppEvent::OpenReasoningPopup { .. }))
    );
}

#[tokio::test]
async fn feedback_selection_popup_snapshot() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.bottom_pane
        .set_composer_text("/feedback".into(), Vec::new(), Vec::new());
    assert_chatwidget_snapshot!(
        "feedback_command_suggestion",
        normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80))
    );
    chat.handle_key_event(KeyCode::Enter.into());
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AppEvent::OpenFeedback))
    );
    chat.open_feedback(crate::ThreadParamsMode::Embedded, /*share*/ None);

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("feedback_selection_popup", popup);
}

#[tokio::test]
async fn cloud_feedback_requires_rendering_each_disclosure_page_before_sharing() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let id = ThreadId::new();
    chat.thread_id = Some(id);
    chat.open_feedback_consent(
        /*share*/ None,
        crate::app_event::FeedbackCategory::Bug,
        crate::ThreadParamsMode::Cloud,
    );
    let mut pages = Vec::new();
    for _ in 0..3 {
        // Repeated presses between frames must not skip text or authorize sharing.
        for code in [
            KeyCode::Enter,
            KeyCode::Char('1'),
            KeyCode::PageDown,
            KeyCode::PageDown,
        ] {
            chat.handle_key_event(code.into());
        }
        assert!(!chat.no_modal_or_popup_active());
        pages.push(super::helpers::render_bottom_popup_at_size(
            &chat, /*width*/ 44, /*height*/ 4,
        ));
    }
    assert_chatwidget_snapshot!("cloud_feedback_compact_consent", pages.join("\n\n"));
    chat.handle_key_event(KeyCode::Enter.into());
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event, AppEvent::OpenFeedbackNote {
                consent: crate::app_event::FeedbackConsent::CloudHistory(thread), ..
            } if thread == id
        ))
    );
}

#[tokio::test]
async fn feedback_stops_before_collecting_a_note_when_no_destination_is_available() {
    use crate::ThreadParamsMode;

    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = None;
    chat.open_feedback(ThreadParamsMode::Cloud, /*share*/ None);
    chat.config.feedback_enabled = false;
    chat.thread_id = Some(ThreadId::new());
    chat.open_feedback(ThreadParamsMode::Cloud, /*share*/ None);
    chat.open_feedback(ThreadParamsMode::Remote, /*share*/ None);

    assert!(chat.bottom_pane.no_modal_or_popup_active());
    let messages = lines_to_single_string(&drain_insert_history(&mut rx).concat());
    insta::assert_snapshot!(messages.trim(), @"
    • Open a Cloud thread to send feedback.

    • Feedback uploads are disabled, and saving a ZIP requires a local app server.

    • Feedback uploads are disabled, and saving a ZIP requires a local app server.
    ");
}

#[tokio::test]
async fn feedback_upload_consent_popup_snapshot() {
    use crate::app_event::FeedbackConsent;
    use crate::app_event::FeedbackDestination;

    let (mut chat, mut rx, _) = make_chatwidget_manual(/*model_override*/ None).await;
    let target = crate::app_event::FeedbackShareTarget {
        thread_id: ThreadId::new(),
        turn_id: "turn-1".into(),
        share: codex_app_server_protocol::FeedbackModelRequestShare {
            user_id: "user".into(),
            chatgpt_account_id: "workspace".into(),
        },
    };
    chat.open_feedback(crate::ThreadParamsMode::Embedded, Some(target.clone()));
    chat.turn_lifecycle.last_turn_id = Some("turn-2".into());
    chat.handle_key_event(KeyCode::Char('1').into());
    assert_matches!(rx.try_recv(), Ok(AppEvent::OpenFeedbackConsent { share: Some(pin), .. }) if pin == target);
    chat.show_selection_view(crate::bottom_pane::feedback_consent_params(
        Some(target.clone()),
        crate::app_event::FeedbackCategory::Bug,
        chat.current_rollout_path.clone(),
        Some("auto-review-rollout-thread-1.jsonl".to_string()),
        /*include_windows_sandbox_log*/ true,
        /*can_save*/ true,
        &codex_feedback::FeedbackDiagnostics::new(vec![codex_feedback::FeedbackDiagnostic {
            headline: "Proxy environment variables are set and may affect connectivity."
                .to_string(),
            details: vec!["HTTPS_PROXY = hello".to_string()],
        }]),
    ));

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("feedback_upload_consent_popup", popup);
    chat.handle_key_event(KeyCode::Char('2').into());
    assert_matches!(
        rx.try_recv(),
        Ok(AppEvent::OpenFeedbackNote {
            consent: FeedbackConsent::NoteOnly,
            share: None,
            ..
        })
    );
    chat.open_feedback_note(
        crate::app_event::FeedbackCategory::Bug,
        FeedbackConsent::SessionLogs,
        Some(target.clone()),
        crate::bottom_pane::FeedbackAudience::External,
        /*can_save*/ true,
    );
    chat.handle_key_event(KeyCode::Enter.into());
    assert_matches!(rx.try_recv(), Ok(AppEvent::SubmitFeedback {
        consent: FeedbackConsent::SessionLogs,
        destination: FeedbackDestination::OpenAi(Some(pin)), ..
    }) if pin == target);
}

#[tokio::test]
async fn feedback_good_result_consent_popup_includes_connectivity_diagnostics_filename() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;

    chat.show_selection_view(crate::bottom_pane::feedback_consent_params(
        /*share*/ None,
        crate::app_event::FeedbackCategory::GoodResult,
        chat.current_rollout_path.clone(),
        Some("auto-review-rollout-thread-1.jsonl".to_string()),
        /*include_windows_sandbox_log*/ false,
        /*can_save*/ true,
        &codex_feedback::FeedbackDiagnostics::new(vec![codex_feedback::FeedbackDiagnostic {
            headline: "Proxy environment variables are set and may affect connectivity."
                .to_string(),
            details: vec!["HTTPS_PROXY = hello".to_string()],
        }]),
    ));

    let popup = render_bottom_popup(&chat, /*width*/ 80);
    assert_chatwidget_snapshot!("feedback_good_result_consent_popup", popup);
}

#[tokio::test]
async fn reasoning_popup_escape_returns_to_model_popup() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(Some("gpt-5.5")).await;
    chat.thread_id = Some(ThreadId::new());
    chat.open_model_popup();

    let preset = get_available_model(&chat, "gpt-5.5");
    chat.open_reasoning_popup(preset);

    let before_escape = render_bottom_popup(&chat, /*width*/ 80);
    assert!(before_escape.contains("Select Reasoning Level"));

    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    let after_escape = render_bottom_popup(&chat, /*width*/ 80);
    assert!(after_escape.contains("Select Model"));
    assert!(!after_escape.contains("Select Reasoning Level"));
}

#[tokio::test]
async fn account_change_dismisses_the_previous_app_directory_snapshot() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    set_chatgpt_auth(&mut chat);
    chat.on_connectors_loaded(
        Ok(ConnectorsSnapshot {
            connectors: vec![serde_json::from_str(
                r#"{"id":"previous-account","name":"Previous Account App","isAccessible":true}"#,
            )
            .expect("valid app")],
        }),
        /*is_final*/ true,
    );
    chat.add_connectors_output();
    let before = render_bottom_popup(&chat, /*width*/ 80);

    chat.update_account_state(
        /*status_account_display*/ None, /*plan_type*/ None,
        /*has_chatgpt_account*/ true, /*has_codex_backend_auth*/ true,
    );
    let after = normalize_snapshot_paths(render_bottom_popup(&chat, /*width*/ 80));
    assert_chatwidget_snapshot!(
        "connector_scope_invalidation",
        format!("Before account change:\n{before}\n\nAfter account change:\n{after}")
    );
}
