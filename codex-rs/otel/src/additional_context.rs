//! Catalog coverage for submitted keys and WorldState sections. Never pass a value or entry here.

use crate::SessionTelemetry;
use crate::events::shared::timestamp;
use crate::targets::OTEL_LOG_ONLY_TARGET;

pub struct AdditionalContextKeyEvent<'a> {
    pub turn_id: &'a str,
    pub slug: &'a str,
    pub getter_enabled: bool,
    pub key: &'a str,
    /// Absent when the catalog has no selection configured, distinct from an empty list.
    pub listed: Option<bool>,
    pub can_defer: bool,
    /// Only submitted entries have an original, pre-truncation value.
    pub submitted_value_bytes: Option<usize>,
}

impl SessionTelemetry {
    pub fn additional_context_key(&self, event: AdditionalContextKeyEvent<'_>) {
        let selection = match event.listed {
            Some(true) => "listed",
            Some(false) => "unlisted",
            None => "missing_list",
        };
        let key_source = if event.submitted_value_bytes.is_some() {
            "additional_context"
        } else {
            "world_state"
        };
        tracing::event!(
            name: "codex.additional_context_key",
            target: OTEL_LOG_ONLY_TARGET,
            tracing::Level::INFO,
            event.name = "codex.additional_context_key",
            event.timestamp = %timestamp(),
            conversation.id = %self.metadata.conversation_id,
            turn.id = event.turn_id,
            user.id = self.metadata.user_id.as_deref(),
            user.account_id = self.metadata.account_id.as_deref(),
            product_sku = self.metadata.product_sku,
            auth_mode = self.metadata.auth_mode.as_deref(),
            session_source = %self.metadata.session_source,
            originator = %self.metadata.originator,
            app.version = self.metadata.app_version,
            client_name = self.metadata.client_name.as_deref(),
            client_version = self.metadata.client_version.as_deref(),
            slug = %event.slug,
            getter_enabled = event.getter_enabled,
            key = event.key,
            selection,
            key_source,
            can_defer = event.can_defer,
            value_bytes = event.submitted_value_bytes,
        );
    }
}
