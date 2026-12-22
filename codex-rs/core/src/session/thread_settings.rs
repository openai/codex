//! Handles persistent thread-settings updates and serializes their persistence
//! with checkpoints written directly to storage.

use super::session::Session;
use super::session::SessionSettingsCommit;
use super::session::SessionSettingsUpdate;
use super::step_settings::StepSettingsUpdate;
use crate::WithTurnExtensionData;
use crate::config::ConstraintResult;
use codex_code_mode::normalize_code_mode_identifier;
use codex_history::RolloutItem;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSettingsSnapshot;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::ThreadStoreResult;
use codex_tools::ToolName;
use codex_tools::code_mode_name_for_tool_name;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::SemaphorePermit;

impl Session {
    /// Persist before publishing so a failed write cannot change the running catalog.
    pub(crate) async fn replace_dynamic_tools(
        &self,
        tools: Vec<DynamicToolSpec>,
    ) -> CodexResult<()> {
        if self.tool_policy.dynamic_tools_only {
            return Err(CodexErr::UnsupportedOperation(
                "Dynamic tools are fixed by the startup tool policy.".into(),
            ));
        }
        let _settings_guard = acquire_persistence_lock(self).await;
        if let Some(live_thread) = self.live_thread() {
            let config = self.get_config().await;
            if !config.allow_persistent_dynamic_tool_updates {
                return Err(CodexErr::UnsupportedOperation(
                    "The host has disabled dynamic tool updates for persistent threads.".into(),
                ));
            }
            {
                let mut state = self.state.lock().await;
                if !state.dynamic_tools_write_pending
                    && DynamicToolCatalog(&state.persisted_dynamic_tools)
                        == DynamicToolCatalog(&tools)
                {
                    // Keep the persisted order and undo any temporary resume override.
                    state.session_configuration.dynamic_tools =
                        Arc::clone(&state.persisted_dynamic_tools);
                    return Ok(());
                }
                state.dynamic_tools_write_pending = true;
            }
            let persistence_error = |error: ThreadStoreError| match error {
                ThreadStoreError::Unsupported { .. } => {
                    CodexErr::UnsupportedOperation(error.to_string())
                }
                _ => CodexErr::Fatal(format!("failed to replace dynamic tools: {error}")),
            };
            live_thread
                .append_items(&[RolloutItem::DynamicToolsUpdated {
                    thread_id: self.thread_id(),
                    tools: tools.clone(),
                }])
                .await
                .map_err(persistence_error)?;
            live_thread.flush().await.map_err(persistence_error)?;
        }
        let tools = Arc::from(tools);
        let mut state = self.state.lock().await;
        state.dynamic_tools_write_pending = false;
        state.persisted_dynamic_tools = Arc::clone(&tools);
        state.session_configuration.dynamic_tools = tools;
        Ok(())
    }

    /// Captures and flushes current settings under the shared persistence permit.
    pub(crate) async fn checkpoint_thread_settings(&self) -> ThreadStoreResult<()> {
        let _settings_guard = acquire_persistence_lock(self).await;
        if let Some(live_thread) = self.live_thread() {
            live_thread
                .append_items(&[RolloutItem::EventMsg(applied_event(self).await)])
                .await?;
            live_thread.flush().await?;
        }
        Ok(())
    }
}

/// A borrowed catalog whose equality ignores order when tool names are unambiguous.
struct DynamicToolCatalog<'a>(&'a [DynamicToolSpec]);

impl PartialEq for DynamicToolCatalog<'_> {
    fn eq(&self, other: &Self) -> bool {
        if self.0 == other.0 {
            return true;
        }
        if self.0.len() != other.0.len() {
            return false;
        }

        self.index()
            .is_some_and(|index| other.index() == Some(index))
    }
}

#[derive(Default, PartialEq)]
struct CatalogIndex<'a> {
    namespaces: HashMap<&'a str, &'a str>,
    functions: HashMap<String, (Option<&'a str>, &'a DynamicToolFunctionSpec)>,
}

impl<'a> DynamicToolCatalog<'a> {
    // Code Mode takes the first function with a given normalized name. A reorder
    // can change the winner, so collisions prevent an order-independent comparison.
    fn index(&self) -> Option<CatalogIndex<'a>> {
        let mut catalog = CatalogIndex::default();
        let mut add = |namespace: Option<&'a str>, tool: &'a DynamicToolFunctionSpec| {
            let name = ToolName::new(namespace.map(str::to_owned), &tool.name);
            let key = normalize_code_mode_identifier(&code_mode_name_for_tool_name(&name));
            catalog
                .functions
                .insert(key, (namespace, tool))
                .is_none()
                .then_some(())
        };
        for spec in self.0 {
            match spec {
                DynamicToolSpec::Function(tool) => add(None, tool)?,
                DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
                    name,
                    description,
                    tools,
                }) => {
                    if catalog.namespaces.insert(name, description).is_some() {
                        return None;
                    }
                    for DynamicToolNamespaceTool::Function(tool) in tools {
                        add(Some(name), tool)?;
                    }
                }
            }
        }
        Some(catalog)
    }
}

/// Applies standalone thread settings. The caller holds the persistence permit through notification.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "the active-turn guard makes continuation invalidation atomic with turn admission"
)]
pub(super) async fn update(
    session: &Session,
    overrides: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
    reply_requested: bool,
) -> ConstraintResult<SessionSettingsCommit> {
    let mut updates = prepare_update(overrides, &session.services.selected_capability_roots);
    updates.persist_effort = updates.step_settings.effort.is_some()
        || updates.step_settings.collaboration_mode.is_some();
    updates.host_acceptance_in_reply = reply_requested;
    let commit = session.update_settings(updates).await?;
    let active_turn = session.active_turn.lock().await;
    // A registered running task retains its lineage so it can be recovered after a daemon
    // restart. Reservations and finishing turns have no interrupted work to continue.
    if active_turn
        .as_ref()
        .is_none_or(|active_turn| active_turn.running().is_none())
    {
        session.state.lock().await.last_started_turn_id = None;
    }
    Ok(commit)
}

/// Converts protocol overrides into the internal settings update shape.
pub(super) fn prepare_update(
    overrides: impl Into<WithTurnExtensionData<ThreadSettingsOverrides>>,
    roots: &[SelectedCapabilityRoot],
) -> SessionSettingsUpdate {
    let WithTurnExtensionData {
        request: overrides,
        turn_extension_init,
    } = overrides.into();
    let ThreadSettingsOverrides {
        request_country,
        environments: environment_requests,
        runtime_workspace_roots,
        profile_workspace_roots,
        approval_policy,
        approvals_reviewer,
        sandbox_policy,
        permission_profile,
        active_permission_profile,
        windows_sandbox_level,
        model,
        effort,
        summary,
        service_tier,
        collaboration_mode,
        personality,
        disabled_plugin_ids,
    } = overrides;
    SessionSettingsUpdate {
        turn_extension_init,
        step_settings: StepSettingsUpdate {
            request_country,
            model,
            effort,
            collaboration_mode,
            reasoning_summary: summary,
            service_tier,
            personality,
            approval_policy,
            approvals_reviewer,
        },
        environments: environment_requests.map(|requests| requests.select(roots)),
        runtime_workspace_roots,
        profile_workspace_roots,
        sandbox_policy,
        permission_profile,
        active_permission_profile,
        windows_sandbox_level,
        disabled_plugin_ids,
        ..Default::default()
    }
}

/// Orders checkpoint publication with settings and history writes that must survive replay.
pub(super) async fn acquire_persistence_lock(session: &Session) -> SemaphorePermit<'_> {
    session
        .thread_settings_persistence
        .acquire()
        .await
        .unwrap_or_else(|_| unreachable!("thread settings persistence semaphore is never closed"))
}

/// Keep checkpoint ordering when a history write outlives its caller.
pub(super) async fn acquire_owned_persistence_lock(session: &Session) -> OwnedSemaphorePermit {
    Arc::clone(&session.thread_settings_persistence)
        .acquire_owned()
        .await
        .unwrap_or_else(|_| unreachable!("thread settings persistence semaphore is never closed"))
}

/// Applies persistent settings and emits the resulting thread-owned snapshot.
pub(super) async fn apply_update(
    session: &Session,
    submission_id: String,
    updates: SessionSettingsUpdate,
) -> ConstraintResult<()> {
    let _settings_guard = acquire_persistence_lock(session).await;
    let commit = session.update_settings(updates).await?;
    emit_applied(session, submission_id, commit.snapshot).await;
    Ok(())
}

/// Emits the snapshot published by one successful settings update.
pub(super) async fn emit_applied(
    session: &Session,
    submission_id: String,
    snapshot: ThreadSettingsSnapshot,
) {
    let msg = EventMsg::ThreadSettingsApplied(ThreadSettingsAppliedEvent {
        thread_id: Some(session.thread_id()),
        thread_settings: snapshot,
    });
    session
        .send_event_raw_without_materializing_rollout(Event {
            id: submission_id,
            msg,
        })
        .await;
}

/// Builds a current thread-owned snapshot for storage checkpoints.
pub(super) async fn applied_event(session: &Session) -> EventMsg {
    EventMsg::ThreadSettingsApplied(ThreadSettingsAppliedEvent {
        thread_id: Some(session.thread_id()),
        thread_settings: session.thread_settings_snapshot().await,
    })
}
