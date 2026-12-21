//! Persist a provider choice on its originating backend, leaving running threads untouched.

use super::App;
use super::AppEvent;
use super::AppServerSession;
use super::BackendId;
use super::Event;
use super::LIST_VIEW;
use super::LOADING_VIEW;
use super::MODEL_LIST_RESTART_HINT;
use super::edit_view;
use super::editor;
use super::loading_with_notice;
use super::progress;
use super::rpc;
use crate::model_catalog::ModelCatalog;
use crate::model_catalog::ProviderChange;
use crate::model_catalog::is_display_rename;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ModelProviderConfigWriteParams;
use codex_app_server_protocol::ProviderSettingsPatch;
use codex_app_server_protocol::WriteStatus;
use std::sync::Arc;
use tokio::sync::watch;

const SAVING_VIEW: &str = "model_provider_saving";

#[derive(derive_more::Debug, Clone)]
pub(crate) enum Write {
    Default {
        id: String,
        name: String,
    },
    #[debug("Settings(..)")]
    Settings(Box<(editor::Draft, ModelProviderConfigWriteParams)>),
}

#[derive(Debug)]
pub(crate) struct Completion {
    backend: BackendId,
    dismissed: watch::Receiver<()>,
    write: Write,
    result: Result<SaveNotice, String>,
}

#[derive(Debug)]
enum SaveNotice {
    Saved(String),
    Selected {
        revision: uuid::Uuid,
        message: String,
    },
    UnconfirmedCreate,
}

impl Write {
    fn affected_catalog(&self) -> Option<&str> {
        let Self::Settings(settings) = self else {
            return None;
        };
        let provider = settings.0.provider.as_ref()?;
        if let ProviderSettingsPatch::CustomGateway(patch) = &settings.1.settings
            && patch.base_url.is_none()
            && patch.env_key.is_none()
            && let Some(name) = &patch.name
            && is_display_rename(&provider.name, name)
        {
            return None;
        }
        Some(&provider.id)
    }

    pub(super) fn start(self, app: &mut App, server: &AppServerSession) {
        let backend = server.backend_id();
        let write = app
            .provider_writes
            .entry(backend)
            .or_insert_with(|| app.model_catalog.provider_write.clone());
        let Ok(mut provider_changed) = write.clone().try_lock_owned() else {
            app.chat_widget
                .add_error_message("A provider change is already saving.".into());
            return;
        };
        let (view, dismissed) = progress(SAVING_VIEW, "Saving model provider…");
        let source = match self {
            Self::Default { .. } => LIST_VIEW,
            Self::Settings(_) => editor::VIEW_ID,
        };
        if !app
            .chat_widget
            .replace_selection_view_if_present(source, view)
        {
            return;
        }
        // Cancel pending requests now, but keep valid rows if the edit is rejected.
        let mut catalogs = Vec::new();
        if let Some(id) = self.affected_catalog() {
            for (_, widget) in app.displayed_backend_editors(backend) {
                widget.cancel_provider_model_requests(id);
                catalogs.push(widget.model_catalog());
            }
            app.model_catalog = app.chat_widget.model_catalog();
        }
        app.chat_widget.sync_model_commands();
        let handle = server.request_handle();
        let scoped = app.chat_widget.model_catalog().provider().is_some();
        let selected = provider_changed
            .selected_provider(server.catalogs.bootstrap_provider.as_deref())
            .map(str::to_owned);
        let tx = app.app_event_tx.clone();
        let offline = app.reconnect.offline;
        tokio::spawn(async move {
            let result = if offline {
                Err("Could not save provider: Reconnect to the app server and try again.".into())
            } else {
                self.run(
                    &handle,
                    &mut provider_changed,
                    &catalogs,
                    scoped,
                    selected.as_deref(),
                )
                .await
            };
            drop(provider_changed);
            tx.send(AppEvent::Provider(Event::Written(Completion {
                backend,
                dismissed,
                write: self,
                result,
            })));
        });
    }

    async fn run(
        &self,
        handle: &AppServerRequestHandle,
        provider_changed: &mut ProviderChange,
        catalogs: &[Arc<ModelCatalog>],
        scoped: bool,
        selected: Option<&str>,
    ) -> Result<SaveNotice, String> {
        match self {
            Self::Settings(settings) => {
                let result = rpc::write_provider(handle, settings.1.clone()).await?;
                // The write succeeded or may have committed. Invalidate before releasing
                // the write lock, even if the completion event never reaches the editor.
                let revision = self.affected_catalog().and_then(|id| {
                    for catalog in catalogs {
                        catalog.clear_provider_models(id);
                    }
                    (selected == Some(id)).then(|| provider_changed.select(id.to_owned(), selected))
                });
                if let rpc::ProviderWrite::Unconfirmed(error) = result {
                    if settings.0.provider.is_none() {
                        return Ok(SaveNotice::UnconfirmedCreate);
                    }
                    return Err(error);
                }
                let message = "Saved provider configuration.".into();
                Ok(match revision {
                    Some(revision) => SaveNotice::Selected { revision, message },
                    None => SaveNotice::Saved(message),
                })
            }
            Self::Default { id, name } => {
                let name = if name.trim().is_empty() {
                    id.as_str()
                } else {
                    name.trim()
                };
                let response = rpc::set_default_provider(handle, id)
                    .await
                    .map_err(|error| match error {
                        TypedRequestError::Server { .. } if rpc::unsupported_method(&error) => {
                            "Update the connected app server to change the default model provider."
                                .into()
                        }
                        TypedRequestError::Server { .. } => {
                            format!("Could not save provider: {error}")
                        }
                        TypedRequestError::Transport { .. }
                        | TypedRequestError::Deserialize { .. } => {
                            // The server may have committed the write before its reply was lost.
                            *provider_changed = ProviderChange::Unconfirmed;
                            format!("Could not confirm whether {name} was saved: {error}")
                        }
                    })?;
                match response.status {
                    WriteStatus::Ok => {
                        let revision = provider_changed.select(id.clone(), selected);
                        // Older servers may ignore modelProvider on model/list.
                        let message = if scoped {
                            format!("New chats will use {name}. Run /new to start one.")
                        } else {
                            format!(
                                "Saved {name} as the default for new chats. {MODEL_LIST_RESTART_HINT}"
                            )
                        };
                        Ok(SaveNotice::Selected { revision, message })
                    }
                    WriteStatus::OkOverridden => {
                        let reason = rpc::override_reason(response);
                        Ok(SaveNotice::Saved(format!("Saved {name}. {reason}")))
                    }
                }
            }
        }
    }
}

impl Completion {
    pub(super) fn finish(self, app: &mut App, backend: BackendId) {
        if backend != self.backend {
            return;
        }
        let present = matches!(self.dismissed.has_changed(), Ok(false));
        if let Ok(SaveNotice::Selected { revision, .. }) = &self.result
            && app.model_catalog.provider_revision() != Some(*revision)
        {
            return;
        }
        app.chat_widget.sync_model_commands();
        if app.model_catalog.provider_may_have_changed()
            || matches!(self.result, Ok(SaveNotice::Selected { .. }))
        {
            app.chat_widget.finish_daybreak_refresh();
            app.chat_widget.dismiss_stale_model_picker();
        }
        match self.result {
            Ok(notice) => {
                let saved = !matches!(notice, SaveNotice::UnconfirmedCreate);
                let message = match notice {
                    SaveNotice::Selected { message, .. } | SaveNotice::Saved(message) => message,
                    SaveNotice::UnconfirmedCreate => {
                        let message = rpc::UNCONFIRMED_CREATE.to_string();
                        app.chat_widget.add_error_message(message.clone());
                        message
                    }
                };
                if saved && !present {
                    app.chat_widget
                        .add_info_message(message.clone(), /*hint*/ None);
                }
                if present {
                    let view = match self.write {
                        Write::Default { .. } => SAVING_VIEW,
                        Write::Settings(_) => {
                            app.chat_widget.dismiss_provider_view(SAVING_VIEW);
                            LIST_VIEW
                        }
                    };
                    reload(app, view, Some(message));
                } else if !reload(app, LIST_VIEW, /*notice*/ None) {
                    // A reopened picker may have started reading before this write committed.
                    reload(app, LOADING_VIEW, /*notice*/ None);
                }
            }
            Err(error) if present => {
                if let Write::Settings(settings) = self.write {
                    let view = edit_view(app, backend, settings.0, Some(error));
                    app.chat_widget
                        .replace_bottom_pane_view_if_present(SAVING_VIEW, view);
                    return;
                }
                app.chat_widget.add_error_message(error.clone());
                reload(app, SAVING_VIEW, Some(error));
            }
            Err(error) => app.chat_widget.add_error_message(error),
        }
    }
}

fn reload(app: &mut App, view_id: &'static str, notice: Option<String>) -> bool {
    let (view, load) = loading_with_notice(notice);
    if app
        .chat_widget
        .replace_selection_view_if_present(view_id, view)
    {
        app.app_event_tx.send(AppEvent::Provider(load));
        return true;
    }
    false
}
