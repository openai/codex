use super::*;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use pretty_assertions::assert_eq;

fn function(name: &str, description: &str) -> DynamicToolFunctionSpec {
    DynamicToolFunctionSpec {
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type": "object", "properties": {}}),
        output_schema: None,
        defer_loading: false,
    }
}

fn release_tools(description: &str) -> Vec<DynamicToolSpec> {
    vec![DynamicToolSpec::Function(function(
        "check_release",
        description,
    ))]
}

fn recorded_catalogs(history: &InitialHistory) -> Vec<Vec<DynamicToolSpec>> {
    history
        .get_rollout_items()
        .iter()
        .filter_map(|item| match item {
            RolloutItem::DynamicToolsUpdated { tools, .. } => Some(tools.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn dynamic_tools_updates_preserve_submission_order_after_caller_stops_waiting() {
    let replacement = release_tools("Check the release.");
    let (mut session, turn_context, rx_event) =
        make_session_and_context_with_auth_and_config_and_rx(
            CodexAuth::from_api_key("Test API Key"),
            replacement.clone(),
            |config| config.allow_persistent_dynamic_tool_updates = true,
        )
        .await;
    let rollout_path =
        attach_thread_persistence(Arc::get_mut(&mut session).expect("unique session")).await;
    let (thread, rx_sub) = make_thread_for_session(
        Arc::clone(&session),
        &turn_context,
        rx_event,
        SessionSource::Exec,
    )
    .await;
    let persistence = thread_settings::acquire_persistence_lock(&session).await;
    let mut first = Box::pin(tokio::task::unconstrained(
        thread.replace_dynamic_tools(Vec::new()),
    ));
    assert!(futures::poll!(first.as_mut()).is_pending());
    drop(first);
    let mut submissions = Box::pin(tokio::task::unconstrained(submission_loop(
        Arc::clone(&session),
        Arc::clone(&turn_context.config),
        rx_sub,
    )));
    assert!(futures::poll!(submissions.as_mut()).is_pending());
    let mut last = Box::pin(tokio::task::unconstrained(
        thread.replace_dynamic_tools(replacement.clone()),
    ));
    assert!(futures::poll!(last.as_mut()).is_pending());
    let mut shutdown = Box::pin(tokio::task::unconstrained(thread.submit(Op::Shutdown)));
    // Shutdown cannot overtake the accepted replacements while persistence is blocked.
    assert!(futures::poll!(shutdown.as_mut()).is_pending());
    assert_eq!(
        session.dynamic_tools().await.as_ref(),
        replacement.as_slice()
    );
    drop(persistence);
    let ((), updated, stopped) = tokio::join!(submissions, last, shutdown);
    updated.expect("replace dynamic tools before shutdown");
    stopped.expect("submit shutdown");
    assert_eq!(
        session.dynamic_tools().await.as_ref(),
        replacement.as_slice()
    );
    let restored = RolloutRecorder::get_rollout_history(&rollout_path)
        .await
        .expect("read persisted catalog");
    assert_eq!(
        recorded_catalogs(&restored),
        vec![Vec::new(), replacement.clone()]
    );
    assert_eq!(restored.get_dynamic_tools(), Some(replacement));
    assert!(matches!(
        thread
            .replace_dynamic_tools(Vec::new())
            .await
            .unwrap_err()
            .details(),
        codex_protocol::error::CodexErrorDetails::InternalAgentDied
    ));
}

#[tokio::test]
async fn dynamic_tools_update_only_persists_catalog_changes() {
    let check = DynamicToolSpec::Function(function("check_release", "Check the release."));
    let publish = DynamicToolSpec::Function(function("publish", "Publish the release."));
    let initial = vec![check.clone(), publish.clone()];
    let reordered = vec![publish.clone(), check];
    let updated = vec![
        publish,
        DynamicToolSpec::Function(function("check_release", "Check the latest release.")),
    ];
    let (mut session, _, _rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        initial.clone(),
        |config| config.allow_persistent_dynamic_tool_updates = true,
    )
    .await;
    let path = attach_thread_persistence(Arc::get_mut(&mut session).expect("unique session")).await;

    // A resume override changes the live tools without changing the persisted catalog.
    session
        .state
        .lock()
        .await
        .session_configuration
        .dynamic_tools = updated.clone().into();
    session.replace_dynamic_tools(reordered).await.unwrap();
    assert_eq!(session.dynamic_tools().await.as_ref(), initial.as_slice());

    for tools in [updated.clone(), Vec::new()] {
        session.replace_dynamic_tools(tools.clone()).await.unwrap();
        session.replace_dynamic_tools(tools).await.unwrap();
    }

    let history = RolloutRecorder::get_rollout_history(&path).await.unwrap();
    assert_eq!(recorded_catalogs(&history), vec![updated, Vec::new()]);
}

#[tokio::test]
async fn dynamic_tools_update_ignores_namespace_order_but_preserves_collision_precedence() {
    let catalog = |names: [&str; 2]| {
        vec![DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
            name: "releases".into(),
            description: "Manage releases.".into(),
            tools: names
                .into_iter()
                .map(|name| DynamicToolNamespaceTool::Function(function(name, "Check a release.")))
                .collect(),
        })]
    };
    let initial = catalog(["check", "publish"]);
    let (mut session, _, _rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        initial.clone(),
        |config| config.allow_persistent_dynamic_tool_updates = true,
    )
    .await;
    let path = attach_thread_persistence(Arc::get_mut(&mut session).expect("unique session")).await;
    session
        .replace_dynamic_tools(catalog(["publish", "check"]))
        .await
        .unwrap();
    assert_eq!(session.dynamic_tools().await.as_ref(), initial.as_slice());

    // Both names become check_release in Code Mode. Reversing them changes the handler.
    let first = catalog(["check-release", "check_release"]);
    let second = catalog(["check_release", "check-release"]);
    session.replace_dynamic_tools(first.clone()).await.unwrap();
    session.replace_dynamic_tools(second.clone()).await.unwrap();
    let history = RolloutRecorder::get_rollout_history(&path).await.unwrap();
    assert_eq!(recorded_catalogs(&history), vec![first, second]);
}

#[tokio::test]
async fn dynamic_tools_update_requires_host_opt_in_only_for_persistent_threads() {
    let (mut session, _) = make_session_and_context().await;
    let initial_tools = release_tools("Check the release.");
    session
        .replace_dynamic_tools(initial_tools.clone())
        .await
        .unwrap();
    let path = attach_thread_persistence(&mut session).await;
    for tools in [initial_tools.clone(), Vec::new()] {
        let error = session.replace_dynamic_tools(tools).await.unwrap_err();
        assert!(matches!(
            error.details(),
            codex_protocol::error::CodexErrorDetails::UnsupportedOperation(_)
        ));
    }
    assert_eq!(
        session.dynamic_tools().await.as_ref(),
        initial_tools.as_slice()
    );
    session.flush_rollout().await.unwrap();
    let history = RolloutRecorder::get_rollout_history(&path).await.unwrap();
    assert_eq!(history.get_dynamic_tools(), Some(initial_tools));
}

#[tokio::test]
async fn dynamic_tools_update_restores_previous_catalog_after_failed_flush() {
    let (mut session, _, _rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        |config| config.allow_persistent_dynamic_tool_updates = true,
    )
    .await;
    let path = open_thread_persistence(Arc::get_mut(&mut session).expect("unique session")).await;
    // Block the first flush so the recorder retains the replacement for retry.
    std::fs::create_dir_all(&path).unwrap();
    let replacement = release_tools("Check the release.");
    let error = session
        .replace_dynamic_tools(replacement.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        error.details(),
        codex_protocol::error::CodexErrorDetails::Fatal(_)
    ));
    assert_eq!(session.dynamic_tools().await.as_ref(), &[]);

    std::fs::remove_dir(&path).unwrap();
    session.replace_dynamic_tools(Vec::new()).await.unwrap();
    session.replace_dynamic_tools(Vec::new()).await.unwrap();
    let history = RolloutRecorder::get_rollout_history(&path).await.unwrap();
    assert_eq!(recorded_catalogs(&history), vec![replacement, Vec::new()]);
}
