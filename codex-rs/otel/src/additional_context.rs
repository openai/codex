//! Catalog coverage for submitted keys and WorldState sections. Never pass a value or entry here.

use crate::ADDITIONAL_CONTEXT_VALUE_BYTES_BUCKETS;
use crate::SessionTelemetry;
use crate::WORLD_STATE_BYTE_COUNT_METRIC;
use crate::events::shared::timestamp;
use crate::targets::OTEL_LOG_ONLY_TARGET;
use crate::targets::OTEL_TRACE_SAFE_TARGET;

/// Coverage and rendered size of one registered WorldState section.
pub struct WorldStateKeyEvent<'a> {
    pub turn_id: &'a str,
    pub key: &'static str,
    pub slug: &'a str,
    pub listed: Option<bool>,
    pub getter_enabled: bool,
    pub can_defer: bool,
    pub byte_count: usize,
}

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

fn catalog_membership(listed: Option<bool>) -> &'static str {
    match listed {
        Some(true) => "listed",
        Some(false) => "unlisted",
        None => "missing_list",
    }
}

impl SessionTelemetry {
    pub fn world_state_telemetry_enabled(&self) -> bool {
        self.metrics.is_some()
            || tracing::enabled!(target: OTEL_TRACE_SAFE_TARGET, tracing::Level::INFO)
    }

    /// Only for registered section IDs. Submitted keys must never reach this target or metric.
    pub fn world_state_key(&self, event: WorldStateKeyEvent<'_>) {
        let delivery = if event.getter_enabled && event.can_defer && event.listed != Some(true) {
            "deferred"
        } else {
            "eager"
        };
        tracing::event!(
            name: "codex.additional_context_key",
            target: OTEL_TRACE_SAFE_TARGET,
            tracing::Level::INFO,
            event.name = "codex.additional_context_key",
            event.timestamp = %timestamp(),
            thread_id = %self.metadata.conversation_id,
            turn_id = event.turn_id,
            product_sku = self.metadata.product_sku,
            originator = %self.metadata.originator,
            slug = event.slug,
            key_source = "world_state",
            key = event.key,
            catalog_membership = catalog_membership(event.listed),
            getter_enabled = event.getter_enabled,
            can_defer = event.can_defer,
            delivery,
            byte_count = event.byte_count,
        );
        // A retained section with no update still has coverage, but contributes no size sample.
        if event.byte_count > 0 {
            self.histogram_with_boundaries(
                WORLD_STATE_BYTE_COUNT_METRIC,
                i64::try_from(event.byte_count).unwrap_or(i64::MAX),
                ADDITIONAL_CONTEXT_VALUE_BYTES_BUCKETS.as_slice(),
                &[("key", event.key), ("delivery", delivery)],
            );
        }
    }

    pub fn additional_context_key(&self, event: AdditionalContextKeyEvent<'_>) {
        let selection = catalog_membership(event.listed);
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
