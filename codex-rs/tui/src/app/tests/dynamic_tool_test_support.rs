use super::App;
use super::AppEvent;
use super::AppServerRequestId;
use super::AppServerSession;

pub(super) fn spawn_approved_task_tool_call(
    app: &App,
    app_server: &AppServerSession,
    request_id: AppServerRequestId,
    params: codex_app_server_protocol::DynamicToolCallParams,
) {
    let request_handle = app_server.request_handle();
    let backend_id = app_server.backend_id();
    let generation = uuid::Uuid::new_v4();
    let mut app_event_tx = app.app_event_tx.for_backend(backend_id);
    // The unversioned recording proxy forwards model/list to the current embedded server.
    app_event_tx.supports_model_provider_selector = true;
    let status_updates = app.dynamic_tool_status_updates.subscribe();
    let mut thread_start_params = crate::app_server_session::thread_start_params_from_config(
        crate::app_server_session::LaunchOverrides::for_session(
            &app.config,
            app_server.thread_params_mode(),
        ),
        &app.config,
        app_server.thread_params_mode(),
        app_server.remote_cwd_override(),
        /*session_start_source*/ None,
    );
    app_server
        .thread_tool_transport()
        .configure(&mut thread_start_params);
    let features = app.config.features.get().clone();
    tokio::spawn(async move {
        let response = crate::dynamic_tools::execute(
            request_handle,
            params,
            thread_start_params,
            features,
            status_updates,
            Some(crate::dynamic_tools::ToolOrigin::AppServer(&app_event_tx)),
        )
        .await;
        app_event_tx.send(AppEvent::DynamicToolCallCompleted {
            backend_id,
            generation,
            request_id,
            response,
        });
    });
}
