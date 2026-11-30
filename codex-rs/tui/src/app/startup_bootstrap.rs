//! Fresh threads use the destination server's model defaults on every connection.
//! Explicit profile launches carry the profile's resolved settings into the first request.

use super::*;
use crate::app_server_session::StartupLaunchChoices;

pub(crate) fn uses_server_owned_fresh_bootstrap(
    selection: &SessionSelection,
    loader_overrides: &LoaderOverrides,
) -> bool {
    matches!(
        selection,
        SessionSelection::StartFresh | SessionSelection::Exit
    ) && loader_overrides.user_config_profile.is_none()
}

pub(super) async fn bootstrap_server_owned_start(
    app_server: &mut AppServerSession,
    config: &mut Config,
    launch_choices: &mut StartupLaunchChoices,
    cli_kv_overrides: &[(String, TomlValue)],
    harness_overrides: &ConfigOverrides,
) -> Result<AppServerBootstrap> {
    let bootstrap = if launch_choices.model.is_none() && launch_choices.effort.is_none() {
        app_server.bootstrap_for_new_thread(config).await
    } else {
        app_server.bootstrap(config).await
    }?;
    apply_managed_new_thread_defaults(
        config,
        app_server.managed_new_thread_defaults(),
        cli_kv_overrides,
        harness_overrides,
    );
    launch_choices.apply_model_defaults(app_server.managed_new_thread_defaults());
    Ok(bootstrap)
}
