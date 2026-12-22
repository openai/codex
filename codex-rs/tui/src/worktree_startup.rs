//! Resolves and allocates the destination before telemetry and login policy are initialized.
//! Source distrust is never upgraded; ownership is bound before exposing the new thread.
//! Failed startup retains the checkout and reports manual recovery until ownership is bound.
use super::*;
use codex_config::ConfigLoadOptions;
use codex_exec_server::LOCAL_FS;
use codex_git_utils::resolve_root_git_project_for_trust;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// Source checks use the effective project map without resolving execution permissions.
#[derive(Clone, Default)]
pub(crate) struct WorktreeSourceConfig {
    pub(crate) cli_overrides: Vec<(String, toml::Value)>,
    pub(crate) options: ConfigLoadOptions,
}

impl WorktreeSourceConfig {
    pub(crate) async fn source_is_untrusted(
        self,
        codex_home: &AbsolutePathBuf,
        cwd: &Path,
    ) -> std::io::Result<bool> {
        let cwd = AbsolutePathBuf::relative_to_current_dir(cwd)?;
        let bootstrap = load_config_toml_with_layer_stack(
            codex_home,
            Some(&cwd),
            self.cli_overrides,
            self.options,
        )
        .await?;
        Ok(project_is_untrusted(&bootstrap, &cwd).await)
    }
}

async fn project_is_untrusted(bootstrap: &ConfigTomlLoadResult, cwd: &AbsolutePathBuf) -> bool {
    let root = resolve_root_git_project_for_trust(LOCAL_FS.as_ref(), cwd).await;
    bootstrap
        .config_toml
        .get_active_project(
            &codex_utils_path::normalize_for_native_workdir(cwd),
            root.as_deref(),
        )
        .is_some_and(|project| project.is_untrusted())
}

#[derive(Clone)]
pub(crate) struct ManagedTuiWorktree {
    manager: codex_worktree::WorktreeManager,
    checkout: codex_worktree::ManagedWorktree,
    // Git canonicalizes the checkout metadata. Trust also uses the original spelling.
    source_cwd: AbsolutePathBuf,
    recovery: Arc<StartupRecovery>,
}

impl ManagedTuiWorktree {
    pub(crate) fn bind(&self, thread_id: ThreadId) -> color_eyre::Result<()> {
        self.manager
            .bind_thread(&self.checkout.root, &thread_id.to_string())
            .map_err(std::io::Error::other)
            .wrap_err("failed to bind managed worktree thread")?;
        self.recovery.finished.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) async fn check_source_policy(
        &self,
        cli_overrides: &[(String, toml::Value)],
        codex_home: &AbsolutePathBuf,
        loader_overrides: &LoaderOverrides,
        bundle: &CloudConfigBundleLoader,
        strict_config: bool,
    ) -> std::io::Result<()> {
        let canonical = AbsolutePathBuf::from_absolute_path(&self.checkout.source_cwd)?;
        let bootstrap = load_config_toml_with_layer_stack(
            codex_home,
            Some(&canonical),
            cli_overrides.to_vec(),
            ConfigLoadOptions {
                loader_overrides: LoaderOverrides {
                    ignore_project_config: true,
                    ..loader_overrides.clone()
                },
                cloud_config_bundle: bundle.clone(),
                strict_config,
            },
        )
        .await?;
        // A symlink into a subdirectory can have a different repository ancestor.
        if project_is_untrusted(&bootstrap, &canonical).await
            || (canonical != self.source_cwd
                && project_is_untrusted(&bootstrap, &self.source_cwd).await)
        {
            return Err(std::io::Error::other(
                "`--worktree` cannot create a checkout from an explicitly untrusted source",
            ));
        }
        Ok(())
    }
}

/// Shared by startup and its background thread request; reports at most once.
struct StartupRecovery {
    root: PathBuf,
    finished: AtomicBool,
}

impl StartupRecovery {
    fn message(&self) -> String {
        format!(
            "Startup did not finish binding a thread to this worktree: {:?}\n\
             The checkout was kept. Inspect it and confirm no session is using it.\n\
             To remove it, run `git worktree remove <checkout-path>` from the source repository,\n\
             replacing <checkout-path> with the path above. Do not use --force.",
            self.root
        )
    }

    fn report(&self) {
        if !self.finished.swap(true, Ordering::Relaxed) {
            restore_terminal_before_fatal_exit();
            let _ = writeln!(std::io::stderr().lock(), "{}", self.message());
        }
    }
}

impl Drop for StartupRecovery {
    fn drop(&mut self) {
        self.report();
    }
}

impl ManagedTuiWorktree {
    pub(crate) fn report_startup_failure(&self) {
        self.recovery.report();
    }
}

async fn latest_thread_cwd(path: Option<PathBuf>, fallback: PathBuf) -> PathBuf {
    let Some(path) = path else { return fallback };
    let (stop, keep_running) = tokio::sync::oneshot::channel::<()>();
    let result = tokio::task::spawn_blocking(move || {
        let reader =
            codex_rollout::open_rollout_seekable_reader(&path, || stop.is_closed()).ok()?;
        let mut scanner = codex_rollout::ReverseJsonlScanner::new(reader).ok()?;
        while let Some(outcome) = scanner.scan_next_rollout_line().ok()? {
            if let codex_rollout::ScanOutcome::Parsed(codex_rollout::RolloutLine {
                item: codex_rollout::RolloutItem::TurnContext(item),
                ..
            }) = outcome
            {
                return Some(item.cwd.into_path_buf());
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(fallback);
    drop(keep_running);
    result
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare(
    cli: &mut Cli,
    source: Config,
    settings: &LocalSettings,
    overrides: &mut ConfigOverrides,
    cli_overrides: Vec<(String, toml::Value)>,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    target: &AppServerTarget,
    arg0_paths: &Arg0DispatchPaths,
    mut source_bundle: CloudConfigBundleLoader,
    embedded_network_policy: &codex_app_server_client::EmbeddedNetworkPolicy,
) -> color_eyre::Result<(Config, CloudConfigBundleLoader, ManagedTuiWorktree)> {
    let mut source_cwd = source.cwd.clone();
    let mut untrusted = source.active_project.is_untrusted();
    if let Some(id_or_name) = cli.fork_session_id.as_deref() {
        let prepared = if should_load_configured_environments(&loader_overrides, target) {
            EnvironmentManager::prepare_from_codex_home(&source.codex_home).await
        } else {
            EnvironmentManager::prepare_from_env().await
        }
        .map_err(std::io::Error::other)?;
        if prepared.default_environment_is_remote() {
            color_eyre::eyre::bail!("`--worktree` is only supported for local sessions");
        }
        let environment = prepared.build(
            Some(ExecServerRuntimeOptions::from_optional_paths(
                arg0_paths.codex_self_exe.clone(),
                arg0_paths.codex_linux_sandbox_exe.clone(),
            )?),
            embedded_network_policy
                .bind(settings.http_client_factory(&source.application_network_policy))
                .with_sensitive_header_protection(),
        )?;
        let mut lookup_target = target.clone();
        let client = Box::pin(start_app_server(
            &mut lookup_target,
            settings,
            arg0_paths.clone(),
            || {
                let mut lookup_config = source.clone();
                lookup_config.analytics_enabled = Some(false);
                Ok(lookup_config)
            },
            cli_overrides.clone(),
            loader_overrides.clone(),
            strict_config,
            source_bundle.clone(),
            codex_feedback::CodexFeedback::new(),
            Arc::new(environment),
            embedded_network_policy.clone(),
            &mut codex_app_server_client::EmbeddedStorage::default(),
        ))
        .await?;
        let mut lookup = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            client,
            lookup_target.thread_params_mode(),
        );
        let resolved = async {
            let target = lookup_session_target_with_app_server(
                crate::resume_picker::SessionPickerAction::Fork,
                &mut lookup,
                &source,
                id_or_name,
            )
            .await?
            .ok_or_else(|| color_eyre::eyre::eyre!("Session not found: {id_or_name}"))?;
            lookup
                .thread_read(target.thread_id, /*include_turns*/ false)
                .await
        }
        .await;
        let shutdown = lookup.shutdown().await;
        let thread = resolved?;
        shutdown?;
        cli.fork_session_id = Some(thread.id);
        if cli.cwd.is_none() {
            let cwd = latest_thread_cwd(thread.path, PathBuf::from(thread.cwd.into_string())).await;
            let cwd = AbsolutePathBuf::from_absolute_path(cwd)?;
            let bootstrap = load_bootstrap_config_or_exit(
                &source.codex_home,
                Some(&cwd),
                cli_overrides.clone(),
                loader_overrides.clone(),
                strict_config,
                CloudConfigBundleLoader::default(),
            )
            .await;
            source_bundle = cloud_config_bundle_for_app_server_target(
                target,
                &bootstrap,
                &source.codex_home,
                embedded_network_policy,
                source_bundle.config_server_resolution(),
            )
            .await?;
            let effective = load_bootstrap_config_or_exit(
                &source.codex_home,
                Some(&cwd),
                cli_overrides.clone(),
                loader_overrides.clone(),
                strict_config,
                source_bundle.clone(),
            )
            .await;
            untrusted = project_is_untrusted(&effective, &cwd).await;
            source_cwd = cwd;
        }
    }
    if untrusted {
        color_eyre::eyre::bail!(
            "`--worktree` cannot create a checkout from an explicitly untrusted source"
        );
    }
    let invocation_cwd = std::env::current_dir()?;
    for path in &mut overrides.additional_writable_roots {
        if path.is_relative() {
            *path = invocation_cwd.join(&*path);
        }
    }
    let host = load_bootstrap_config_or_exit(
        &source.codex_home,
        /*cwd*/ None,
        Vec::new(),
        LoaderOverrides::default(),
        strict_config,
        CloudConfigBundleLoader::default(),
    )
    .await;
    let manager = codex_worktree::WorktreeManager::new(
        codex_worktree::WorktreeSettings::for_cli(
            &source.codex_home,
            host.config_toml.desktop.as_ref(),
        )
        .map_err(std::io::Error::other)?,
    );
    let checkout = manager
        .create(&codex_worktree::CreateWorktree {
            source_cwd: source_cwd.to_path_buf(),
            base: None,
        })
        .map_err(std::io::Error::other)?;
    let recovery = Arc::new(StartupRecovery {
        root: checkout.root.clone(),
        finished: AtomicBool::new(false),
    });
    let managed = ManagedTuiWorktree {
        manager,
        checkout,
        source_cwd,
        recovery,
    };
    let destination = AbsolutePathBuf::from_absolute_path(managed.checkout.cwd.clone())?;
    let bootstrap = load_config_toml_with_layer_stack(
        &source.codex_home,
        Some(&destination),
        cli_overrides.clone(),
        codex_config::ConfigLoadOptions {
            loader_overrides: loader_overrides.clone(),
            strict_config,
            cloud_config_bundle: CloudConfigBundleLoader::default(),
        },
    )
    .await?;
    let bundle = cloud_config_bundle_for_app_server_target(
        target,
        &bootstrap,
        &source.codex_home,
        embedded_network_policy,
        source_bundle.config_server_resolution(),
    )
    .await?;
    managed
        .check_source_policy(
            &cli_overrides,
            &source.codex_home,
            &loader_overrides,
            &bundle,
            strict_config,
        )
        .await?;
    overrides.cwd = Some(managed.checkout.cwd.clone());
    let config = ConfigBuilder::default()
        .cli_overrides(cli_overrides)
        .harness_overrides(overrides.clone())
        .loader_overrides(loader_overrides)
        .cloud_config_bundle(bundle.clone())
        .strict_config(strict_config)
        .build()
        .await?;
    cli.cwd = Some(managed.checkout.cwd.clone());
    Ok((config, bundle, managed))
}

#[cfg(test)]
#[path = "worktree_startup_tests.rs"]
mod tests;
