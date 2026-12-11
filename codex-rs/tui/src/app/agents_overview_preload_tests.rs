#![cfg(test)]

use super::*;
use crate::app::test_support::make_test_app;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::ThreadParamsMode;
use crate::backend_id::BackendId;
use codex_app_server_client::AppServerClient;
use codex_app_server_client::CloudClient;
use codex_protocol::ThreadId;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn preview_is_scoped_to_owner_and_thread_and_discarded_on_discovery_reset() {
    let mut app = make_test_app().await;
    let owner = BackendId::new();
    let other_owner = BackendId::new();
    let _sessions = [owner, other_owner].map(|id| {
        let (client, commands, events) = CloudClient::channel(/*capacity*/ 1);
        let client = AppServerClient::Cloud(client);
        let session = AppServerSession::new(id, client, ThreadParamsMode::Cloud);
        app.backend_registry.connect(&session);
        (session, commands, events)
    });
    let thread_id = ThreadId::new();
    let frames = FrameRequester::test_dummy();
    let key = PreviewKey {
        thread: owner.thread(thread_id),
        updated_at: 1,
        recency_at: None,
    };
    let cache = &mut app.agents_overview.cloud_previews;
    let mut resource = cache.bind(key, frames.clone(), async { Ok(Vec::new()) });
    resource.ready().await.unwrap();
    let mut target = SessionTarget {
        backend_id: owner,
        thread_id,
        path: None,
        cwd: None,
        history_mode: None,
    };
    let preview =
        |app: &App, target: &SessionTarget| app.cloud_open_preview(target, frames.clone());
    let mut checked = preview(&app, &target).unwrap();
    assert_eq!(checked.snapshot(), None);
    // This synthetic handle has no bound login. Even populated cached history
    // must stay hidden when credential revalidation is unavailable.
    assert!(checked.ready().await.is_err());
    assert_eq!(checked.snapshot(), None);
    target.backend_id = other_owner;
    assert!(preview(&app, &target).is_none());
    target.backend_id = owner;
    target.thread_id = ThreadId::new();
    assert!(preview(&app, &target).is_none());
    target.thread_id = thread_id;
    let mut tui = crate::tui::test_support::make_test_tui().unwrap();
    app.begin_cloud_open(&mut tui, target.clone(), "Saved task".into())
        .unwrap();
    app.agents_overview.cloud_open.as_mut().unwrap().preview = Some(resource);
    app.reset_agents_overview_discovery(owner);
    let opening = app.agents_overview.cloud_open.as_ref().unwrap();
    assert!(opening.preview.is_none());
    assert!(preview(&app, &target).is_none());
}
