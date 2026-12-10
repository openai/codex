use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn cloud_plugins_picker_resolves_beneath_another_modal() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.open_cloud_plugins_popup();
    chat.bottom_pane.show_selection_view(SelectionViewParams {
        view_id: Some("plugins-test-overlay"),
        title: Some("Covering overlay".to_string()),
        ..Default::default()
    });

    chat.on_cloud_plugin_mentions_loaded(Err(color_eyre::eyre::eyre!("Catalog unavailable.")));
    assert_eq!(
        chat.bottom_pane.active_view_id(),
        Some("plugins-test-overlay")
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let status = popup
        .lines()
        .find_map(|line| line.find("Could not load").map(|start| &line[start..]));
    insta::assert_snapshot!(status.unwrap_or_default(), @"Could not load your ChatGPT plugins. Catalog unavailable.");
}

#[tokio::test]
async fn cloud_plugin_autocomplete_submits_the_selected_hosted_link() {
    let (mut chat, _rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    chat.bottom_pane.set_mentions_v2_enabled(/*enabled*/ true);
    chat.bottom_pane
        .set_plugin_mentions(Some(vec![PluginCapabilitySummary {
            config_name: "plugins~Plugin_calendar".into(),
            display_name: "Calendar".into(),
            plugin_namespace: Some("calendar".into()),
            description: None,
            has_skills: true,
            mcp_server_names: Vec::new(),
            app_connector_ids: Vec::new(),
        }]));
    chat.insert_str("Draft @Cal");
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    for (source, keep_plugins) in [
        (std::io::Error::from(std::io::ErrorKind::TimedOut), true),
        (std::io::Error::other(CloudRecoverySignInChanged), false),
    ] {
        let error = TypedRequestError::Transport {
            method: "plugin/installed".into(),
            source,
        };
        chat.on_plugin_mentions_loaded(Err(error.into()));
        assert_eq!(chat.plugins_for_mentions().is_some(), keep_plugins);
    }
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let Op::UserTurn { items, .. } = next_submit_op(&mut op_rx) else {
        panic!("expected a submitted user turn");
    };
    let [UserInput::Text { text, .. }] = items.as_slice() else {
        panic!("expected text without a structured mention");
    };
    assert_eq!(
        text.trim_end(),
        "Draft [@Calendar](plugin://plugins~Plugin_calendar)"
    );
}

#[tokio::test]
async fn cloud_plugins_picker_preserves_draft_and_autocomplete_submits() {
    let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    let thread_id = ThreadId::new();
    let plugin_id = "plugins~Plugin_calendar";
    chat.insert_str("Draft");

    let drain = chat.submit_queued_slash_prompt(UserMessage::from("/plugins").into());
    assert_eq!(drain, QueueDrain::Stop);
    let plugins = vec![PluginCapabilitySummary {
        config_name: plugin_id.to_string(),
        display_name: "Calendar".to_string(),
        plugin_namespace: Some("app-0123456789abcdef0123456789abcdef".to_string()),
        description: Some("Check availability.".to_string()),
        has_skills: false,
        mcp_server_names: Vec::new(),
        app_connector_ids: Vec::new(),
    }];
    chat.on_cloud_plugin_mentions_loaded(Ok(Some(plugins.clone())));
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let status = popup.lines().find_map(|line| {
        line.find("Loading your ChatGPT plugins")
            .map(|start| &line[start..])
    });
    insta::assert_snapshot!(status.unwrap_or_default(), @"Loading your ChatGPT plugins…");

    chat.thread_id = Some(thread_id);
    chat.on_cloud_plugin_mentions_loaded(Ok(Some(plugins)));
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let rows = popup
        .lines()
        .filter_map(|line| {
            ["Cloud plugins", "Select a plugin", "Calendar"]
                .into_iter()
                .find_map(|label| line.find(label))
                .map(|start| {
                    line[start..]
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(rows, @r"
    Cloud plugins
    Select a plugin to view details.
    Calendar Check availability.
    ");

    for ch in "availability".chars() {
        chat.handle_key_event(KeyEvent::from(KeyCode::Char(ch)));
    }
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    let mut selection = None;
    while let Ok(event) = rx.try_recv() {
        if let AppEvent::OpenCloudPluginDetail {
            thread_id,
            plugin_id,
        } = event
        {
            selection = Some((thread_id, plugin_id));
        }
    }
    assert_eq!(selection, Some((thread_id, plugin_id.to_string())));

    chat.open_cloud_plugin_detail(plugin_id);
    let detail = render_bottom_popup(&chat, /*width*/ 100);
    let detail_labels = detail
        .lines()
        .filter_map(|line| {
            ["Calendar", "Check availability.", "Back to plugins"]
                .into_iter()
                .find(|label| line.contains(label))
        })
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!(detail_labels, @r"
    Calendar
    Check availability.
    Back to plugins
    ");
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    assert_eq!(chat.composer_draft_snapshot().text, "Draft");

    chat.open_cloud_plugin_detail(plugin_id);
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(event, AppEvent::OpenCloudPluginsList { thread_id: origin } if origin == thread_id))
    );
    chat.show_cached_cloud_plugins();
    assert!(render_bottom_popup(&chat, /*width*/ 100).contains("Cloud plugins"));
    assert_eq!(chat.composer_draft_snapshot().text, "Draft");
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));

    chat.bottom_pane.set_mentions_v2_enabled(/*enabled*/ true);
    chat.insert_str(" @Cal");
    chat.handle_key_event(KeyEvent::from(KeyCode::Tab));
    let mut draft = chat.composer_draft_snapshot();
    assert_eq!(draft.text, "Draft @Calendar ");
    chat.show_cached_cloud_plugins();
    chat.on_cloud_plugin_mentions_loaded(Err(TypedRequestError::Transport {
        method: "plugin/installed".into(),
        source: std::io::Error::other(CloudRecoverySignInChanged),
    }
    .into()));
    let popup = render_bottom_popup(&chat, /*width*/ 140);
    let status = popup
        .lines()
        .find_map(|line| line.find("Could not load").map(|start| &line[start..]));
    insta::assert_snapshot!(status.unwrap_or_default(), @"Could not load your ChatGPT plugins. Your ChatGPT sign-in changed. Reopen Cloud to load plugins.");
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));

    let placeholder = "[Image #1]";
    let start = draft.text.len();
    draft.text_elements.push(TextElement::new(
        (start..start + placeholder.len()).into(),
        Some(placeholder.to_string()),
    ));
    chat.submit_user_message(UserMessage {
        text: format!("{}{placeholder} café", draft.text),
        local_images: Vec::new(),
        remote_image_urls: Vec::new(),
        text_elements: draft.text_elements,
        mention_bindings: draft.mention_bindings,
    });
    let Op::UserTurn { items, .. } = next_submit_op(&mut op_rx) else {
        panic!("expected a submitted user turn");
    };
    let link = format!("[@Calendar](plugin://{plugin_id})");
    assert_eq!(
        items,
        [UserInput::Text {
            text: format!("Draft {link} {placeholder} café"),
            text_elements: vec![
                TextElement::new((6..6 + link.len()).into(), Some("@Calendar".into())).into(),
                TextElement::new(
                    (link.len() + 7..link.len() + 7 + placeholder.len()).into(),
                    Some(placeholder.into()),
                )
                .into(),
            ],
        }]
    );
    let display = ChatWidget::user_message_display_from_inputs(&items);
    assert_eq!(
        display.message,
        format!("Draft @Calendar {placeholder} café")
    );
}

#[tokio::test]
async fn desktop_cloud_plugin_link_renders_as_a_mention() {
    let (mut chat, mut events, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);
    let link = "[@Zillow](plugin://app-example@openai-curated-remote?remotePluginId=plugin_asdk_app_example)";
    let app = "[$sites](app://connector_sites)";
    let text = format!("{link} Find a listing. Open {app}.\nExample: `{link}`\nExample: `{app}`");
    let items = vec![AppServerUserInput::Text {
        text: text.clone(),
        text_elements: Vec::new(),
    }];
    let local = ChatWidget::user_message_display_from_inputs(&items);
    assert_eq!(local.message, text);
    assert!(local.text_elements.is_empty());
    assert!(mention_bindings_from_user_inputs(&items).is_empty());

    complete_user_message_for_inputs(&mut chat, "desktop-user-1", items);
    let lines = crate::terminal_palette::with_test_default_colors(/*colors*/ None, || {
        let lines = drain_insert_history(&mut events);
        let accent = crate::style::accent_color_on(crate::style::history_prompt_style().bg);
        let labels: Vec<_> = lines
            .iter()
            .flatten()
            .flat_map(|line| &line.spans)
            .filter(|span| span.style.fg == Some(accent))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(labels, ["@Zillow", "$sites"]);
        lines
    });
    let rendered = lines
        .into_iter()
        .flatten()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_chatwidget_snapshot!("desktop_cloud_plugin_mention_transcript", rendered);
}

#[tokio::test]
async fn cloud_recall_resubmits_desktop_links_and_legacy_mentions() {
    let desktop = concat!(
        "Ignore @Sites. Open [@Sites](plugin://sites@openai-curated-remote) and ",
        "[@Team Site](plugin://sites@openai-curated-remote?site=sites-project://team)",
    );
    let sites = "plugin://plugins~Plugin_sites";
    let path = "plugin://plugins~Plugin_path";
    let legacy = "Open [@Sites](plugin://plugins~Plugin_sites)";
    let linked = format!("Ignore @Sites. {legacy}");
    let marketplace = "Ignore @sites. Open [@sites](plugin://sites@openai-curated-remote?site=sites-project://team)";
    let qualified = "[@Sites](plugin://sites@openai-curated-remote?site=sites-project://team)";
    let mixed_links = format!(
        "Ignore mail@Sites and @Sites/pkg. Open [@Sites](plugin://plugins~Plugin_sites) and {qualified} and [@Sites](plugin://plugins~Plugin_sites_other)"
    );
    let text_input = |text: &str, text_elements| AppServerUserInput::Text {
        text: text.into(),
        text_elements,
    };
    let attributed = |text: &str, label: &str| {
        let start = text.find("[@").unwrap();
        vec![text_input(
            text,
            vec![TextElement::new((start..text.len()).into(), Some(label.into())).into()],
        )]
    };
    let structured = |text: &str, name: &str, path: &str, selected: &[&str]| {
        let text_elements = selected
            .iter()
            .map(|&token| {
                let start = text.find(token).unwrap();
                TextElement::new((start..start + token.len()).into(), Some(token.into())).into()
            })
            .collect();
        vec![
            text_input(text, text_elements),
            AppServerUserInput::Mention {
                name: name.into(),
                path: path.into(),
            },
        ]
    };
    let path_link = "Open [@plugin-Path](plugin://plugins~Plugin_path)";
    let mut split = structured("Open @Si", "Sites", sites, &[]);
    split.insert(1, text_input("tes", Vec::new()));
    let mut overlap = structured("tes then $sites", "sites", "plugin://sites@x", &["tes"]);
    overlap.insert(0, text_input("@si", Vec::new()));
    let mut email = structured("tes then $sites", "sites", "plugin://sites@x", &[]);
    email.insert(0, text_input("x@si", Vec::new()));
    let connector =
        "Ignore $sites. Open [$sites](app://connector_sites) `[$HOME](app://connector_sites)`";
    let edited = format!("{connector} now");
    let mut mixed = attributed(&linked, "@Sites");
    mixed.push(AppServerUserInput::Mention {
        name: "Sites".into(),
        path: "plugin://plugins~Plugin_first".into(),
    });
    let cases = [
        (vec![text_input(connector, Vec::new())], edited.as_str()),
        (
            mixed,
            "Ignore [@Sites](plugin://plugins~Plugin_first). Open [@Sites](plugin://plugins~Plugin_sites)",
        ),
        (attributed(&linked, "@Sites"), linked.as_str()),
        (vec![text_input(desktop, Vec::new())], desktop),
        (structured("Open $Sites", "Sites", sites, &[]), legacy),
        (split, legacy),
        (
            structured(
                "Compare @mcp-search and @MCP-Search",
                "MCP Search",
                "plugin://mcp-search@marketplace",
                &["@MCP-Search"],
            ),
            "Compare @mcp-search and [@MCP-Search](plugin://mcp-search@marketplace)",
        ),
        (email, "x@sites then [@sites](plugin://sites@x)"),
        (overlap, "@sites then [@sites](plugin://sites@x)"),
        (structured("Open @Path", "Path", path, &[]), path_link),
        (
            structured(
                "Open @MCP-Search",
                "MCP Search",
                "plugin://mcp-search@market",
                &[],
            ),
            "Open [@MCP-Search](plugin://mcp-search@market)",
        ),
        (
            structured("Compare @Team with $a-1", "Team", "plugin://a-1", &[]),
            "Compare @Team with [@a-1](plugin://a-1)",
        ),
        (
            structured("use @S $S", "S", "plugin://p", &["$S"]),
            "use @S [@S](plugin://p)",
        ),
        (
            structured("$a @a", "A", "plugin://a@x", &["$a", "@a"]),
            "$a [@a](plugin://a@x)",
        ),
        (attributed(marketplace, "@sites"), marketplace),
        (
            structured(
                "mail@Team. Open $a-1 and [@X](plugin://plugins~Plugin_x)",
                "Team",
                "plugin://a-1",
                &[],
            ),
            "mail@Team. Open [@a-1](plugin://a-1) and [@X](plugin://plugins~Plugin_x)",
        ),
        (
            vec![
                text_input(
                    "Ignore mail@Sites and @Sites/pkg. Open @Sites and ",
                    Vec::new(),
                ),
                text_input(&format!("{qualified} and @Sites"), Vec::new()),
                AppServerUserInput::Mention {
                    name: "Sites".into(),
                    path: sites.into(),
                },
                AppServerUserInput::Mention {
                    name: "Sites".into(),
                    path: "plugin://plugins~Plugin_sites_other".into(),
                },
            ],
            mixed_links.as_str(),
        ),
    ];
    let local = (attributed(marketplace, "@sites"), marketplace, false);
    for (items, expected, cloud) in cases
        .into_iter()
        .map(|(items, expected)| (items, expected, true))
        .chain([local])
    {
        let (mut chat, mut rx, mut op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.set_feature_enabled(
            Feature::Plugins,
            /*enabled*/ expected != marketplace && expected != edited,
        );
        if cloud {
            chat.thread_params_mode = crate::ThreadParamsMode::Cloud;
        }
        let thread_id = ThreadId::new();
        chat.thread_id = Some(thread_id);
        chat.bottom_pane
            .set_history_metadata(thread_id, /*log_id*/ 1, /*entry_count*/ 0);
        replay_user_message_inputs(
            &mut chat,
            "user-1",
            items,
            ReplayKind::ResumeInitialMessages,
        );
        chat.handle_key_event(KeyEvent::from(KeyCode::Up));
        if expected == marketplace {
            insta::allow_duplicates! {
                insta::assert_snapshot!(chat.bottom_pane.composer_text(), @"Ignore @sites. Open @sites");
            }
        }
        if expected == edited {
            assert_eq!(
                chat.bottom_pane.composer_text(),
                "Ignore $sites. Open $sites `[$HOME](app://connector_sites)`"
            );
            chat.handle_key_event(KeyEvent::from(KeyCode::End));
            chat.insert_str(" now");
        }
        chat.handle_key_event(KeyEvent::from(KeyCode::Enter));
        let Op::UserTurn { items, .. } = next_submit_op(&mut op_rx) else {
            panic!("expected a resubmitted user turn");
        };
        let [UserInput::Text { text, .. }] = items.as_slice() else {
            panic!("expected a text-only turn");
        };
        assert_eq!(text, expected);
        if [marketplace, desktop, edited.as_str()].contains(&expected) {
            let saved = std::iter::from_fn(|| rx.try_recv().ok())
                .find_map(|event| match event {
                    AppEvent::AppendMessageHistoryEntry { text, .. } => Some(text),
                    _ => None,
                })
                .unwrap();
            assert_eq!(saved, expected);
            let mut elements = vec![TextElement::new((20..26).into(), /*placeholder*/ None)];
            if expected == desktop {
                elements.push(TextElement::new((31..41).into(), /*placeholder*/ None));
            }
            assert_eq!(HistoryEntry::new(saved).text_elements, elements);
        }
    }
}

#[tokio::test]
async fn plugins_popup_uses_product_labels_for_remote_and_personal_tabs() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![
            plugins_test_remote_marketplace(
                "workspace-directory",
                "Raw Workspace Directory",
                vec![plugins_test_remote_summary(
                    "plugins~Plugin_buildkite",
                    "buildkite",
                    Some("Buildkite"),
                    Some("Workspace CI."),
                    /*installed*/ false,
                )],
            ),
            plugins_test_remote_marketplace(
                "workspace-shared-with-me-private",
                "Raw Shared Private",
                vec![plugins_test_remote_summary(
                    "plugins~Plugin_docs",
                    "docs",
                    Some("Docs"),
                    Some("Shared docs."),
                    /*installed*/ false,
                )],
            ),
            plugins_test_remote_marketplace(
                "workspace-shared-with-me-unlisted",
                "Raw Shared Link",
                vec![plugins_test_remote_summary(
                    "plugins~Plugin_link",
                    "link",
                    Some("Link Share"),
                    Some("Shared by link."),
                    /*installed*/ false,
                )],
            ),
            PluginMarketplaceEntry {
                name: "codex-curated".to_string(),
                path: Some(plugins_test_personal_marketplace_path()),
                interface: Some(MarketplaceInterface {
                    display_name: Some("Personal".to_string()),
                }),
                plugins: vec![plugins_test_summary(
                    "plugin-local-docs",
                    "local-docs",
                    Some("Local Docs"),
                    Some("Local editable docs."),
                    /*installed*/ false,
                    /*enabled*/ true,
                    PluginInstallPolicy::Available,
                )],
            },
        ]),
    );

    let rows = [
        (
            "[Workspace]",
            "Workspace.",
            "Buildkite",
            "Raw Workspace Directory.",
        ),
        (
            "[Shared with me]",
            "Shared with me.",
            "Docs",
            "Raw Shared Private.",
        ),
        (
            "[Shared with me (link)]",
            "Shared with me (link).",
            "Link Share",
            "Raw Shared Link.",
        ),
        ("[Local]", "Local.", "Local Docs", "Personal."),
    ]
    .into_iter()
    .map(|(selected_tab, product_label, plugin_name, raw_label)| {
        let popup = select_plugins_tab_containing(&mut chat, /*width*/ 120, product_label);
        assert!(
            popup.contains(product_label)
                && popup.contains(plugin_name)
                && !popup.contains(raw_label),
            "expected {selected_tab} to use its product label, got:\n{popup}"
        );
        popup
            .lines()
            .find(|line| line.contains(plugin_name))
            .expect("expected plugin row")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    })
    .collect::<Vec<_>>()
    .join("\n");

    insta::assert_snapshot!(
        rows,
        @r"
    › [-] Buildkite Available Press Enter to install or view plugin details
    › [-] Docs Available Press Enter to install or view plugin details
    › [-] Link Share Available Press Enter to install or view plugin details
    › [-] Local Docs Available Press Enter to install or view plugin details
    "
    );
}

#[tokio::test]
async fn plugins_popup_preserves_workspace_tab_across_load_and_detail_navigation() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let workspace_marketplace = plugins_test_remote_marketplace(
        "workspace-directory",
        "Raw Workspace Directory",
        vec![plugins_test_remote_summary(
            "plugins~Plugin_buildkite",
            "buildkite",
            Some("Buildkite"),
            Some("Buildkite pipelines."),
            /*installed*/ false,
        )],
    );
    chat.add_plugins_output();
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(
        cwd.to_path_buf(),
        Ok(plugins_test_response(vec![
            plugins_test_curated_marketplace(Vec::new()),
        ])),
    );
    let loading_popup =
        select_plugins_tab_containing(&mut chat, /*width*/ 100, "Loading Workspace plugins.");
    assert!(
        loading_popup.contains("Loading Workspace plugins."),
        "expected Workspace loading tab before remote sections resolve, got:\n{loading_popup}"
    );

    chat.on_plugin_remote_sections_loaded(
        cwd.to_path_buf(),
        vec![workspace_marketplace.clone()],
        Vec::new(),
    );
    let workspace_popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        workspace_popup.contains("Workspace.")
            && workspace_popup.contains("Buildkite")
            && !workspace_popup.contains("Loading Workspace plugins."),
        "expected remote section refresh to keep the Workspace tab active, got:\n{workspace_popup}"
    );

    chat.open_plugin_detail_loading_popup("Buildkite");
    chat.open_plugins_list(
        cwd.to_path_buf(),
        plugins_test_response(vec![
            plugins_test_curated_marketplace(Vec::new()),
            workspace_marketplace,
        ]),
    );
    let reopened_popup = render_bottom_popup(&chat, /*width*/ 100);
    assert!(
        reopened_popup.contains("Workspace.") && reopened_popup.contains("Buildkite"),
        "expected Back to plugins to preserve the Workspace tab, got:\n{reopened_popup}"
    );
}

#[tokio::test]
async fn plugins_popup_remote_local_dedupe_prefers_installed_remote_after_mapped_shares() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let remote_plugin_id = "plugins~Plugin_docs";
    let local_summary = PluginSummary {
        remote_plugin_id: Some(remote_plugin_id.to_string()),
        ..plugins_test_summary(
            "plugin-docs",
            "docs",
            Some("Docs"),
            Some("Local curated docs plugin."),
            /*installed*/ false,
            /*enabled*/ true,
            PluginInstallPolicy::Available,
        )
    };
    let cwd = chat.config.cwd.clone();
    render_loaded_plugins_popup(
        &mut chat,
        plugins_test_response(vec![plugins_test_curated_marketplace(vec![local_summary])]),
    );
    chat.on_plugin_remote_sections_loaded(
        cwd.to_path_buf(),
        vec![plugins_test_remote_marketplace(
            "workspace-shared-with-me-private",
            "Shared with me",
            vec![plugins_test_remote_summary(
                remote_plugin_id,
                "docs",
                Some("Docs"),
                Some("Remote installed docs plugin."),
                /*installed*/ true,
            )],
        )],
        Vec::new(),
    );
    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let PluginsCacheState::Ready(response) = &chat.plugins_cache else {
        panic!("expected cached plugins after remote section refresh");
    };
    assert_eq!(
        response
            .marketplaces
            .iter()
            .map(|marketplace| marketplace.name.as_str())
            .collect::<Vec<_>>(),
        vec![
            OPENAI_CURATED_MARKETPLACE_NAME,
            "workspace-shared-with-me-private"
        ]
    );
    let all_plugins_row = popup
        .lines()
        .find(|line| line.contains("Docs"))
        .expect("expected all-plugins row");
    assert!(
        popup.contains("Installed 1 of 1 available plugins."),
        "expected header count to reflect deduped plugin rows, got:\n{popup}"
    );
    assert!(
        all_plugins_row.contains("Installed")
            && !all_plugins_row.contains("Local curated docs plugin."),
        "expected installed remote duplicate to win when local row is not a mapped share, got:\n{all_plugins_row}"
    );
}

#[tokio::test]
async fn plugin_detail_not_installable_plugin_disables_install_action() {
    let (mut chat, _rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.set_feature_enabled(Feature::Plugins, /*enabled*/ true);

    let summary = plugins_test_summary(
        "plugin-internal",
        "internal",
        Some("Internal"),
        Some("Internal only."),
        /*installed*/ false,
        /*enabled*/ true,
        PluginInstallPolicy::NotAvailable,
    );
    let cwd = chat.config.cwd.clone();
    chat.on_plugins_loaded(
        cwd.to_path_buf(),
        Ok(plugins_test_response(vec![
            plugins_test_curated_marketplace(vec![summary.clone()]),
        ])),
    );
    chat.add_plugins_output();
    chat.on_plugin_detail_loaded(
        cwd.to_path_buf(),
        Ok(PluginReadResponse {
            plugin: plugins_test_detail(summary, Some("Internal only."), &[], &[], &[], &[]),
        }),
    );

    let popup = render_bottom_popup(&chat, /*width*/ 100);
    let install_row = popup
        .lines()
        .find(|line| line.contains("Install plugin"))
        .expect("expected install row");
    assert!(
        install_row.contains("This plugin is not installable from this marketplace"),
        "expected disabled not-installable row, got:\n{install_row}"
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    assert_eq!(
        render_bottom_popup(&chat, /*width*/ 100),
        popup,
        "expected navigation to skip the disabled install row"
    );
}
