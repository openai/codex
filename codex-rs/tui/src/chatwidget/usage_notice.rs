//! Quota notices for rolling windows and provider monthly spend.
//! Sparse turns retain omitted windows. For independent providers they also confirm recovery.
//! Details target half the composer gap; the shortest notice may use its full width.

use super::ChatWidget;
use super::rate_limits::RateLimitSnapshotSource;
use super::rate_limits::is_approximate_window;
use super::rate_limits::limit_label_for_window;
use crate::clock_format::ClockFormat;
use crate::footer_hint::first_fitting_line;
use chrono::DateTime;
use chrono::Local;
use codex_app_server_protocol::CreditsSnapshot;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_app_server_protocol::RateLimitWindow;
use codex_protocol::account::PlanType;
use ratatui::text::Line;

const SPEND_LIMIT_WARNING_THRESHOLDS: [i32; 2] = [70, 85];

pub(super) fn warnings_hidden() -> bool {
    #[cfg(test)]
    if crate::test_support::HIDE_USAGE_LIMIT_WARNINGS
        .try_get()
        .is_ok()
    {
        return true;
    }
    codex_statsig::Gate::new("codex-app-hide-usage-limit-warnings").is_enabled()
}

#[derive(Default)]
pub(super) struct UsageNoticeState {
    primary: Option<RateLimitWindow>,
    secondary: Option<RateLimitWindow>,
    spend_warning: Option<SpendWarning>,
    // A retained chat keeps its own percentage and reset time when focus moves.
    pub(super) spend_notice: Option<(i32, i64)>,
    plan_type: Option<PlanType>,
    credits: Option<CreditsSnapshot>,
    turn_only: bool,
    latest_read_id: u64,
    stale_through: Option<u64>,
    pub(super) applying_stale_read: bool,
}

/// Keep the highest warning across chats for the same provider, limit, and billing period.
struct SpendWarning {
    provider_id: String,
    resets_at: i64,
    limit: String,
    threshold: i32,
}

impl UsageNoticeState {
    fn line(
        &self,
        width: u16,
        now: DateTime<Local>,
        clock_format: ClockFormat,
    ) -> Option<Line<'static>> {
        let rolling = self.current();
        let spend_limit = self
            .spend_notice
            .filter(|(_, resets_at)| *resets_at > now.timestamp());
        // Both can be active when the provider also sends rolling limits on inference turns.
        let (label, used_percent, resets_at, turn_only) = match (spend_limit, rolling) {
            (Some((used, reset)), ref rolling)
                if rolling
                    .as_ref()
                    .is_none_or(|(window, _)| used >= window.used_percent) =>
            {
                ("monthly spend".to_owned(), used, Some(reset), false)
            }
            (_, Some((window, secondary))) => (
                limit_label_for_window(window.window_duration_mins, secondary),
                window.used_percent,
                window.resets_at,
                self.turn_only,
            ),
            (_, None) => return None,
        };
        // Percentages are rounded by the protocol; 100% alone does not prove a hard stop.
        let remaining = if used_percent >= 100 {
            "<1%".to_string()
        } else {
            format!("{}%", 100 - used_percent)
        };
        let emphasis = if used_percent >= 95 { "only " } else { "" };
        let summary = format!("⚠ {label} limit: {emphasis}{remaining} left");
        let reset = resets_at
            .and_then(|timestamp| DateTime::from_timestamp(timestamp, /*nsecs*/ 0))
            .filter(|reset| *reset > now)
            .map(|reset| {
                format!(
                    " · resets at {}",
                    crate::status::format_reset_timestamp(
                        reset.with_timezone(&Local),
                        now,
                        clock_format
                    )
                )
            })
            .unwrap_or_default();
        let mut style = crate::style::warning_notice_style();
        if used_percent >= 90 {
            style = style.bold();
        }
        let compact = Line::from(format!("⚠ {label} {remaining} left"));
        // Prefer half the row, but keep a complete warning on narrow terminals.
        let notice_width = (usize::from(width) / 2)
            .max(compact.width())
            .min(usize::from(width)) as u16;
        let hint = if turn_only { "" } else { " · /status" };
        let line = first_fitting_line(
            [
                Line::from(format!("{summary}{reset}{hint}")),
                Line::from(format!("{summary}{hint}")),
                Line::from(summary),
                compact,
            ],
            notice_width,
        );
        (!line.spans.is_empty()).then_some(line.style(style))
    }

    pub(super) fn update(
        &mut self,
        snapshot: &RateLimitSnapshot,
        source: RateLimitSnapshotSource,
        plan_type: Option<PlanType>,
    ) -> bool {
        if matches!(source, RateLimitSnapshotSource::AccountUsage) && self.applying_stale_read {
            return false;
        }
        let previous = self.current();
        self.turn_only = matches!(source, RateLimitSnapshotSource::ProviderTurn);
        let rolling = !matches!(source, RateLimitSnapshotSource::AccountUsage);
        if rolling {
            self.stale_through = Some(self.latest_read_id);
        }
        self.plan_type = snapshot.plan_type.or(self.plan_type).or(plan_type);
        for (current, incoming) in [
            (&mut self.primary, &snapshot.primary),
            (&mut self.secondary, &snapshot.secondary),
        ] {
            if !rolling {
                *current = incoming.clone();
                continue;
            }
            let Some(incoming) = incoming else {
                continue;
            };
            let mut window = incoming.clone();
            if let Some(previous) = current {
                window.window_duration_mins = window
                    .window_duration_mins
                    .or(previous.window_duration_mins);
                window.resets_at = window.resets_at.or(previous.resets_at);
                let threshold = warning_threshold(self.plan_type, window.window_duration_mins);
                if !self.turn_only
                    && previous.used_percent >= threshold
                    && window.used_percent < threshold
                {
                    continue;
                }
            }
            *current = Some(window);
        }
        if !rolling || snapshot.credits.is_some() {
            self.credits = snapshot.credits.clone();
        }
        self.current() != previous
    }

    /// Select the lowest remaining capacity and whether it is the secondary window.
    pub(super) fn current(&self) -> Option<(RateLimitWindow, bool)> {
        if self
            .credits
            .as_ref()
            .is_some_and(|credits| credits.unlimited || credits.has_credits)
        {
            return None;
        }
        // max_by_key chooses the last equal entry, giving the primary window priority.
        [(&self.secondary, true), (&self.primary, false)]
            .into_iter()
            .filter_map(|(window, secondary)| Some((window.as_ref()?, secondary)))
            .filter(|(window, _)| {
                window.used_percent
                    >= warning_threshold(self.plan_type, window.window_duration_mins)
            })
            .max_by_key(|(window, _)| window.used_percent)
            .map(|(window, secondary)| (window.clone(), secondary))
    }
}

pub(super) fn warning_threshold(plan_type: Option<PlanType>, window_minutes: Option<i64>) -> i32 {
    if matches!(plan_type, Some(PlanType::Plus | PlanType::Team))
        && window_minutes.is_some_and(|minutes| {
            is_approximate_window(minutes, /*expected_minutes*/ 5 * 60)
        })
    {
        50
    } else {
        75
    }
}

impl ChatWidget {
    /// Only the history of announced thresholds follows focus between chats on one provider.
    pub(crate) fn inherit_provider_spend_warning(&mut self, previous: &mut Self) {
        if let Some(warning) = previous.usage_notice_state.spend_warning.take() {
            self.usage_notice_state.spend_warning = Some(warning);
        }
    }

    pub(super) fn update_provider_spend_warning(
        &mut self,
        snapshot: &RateLimitSnapshot,
        details: &str,
    ) {
        let now = Local::now().timestamp();
        let Some(limit) = snapshot.individual_limit.as_ref().filter(|limit| {
            limit.unit == codex_app_server_protocol::SpendControlUnit::Usd
                && limit.limit != "unlimited"
                && limit.limit.bytes().any(|b| matches!(b, b'1'..=b'9'))
                && limit.resets_at > now
        }) else {
            self.usage_notice_state.spend_warning = None;
            if self.usage_notice_state.spend_notice.take().is_some() {
                self.request_redraw();
            }
            return;
        };
        let provider_id = self.quota_provider_id().to_owned();
        let warning = &mut self.usage_notice_state.spend_warning;
        if warning.as_ref().is_some_and(|state| {
            state.provider_id != provider_id
                || state.resets_at != limit.resets_at
                || state.limit != limit.limit
        }) {
            *warning = None;
        }
        let used = 100 - limit.remaining_percent.clamp(/*min*/ 0, /*max*/ 100);
        let threshold = SPEND_LIMIT_WARNING_THRESHOLDS
            .into_iter()
            .rfind(|threshold| used >= *threshold)
            .filter(|_| snapshot.spend_control_reached != Some(true));
        let notice = threshold.map(|_| (used, limit.resets_at));
        let changed = self.usage_notice_state.spend_notice != notice;
        self.usage_notice_state.spend_notice = notice;
        if let Some(threshold) = threshold
            && warning
                .as_ref()
                .is_none_or(|state| threshold > state.threshold)
            && !warnings_hidden()
        {
            *warning = Some(SpendWarning {
                provider_id,
                resets_at: limit.resets_at,
                limit: limit.limit.clone(),
                threshold,
            });
            let percentage = if used == 100 {
                ">99%".to_owned()
            } else {
                format!("{used}%")
            };
            let warning =
                format!("Monthly spend is at {percentage} ({details}). Run /status for details.");
            self.add_to_history(crate::history_cell::new_visible_warning_event(warning));
        }
        if changed {
            self.request_redraw();
        }
    }

    pub(crate) fn usage_notice(&self, width: u16) -> Option<Line<'static>> {
        if self.has_applicable_backend_banner()
            || self.codex_rate_limit_reached_type.is_some()
            || self.codex_spend_control_reached == Some(true)
        {
            return None;
        }
        self.usage_notice_state
            .line(width, Local::now(), self.clock_format)
            .filter(|_| !warnings_hidden())
    }

    pub(crate) fn start_usage_notice_read(&mut self, request_id: u64) {
        self.usage_notice_state.latest_read_id = request_id;
    }

    pub(crate) fn apply_usage_notice_read(&mut self, request_id: u64) {
        // A newer failed read does not invalidate an older successful one. Only rolling
        // updates received since that read began make it too old to confirm recovery.
        self.usage_notice_state.applying_stale_read = self
            .usage_notice_state
            .stale_through
            .is_some_and(|id| request_id <= id);
    }
}

#[cfg(test)]
#[path = "usage_notice_tests.rs"]
mod tests;
