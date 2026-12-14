//! Seasonal, local-only Deep Ocean recap. Both entry points use the same player.
//! The invitation belongs to the launching widget, never to a resumed or remote thread.

use super::ChatWidget;
use crate::app_event::AppEvent;
use crate::bottom_pane::ActionableBanner;
use crate::bottom_pane::SelectionItem;
use crate::legacy_core::config::edit::ConfigEdit;
use crate::legacy_core::config::edit::ConfigEditsBuilder;
use crate::tui::Tui;
use chrono::Datelike;
use chrono::Local;
use chrono::NaiveDate;
use codex_app_server_client::AppServerRequestHandle;
use ratatui::style::Stylize;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

#[cfg(any(target_os = "macos", all(windows, target_env = "msvc")))]
mod audio;
#[cfg(not(any(target_os = "macos", all(windows, target_env = "msvc"))))]
mod audio {
    //! Targets without a supported audio device backend play silently.
    pub(super) struct Audio;
    pub(super) async fn prepare(_cues: [f64; 5]) -> std::io::Result<Vec<[f32; 2]>> {
        Ok(Vec::new())
    }
    impl Audio {
        pub(super) fn open(
            _samples: std::sync::Arc<Vec<[f32; 2]>>,
            _enabled: bool,
        ) -> Option<Self> {
            None
        }
        pub(super) fn set_enabled(&self, _enabled: bool) {}
    }
}
mod display;
mod film;
mod history;
mod ocean;
mod player;
#[cfg(any(target_os = "macos", all(windows, target_env = "msvc")))]
mod score;
#[cfg(test)]
#[path = "recap_tests.rs"]
mod tests;
mod tools;

const YEAR: i32 = 2026;

fn in_season(day: NaiveDate) -> bool {
    (day.year() == YEAR && day.month() == 12) || (day.year() == YEAR + 1 && day.month() == 1)
}

fn available() -> bool {
    in_season(Local::now().date_naive())
}

pub(super) enum State {
    Checking(AbortOnDropHandle<()>),
    Offered,
}

#[derive(Debug)]
pub(crate) enum Action {
    Ready { offer: bool },
    Watch,
    Dismiss,
    Replay,
}

impl ChatWidget {
    pub(super) fn year_recap_usage_item(&self, today: NaiveDate) -> Option<SelectionItem> {
        if !in_season(today) || !self.can_watch_year_recap() {
            return None;
        }
        Some(SelectionItem {
            name: format!("Watch {YEAR} recap"),
            description: Some("Your year in Codex".into()),
            actions: vec![Box::new(|tx| tx.send(AppEvent::YearRecap(Action::Replay)))],
            dismiss_on_select: true,
            ..Default::default()
        })
    }

    fn can_watch_year_recap(&self) -> bool {
        self.has_chatgpt_account()
            && self.local_settings.tui.alternate_screen != codex_config::types::AltScreenMode::Never
            && self.has_codex_backend_auth()
            && self.is_session_configured()
            && !self.is_read_only_view()
            && !self.has_provider_error()
            && self
                .remote_connection
                .as_ref()
                .is_none_or(|connection| connection.is_local_daemon)
            // Startup and reconnect set this from the same remote workspace/environment
            // check as playback. Multi-environment threads have no single default cwd.
            && self.local_worktree_operations
            && self
                .default_environment_cwd
                .as_ref()
                .is_none_or(|cwd| cwd.is_server_local)
            && !self.active_side_conversation
            && !self.is_user_turn_pending_or_running()
    }

    fn year_recap_idle(&self) -> bool {
        !self.local_settings.tui.recap_2026_seen
            && self.can_watch_year_recap()
            && !self.security_setup_presented
            && !self.has_applicable_backend_banner()
            && !self.has_pending_submission()
            && !self.has_pending_protected_request()
            && self.no_modal_or_popup_active()
            && self.composer_is_empty()
            && self.bottom_pane.composer_input_enabled()
    }

    pub(crate) fn check_year_recap(&mut self) {
        if !available() || !self.year_recap_idle() || self.config.model_provider_id != "openai" {
            return;
        }
        let tx = self.app_event_tx.clone();
        let home = self.config.codex_home.clone();
        self.year_recap = Some(State::Checking(AbortOnDropHandle::new(tokio::spawn(
            async move {
                // Let immediate input cancel the offer before touching the filesystem.
                tokio::time::sleep(Duration::from_millis(300)).await;
                // Dropping a blocking task's handle alone leaves it walking the archive.
                let cancel = CancellationToken::new();
                let _guard = cancel.clone().drop_guard();
                let check = tokio::task::spawn_blocking(move || {
                    history::should_invite(home.as_ref(), &cancel)
                });
                let offer = matches!(
                    tokio::time::timeout(Duration::from_secs(3), check).await,
                    Ok(Ok(true))
                );
                tx.send(AppEvent::YearRecap(Action::Ready { offer }));
            },
        ))));
    }

    pub(crate) fn cancel_year_recap_check(&mut self) {
        if let Some(State::Checking(task)) = &self.year_recap {
            task.abort();
            self.year_recap = None;
        }
    }

    pub(crate) fn retire_year_recap(&mut self) {
        if let Some(State::Offered) = self.year_recap.take() {
            self.bottom_pane.set_inline_banner(/*banner*/ None);
        }
    }

    fn offer_year_recap(&mut self) {
        self.year_recap = Some(State::Offered);
        self.bottom_pane.set_inline_banner(Some(ActionableBanner {
            title: format!("Your {YEAR} Codex Recap"),
            arrow_navigation: true,
            actions: vec![
                SelectionItem {
                    name: "Watch now".into(),
                    actions: vec![Box::new(|tx| tx.send(AppEvent::YearRecap(Action::Watch)))],
                    ..Default::default()
                },
                SelectionItem {
                    name: format!("Don’t ask again for {YEAR}"),
                    actions: vec![Box::new(|tx| tx.send(AppEvent::YearRecap(Action::Dismiss)))],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }));
    }

    async fn record_year_recap_seen(&mut self) {
        if self.local_settings.tui.recap_2026_seen {
            return;
        }
        let result = ConfigEditsBuilder::new(&self.local_settings.codex_home)
            .with_edits([ConfigEdit::SetPath {
                segments: vec!["tui".into(), "recap_2026_seen".into()],
                value: toml_edit::value(true),
            }])
            .apply()
            .await;
        match result {
            Ok(()) => self.local_settings.tui.recap_2026_seen = true,
            Err(_) => self.add_error_message("Couldn’t save your recap preference.".into()),
        }
    }

    pub(crate) async fn year_recap_action(
        &mut self,
        tui: &mut Tui,
        action: Action,
        server: AppServerRequestHandle,
    ) {
        if !available() || !tui.is_alt_screen_enabled() {
            self.retire_year_recap();
            if matches!(action, Action::Watch | Action::Replay) {
                self.add_error_message(
                    "Year recap requires an alternate screen during December or January.".into(),
                );
            }
            return;
        }
        match action {
            Action::Ready { offer } => {
                if matches!(self.year_recap, Some(State::Checking(_))) {
                    self.year_recap = None;
                    if offer && self.year_recap_idle() {
                        self.offer_year_recap();
                    }
                }
                return;
            }
            Action::Watch | Action::Dismiss => {
                let Some(State::Offered) = self.year_recap.take() else {
                    return;
                };
                let active = self.bottom_pane.inline_banner_lifecycle() == (true, false);
                self.bottom_pane.set_inline_banner(/*banner*/ None);
                if !active {
                    return;
                }
                if !self.year_recap_idle() {
                    if matches!(action, Action::Watch) {
                        self.add_info_message(
                            "Recap unavailable right now. Try again from /usage.".into(),
                            /*hint*/ None,
                        );
                    }
                    return;
                }
                if matches!(action, Action::Dismiss) {
                    self.record_year_recap_seen().await;
                    return;
                }
            }
            Action::Replay => {
                if !self.can_watch_year_recap() {
                    return;
                }
                self.retire_year_recap();
            }
        }
        let hint = match player::run(tui, self, &server).await {
            Ok(player::Outcome::Finished) => "Replay from /usage",
            Ok(player::Outcome::Cancelled) => "Watch later from /usage",
            Ok(player::Outcome::Unavailable(message)) => {
                self.add_info_message(message.into(), /*hint*/ None);
                return;
            }
            Err(err) => {
                tracing::warn!(kind = ?err.kind(), "year recap playback failed");
                self.add_error_message("Couldn’t play your recap. Try again from /usage.".into());
                return;
            }
        };
        self.bottom_pane
            .show_footer_flash(hint.dim().into(), Duration::from_secs(5));
        tui.frame_requester().schedule_frame();
    }
}
