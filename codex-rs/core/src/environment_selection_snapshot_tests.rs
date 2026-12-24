//! Regression coverage for environment snapshots and pending configuration.

use super::*;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::capabilities::EnvironmentCapabilityRoots;
use codex_protocol::protocol::SessionSource;
use codex_protocol::sandbox::SandboxType;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::timeout;

impl ThreadEnvironments {
    pub(crate) fn for_test(
        manager: &Arc<EnvironmentManager>,
        selections: &[TurnEnvironmentSelection],
        snapshot: TurnEnvironmentSnapshot,
    ) -> Self {
        Self::from_selections(
            Arc::clone(manager),
            crate::shell::default_user_shell(),
            ThreadEnvironmentDefaults::new(tests::test_environment_config(), SandboxType::None),
            ShellSnapshot::disabled(),
            selections,
            snapshot,
            /*non_blocking_snapshots*/ false,
            /*executor_discovery*/ None,
        )
    }
}

fn register_remote(manager: &EnvironmentManager, url: &str) -> Arc<Environment> {
    manager
        .upsert_environment("remote".into(), url.into(), /*connect_timeout*/ None)
        .unwrap();
    manager.get_environment("remote").unwrap()
}

fn fail_startup(
    state: &Mutex<ThreadEnvironmentsState>,
    error: ExecServerError,
) -> TurnEnvironmentResolution {
    let mut state = state.lock().unwrap();
    let [env] = &mut state.environments[..] else {
        panic!("expected one environment")
    };
    env.resolution = futures::future::ready(Err(Arc::new(error)))
        .boxed()
        .shared();
    env.resolution.clone()
}

fn remote_parent(
    manager: &Arc<EnvironmentManager>,
    config: EnvironmentConfigState,
) -> (ThreadEnvironments, [TurnEnvironmentSelection; 1]) {
    register_remote(manager, "http://example.com");
    let selected = [TurnEnvironmentSelection {
        environment_id: "remote".into(),
        config,
        ..core_test_support::test_codex::local(AbsolutePathBuf::current_dir().unwrap())
    }];
    let parent =
        ThreadEnvironments::for_test(manager, &selected, TurnEnvironmentSnapshot::default());
    parent.activate_configured(async_channel::unbounded().0);
    (parent, selected)
}

#[tokio::test]
async fn child_inherits_each_environment_once_in_requested_order() {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let [first, second] = ["first", "second"].map(|id| {
        manager
            .upsert_environment(
                id.to_string(),
                format!("http://{id}.example.com"),
                /*connect_timeout*/ None,
            )
            .unwrap();
        TurnEnvironmentSelection {
            environment_id: id.to_string(),
            config: EnvironmentConfigState::Pending,
            ..core_test_support::test_codex::local(AbsolutePathBuf::current_dir().unwrap())
        }
    });
    let parent = ThreadEnvironments::for_test(
        &manager,
        &[first.clone(), second.clone()],
        TurnEnvironmentSnapshot::default(),
    );

    // Neither executor is registered in the child, so both must come from the snapshot.
    let child = ThreadEnvironments::for_test(
        &Arc::new(EnvironmentManager::default_for_tests()),
        &[second.clone(), first.clone(), second.clone()],
        parent.configured_snapshot_now(),
    );
    assert_eq!(
        child.configured_snapshot_now().all_selections(),
        vec![second, first]
    );
}

#[tokio::test]
async fn workspace_override_uses_the_captured_executor() {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (parent, mut selected) = remote_parent(&manager, EnvironmentConfigState::Pending);
    let original = manager.get_environment("remote").unwrap();
    let snapshot = parent.configured_snapshot_now();
    register_remote(&manager, "http://example.org");
    selected[0].cwd = selected[0].cwd.join("child").unwrap();
    let child = ThreadEnvironments::for_test(&manager, &selected, snapshot);
    let configured = child.configured_snapshot_now();
    let binding = configured.starting().next().unwrap();
    assert!(Arc::ptr_eq(&binding.attachment.environment, &original));
    assert!(child.inherited_configurations().is_empty());
}

#[test_case::test_matrix(
    [ExecServerError::Closed, ExecServerError::Protocol("invalid".into())],
    [ExecServerError::Closed, ExecServerError::Protocol("invalid".into())],
    [EnvironmentConfigState::Pending, EnvironmentConfigState::FromThread, EnvironmentConfigState::Ready(tests::test_environment_config())]
)]
#[tokio::test]
async fn delegated_reselection_uses_the_new_binding_and_its_retry_policy(
    original_error: ExecServerError,
    replacement_error: ExecServerError,
    config: EnvironmentConfigState,
) {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    // Cover identical selections (including pending) and a change in configuration.
    let original = match config {
        EnvironmentConfigState::Pending => EnvironmentConfigState::Pending,
        _ => EnvironmentConfigState::FromThread,
    };
    let (parent, mut selected) = remote_parent(&manager, original);
    let child = ThreadEnvironments::for_test(&manager, &selected, parent.configured_snapshot_now());
    child.activate_configured(async_channel::unbounded().0);
    let original = manager.get_environment("remote").unwrap();

    let replacement = register_remote(&manager, "http://example.org");
    child.update_configured_selections(&[]);
    let pending = matches!(config, EnvironmentConfigState::Pending);
    selected[0].config = config;
    if matches!(selected[0].config, EnvironmentConfigState::FromThread) {
        // Reattaching a cleared workspace must also pick B without displacing A.
        child.update_thread_selections(&selected, &selected);
        assert!(Arc::ptr_eq(
            &child.state.lock().unwrap().environments[0]
                .attachment
                .environment,
            &original
        ));
    } else {
        child.update_configured_selections(&selected);
    }
    drop(fail_startup(&child.state, original_error));
    // A retry of B must survive both removal and replacement by C.
    let should_retry = matches!(replacement_error, ExecServerError::Closed);
    let failure = fail_startup(&child.configured, replacement_error);
    manager.remove_environment("remote").unwrap();
    if !pending {
        register_remote(&manager, "http://example.net");
    }
    child.activate_selections(&selected);
    for state in [&child.state, &child.configured] {
        let state = state.lock().unwrap();
        let env = &state.environments[0];
        assert!(Arc::ptr_eq(&env.attachment.environment, &replacement));
        assert_eq!(!failure.ptr_eq(&env.resolution), should_retry);
    }
}

#[test_case::test_case(EnvironmentConfigState::Failed("offline".into()), EnvironmentConfigState::Ready(tests::test_environment_config()); "failed to ready")]
#[test_case::test_case(EnvironmentConfigState::Ready(tests::test_environment_config()), EnvironmentConfigState::Pending; "ready to pending")]
#[tokio::test]
async fn reselect_unregistered_workspace(old: EnvironmentConfigState, new: EnvironmentConfigState) {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (parent, mut selected) = remote_parent(&manager, old);
    let child = ThreadEnvironments::for_test(&manager, &selected, parent.configured_snapshot_now());
    child.activate_configured(async_channel::unbounded().0);

    child.update_configured_selections(&[]);
    manager.remove_environment("remote").unwrap();
    selected[0].config = new;
    child.update_configured_selections(&selected);
    let replacement = matches!(selected[0].config, EnvironmentConfigState::Pending)
        .then(|| register_remote(&manager, "http://example.org"));
    child.activate_selections(&selected);
    let active = &child.state.lock().unwrap().environments;
    match replacement {
        Some(executor) => assert!(Arc::ptr_eq(&active[0].attachment.environment, &executor)),
        None => assert!(active.is_empty()),
    }
}

#[tokio::test]
async fn active_update_retries_both_copies_of_the_same_binding() {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (parent, selected) = remote_parent(&manager, EnvironmentConfigState::FromThread);
    let child = ThreadEnvironments::for_test(&manager, &selected, parent.configured_snapshot_now());
    child.activate_configured(async_channel::unbounded().0);
    let active = fail_startup(&child.state, ExecServerError::Closed);
    let configured = fail_startup(&child.configured, ExecServerError::Closed);

    child.update_selections(&selected);
    assert!(!active.ptr_eq(&child.state.lock().unwrap().environments[0].resolution));
    assert!(!configured.ptr_eq(&child.configured.lock().unwrap().environments[0].resolution));
}

#[test_case::test_case(false; "parent still registered")]
#[test_case::test_case(true; "parent retry after removal")]
#[tokio::test]
async fn retry_preserves_pending_owner_after_child_eviction(remove_registration: bool) {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (parent, selected) = remote_parent(&manager, EnvironmentConfigState::Pending);
    let child = ThreadEnvironments::for_test(
        &manager,
        &selected,
        ThreadEnvironments::snapshot_state(&parent.state),
    );
    child.activate_configured(async_channel::unbounded().0);
    drop(fail_startup(&child.configured, ExecServerError::Closed));
    drop(fail_startup(&child.state, ExecServerError::Closed));
    child.activate_selections(&selected);
    let evicted = child.configured_snapshot_now();
    drop(child);

    if remove_registration {
        drop(fail_startup(&parent.state, ExecServerError::Closed));
        manager.remove_environment("remote").unwrap();
    }
    let config = tests::test_environment_config();
    let [mut remote] = selected;
    remote.config = EnvironmentConfigState::Ready(config.clone());
    parent.update_selections(&[remote]);
    let owner = evicted
        .starting()
        .next()
        .unwrap()
        .owner_configuration()
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), owner).await.unwrap(),
        Ok(config)
    );
}

#[test_case::test_case(EnvironmentConfigState::Pending; "configuration arrives after retry")]
#[test_case::test_case(EnvironmentConfigState::Ready(tests::test_environment_config()); "configuration arrives with retry")]
#[tokio::test]
async fn parent_retry_on_replacement_cancels_the_original_configuration(
    replacement_config: EnvironmentConfigState,
) {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    let (parent, mut selected) = remote_parent(&manager, EnvironmentConfigState::Pending);
    let child = ThreadEnvironments::for_test(&manager, &selected, parent.configured_snapshot_now());
    child.activate_configured(async_channel::unbounded().0);
    drop(fail_startup(&parent.configured, ExecServerError::Closed));
    drop(fail_startup(&child.configured, ExecServerError::Closed));
    drop(fail_startup(&child.state, ExecServerError::Closed));
    register_remote(&manager, "http://example.org");
    child.activate_selections(&selected);
    let inherited = child.configured_snapshot_now();
    let owner = inherited
        .starting()
        .next()
        .unwrap()
        .owner_configuration()
        .unwrap();

    selected[0].config = replacement_config;
    parent.update_configured_selections(&selected);
    selected[0].config = EnvironmentConfigState::Ready(tests::test_environment_config());
    parent.update_configured_selections(&selected);
    assert_eq!(
        timeout(Duration::from_secs(5), owner).await.unwrap(),
        Err("environment configuration was canceled".to_string())
    );
}

#[test]
fn execution_reports_a_bounded_startup_failure_only_in_on_use_mode() {
    let selection = core_test_support::test_codex::local(AbsolutePathBuf::current_dir().unwrap());
    let environment_id = selection.environment_id.clone();
    // The final character crosses the 256-byte error detail limit.
    let reason = "x".repeat(255);
    let mut snapshot = TurnEnvironmentSnapshot::default();
    snapshot.push_failed(selection, &format!("{reason}é"));

    assert_eq!(
        snapshot.resolve_env(/*target*/ None).unwrap_err(),
        ResolveEnvError::Unavailable(environment_id.clone())
    );
    snapshot.status_mode = EnvironmentStatusMode::OnUse;
    assert_eq!(
        snapshot.resolve_env(/*target*/ None).unwrap_err(),
        ResolveEnvError::Failed {
            environment_id,
            reason,
        }
    );
}

/// Roots stay attached through config changes and retain API ordering across environment states.
#[tokio::test]
async fn capability_roots_follow_attachments_through_configuration_changes() {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    manager
        .upsert_environment(
            "other".to_string(),
            "http://example.com".to_string(),
            /*connect_timeout*/ None,
        )
        .expect("register other environment");
    let cwd = PathUri::from_abs_path(&AbsolutePathBuf::current_dir().expect("cwd"));
    let mut local = TurnEnvironmentSelection {
        selected_capability_roots: Default::default(),
        environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
        cwd: cwd.clone(),
        workspace_roots: Vec::new(),
        config: EnvironmentConfigState::Pending,
    };
    let mut other = TurnEnvironmentSelection {
        environment_id: "other".to_string(),
        config: EnvironmentConfigState::Failed("offline".to_string()),
        ..local.clone()
    };
    let roots = [(&other, "first"), (&local, "second"), (&other, "third")]
        .into_iter()
        .map(|(selection, id)| SelectedCapabilityRoot {
            id: id.to_string(),
            location: CapabilityRootLocation::Environment {
                environment_id: selection.environment_id.clone(),
                path: cwd.clone(),
            },
        })
        .collect::<Vec<_>>();
    local.selected_capability_roots =
        EnvironmentCapabilityRoots::for_environment(&local.environment_id, &roots);
    other.selected_capability_roots =
        EnvironmentCapabilityRoots::for_environment(&other.environment_id, &roots);
    let parent = ThreadEnvironments::new(
        Arc::clone(&manager),
        crate::shell::default_user_shell(),
        ThreadEnvironmentDefaults::new(tests::test_environment_config(), SandboxType::None),
        ShellSnapshot::disabled(),
        TurnEnvironmentSnapshot::default(),
        /*non_blocking_snapshots*/ false,
        /*executor_discovery*/ None,
    );
    parent.update_selections(&[local.clone(), other.clone()]);
    let snapshot = parent.snapshot().await;
    assert_eq!(snapshot.selected_capability_roots(), roots);
    let pending = snapshot.get(&local.environment_id).unwrap();
    assert_eq!(pending.readiness(), Ok(EnvironmentStatus::Starting));
    assert_eq!(
        snapshot
            .resolve_env(Some(&local.environment_id))
            .unwrap_err(),
        ResolveEnvError::Unavailable(local.environment_id.clone())
    );
    assert_eq!(
        pending
            .for_execution(EnvironmentStatusMode::OnUse)
            .unwrap_err(),
        ResolveEnvError::Starting(local.environment_id.clone())
    );
    let failed = snapshot.get(&other.environment_id).unwrap();
    assert_eq!(failed.readiness(), Err("offline"));
    assert_eq!(
        failed
            .for_execution(EnvironmentStatusMode::Inline)
            .unwrap_err(),
        ResolveEnvError::Unavailable(other.environment_id.clone())
    );
    let starting = Arc::clone(&snapshot.starting().next().unwrap().attachment);

    let child = ThreadEnvironments::new(
        Arc::clone(&manager),
        crate::shell::default_user_shell(),
        ThreadEnvironmentDefaults::new(tests::test_environment_config(), SandboxType::None),
        ShellSnapshot::disabled(),
        snapshot,
        /*non_blocking_snapshots*/ false,
        /*executor_discovery*/ None,
    );
    child.activate_configured(async_channel::unbounded().0);
    assert_eq!(
        child.snapshot().await.selected_capability_roots(),
        vec![roots[1].clone()]
    );

    local.config = EnvironmentConfigState::Ready(tests::test_environment_config());
    parent.update_selections(&[local.clone(), other.clone()]);
    let ready = parent.snapshot().await;
    assert!(
        ready
            .get(&local.environment_id)
            .unwrap()
            .for_execution(EnvironmentStatusMode::OnUse)
            .is_ok()
    );
    assert_eq!(ready.selected_capability_roots(), roots);

    local.cwd = cwd.join("changed-cwd").expect("changed cwd");
    parent.update_selections(&[other.clone(), local.clone()]);
    assert_eq!(parent.snapshot().await.selected_capability_roots(), roots);

    // A second thread selects different roots on the same executor without changing the parent.
    let independent_roots = vec![SelectedCapabilityRoot {
        id: "independent".to_string(),
        ..roots[1].clone()
    }];
    local.selected_capability_roots =
        EnvironmentCapabilityRoots::for_environment(&local.environment_id, &independent_roots);
    child.update_selections(std::slice::from_ref(&local));
    assert_eq!(
        child.snapshot().await.selected_capability_roots(),
        independent_roots
    );
    assert_eq!(parent.snapshot().await.selected_capability_roots(), roots);
    let child_snapshot = child.snapshot().await;
    let child_local = child_snapshot
        .resolve_env(/*target*/ None)
        .expect("child executor");
    let parent_snapshot = parent.snapshot().await;
    let parent_local = parent_snapshot
        .resolve_env(Some(LOCAL_ENVIRONMENT_ID))
        .expect("parent executor");
    assert!(Arc::ptr_eq(
        child_local.environment(),
        parent_local.environment()
    ));
    assert!(Arc::ptr_eq(&starting, &parent_local.attachment));
    parent.update_selections(std::slice::from_ref(&local));
    assert!(!parent_local.attachment.detached.is_cancelled());
    drop(parent);
    assert!(parent_local.attachment.detached.is_cancelled());
    assert!(!child_local.attachment.detached.is_cancelled());
}

#[test_case::test_case(false; "standalone startup")]
#[test_case::test_case(true; "configured startup")]
#[tokio::test]
async fn unpolled_snapshot_does_not_delay_canceling_a_removed_environment(shared_startup: bool) {
    let cwd = PathUri::from_abs_path(&AbsolutePathBuf::current_dir().expect("cwd"));
    let selection = TurnEnvironmentSelection {
        selected_capability_roots: Default::default(),
        environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
        cwd: cwd.clone(),
        workspace_roots: vec![cwd],
        config: EnvironmentConfigState::Pending,
    };
    let environments = ThreadEnvironments::new(
        Arc::new(EnvironmentManager::default_for_tests()),
        crate::shell::default_user_shell(),
        ThreadEnvironmentDefaults::new(tests::test_environment_config(), SandboxType::None),
        ShellSnapshot::disabled(),
        TurnEnvironmentSnapshot::default(),
        /*non_blocking_snapshots*/ false,
        /*executor_discovery*/ None,
    );
    if shared_startup {
        environments.update_configured_selections(std::slice::from_ref(&selection));
    }
    environments.update_selections(std::slice::from_ref(&selection));
    let starting = environments
        .snapshot()
        .await
        .starting()
        .next()
        .unwrap()
        .clone();
    let held_snapshot = environments.snapshot();
    let original = Arc::downgrade(&starting.attachment);

    environments.update_selections(&[]);
    assert!(starting.attachment.detached.is_cancelled());

    let error = timeout(Duration::from_secs(5), starting.wait_until_ready())
        .await
        .expect("removing the environment should cancel the wait before the old snapshot is polled")
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("environment configuration was canceled")
    );
    assert_eq!(
        held_snapshot
            .await
            .resolve_env(/*target*/ None)
            .unwrap_err(),
        ResolveEnvError::Unavailable(selection.environment_id.clone())
    );

    environments.update_selections(&[selection]);
    let snapshot = environments.snapshot_now();
    let reattached = &snapshot.starting().next().unwrap().attachment;
    assert!(Arc::ptr_eq(
        &reattached.environment,
        &starting.attachment.environment
    ));
    assert!(!Arc::ptr_eq(reattached, &starting.attachment));
    environments.update_configured_selections(&[]);
    assert!(!reattached.detached.is_cancelled());
    drop(starting);
    assert!(original.upgrade().is_none());
}

#[tokio::test]
async fn updating_another_environment_retries_the_executor_without_canceling_pending_config() {
    let manager = Arc::new(EnvironmentManager::default_for_tests());
    manager
        .upsert_environment(
            "failing".to_string(),
            "http://example.com".to_string(),
            /*connect_timeout*/ None,
        )
        .unwrap();
    let cwd = PathUri::from_abs_path(&AbsolutePathBuf::current_dir().unwrap());
    let mut local = TurnEnvironmentSelection {
        selected_capability_roots: Default::default(),
        environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
        cwd,
        workspace_roots: Vec::new(),
        config: EnvironmentConfigState::FromThread,
    };
    let mut pending = TurnEnvironmentSelection {
        environment_id: "failing".to_string(),
        config: EnvironmentConfigState::Pending,
        ..local.clone()
    };
    let environments = ThreadEnvironments::new(
        manager,
        crate::shell::default_user_shell(),
        ThreadEnvironmentDefaults::new(tests::test_environment_config(), SandboxType::None),
        ShellSnapshot::disabled(),
        TurnEnvironmentSnapshot::default(),
        /*non_blocking_snapshots*/ true,
        /*executor_discovery*/ None,
    );
    let current = || {
        let state = environments.state.lock().unwrap();
        let failing = &state.environments[1];
        (
            failing.resolution.clone(),
            failing.pending_completion.as_ref().unwrap().subscribe(),
            pending_configuration(failing.pending_completion.as_ref().unwrap()),
        )
    };

    environments.update_selections(&[local.clone(), pending.clone()]);
    let (first_attempt, mut original_config, original_owner) = current();
    assert!(first_attempt.clone().await.is_err());

    local.config = EnvironmentConfigState::Ready(tests::test_environment_config());
    environments.update_selections(&[local.clone(), pending.clone()]);
    let (second_attempt, second_config, _) = current();
    assert!(!first_attempt.ptr_eq(&second_attempt));
    assert!(original_config.same_channel(&second_config));
    assert!(second_attempt.await.is_err());
    assert!(original_config.borrow().is_none());

    let config = tests::test_environment_config();
    pending.config = EnvironmentConfigState::Ready(config.clone());
    environments.update_selections(&[local, pending]);
    let received = timeout(
        Duration::from_secs(/*secs*/ 5),
        original_config.wait_for(Option::is_some),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    assert_eq!(received, Some(Ok(config.clone())));
    assert_eq!(original_owner.await, Ok(config));
}

#[tokio::test]
async fn credential_refresh_does_not_restore_a_removed_environment() {
    let home = tempfile::tempdir().expect("home");
    let cwd = AbsolutePathBuf::from_absolute_path(home.path()).expect("cwd");
    let cwd_uri = PathUri::from_abs_path(&cwd);
    let session_id = ThreadId::new();
    let telemetry = SessionTelemetry::new(
        session_id,
        "test",
        "test",
        /*account_id*/ None,
        /*account_email*/ None,
        /*auth_mode*/ None,
        "test".to_string(),
        /*log_user_prompts*/ false,
        "test".to_string(),
        SessionSource::Cli,
    );
    let (broker, _) = watch::channel(SnapshotCredentialBrokerState::Starting);
    let shell_snapshot = ShellSnapshot::new(
        cwd,
        session_id,
        telemetry,
        /*state_db*/ None,
        Some(broker),
        /*prefer_executor_snapshots*/ false,
    );
    let environments = Arc::new(ThreadEnvironments::new(
        Arc::new(EnvironmentManager::default_for_tests()),
        crate::shell::default_user_shell(),
        ThreadEnvironmentDefaults::new(tests::test_environment_config(), SandboxType::None),
        shell_snapshot,
        TurnEnvironmentSnapshot::default(),
        /*non_blocking_snapshots*/ false,
        /*executor_discovery*/ None,
    ));
    environments.update_selections(&[TurnEnvironmentSelection {
        selected_capability_roots: Default::default(),
        environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
        cwd: cwd_uri.clone(),
        workspace_roots: vec![cwd_uri],
        config: EnvironmentConfigState::FromThread,
    }]);
    let resolution = environments.state.lock().unwrap().environments[0]
        .resolution
        .clone();
    let resolved = resolution.await.expect("local is ready");
    let (refresh_paused_tx, refresh_paused_rx) = oneshot::channel();
    let (resume_refresh_tx, resume_refresh_rx) = std::sync::mpsc::channel();
    // Pause the credential refresh while it is using the current list.
    environments.state.lock().unwrap().environments[0].resolution = async move {
        refresh_paused_tx.send(()).expect("signal refresh paused");
        resume_refresh_rx.recv().expect("resume refresh");
        Ok(resolved)
    }
    .boxed()
    .shared();

    let refreshing = Arc::clone(&environments);
    let refresh = tokio::task::spawn_blocking(move || {
        refreshing.set_snapshot_credential_broker(SnapshotCredentialBrokerState::Unavailable);
    });
    timeout(Duration::from_secs(/*secs*/ 5), refresh_paused_rx)
        .await
        .expect("credential refresh should reach the old list")
        .expect("refresh paused");
    let (removal_started_tx, removal_started_rx) = oneshot::channel();
    let removing = Arc::clone(&environments);
    let mut removal = tokio::task::spawn_blocking(move || {
        removal_started_tx.send(()).expect("signal removal started");
        removing.update_selections(&[]);
    });
    timeout(Duration::from_secs(/*secs*/ 5), removal_started_rx)
        .await
        .expect("removal should start")
        .expect("removal started");
    let early_removal = timeout(Duration::from_secs(/*secs*/ 1), &mut removal)
        .await
        .ok();
    let removal_finished_early = early_removal.is_some();

    resume_refresh_tx
        .send(())
        .expect("release credential refresh");
    refresh.await.expect("credential refresh finished");
    match early_removal {
        Some(result) => result.expect("removal finished"),
        None => removal.await.expect("removal finished"),
    }
    assert_eq!(environments.selections(), Vec::new());
    assert!(
        !removal_finished_early,
        "removal should wait until the credential refresh finishes"
    );
}
