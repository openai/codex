//! Host skill reads without a ready local executor use the host's sandbox settings.

use super::fallback_host_skill_sandbox;
use crate::session::tests::make_session_and_context;
use codex_file_system::WindowsSandboxSelection;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_sandboxing::SandboxType;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use std::sync::Arc;

#[tokio::test]
async fn host_skill_fallback_uses_the_effective_windows_backend_and_turn_level() {
    let (_, mut turn) = make_session_and_context().await;
    let config = Arc::make_mut(&mut turn.config);
    config.permissions.windows_sandbox_type = SandboxType::None;
    config.prefer_mxc = false;
    turn.windows_sandbox_level = WindowsSandboxLevel::RestrictedToken;
    let windows = PathUri::parse("file:///C:/workspace").expect("Windows host cwd");
    assert_eq!(
        fallback_host_skill_sandbox(&turn, windows.clone()).windows_sandbox_selection,
        WindowsSandboxSelection::RestrictedToken
    );

    Arc::make_mut(&mut turn.config).prefer_mxc = true;
    assert_eq!(
        fallback_host_skill_sandbox(&turn, windows).windows_sandbox_selection,
        WindowsSandboxSelection::Mxc
    );
    let unix = PathUri::parse("file:///workspace").expect("Unix host cwd");
    assert_eq!(
        fallback_host_skill_sandbox(&turn, unix).windows_sandbox_selection,
        WindowsSandboxSelection::Disabled
    );
}
