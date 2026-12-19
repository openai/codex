use crate::legacy_core::config::Config;
use crate::line_truncation::line_width;
use crate::session_state::ConfirmedPermissions;
use crate::style::accent_color;
use crate::token_usage::TokenUsage;
use crate::token_usage::TokenUsageInfo;
use crate::version::CODEX_CLI_VERSION;
use chrono::DateTime;
use chrono::Local;
use codex_app_server_protocol::AskForApproval;
use codex_model_provider::provider_uses_first_party_auth_path;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_model_provider_info::WireApi;
use codex_protocol::ThreadId;
use codex_protocol::account::PlanType;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_READ_ONLY;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_path_uri::PathUri;
use codex_utils_sandbox_summary::summarize_permission_profile;
use ratatui::prelude::*;
use ratatui::style::Stylize;
use std::collections::BTreeSet;
use std::path::PathBuf;

use super::account::StatusAccountDisplay;
use super::format::FieldFormatter;
use super::format::ReportRow;
use super::format::StatusField;
use super::format::StatusTab;
use super::format::push_label;
use super::helpers::compose_account_display;
use super::helpers::compose_model_display;
use super::helpers::format_directory_display;
use super::helpers::format_tokens_compact;
use super::rate_limits::RateLimitSnapshotDisplay;
use super::rate_limits::StatusRateLimitData;
use super::rate_limits::StatusRateLimitRow;
use super::rate_limits::StatusRateLimitValue;
use super::rate_limits::compose_rate_limit_data;
use super::rate_limits::compose_rate_limit_data_many;
use super::rate_limits::format_status_limit_summary;
use super::rate_limits::render_status_limit_progress_bar;
use super::remote_connection::RemoteConnectionStatus;
use super::thread_usage::StatusThreadUsage;
use crate::wrapping::RtOptions;
use crate::wrapping::word_wrap_lines;
use std::sync::RwLock;

const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/settings/usage";

#[derive(Debug, Clone)]
struct StatusContextWindowData {
    percent_remaining: i64,
    tokens_in_context: i64,
    window: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct StatusTokenUsageData {
    total: i64,
    input: i64,
    output: i64,
    context_window: Option<StatusContextWindowData>,
}

#[derive(Debug)]
struct StatusRateLimitState {
    account: Option<StatusAccountDisplay>,
    rate_limits: StatusRateLimitData,
    refreshing_rate_limits: bool,
}

impl StatusRateLimitState {
    fn update_quota_plan(&mut self, quota_plan: Option<PlanType>) {
        if let (Some(StatusAccountDisplay::ChatGpt { plan, .. }), Some(quota_plan)) =
            (&mut self.account, quota_plan)
        {
            *plan = Some(super::plan_type_display_name(quota_plan));
        }
    }
}

enum StatusLayout {
    Tabs,
    FullReport,
}

impl StatusReport {
    pub(crate) fn usage_url(&self) -> Option<&'static str> {
        (self.uses_chatgpt_quota && !crate::analytics::member_usage_hidden())
            .then_some(CHATGPT_USAGE_URL)
    }

    pub(crate) fn copy_text(&self) -> String {
        self.display_lines(u16::MAX)
            .iter()
            .map(|line| line.to_string().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string()
    }

    pub(crate) fn reserve_thread_usage_label_width(&self) {
        self.thread_usage.reserve_label_width();
    }

    pub(crate) fn finish_rate_limit_refresh(
        &self,
        rate_limits: &[RateLimitSnapshotDisplay],
        quota_plan: Option<PlanType>,
        now: DateTime<Local>,
    ) {
        let rate_limits = if rate_limits.len() <= 1 {
            compose_rate_limit_data(rate_limits.first(), now)
        } else {
            compose_rate_limit_data_many(rate_limits, now)
        };
        #[expect(clippy::expect_used)]
        let mut state = self
            .rate_limit_state
            .write()
            .expect("status rate-limit state poisoned");
        state.rate_limits = rate_limits;
        state.refreshing_rate_limits = false;
        state.update_quota_plan(quota_plan);
    }

    pub(crate) fn set_thread_usage(
        &self,
        estimate: Option<codex_app_server_protocol::ThreadUsage>,
        plan: Option<PlanType>,
    ) {
        self.thread_usage.set_estimate(estimate, plan);
    }
}

#[derive(Debug)]
pub(crate) struct StatusReport {
    model_id: String,
    model_name: String,
    model_details: Vec<String>,
    directory: PathBuf,
    permissions: String,
    agents_summary: String,
    collaboration_mode: Option<String>,
    model_provider: Option<String>,
    remote_connection: Option<RemoteConnectionStatus>,
    uses_chatgpt_quota: bool,
    thread_name: Option<String>,
    session_id: Option<String>,
    forked_from: Option<String>,
    token_usage: StatusTokenUsageData,
    rate_limit_state: RwLock<StatusRateLimitState>,
    thread_usage: StatusThreadUsage,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn new_status_output(
    config: &Config,
    account_display: Option<&StatusAccountDisplay>,
    token_info: Option<&TokenUsageInfo>,
    total_usage: &TokenUsage,
    session_id: &Option<ThreadId>,
    thread_name: Option<String>,
    forked_from: Option<ThreadId>,
    rate_limits: Option<&RateLimitSnapshotDisplay>,
    quota_plan: Option<PlanType>,
    now: DateTime<Local>,
    model_name: &str,
    collaboration_mode: Option<&str>,
    reasoning_effort_override: Option<Option<ReasoningEffort>>,
) -> StatusReport {
    let snapshots = rate_limits.map(std::slice::from_ref).unwrap_or_default();
    new_status_output_with_rate_limits(
        config,
        account_display,
        token_info,
        total_usage,
        session_id,
        thread_name,
        forked_from,
        snapshots,
        quota_plan,
        now,
        model_name,
        collaboration_mode,
        reasoning_effort_override,
        /*refreshing_rate_limits*/ false,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn new_status_output_with_rate_limits(
    config: &Config,
    account_display: Option<&StatusAccountDisplay>,
    token_info: Option<&TokenUsageInfo>,
    total_usage: &TokenUsage,
    session_id: &Option<ThreadId>,
    thread_name: Option<String>,
    forked_from: Option<ThreadId>,
    rate_limits: &[RateLimitSnapshotDisplay],
    quota_plan: Option<PlanType>,
    now: DateTime<Local>,
    model_name: &str,
    collaboration_mode: Option<&str>,
    reasoning_effort_override: Option<Option<ReasoningEffort>>,
    refreshing_rate_limits: bool,
) -> StatusReport {
    StatusReport::new(
        config,
        model_name.to_string(),
        Some(&ConfirmedPermissions {
            block_directory_fork: false,
            profile: config.permissions.effective_permission_profile(),
            active: config.permissions.active_permission_profile(),
            policy: config.permissions.approval_policy.value().into(),
            reviewer: config.approvals_reviewer,
            cwd: PathUri::from_abs_path(&config.cwd),
            roots: config.effective_workspace_roots(),
        }),
        config.model_provider.requires_openai_auth,
        /*model_provider_id*/ None,
        /*remote_connection*/ None,
        account_display,
        token_info,
        total_usage,
        session_id,
        thread_name,
        forked_from,
        rate_limits,
        quota_plan,
        now,
        model_name,
        collaboration_mode,
        reasoning_effort_override,
        "<none>".to_string(),
        refreshing_rate_limits,
    )
}

impl StatusReport {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        config: &Config,
        model_id: String,
        confirmed_permissions: Option<&ConfirmedPermissions>,
        uses_chatgpt_quota: bool,
        model_provider_id: Option<&str>,
        remote_connection: Option<&RemoteConnectionStatus>,
        account_display: Option<&StatusAccountDisplay>,
        token_info: Option<&TokenUsageInfo>,
        total_usage: &TokenUsage,
        session_id: &Option<ThreadId>,
        thread_name: Option<String>,
        forked_from: Option<ThreadId>,
        rate_limits: &[RateLimitSnapshotDisplay],
        quota_plan: Option<PlanType>,
        now: DateTime<Local>,
        model_name: &str,
        collaboration_mode: Option<&str>,
        reasoning_effort_override: Option<Option<ReasoningEffort>>,
        agents_summary: String,
        refreshing_rate_limits: bool,
    ) -> Self {
        let model_provider = model_provider_id
            .filter(|id| !id.trim().is_empty())
            .map(str::to_string);
        let mut config_entries = vec![
            ("workdir", config.cwd.display().to_string()),
            ("model", model_name.to_string()),
        ];
        if let Some(provider_id) = &model_provider {
            config_entries.insert(2, ("provider", provider_id.clone()));
        }
        if config.model_provider.wire_api == WireApi::Responses {
            let effort_value = reasoning_effort_override
                .unwrap_or_else(|| config.model_reasoning_effort.clone())
                .map(|effort| effort.to_string())
                .unwrap_or_else(|| "none".to_string());
            config_entries.push(("reasoning effort", effort_value));
            if remote_connection.is_none() {
                config_entries.push((
                    "reasoning summaries",
                    config
                        .model_reasoning_summary
                        .map(|summary| summary.to_string())
                        .unwrap_or_else(|| "auto".to_string()),
                ));
            }
        }
        let (model_name, model_details) = compose_model_display(model_name, &config_entries);
        let permissions = confirmed_permissions
            .map(|snapshot| {
                let sandbox =
                    status_permission_summary(&snapshot.profile, &snapshot.cwd, &snapshot.roots);
                let suffix = workspace_root_suffix(&snapshot.roots, &snapshot.cwd);
                status_permissions_label(
                    snapshot.active.as_ref(),
                    &snapshot.profile,
                    snapshot.policy,
                    &sandbox,
                    &snapshot.approval_label(),
                    suffix.as_deref(),
                )
            })
            .unwrap_or_else(|| "Unknown".into());
        let mut account = compose_account_display(account_display);
        let workspace_matches_provider = if remote_connection.is_some() {
            // A connected server owns the provider definitions; only the built-in ID is certain.
            model_provider
                .as_deref()
                .is_none_or(|provider| provider == OPENAI_PROVIDER_ID)
        } else {
            config
                .model_providers
                .get(
                    model_provider
                        .as_deref()
                        .unwrap_or(&config.model_provider_id),
                )
                .is_some_and(provider_uses_first_party_auth_path)
        };
        if !workspace_matches_provider
            && let Some(StatusAccountDisplay::ChatGpt { workspace, .. }) = &mut account
        {
            *workspace = None;
        }
        let session_id = session_id.as_ref().map(std::string::ToString::to_string);
        let forked_from = forked_from.map(|id| id.to_string());
        let default_usage = TokenUsage::default();
        let (context_usage, context_window) = match token_info {
            Some(info) => (&info.last_token_usage, info.model_context_window),
            None => (&default_usage, config.model_context_window),
        };
        let context_window = context_window.map(|window| StatusContextWindowData {
            percent_remaining: context_usage.percent_of_context_window_remaining(window),
            tokens_in_context: context_usage.tokens_in_context_window(),
            window,
        });

        let token_usage = StatusTokenUsageData {
            total: total_usage.blended_total(),
            input: total_usage.non_cached_input(),
            output: total_usage.output_tokens,
            context_window,
        };
        let rate_limits = if rate_limits.len() <= 1 {
            compose_rate_limit_data(rate_limits.first(), now)
        } else {
            compose_rate_limit_data_many(rate_limits, now)
        };
        let mut rate_limit_state = StatusRateLimitState {
            account,
            rate_limits,
            refreshing_rate_limits,
        };
        rate_limit_state.update_quota_plan(quota_plan);
        let thread_usage = StatusThreadUsage::default();

        Self {
            model_id,
            model_name,
            model_details,
            directory: config.cwd.to_path_buf(),
            permissions,
            collaboration_mode: collaboration_mode.map(ToString::to_string),
            model_provider,
            remote_connection: remote_connection.cloned(),
            uses_chatgpt_quota,
            thread_name,
            session_id,
            forked_from,
            token_usage,
            agents_summary,
            rate_limit_state: RwLock::new(rate_limit_state),
            thread_usage,
        }
    }

    fn token_usage_spans(&self) -> Vec<Span<'static>> {
        let total_fmt = format_tokens_compact(self.token_usage.total);
        let input_fmt = format_tokens_compact(self.token_usage.input);
        let output_fmt = format_tokens_compact(self.token_usage.output);

        vec![
            Span::from(total_fmt),
            Span::from(" total "),
            Span::from(" (").dim(),
            Span::from(input_fmt).dim(),
            Span::from(" input").dim(),
            Span::from(" + ").dim(),
            Span::from(output_fmt).dim(),
            Span::from(" output").dim(),
            Span::from(")").dim(),
        ]
    }

    fn context_window_spans(&self) -> Option<Vec<Span<'static>>> {
        let context = self.token_usage.context_window.as_ref()?;
        let percent = context.percent_remaining;
        let used_fmt = format_tokens_compact(context.tokens_in_context);
        let window_fmt = format_tokens_compact(context.window);

        Some(vec![
            Span::from(format!("{percent}% left")),
            Span::from(" (").dim(),
            Span::from(used_fmt).dim(),
            Span::from(" used / ").dim(),
            Span::from(window_fmt).dim(),
            Span::from(")").dim(),
        ])
    }

    fn rate_limit_rows(
        &self,
        state: &StatusRateLimitState,
        available_inner_width: usize,
        formatter: &FieldFormatter,
    ) -> Vec<ReportRow> {
        match &state.rate_limits {
            StatusRateLimitData::Available(rows_data) => {
                if rows_data.is_empty() {
                    return vec![formatter.row(
                        "Limits",
                        vec![Span::from("not available for this account").dim()],
                    )];
                }

                self.format_limit_rows(rows_data, available_inner_width, formatter)
            }
            StatusRateLimitData::Stale(rows_data) => {
                let mut lines = self.format_limit_rows(rows_data, available_inner_width, formatter);
                lines.push(formatter.row(
                    "Warning",
                    vec![Span::from(if state.refreshing_rate_limits {
                        "limits may be stale - run /status again shortly."
                    } else {
                        "limits may be stale - start new turn to refresh."
                    })
                    .dim()],
                ));
                lines
            }
            StatusRateLimitData::Unavailable => {
                vec![formatter.row(
                    "Limits",
                    vec![Span::from("not available for this account").dim()],
                )]
            }
            StatusRateLimitData::Missing => {
                vec![formatter.row(
                    "Limits",
                    vec![Span::from(if state.refreshing_rate_limits {
                        "refresh requested; run /status again shortly."
                    } else {
                        "data not available yet"
                    })
                    .dim()],
                )]
            }
        }
    }

    fn format_limit_rows(
        &self,
        rows: &[StatusRateLimitRow],
        available_inner_width: usize,
        formatter: &FieldFormatter,
    ) -> Vec<ReportRow> {
        let mut formatted = Vec::with_capacity(rows.len());

        for row in rows {
            let mut lines = Vec::new();
            let mut value;
            match &row.value {
                StatusRateLimitValue::Window {
                    percent_used,
                    less_than_one_percent_left,
                    resets_at,
                    details,
                } => {
                    let percent_remaining = (100.0 - percent_used).clamp(0.0, 100.0);
                    let summary = if *less_than_one_percent_left {
                        "<1% left".to_owned()
                    } else {
                        format_status_limit_summary(percent_remaining)
                    };
                    value = summary.clone();
                    let full_value_spans = vec![
                        Span::from(render_status_limit_progress_bar(percent_remaining)),
                        Span::from(" "),
                        Span::from(summary.clone()),
                    ];
                    // On narrow terminals, keep the percentage visible rather than
                    // letting the fixed-width progress bar crowd out the reset time.
                    let value_spans = if line_width(&Line::from(full_value_spans.clone()))
                        <= formatter.value_width(available_inner_width)
                    {
                        full_value_spans
                    } else {
                        vec![Span::from(summary)]
                    };
                    let base_spans = formatter.full_spans(row.label.as_str(), value_spans);
                    let base_line = Line::from(base_spans.clone());

                    if let Some(resets_at) = resets_at.as_ref() {
                        let reset_text = format!("(resets {resets_at})");
                        value.push(' ');
                        value.push_str(&reset_text);
                        let resets_span = Span::from(reset_text.clone()).dim();
                        let mut inline_spans = base_spans.clone();
                        inline_spans.push(Span::from(" ").dim());
                        inline_spans.push(resets_span.clone());

                        if line_width(&Line::from(inline_spans.clone())) <= available_inner_width {
                            lines.push(Line::from(inline_spans));
                        } else {
                            lines.push(base_line);
                            let reset_width = formatter.value_width(available_inner_width).max(1);
                            let wrap_options =
                                textwrap::Options::new(reset_width).break_words(false);
                            // Reset timestamps are the actionable part of this row, so wrap them
                            // onto continuation lines instead of truncating partial times/dates.
                            lines.extend(
                                textwrap::wrap(reset_text.as_str(), wrap_options)
                                    .into_iter()
                                    .map(|wrapped| {
                                        formatter.continuation(vec![
                                            Span::from(wrapped.into_owned()).dim(),
                                        ])
                                    }),
                            );
                        }
                    } else {
                        lines.push(base_line);
                    }
                    if let Some(details) = details {
                        value.push(' ');
                        value.push_str(details);
                        let detail_width = formatter.value_width(available_inner_width).max(1);
                        let wrap_options = textwrap::Options::new(detail_width).break_words(false);
                        lines.extend(
                            textwrap::wrap(details.as_str(), wrap_options)
                                .into_iter()
                                .map(|wrapped| {
                                    formatter
                                        .continuation(vec![Span::from(wrapped.into_owned()).dim()])
                                }),
                        );
                    }
                }
                StatusRateLimitValue::Text(text) => {
                    value = text.clone();
                    lines.push(Line::from(
                        formatter.full_spans(&row.label, vec![text.clone().into()]),
                    ));
                }
            }
            let field = row.field_id.clone().map(|id| StatusField {
                id,
                label: row.label.clone(),
                value,
            });
            formatted.push(ReportRow { field, lines });
        }

        formatted
    }

    fn collect_rate_limit_labels(
        &self,
        state: &StatusRateLimitState,
        seen: &mut BTreeSet<String>,
        labels: &mut Vec<String>,
    ) {
        match &state.rate_limits {
            StatusRateLimitData::Available(rows) => {
                if rows.is_empty() {
                    push_label(labels, seen, "Limits");
                } else {
                    for row in rows {
                        push_label(labels, seen, row.label.as_str());
                    }
                }
            }
            StatusRateLimitData::Stale(rows) => {
                for row in rows {
                    push_label(labels, seen, row.label.as_str());
                }
                push_label(labels, seen, "Warning");
            }
            StatusRateLimitData::Unavailable => push_label(labels, seen, "Limits"),
            StatusRateLimitData::Missing => push_label(labels, seen, "Limits"),
        }
    }
}

fn status_permission_summary(
    permission_profile: &PermissionProfile,
    cwd: &PathUri,
    workspace_roots: &[PathUri],
) -> String {
    let summary = summarize_permission_profile(permission_profile, cwd, workspace_roots);
    if let Some(details) = summary.strip_prefix("read-only") {
        if details.contains("(network access enabled)") {
            return "read-only with network access".to_string();
        }
        return "read-only".to_string();
    }
    if let Some(details) = summary.strip_prefix("workspace-write") {
        if details.contains("(network access enabled)") {
            return "workspace with network access".to_string();
        }
        return "workspace".to_string();
    }
    if summary == "custom permissions (network access enabled)" {
        return "custom permissions with network access".to_string();
    }
    summary
}

fn workspace_root_suffix(workspace_roots: &[PathUri], cwd: &PathUri) -> Option<String> {
    let extra_roots = workspace_roots
        .iter()
        .filter(|root| root.to_string() != cwd.to_string())
        .map(PathUri::inferred_native_path_string)
        .collect::<Vec<_>>();
    if extra_roots.is_empty() {
        None
    } else {
        Some(format!(" [{}]", extra_roots.join(", ")))
    }
}

fn status_permissions_label(
    active_permission_profile: Option<&ActivePermissionProfile>,
    permission_profile: &PermissionProfile,
    approval_policy: AskForApproval,
    sandbox: &str,
    approval: &str,
    workspace_root_suffix: Option<&str>,
) -> String {
    let active_id = active_permission_profile.map(|active| active.id.as_str());
    match active_id {
        Some(BUILT_IN_PERMISSION_PROFILE_READ_ONLY) => {
            let label = if sandbox == "read-only with network access" {
                "Read Only with network access"
            } else {
                "Read Only"
            };
            return format!("{label} ({approval})");
        }
        Some(BUILT_IN_PERMISSION_PROFILE_WORKSPACE) => match sandbox {
            "workspace" => {
                return format!(
                    "Workspace{} ({approval})",
                    workspace_root_suffix.unwrap_or("")
                );
            }
            "workspace with network access" => {
                return format!(
                    "Workspace with network access{} ({approval})",
                    workspace_root_suffix.unwrap_or("")
                );
            }
            _ => {}
        },
        Some(BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS)
            if permission_profile == &PermissionProfile::Disabled =>
        {
            return if approval_policy == AskForApproval::Never {
                "Full Access".to_string()
            } else {
                format!("No Sandbox ({approval})")
            };
        }
        Some(id) => {
            // The legacy sandbox can omit restrictions of a named profile.
            return match workspace_root_suffix {
                Some(roots) if sandbox.starts_with("workspace") => {
                    format!("Profile {id} (workspace roots{roots}, {approval})")
                }
                _ => format!("Profile {id} ({approval})"),
            };
        }
        None => {}
    }

    if sandbox == "read-only" {
        return format!("Read Only ({approval})");
    }
    if approval_policy == AskForApproval::OnRequest && sandbox == "workspace" {
        return format!(
            "Workspace{} ({approval})",
            workspace_root_suffix.unwrap_or("")
        );
    }
    if approval_policy == AskForApproval::Never
        && permission_profile == &PermissionProfile::Disabled
    {
        return "Full Access".to_string();
    }
    let sandbox = decorate_workspace_sandbox_label(sandbox, workspace_root_suffix);
    format!("Custom ({sandbox}, {approval})")
}

fn decorate_workspace_sandbox_label(sandbox: &str, workspace_root_suffix: Option<&str>) -> String {
    match workspace_root_suffix {
        Some(suffix) if sandbox.starts_with("workspace") => format!("{sandbox}{suffix}"),
        _ => sandbox.to_string(),
    }
}

impl StatusReport {
    pub(crate) const TAB_TITLES: [&str; 3] = ["Overview", "Configuration", "Session"];

    pub(crate) fn tabs(&self, width: u16) -> [StatusTab; Self::TAB_TITLES.len()] {
        self.render_sections(width, StatusLayout::Tabs)
    }

    pub(crate) fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
        let [overview, mut configuration, session] =
            self.render_sections(width, StatusLayout::FullReport);
        configuration.lines.extend(session.lines);
        configuration.lines.extend(overview.lines);
        configuration.lines
    }

    fn render_sections(
        &self,
        width: u16,
        layout: StatusLayout,
    ) -> [StatusTab; Self::TAB_TITLES.len()] {
        let available_width = usize::from(width);
        if available_width == 0 {
            return Default::default();
        }
        let tabbed = matches!(layout, StatusLayout::Tabs);

        #[expect(clippy::expect_used)]
        let rate_limit_state = self
            .rate_limit_state
            .read()
            .expect("status rate-limit state poisoned");
        let account_value = rate_limit_state
            .account
            .as_ref()
            .map(|account| match account {
                StatusAccountDisplay::ChatGpt { email, plan, .. } => match (email, plan) {
                    (Some(email), Some(plan)) => format!("{email} ({plan})"),
                    (Some(email), None) => email.clone(),
                    (None, Some(plan)) => plan.clone(),
                    (None, None) => "ChatGPT".to_string(),
                },
                StatusAccountDisplay::ApiKey => {
                    "API key configured (run codex login to use ChatGPT)".to_string()
                }
            });

        let workspace = match &rate_limit_state.account {
            Some(StatusAccountDisplay::ChatGpt { workspace, .. }) => workspace.as_deref(),
            _ => None,
        };

        let mut labels: Vec<String> = vec!["Model", "Directory", "Permissions", "Agents.md"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let mut seen: BTreeSet<String> = labels.iter().cloned().collect();
        let thread_name = self.thread_name.as_deref().filter(|name| !name.is_empty());
        if self.model_provider.is_some() {
            push_label(&mut labels, &mut seen, "Model provider");
        }
        if account_value.is_some() {
            push_label(&mut labels, &mut seen, "Account");
        }
        if workspace.is_some() {
            push_label(&mut labels, &mut seen, "ChatGPT workspace");
        }
        if thread_name.is_some() {
            push_label(&mut labels, &mut seen, "Thread name");
        }
        if self.session_id.is_some() {
            push_label(&mut labels, &mut seen, "Session");
        }
        if self.session_id.is_some() && self.forked_from.is_some() {
            push_label(&mut labels, &mut seen, "Forked from");
        }
        if self.collaboration_mode.is_some() {
            push_label(&mut labels, &mut seen, "Collaboration mode");
        }
        push_label(&mut labels, &mut seen, "Token usage");
        if self.token_usage.context_window.is_some() {
            push_label(&mut labels, &mut seen, "Context window");
        }
        let show_member_usage = !crate::analytics::member_usage_hidden();
        let show_rate_limits = !self.uses_chatgpt_quota || show_member_usage;
        if show_rate_limits {
            self.collect_rate_limit_labels(&rate_limit_state, &mut seen, &mut labels);
        }
        if show_member_usage {
            self.thread_usage.push_labels(&mut labels, &mut seen);
        }

        // The panel supplies its own gutter and limits long labels to leave room for values.
        let (max_label_width, field_indent) = if tabbed {
            (available_width / 3, "")
        } else {
            (usize::MAX, "  ")
        };
        let formatter = FieldFormatter::from_labels(&labels, max_label_width, field_indent);
        let value_width = formatter.value_width(available_width);

        let mut server = Vec::new();
        if let Some(remote_connection) = self.remote_connection.as_ref() {
            let value = if remote_connection.is_local_daemon {
                Line::from("Local background server")
            } else {
                let mut spans = vec![remote_connection.address.clone().into()];
                if let Some(version) = &remote_connection.version {
                    spans.push(format!(" ({version})").dim());
                }
                Line::from(spans)
            };
            server.push(formatter.wrapped_row("Server", value, value_width));
            if !tabbed {
                server.push(ReportRow::spacer());
            }
        }

        let mut model_spans = vec![Span::from(self.model_name.clone())];
        if !self.model_details.is_empty() {
            model_spans.push(Span::from(" (").dim());
            model_spans.push(Span::from(self.model_details.join(", ")).dim());
            model_spans.push(Span::from(")").dim());
        }

        let directory_value = format_directory_display(&self.directory, /*max_width*/ None);

        let model = formatter.row_with_value("Model", model_spans, self.model_id.clone());
        let mut overview = if tabbed {
            let mut rows = server.clone();
            rows.push(model.clone());
            rows
        } else {
            vec![ReportRow::spacer()]
        };
        let mut configuration = server;
        configuration.push(model);
        if let Some(model_provider) = self.model_provider.as_ref() {
            configuration
                .push(formatter.row("Model provider", vec![Span::from(model_provider.clone())]));
        }
        configuration.push(formatter.row_with_value(
            "Directory",
            vec![Span::from(directory_value)],
            self.directory.to_string_lossy().into_owned(),
        ));
        configuration
            .push(formatter.row("Permissions", vec![Span::from(self.permissions.clone())]));
        configuration
            .push(formatter.row("Agents.md", vec![Span::from(self.agents_summary.clone())]));

        let mut session = Vec::new();
        if let Some(account_value) = account_value {
            session.push(formatter.row("Account", vec![Span::from(account_value)]));
        }
        if let Some(workspace) = workspace {
            session
                .push(formatter.row("ChatGPT workspace", vec![Span::from(workspace.to_owned())]));
        }

        if let Some(thread_name) = thread_name {
            session.push(formatter.row("Thread name", vec![Span::from(thread_name.to_string())]));
        }
        if let Some(collab_mode) = self.collaboration_mode.as_ref() {
            session
                .push(formatter.row("Collaboration mode", vec![Span::from(collab_mode.clone())]));
        }
        if let Some(id) = self.session_id.as_ref() {
            session.push(formatter.row("Session", vec![Span::from(id.clone())]));
        }
        if self.session_id.is_some()
            && let Some(forked_from) = self.forked_from.as_ref()
        {
            session.push(formatter.row("Forked from", vec![Span::from(forked_from.clone())]));
        }

        // Hide token usage only for ChatGPT subscribers
        if !matches!(
            rate_limit_state.account,
            Some(StatusAccountDisplay::ChatGpt { .. })
        ) {
            overview.push(formatter.row("Token usage", self.token_usage_spans()));
        }

        if let Some(mut spans) = self.context_window_spans() {
            let value = spans.iter().map(|span| span.content.as_ref()).collect();
            if tabbed && let Some(context) = &self.token_usage.context_window {
                let bar = render_status_limit_progress_bar(context.percent_remaining as f64);
                if line_width(&Line::from(spans.clone())) + bar.chars().count() < value_width {
                    spans.insert(0, format!("{bar} ").into());
                }
            }
            overview.push(formatter.row_with_value("Context window", spans, value));
        }

        if show_rate_limits {
            overview.extend(self.rate_limit_rows(&rate_limit_state, available_width, &formatter));
        }
        if show_member_usage {
            let thread_usage_rows = self.thread_usage.rows(&formatter, value_width);
            if !thread_usage_rows.is_empty() {
                overview.push(ReportRow::spacer());
                overview.extend(thread_usage_rows);
            }
        }

        // Leave room for the two-column title mark even in a tiny terminal.
        let indent = if available_width >= field_indent.len() + 2 {
            field_indent
        } else {
            ""
        };
        let mut rendered = Vec::new();
        if !tabbed {
            let mut title = vec![indent.into()];
            title.extend(crate::history_cell::codex_title(CODEX_CLI_VERSION));
            rendered = word_wrap_lines(
                [Line::from(title)],
                RtOptions::new(available_width).subsequent_indent(indent.into()),
            );
            rendered.push(Line::default());
            // Providers such as Bedrock manage limits and billing elsewhere.
            if let Some(usage_url) = self.usage_url() {
                rendered.extend(word_wrap_lines(
                    [
                        Line::from(vec![
                            "Visit ".fg(accent_color()),
                            usage_url.fg(accent_color()).underlined(),
                            " for up-to-date".fg(accent_color()),
                        ]),
                        "information on rate limits and credits"
                            .fg(accent_color())
                            .into(),
                    ],
                    RtOptions::new(available_width)
                        .initial_indent(indent.into())
                        .subsequent_indent(indent.into())
                        .word_separator(textwrap::WordSeparator::AsciiSpace)
                        .word_splitter(textwrap::WordSplitter::NoHyphenation),
                ));
                rendered.push(Line::default());
            }
        }
        if !rendered.is_empty() {
            configuration.insert(
                0,
                ReportRow {
                    field: None,
                    lines: rendered,
                },
            );
        }
        [overview, configuration, session]
            .map(|rows| formatter.layout(rows, available_width, indent))
    }
}
