//! Rate-limit and credits display shaping for status surfaces.
//!
//! This module maps `RateLimitSnapshot` protocol payloads into display-oriented rows that the TUI
//! can render in `/status` and status-line contexts without duplicating formatting logic.
//!
//! The key contract is that time-sensitive values are interpreted relative to a caller-provided
//! capture timestamp so stale detection and reset labels remain coherent for a given draw cycle.
use crate::chatwidget::fallback_limit_label;
use crate::chatwidget::limit_label_for_window;
use crate::clock_format::ClockFormat;
use crate::text_formatting::capitalize_first;

use super::format::StatusFieldId;
use super::helpers::format_reset_timestamp;
use chrono::DateTime;
use chrono::Duration as ChronoDuration;
use chrono::Local;
use chrono::Utc;
use codex_app_server_protocol::CreditsSnapshot as CoreCreditsSnapshot;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_app_server_protocol::RateLimitWindow;
use codex_app_server_protocol::SpendControlLimitSnapshot as CoreSpendControlLimitSnapshot;
use codex_app_server_protocol::SpendControlUnit;
use codex_protocol::num_format::format_with_separators;

const STATUS_LIMIT_BAR_SEGMENTS: usize = 20;
const STATUS_LIMIT_BAR_FILLED: &str = "█";
const STATUS_LIMIT_BAR_EMPTY: &str = "░";

#[derive(Debug, Clone)]
pub(crate) struct StatusRateLimitRow {
    pub field_id: Option<StatusFieldId>,
    /// Human-readable row label, such as `"5h limit"`, `"Monthly limit"`, or `"Credits"`.
    pub label: String,
    /// Value payload for the row.
    pub value: StatusRateLimitValue,
}

/// Display value variants for a single rate-limit row.
#[derive(Debug, Clone)]
pub(crate) enum StatusRateLimitValue {
    /// Percent-based usage window with optional reset timestamp text.
    Window {
        /// Percent of the window that has been consumed.
        percent_used: f64,
        less_than_one_percent_left: bool,
        /// Localized reset string, or `None` when unknown.
        resets_at: Option<String>,
        /// Optional detail line rendered beneath the progress bar.
        details: Option<String>,
    },
    /// Plain text value used for non-window rows.
    Text(String),
}

/// Availability state for rate-limit data shown in status output.
#[derive(Debug, Clone)]
pub(crate) enum StatusRateLimitData {
    /// Snapshot data is recent enough for normal rendering.
    Available(Vec<StatusRateLimitRow>),
    /// Snapshot data exists but is older than the staleness threshold.
    Stale(Vec<StatusRateLimitRow>),
    /// The refresh completed, but the response did not include displayable usage data.
    Unavailable,
    /// No snapshot data is currently available.
    Missing,
}

/// Maximum age before a snapshot is considered stale in status output.
pub(crate) const RATE_LIMIT_STALE_THRESHOLD_MINUTES: i64 = 15;

/// Display-friendly representation of one usage window from a snapshot.
#[derive(Debug, Clone)]
pub(crate) struct RateLimitWindowDisplay {
    pub captured_at: DateTime<Local>,
    /// Percent used for the window.
    pub used_percent: f64,
    /// Unix time from the server, before formatting for the local clock.
    pub resets_at_unix: Option<i64>,
    /// Human-readable local reset time.
    pub resets_at: Option<String>,
    /// Window length in minutes when provided by the server.
    pub window_minutes: Option<i64>,
}

impl RateLimitWindowDisplay {
    fn from_window(
        window: &RateLimitWindow,
        captured_at: DateTime<Local>,
        clock_format: ClockFormat,
    ) -> Self {
        let resets_at_utc = window
            .resets_at
            .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
            .map(|dt| dt.with_timezone(&Local));
        let resets_at =
            resets_at_utc.map(|dt| format_reset_timestamp(dt, captured_at, clock_format));

        Self {
            captured_at,
            used_percent: f64::from(window.used_percent),
            resets_at_unix: window.resets_at,
            resets_at,
            window_minutes: window.window_duration_mins,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RateLimitSnapshotDisplay {
    /// Canonical limit identifier (for example: `codex` or `codex_other`).
    pub limit_id: String,
    /// Display name used in model-specific headings.
    pub limit_name: String,
    /// Optional normal model associated with this account-read quota alias.
    pub normal_model_slug: Option<String>,
    /// Local timestamp representing when this display snapshot was captured.
    pub captured_at: DateTime<Local>,
    /// Primary usage window.
    pub primary: Option<RateLimitWindowDisplay>,
    /// Secondary usage window.
    pub secondary: Option<RateLimitWindowDisplay>,
    /// Optional credits metadata when available.
    pub credits: Option<CreditsSnapshotDisplay>,
    /// Effective monthly limit, in workspace credits or provider currency.
    pub individual_limit: Option<SpendControlLimitSnapshotDisplay>,
}

/// Display-ready credits state extracted from protocol snapshots.
#[derive(Debug, Clone)]
pub(crate) struct CreditsSnapshotDisplay {
    /// Whether credits tracking is enabled for the account.
    pub has_credits: bool,
    /// Whether the account has unlimited credits.
    pub unlimited: bool,
    /// Raw balance text as provided by the backend.
    pub balance: Option<String>,
}

/// Display-ready effective monthly limit extracted from spend controls.
#[derive(Debug, Clone)]
pub(crate) struct SpendControlLimitSnapshotDisplay {
    /// Local timestamp representing when this monthly usage value was captured.
    pub captured_at: DateTime<Local>,
    pub percent_remaining: Option<f64>,
    pub details: String,
    pub label: &'static str,
    pub less_than_one_percent_left: bool,
    pub resets_at: Option<String>,
}

/// Converts a protocol snapshot into UI-friendly display data.
///
/// Pass the timestamp from the same observation point as `snapshot`; supplying a significantly
/// older or newer `captured_at` can produce misleading reset labels and stale classification.
#[cfg(test)]
pub(crate) fn rate_limit_snapshot_display(
    snapshot: &RateLimitSnapshot,
    captured_at: DateTime<Local>,
) -> RateLimitSnapshotDisplay {
    rate_limit_snapshot_display_for_limit(
        snapshot,
        "codex".to_string(),
        captured_at,
        ClockFormat::TwentyFourHour,
    )
}

pub(crate) fn rate_limit_snapshot_display_for_limit(
    snapshot: &RateLimitSnapshot,
    limit_name: String,
    captured_at: DateTime<Local>,
    clock_format: ClockFormat,
) -> RateLimitSnapshotDisplay {
    RateLimitSnapshotDisplay {
        limit_id: snapshot.limit_id.clone().unwrap_or_else(|| "codex".into()),
        normal_model_slug: snapshot.normal_model_slug.clone(),
        limit_name,
        captured_at,
        primary: snapshot
            .primary
            .as_ref()
            .map(|window| RateLimitWindowDisplay::from_window(window, captured_at, clock_format)),
        secondary: snapshot
            .secondary
            .as_ref()
            .map(|window| RateLimitWindowDisplay::from_window(window, captured_at, clock_format)),
        credits: snapshot.credits.as_ref().map(CreditsSnapshotDisplay::from),
        individual_limit: snapshot.individual_limit.as_ref().and_then(|limit| {
            SpendControlLimitSnapshotDisplay::from_limit(
                limit,
                snapshot.spend_control_reached,
                captured_at,
                clock_format,
            )
        }),
    }
}

impl From<&CoreCreditsSnapshot> for CreditsSnapshotDisplay {
    fn from(value: &CoreCreditsSnapshot) -> Self {
        Self {
            has_credits: value.has_credits,
            unlimited: value.unlimited,
            balance: value.balance.clone(),
        }
    }
}

impl SpendControlLimitSnapshotDisplay {
    fn from_limit(
        value: &CoreSpendControlLimitSnapshot,
        reached: Option<bool>,
        captured_at: DateTime<Local>,
        clock_format: ClockFormat,
    ) -> Option<Self> {
        let amount = |raw: &str| match value.unit {
            SpendControlUnit::Credit => format_credit_amount(raw),
            SpendControlUnit::Usd => format_usd_amount(raw),
        };
        let used = amount(&value.used)?;
        let (label, suffix) = match value.unit {
            SpendControlUnit::Credit => ("Monthly credit limit", " credits"),
            SpendControlUnit::Usd => ("Monthly spend", ""),
        };
        let less_than_one_percent_left = value.remaining_percent == 0 && reached == Some(false);
        let (percent_remaining, details) = if value.limit == "unlimited" {
            (None, format!("{used}{suffix} used · No limit"))
        } else {
            let limit = amount(&value.limit)?;
            let details =
                if value.unit == SpendControlUnit::Usd && reached == Some(false) && used == limit {
                    format!("<$0.01 left of {limit}")
                } else {
                    format!("{used} of {limit}{suffix} used")
                };
            (
                Some(f64::from(value.remaining_percent.clamp(0, 100))),
                details,
            )
        };
        Some(Self {
            captured_at,
            percent_remaining,
            details,
            label,
            less_than_one_percent_left,
            resets_at: DateTime::<Utc>::from_timestamp(value.resets_at, 0).map(|dt| {
                format_reset_timestamp(dt.with_timezone(&Local), captured_at, clock_format)
            }),
        })
    }
}

/// Builds display rows from a snapshot and marks stale data by capture age.
///
/// Callers should pass `Local::now()` for `now` at render time; using a cached timestamp can make
/// fresh data appear stale or prevent stale warnings from appearing.
pub(crate) fn compose_rate_limit_data(
    snapshot: Option<&RateLimitSnapshotDisplay>,
    now: DateTime<Local>,
) -> StatusRateLimitData {
    match snapshot {
        Some(snapshot) => compose_rate_limit_data_many(std::slice::from_ref(snapshot), now),
        None => StatusRateLimitData::Missing,
    }
}

pub(crate) fn compose_rate_limit_data_many(
    snapshots: &[RateLimitSnapshotDisplay],
    now: DateTime<Local>,
) -> StatusRateLimitData {
    if snapshots.is_empty() {
        return StatusRateLimitData::Missing;
    }

    let mut rows = Vec::with_capacity(snapshots.len().saturating_mul(3));
    let mut stale = false;

    // Show ordinary plan usage before model-specific quotas, regardless of backend bucket IDs.
    let mut ordered_snapshots = snapshots.iter().collect::<Vec<_>>();
    ordered_snapshots.sort_by_key(|snapshot| !snapshot.limit_name.eq_ignore_ascii_case("codex"));
    for snapshot in ordered_snapshots {
        let credit_value = snapshot.credits.as_ref().and_then(credit_status_value);
        // Metadata-only buckets have no visible values and should not leave an empty heading.
        if snapshot.primary.is_none()
            && snapshot.secondary.is_none()
            && credit_value.is_none()
            && snapshot.individual_limit.is_none()
        {
            continue;
        }
        stale |= now.signed_duration_since(snapshot.captured_at)
            > ChronoDuration::minutes(RATE_LIMIT_STALE_THRESHOLD_MINUTES);
        stale |= snapshot
            .individual_limit
            .as_ref()
            .map(|limit| {
                now.signed_duration_since(limit.captured_at)
                    > ChronoDuration::minutes(RATE_LIMIT_STALE_THRESHOLD_MINUTES)
            })
            .unwrap_or(false);

        let limit_bucket_label = crate::model_catalog::model_display_name(&snapshot.limit_name);
        let show_limit_prefix = !limit_bucket_label.eq_ignore_ascii_case("codex");
        let primary_label = snapshot
            .primary
            .as_ref()
            .map(|window| {
                limit_label_for_window(window.window_minutes, /*is_secondary*/ false)
            })
            .map(|label| capitalize_first(&label));
        let secondary_label = snapshot
            .secondary
            .as_ref()
            .map(|window| limit_label_for_window(window.window_minutes, /*is_secondary*/ true))
            .map(|label| capitalize_first(&label));
        let window_count =
            usize::from(snapshot.primary.is_some()) + usize::from(snapshot.secondary.is_some());
        let combine_non_codex_single_limit = show_limit_prefix && window_count == 1;

        let monthly_only =
            window_count == 0 && credit_value.is_none() && snapshot.individual_limit.is_some();
        if show_limit_prefix && !combine_non_codex_single_limit && !monthly_only {
            rows.push(StatusRateLimitRow {
                field_id: None,
                label: format!("{limit_bucket_label} limit"),
                value: StatusRateLimitValue::Text(String::new()),
            });
        }

        if let Some(primary) = snapshot.primary.as_ref() {
            let label = if combine_non_codex_single_limit {
                format!(
                    "{} {} limit",
                    limit_bucket_label,
                    primary_label.clone().unwrap_or_else(|| capitalize_first(
                        fallback_limit_label(/*is_secondary*/ false)
                    ))
                )
            } else {
                format!(
                    "{} limit",
                    primary_label.clone().unwrap_or_else(|| capitalize_first(
                        fallback_limit_label(/*is_secondary*/ false)
                    ))
                )
            };
            rows.push(StatusRateLimitRow {
                field_id: Some(StatusFieldId::Primary(
                    snapshot.limit_id.clone(),
                    primary.window_minutes,
                )),
                label,
                value: StatusRateLimitValue::Window {
                    percent_used: primary.used_percent,
                    less_than_one_percent_left: false,
                    resets_at: primary.resets_at.clone(),
                    details: None,
                },
            });
        }

        if let Some(secondary) = snapshot.secondary.as_ref() {
            let label = if combine_non_codex_single_limit {
                format!(
                    "{} {} limit",
                    limit_bucket_label,
                    secondary_label.clone().unwrap_or_else(|| capitalize_first(
                        fallback_limit_label(/*is_secondary*/ true)
                    ))
                )
            } else {
                format!(
                    "{} limit",
                    secondary_label.clone().unwrap_or_else(|| capitalize_first(
                        fallback_limit_label(/*is_secondary*/ true)
                    ))
                )
            };
            rows.push(StatusRateLimitRow {
                field_id: Some(StatusFieldId::Secondary(
                    snapshot.limit_id.clone(),
                    secondary.window_minutes,
                )),
                label,
                value: StatusRateLimitValue::Window {
                    percent_used: secondary.used_percent,
                    less_than_one_percent_left: false,
                    resets_at: secondary.resets_at.clone(),
                    details: None,
                },
            });
        }

        if let Some(value) = credit_value {
            rows.push(StatusRateLimitRow {
                field_id: Some(StatusFieldId::Credits(snapshot.limit_id.clone())),
                label: "Credits".to_string(),
                value: StatusRateLimitValue::Text(value),
            });
        }
        if let Some(individual_limit) = snapshot.individual_limit.as_ref() {
            let details = &individual_limit.details;
            let value = match individual_limit.percent_remaining {
                Some(percent_remaining) => StatusRateLimitValue::Window {
                    percent_used: 100.0 - percent_remaining,
                    less_than_one_percent_left: individual_limit.less_than_one_percent_left,
                    resets_at: individual_limit.resets_at.clone(),
                    details: Some(details.clone()),
                },
                None => {
                    let reset = individual_limit
                        .resets_at
                        .as_ref()
                        .map(|at| format!(" (resets {at})"))
                        .unwrap_or_default();
                    StatusRateLimitValue::Text(format!("{details}{reset}"))
                }
            };
            rows.push(StatusRateLimitRow {
                field_id: Some(StatusFieldId::Monthly(snapshot.limit_id.clone())),
                label: individual_limit.label.to_owned(),
                value,
            });
        }
    }

    if rows.is_empty() {
        StatusRateLimitData::Unavailable
    } else if stale {
        StatusRateLimitData::Stale(rows)
    } else {
        StatusRateLimitData::Available(rows)
    }
}

/// Renders a fixed-width progress bar from remaining percentage.
///
/// This function expects a remaining value in the `0..=100` range and clamps out-of-range input.
/// Passing a used percentage by mistake will invert the bar and mislead users.
pub(crate) fn render_status_limit_progress_bar(percent_remaining: f64) -> String {
    render_limit_progress_bar(percent_remaining, STATUS_LIMIT_BAR_SEGMENTS)
}

/// Shared bar geometry for the status card and compact composer usage indicators.
pub(crate) fn render_limit_progress_bar(percent_remaining: f64, segments: usize) -> String {
    let ratio = (percent_remaining / 100.0).clamp(0.0, 1.0);
    let filled = (ratio * segments as f64).round() as usize;
    let filled = filled.min(segments);
    let empty = segments.saturating_sub(filled);
    format!(
        "[{}{}]",
        STATUS_LIMIT_BAR_FILLED.repeat(filled),
        STATUS_LIMIT_BAR_EMPTY.repeat(empty)
    )
}

/// Formats a compact textual summary from remaining percentage.
pub(crate) fn format_status_limit_summary(percent_remaining: f64) -> String {
    format!("{percent_remaining:.0}% left")
}

/// Formats the value of the workspace credits field when available.
/// Unlimited credits are shown explicitly; finite credits show their rounded
/// balance or `Available` when the balance is hidden.
fn credit_status_value(credits: &CreditsSnapshotDisplay) -> Option<String> {
    if credits.unlimited {
        return Some("Unlimited".to_string());
    }
    if !credits.has_credits {
        return None;
    }
    let value = credits
        .balance
        .as_deref()
        .and_then(format_credit_balance)
        .map_or_else(
            || "Available".to_string(),
            |display_balance| format!("{display_balance} credits"),
        );
    Some(value)
}

fn format_credit_balance(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(int_value) = trimmed.parse::<i64>()
        && int_value > 0
    {
        return Some(int_value.to_string());
    }

    if let Ok(value) = trimmed.parse::<f64>()
        && value.is_finite()
        && value > 0.0
    {
        let rounded = value.round() as i64;
        return Some(rounded.to_string());
    }

    None
}

fn format_usd_amount(raw: &str) -> Option<String> {
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    if !whole.bytes().all(|b| b.is_ascii_digit()) || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let dollars = u128::from(whole.parse::<u64>().ok()?);
    // Round decimal digits directly so half cents like $1.005 round to $1.01.
    let digit = |i: usize| u128::from(fraction.as_bytes().get(i).copied().unwrap_or(b'0') - b'0');
    let cents = dollars * 100 + digit(0) * 10 + digit(1);
    if cents == 0 && fraction.bytes().any(|b| b != b'0') {
        return Some("<$0.01".into());
    }
    let cents = cents + u128::from(digit(2) >= 5);
    Some(format!("${}.{:02}", cents / 100, cents % 100))
}

fn format_credit_amount(raw: &str) -> Option<String> {
    let value = raw.trim().parse::<f64>().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some(format_with_separators(value.round() as i64))
}

#[cfg(test)]
mod tests {
    use super::CreditsSnapshotDisplay;
    use super::RateLimitSnapshotDisplay;
    use super::RateLimitWindowDisplay;
    use super::StatusRateLimitData;
    use super::compose_rate_limit_data_many;
    use chrono::Local;
    use pretty_assertions::assert_eq;

    fn window(used_percent: f64) -> RateLimitWindowDisplay {
        RateLimitWindowDisplay {
            captured_at: Local::now(),
            used_percent,
            resets_at_unix: None,
            resets_at: Some("soon".to_string()),
            window_minutes: Some(300),
        }
    }

    #[test]
    fn non_codex_single_limit_renders_combined_row() {
        let now = Local::now();
        let codex = RateLimitSnapshotDisplay {
            limit_id: "codex".to_string(),
            limit_name: "codex".to_string(),
            normal_model_slug: None,
            captured_at: now,
            primary: Some(window(/*used_percent*/ 10.0)),
            secondary: None,
            credits: Some(CreditsSnapshotDisplay {
                has_credits: true,
                unlimited: false,
                balance: Some("25".to_string()),
            }),
            individual_limit: None,
        };
        let other = RateLimitSnapshotDisplay {
            limit_id: "codex-other".to_string(),
            limit_name: "codex-other".to_string(),
            normal_model_slug: None,
            captured_at: now,
            primary: Some(window(/*used_percent*/ 20.0)),
            secondary: None,
            credits: Some(CreditsSnapshotDisplay {
                has_credits: true,
                unlimited: false,
                balance: Some("99".to_string()),
            }),
            individual_limit: None,
        };

        let rows = match compose_rate_limit_data_many(&[codex, other], now) {
            StatusRateLimitData::Available(rows) => rows,
            other => panic!("unexpected status: {other:?}"),
        };

        let labels: Vec<String> = rows.iter().map(|row| row.label.clone()).collect();
        assert_eq!(
            labels,
            vec![
                "5h limit".to_string(),
                "Credits".to_string(),
                "codex-other 5h limit".to_string(),
                "Credits".to_string(),
            ]
        );
        assert_eq!(rows.iter().filter(|row| row.label == "Credits").count(), 2);
    }

    #[test]
    fn non_codex_multi_limit_keeps_group_row() {
        let now = Local::now();
        let other = RateLimitSnapshotDisplay {
            limit_id: "codex-other".to_string(),
            limit_name: "codex-other".to_string(),
            normal_model_slug: None,
            captured_at: now,
            primary: Some(RateLimitWindowDisplay {
                captured_at: now,
                used_percent: 20.0,
                resets_at_unix: None,
                resets_at: Some("soon".to_string()),
                window_minutes: Some(60),
            }),
            secondary: Some(RateLimitWindowDisplay {
                captured_at: now,
                used_percent: 40.0,
                resets_at_unix: None,
                resets_at: Some("later".to_string()),
                window_minutes: Some(2 * 60),
            }),
            credits: None,
            individual_limit: None,
        };

        let rows = match compose_rate_limit_data_many(&[other], now) {
            StatusRateLimitData::Available(rows) => rows,
            other => panic!("unexpected status: {other:?}"),
        };
        let labels: Vec<String> = rows.iter().map(|row| row.label.clone()).collect();
        assert_eq!(
            labels,
            vec![
                "codex-other limit".to_string(),
                "Usage limit".to_string(),
                "Secondary usage limit".to_string(),
            ]
        );
    }
}
