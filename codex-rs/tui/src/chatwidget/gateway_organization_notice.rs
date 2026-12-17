//! Presents gateway notices without displacing usage or security controls.
//! The app loop owns the notice across thread navigation and saves only explicit dismissal.
use super::ChatWidget;
use crate::app_event::AppEvent;
use crate::bottom_pane::ActionableBanner;
use crate::bottom_pane::SelectionItem;
use crate::gateway_organization_notice::Notice;
use codex_app_server_protocol::DismissOrganizationMessageParams;

const VIEW_ID: &str = "gateway-organization-announcement";

impl ChatWidget {
    pub(crate) fn sync_gateway_organization_notice(
        &mut self,
        notice: Option<&mut Notice>,
    ) -> Option<DismissOrganizationMessageParams> {
        let owns_banner = self.bottom_pane.inline_banner_id() == Some(VIEW_ID);
        let Some(notice) = notice else {
            if owns_banner {
                self.bottom_pane.set_inline_banner(/*banner*/ None);
            }
            return None;
        };
        if owns_banner
            && notice.presented
            && !notice.dismissed
            && self.bottom_pane.inline_banner_lifecycle().1
        {
            notice.dismissed = true;
            self.bottom_pane.set_inline_banner(/*banner*/ None);
            return Some(notice.params.clone());
        }
        if notice.dismissed
            || self.has_applicable_backend_banner()
            || (self.security_setup_presented && !self.bottom_pane.inline_banner_lifecycle().1)
        {
            return None;
        }
        if owns_banner && notice.presented {
            return None;
        }
        // Preserve a security reminder's dismissal before taking its shared slot.
        self.clear_security_setup_banner();
        let body = notice.body.clone();
        self.bottom_pane.set_inline_banner(Some(ActionableBanner {
            title: "Organization announcement".to_string(),
            description: body.clone(),
            actions: vec![SelectionItem {
                name: "Read full announcement".to_string(),
                actions: vec![Box::new(move |tx| {
                    tx.send(AppEvent::OpenOrganizationAnnouncement { body: body.clone() });
                })],
                ..Default::default()
            }],
            view_id: Some(VIEW_ID),
            ..Default::default()
        }));
        notice.presented = true;
        None
    }
}
