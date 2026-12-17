#![cfg(test)]

use super::*;
use crate::gateway_organization_notice::Notice;
use codex_app_server_protocol::DismissOrganizationMessageParams;

#[tokio::test]
async fn informational_notice() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(Some("test-model-a")).await;
    let params = DismissOrganizationMessageParams {
        scope_id: "gateway-employee".into(),
        message_id: "announcement-1".into(),
    };
    let mut notice = Notice {
        params: params.clone(),
        body: "Do not submit customer secrets.\nUse the approved company tools.".into(),
        presented: false,
        dismissed: false,
    };
    assert_eq!(
        chat.sync_gateway_organization_notice(Some(&mut notice)),
        None
    );
    insta::assert_snapshot!(normalize_snapshot_paths(render_bottom_popup(
        &chat, /*width*/ 70
    )));
    assert_eq!(
        chat.sync_gateway_organization_notice(Some(&mut notice)),
        None
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
    assert!(
        matches!(events.try_recv(), Ok(AppEvent::OpenOrganizationAnnouncement { body }) if body == notice.body)
    );
    assert_eq!(
        chat.sync_gateway_organization_notice(Some(&mut notice)),
        None
    );
    chat.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        chat.sync_gateway_organization_notice(Some(&mut notice)),
        Some(params)
    );
    assert!(!render_bottom_popup(&chat, /*width*/ 70).contains("Organization announcement"));
    // The owning app keeps dismissal when thread navigation recreates the widget.
    let (mut replacement, _events, _ops) = make_chatwidget_manual(Some("test-model-a")).await;
    assert_eq!(
        replacement.sync_gateway_organization_notice(Some(&mut notice)),
        None
    );
    assert!(!render_bottom_popup(&replacement, /*width*/ 70).contains("Organization announcement"));
}
