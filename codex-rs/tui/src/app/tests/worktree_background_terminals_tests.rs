use super::*;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::ThreadBackgroundTerminalsListResponse;
use pretty_assertions::assert_eq;

#[test]
fn old_local_daemon_worktree_error_suggests_update() -> Result<()> {
    let thread_id = ThreadId::from_string("123e4567-e89b-12d3-a456-426614174000")?;
    let target = AppServerTarget::LocalDaemon {
        allow_embedded_fallback: true,
        endpoint: crate::RemoteAppServerEndpoint::UnixSocket {
            socket_path: AbsolutePathBuf::relative_to_current_dir("codex.sock")?,
        },
    };
    let missing_method = |code, message: &str| {
        Err(TypedRequestError::Server {
            method: "thread/backgroundTerminals/list".to_string(),
            source: JSONRPCErrorError {
                code,
                message: message.to_string(),
                data: None,
            },
        })
    };
    let mut features = codex_features::Features::with_defaults();
    let message = managed_worktree_creation::background_terminals_blocker(
        thread_id,
        missing_method(-32601, "method not found"),
        &target,
        &features,
    )
    .expect("unsupported daemon must block worktree creation");
    let cell = crate::history_cell::new_error_event(message.clone());
    insta::assert_snapshot!(
        lines_to_single_string(&cell.display_lines(/*width*/ 120)),
        @"■ The local Codex service cannot check background terminals. Run `codex app-server daemon update`, then restart Codex."
    );
    assert_eq!(
        managed_worktree_creation::background_terminals_blocker(
            thread_id,
            missing_method(
                -32600,
                "Invalid request: unknown variant `thread/backgroundTerminals/list`"
            ),
            &target,
            &features,
        ),
        Some(message),
    );
    let unavailable = managed_worktree_creation::background_terminals_blocker(
        thread_id,
        missing_method(-32600, "Invalid request: unknown variant `another/method`"),
        &target,
        &features,
    )
    .expect("lookup errors must block the change");
    let cell = crate::history_cell::new_error_event(unavailable.clone());
    insta::assert_snapshot!(
        lines_to_single_string(&cell.display_lines(/*width*/ 120)),
        @"■ Could not check background terminals for thread 123e4567-e89b-12d3-a456-426614174000."
    );
    assert_eq!(
        managed_worktree_creation::background_terminals_blocker(
            thread_id,
            missing_method(-32601, "method not found"),
            &AppServerTarget::Embedded,
            &features,
        ),
        Some(unavailable),
    );
    assert_eq!(
        managed_worktree_creation::background_terminals_blocker(
            thread_id,
            Ok(ThreadBackgroundTerminalsListResponse {
                data: Vec::new(),
                next_cursor: None,
            }),
            &target,
            &features,
        ),
        None,
    );
    features.disable(Feature::DaemonUpdates);
    let message = managed_worktree_creation::background_terminals_blocker(
        thread_id,
        missing_method(-32601, "method not found"),
        &target,
        &features,
    )
    .expect("unsupported daemon must block worktree creation");
    let cell = crate::history_cell::new_error_event(message);
    insta::assert_snapshot!(
        lines_to_single_string(&cell.display_lines(/*width*/ 120)),
        @"■ The local Codex service cannot check background terminals. Contact your administrator to update it."
    );
    Ok(())
}
