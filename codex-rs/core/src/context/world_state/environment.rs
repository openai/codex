use super::Placement;
use super::PreviousSectionState;
use super::SectionTransition;
use super::WorldStateSection;
use super::WorldStateUpdate;
use super::WorldStateUpdateContent;
use crate::context::ContextualUserFragment;
use crate::context::environment_context::FileSystemContext;
use crate::context::environment_context::FileSystemFormat;
use crate::context::environment_context::NetworkContext;
use crate::context::environment_context::push_xml_escaped_text;
use crate::environment_selection::EnvironmentStatus;
use crate::environment_selection::EnvironmentStatusMode;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::TurnEnvironmentState;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::shell::ShellType;
use codex_environment_id::ModelEnvironmentId;
use codex_environment_id::RegisteredEnvironmentId;
use codex_features::Feature;
use codex_protocol::AgentPath;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::input_text;
use codex_protocol::protocol::NetworkAccess;
use codex_state::SessionModelIdMapping;
use codex_utils_output_truncation::ErrorContextBudget;
use codex_utils_path_uri::PathUri;
use entries::Environments;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Output;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Mutex;

mod entries;
mod info;

pub(crate) use info::EnvironmentInfo;

static POWERSHELL_VERSIONS: LazyLock<Mutex<BTreeMap<PathBuf, Option<String>>>> =
    LazyLock::new(Mutex::default);

const ENVIRONMENT_CONTEXT_KIND: &str = "environments.environment_context";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EnvironmentContextMode {
    #[default]
    Inline,
    Roster,
}

/// Environment values visible to the model.
#[derive(Clone, Debug, Default)]
pub(crate) struct EnvironmentsState {
    environments: Environments,
    // Keep each environment named and its rules grouped together, even when there is only one.
    per_environment: bool,
    mode: EnvironmentContextMode,
    status_mode: EnvironmentStatusMode,
    // TODO(anp): Report shell versions alongside the environments that run those shells.
    shell_version: Option<String>,
    current_date: Option<String>,
    current_date_is_utc: bool,
    timezone: Option<String>,
    network: Option<NetworkContext>,
    // TODO(anp): Render one filesystem context per selected environment in the shared layout.
    filesystem: Option<FileSystemContext>,
    subagents: Option<String>,
}

impl EnvironmentsState {
    /// The legacy prompt has one shared policy and marks its owner. Choose by ID
    /// so input order cannot change the display. This never selects an executor.
    pub(crate) fn legacy_display_environment(
        snapshot: &TurnEnvironmentSnapshot,
    ) -> Option<&TurnEnvironment> {
        snapshot
            .turn_environments()
            .min_by_key(|env| &env.selection.environment_id)
    }

    pub(crate) async fn from_turn_context_with_environments(
        turn_context: &TurnContext,
        environments: &TurnEnvironmentSnapshot,
        current_date: Option<String>,
        mapping: Option<&SessionModelIdMapping>,
        mode: EnvironmentContextMode,
    ) -> CodexResult<Self> {
        let per_environment = turn_context
            .config
            .features
            .enabled(Feature::PerEnvironmentContext);
        let legacy_environment = if per_environment {
            None
        } else {
            Self::legacy_display_environment(environments)
        };
        let filesystem_format = if turn_context
            .config
            .features
            .enabled(Feature::CompactFilesystemContext)
        {
            FileSystemFormat::Compact
        } else {
            FileSystemFormat::Full
        };
        let shell_version = if mode == EnvironmentContextMode::Inline
            && turn_context
                .config
                .features
                .enabled(Feature::PowerShellShellVersion)
            && let Some(environment) = environments.single_local_environment()
            && let Some(shell) = environment.shell.as_ref()
            && shell.shell_type == ShellType::PowerShell
        {
            powershell_version(&shell.shell_path).await
        } else {
            None
        };
        let states = environment_states(
            environments,
            per_environment,
            legacy_environment,
            filesystem_format,
        );
        let states = match mapping {
            Some(mapping) => {
                let ids = environments.environment_ids(mapping).await?;
                ids.into_iter().zip(states).collect()
            }
            None => environments.registered_ids().zip(states).collect(),
        };
        Ok(Self {
            environments: states,
            status_mode: environments.status_mode,
            per_environment,
            mode,
            shell_version,
            current_date_is_utc: current_date.is_some()
                && turn_context
                    .config
                    .features
                    .enabled(Feature::UtcEnvironmentDate),
            current_date,
            timezone: turn_context
                .timezone
                .clone()
                .filter(|_| turn_context.config.include_environment_context_time),
            network: network_from_turn_context(turn_context),
            filesystem: legacy_environment.map(|environment| {
                FileSystemContext::from_permission_profile(
                    environment.permission_profile(),
                    environment.workspace_roots(),
                    filesystem_format,
                )
            }),
            subagents: None,
        })
    }

    pub(crate) fn with_subagents(mut self, subagents: String) -> Self {
        if !subagents.is_empty() {
            self.subagents = Some(subagents);
        }
        self
    }

    fn rendered_network(&self) -> Option<String> {
        self.network.as_ref().map(|network| {
            let network = network.render();
            if self.per_environment {
                // This shared list does not include each environment's own domain restrictions.
                format!("<thread_network_requirements>{network}</thread_network_requirements>")
            } else {
                network
            }
        })
    }

    fn inline_snapshot(&self) -> EnvironmentsSnapshot {
        let multiple_environments = self.environments.len() > 1;
        let environments = self
            .environments
            .iter()
            .map(|(registered, model_id, environment)| {
                let snapshot = EnvironmentSnapshot {
                    model_id,
                    cwd: environment.cwd.inferred_native_path_string(),
                    status: environment.status,
                    error: environment.error.clone(),
                    shell: environment.shell.clone(),
                    legacy_designation: multiple_environments && environment.legacy_designation,
                    filesystem: environment
                        .filesystem
                        .as_deref()
                        .map(FileSystemContext::render),
                    network_access: environment.network_access,
                };
                (registered.clone(), snapshot)
            })
            .collect();
        EnvironmentsSnapshot {
            uses_model_ids: matches!(self.environments, Environments::Assigned(_)),
            roster: None,
            per_environment: self.per_environment,
            environments,
            shell_version: self.shell_version.clone(),
            current_date: self.current_date.clone(),
            current_date_is_utc: self.current_date_is_utc,
            timezone: self.timezone.clone(),
            network: self.rendered_network(),
            filesystem: self.filesystem.as_ref().map(FileSystemContext::render),
            subagents: self.subagents.clone(),
        }
    }

    fn rendered_roster(&self) -> EnvironmentRoster {
        EnvironmentRoster {
            ids: self
                .environments
                .iter()
                .map(|(registered, model_id, _)| display_name(registered, model_id))
                .collect(),
        }
    }

    fn rendered_full(&self) -> InlineEnvironments {
        InlineEnvironments {
            updates: self
                .environments
                .iter()
                .map(|(registered, model_id, environment)| {
                    (
                        display_name(registered, model_id),
                        EnvironmentUpdate::Current(environment.clone()),
                    )
                })
                .collect(),
            legacy_single: !self.per_environment
                && is_legacy_single(&self.environments, self.status_mode),
            legacy_labels: !self.per_environment && self.environments.len() > 1,
            shell_version: self.shell_version.clone(),
            shell_version_removed: false,
            current_date: self.current_date.clone(),
            current_date_removed: false,
            current_date_is_utc: self.current_date_is_utc,
            timezone: self.timezone.clone(),
            network: self.rendered_network(),
            filesystem: self.filesystem.clone(),
        }
    }
}

impl WorldStateSection for EnvironmentsState {
    const ID: &'static str = "environments";
    type Snapshot = EnvironmentsSnapshot;

    fn can_defer(&self) -> bool {
        false
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionTransition<Self::Snapshot> {
        let empty = EnvironmentsSnapshot::default();
        // The host roster is attached later and may be the only initial content.
        let initial = !matches!(previous, PreviousSectionState::Known(_));
        let previous = match previous {
            PreviousSectionState::Known(previous) => {
                // An inconsistent saved section cannot tell us which names to remove.
                if previous
                    .environments
                    .values()
                    .all(|entry| entry.model_id.is_some() == previous.uses_model_ids)
                {
                    previous
                } else {
                    tracing::warn!("ignoring environment snapshot with inconsistent model IDs");
                    &empty
                }
            }
            PreviousSectionState::Absent | PreviousSectionState::Unknown => &empty,
        };
        let update = |body| WorldStateUpdate {
            placement: Placement::Mergeable,
            content: WorldStateUpdateContent::Environment(Box::new(RenderedEnvironments {
                body,
                subagents: self.subagents.clone(),
            })),
        };
        if self.mode == EnvironmentContextMode::Roster {
            let roster = self.rendered_roster();
            let changed = previous.roster.as_ref() != Some(&roster.ids);
            // Older readers ignore the roster and see an empty inline baseline. They
            // will publish the environment facts on their first turn after a downgrade.
            let snapshot = EnvironmentsSnapshot {
                roster: Some(roster.ids.clone()),
                ..Default::default()
            };
            let fragment = changed.then(|| update(EnvironmentBody::Roster(roster)));
            return (Some(snapshot), fragment.into_iter().collect());
        }
        let current = self.inline_snapshot();
        if previous.roster.is_some() {
            return (
                Some(current),
                vec![update(EnvironmentBody::Inline(self.rendered_full()))],
            );
        }
        let shell_version_added =
            current.shell_version.is_some() && previous.shell_version.is_none();
        let format_changed = current.per_environment != previous.per_environment
            || (current.per_environment
                && previous
                    .environments
                    .values()
                    .any(|env| env.legacy_designation));
        let multiple_environments = current.environments.len() > 1;
        let previous_multiple_environments = previous.environments.len() > 1;
        let mut updates = BTreeMap::new();
        // Record removals first so a current entry wins if it reuses a displayed name.
        for (registered, old) in &previous.environments {
            if current
                .environments
                .get(registered)
                .is_none_or(|entry| entry.model_id != old.model_id)
            {
                updates.insert(
                    display_name(registered, old.model_id),
                    EnvironmentUpdate::Unavailable,
                );
            }
        }
        // A singleton snapshot omits the legacy label, but a transition from
        // multiple environments still needs to announce it in the shared layout.
        for (registered, model_id, environment) in self.environments.iter() {
            if previous.environments.get(registered).is_none_or(|old| {
                format_changed
                    || multiple_environments != previous_multiple_environments
                    || (shell_version_added && old.shell.is_none())
                    || !current.environments[registered].has_same_diff_value(old, self.status_mode)
            }) {
                updates.insert(
                    display_name(registered, model_id),
                    EnvironmentUpdate::Current(environment.clone()),
                );
            }
        }
        let turn_context_values_changed = format_changed
            || current.shell_version != previous.shell_version
            || current.current_date != previous.current_date
            || current.current_date_is_utc != previous.current_date_is_utc
            || current.timezone != previous.timezone
            || current.network != previous.network
            || current.filesystem != previous.filesystem;
        let legacy_single = !self.per_environment
            && is_legacy_single(&self.environments, self.status_mode)
            && updates
                .values()
                .all(|update| matches!(update, EnvironmentUpdate::Current(_)));
        let fragment = (initial || !updates.is_empty() || turn_context_values_changed).then(|| {
            update(EnvironmentBody::Inline(InlineEnvironments {
                updates,
                legacy_single,
                legacy_labels: !self.per_environment
                    && (multiple_environments || previous_multiple_environments),
                shell_version: self.shell_version.clone(),
                shell_version_removed: self.shell_version.is_none()
                    && previous.shell_version.is_some(),
                current_date: self.current_date.clone(),
                current_date_removed: self.current_date.is_none()
                    && previous.current_date.is_some(),
                current_date_is_utc: if self.current_date.is_some() {
                    self.current_date_is_utc
                } else {
                    previous.current_date_is_utc
                },
                timezone: self.timezone.clone(),
                network: current.network.clone(),
                filesystem: self.filesystem.clone(),
            }))
        });
        (Some(current), fragment.into_iter().collect())
    }
}

impl ContextualUserFragment for EnvironmentsState {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind(ENVIRONMENT_CONTEXT_KIND.to_string())
    }

    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        environment_context_markers()
    }

    fn body(&self) -> ContentItem {
        let body = match self.mode {
            EnvironmentContextMode::Inline => EnvironmentBody::Inline(self.rendered_full()),
            EnvironmentContextMode::Roster => EnvironmentBody::Roster(self.rendered_roster()),
        };
        RenderedEnvironments {
            body,
            subagents: self.subagents.clone(),
        }
        .body()
    }
}

pub(crate) struct RenderedEnvironments {
    body: EnvironmentBody,
    pub(super) subagents: Option<String>,
}

enum EnvironmentBody {
    Inline(InlineEnvironments),
    Roster(EnvironmentRoster),
}

struct EnvironmentRoster {
    ids: BTreeSet<String>,
}

struct InlineEnvironments {
    updates: BTreeMap<String, EnvironmentUpdate>,
    legacy_single: bool,
    legacy_labels: bool,
    shell_version: Option<String>,
    shell_version_removed: bool,
    current_date: Option<String>,
    current_date_removed: bool,
    current_date_is_utc: bool,
    timezone: Option<String>,
    network: Option<String>,
    filesystem: Option<FileSystemContext>,
}

impl RenderedEnvironments {
    pub(super) fn is_empty(&self) -> bool {
        match &self.body {
            EnvironmentBody::Roster(_) => false,
            EnvironmentBody::Inline(inline) => inline.is_empty() && self.subagents.is_none(),
        }
    }
}

impl InlineEnvironments {
    fn is_empty(&self) -> bool {
        self.updates.is_empty()
            && self.shell_version.is_none()
            && !self.shell_version_removed
            && self.current_date.is_none()
            && !self.current_date_removed
            && self.timezone.is_none()
            && self.network.is_none()
            && self.filesystem.is_none()
    }
}

enum EnvironmentUpdate {
    Current(EnvironmentState),
    Unavailable,
}

impl ContextualUserFragment for RenderedEnvironments {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind(ENVIRONMENT_CONTEXT_KIND.to_string())
    }

    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        environment_context_markers()
    }

    fn body(&self) -> ContentItem {
        let mut rendered = match &self.body {
            EnvironmentBody::Inline(inline) => inline.render(),
            EnvironmentBody::Roster(roster) => roster.render(),
        };
        if let Some(subagents) = &self.subagents {
            if !rendered.ends_with('\n') {
                rendered.push('\n');
            }
            rendered.push_str("  <subagents>\n");
            for line in subagents.lines() {
                rendered.push_str("    ");
                rendered.push_str(line);
                rendered.push('\n');
            }
            rendered.push_str("  </subagents>\n");
        }
        input_text(rendered)
    }
}

impl EnvironmentRoster {
    fn render(&self) -> String {
        let mut rendered = String::new();
        for id in &self.ids {
            rendered.push_str("<environment id=\"");
            push_xml_escaped_text(&mut rendered, id);
            rendered.push_str("\"/>");
        }
        rendered
    }
}

impl InlineEnvironments {
    fn render(&self) -> String {
        let mut rendered = String::from("\n");
        if self.legacy_single {
            if let Some(EnvironmentUpdate::Current(environment)) = self.updates.values().next() {
                push_environment_values(&mut rendered, environment, "  ");
            }
        } else if !self.updates.is_empty() {
            rendered.push_str("  <environments>\n");
            for (id, update) in &self.updates {
                match update {
                    EnvironmentUpdate::Current(environment) => {
                        rendered.push_str("    <environment id=\"");
                        push_xml_escaped_text(&mut rendered, id);
                        rendered.push('"');
                        if self.legacy_labels {
                            rendered.push_str(if environment.legacy_designation {
                                " primary=\"true\""
                            } else {
                                " primary=\"false\""
                            });
                        }
                        rendered.push_str(">\n");
                        push_environment_values(&mut rendered, environment, "      ");
                        rendered.push_str("    </environment>\n");
                    }
                    EnvironmentUpdate::Unavailable => {
                        rendered.push_str("    <environment id=\"");
                        push_xml_escaped_text(&mut rendered, id);
                        rendered.push_str("\" status=\"unavailable\" />\n");
                    }
                }
            }
            rendered.push_str("  </environments>\n");
        }
        if self.shell_version_removed {
            rendered.push_str("  <shell_version status=\"unavailable\" />\n");
        } else {
            let shell_version = self.shell_version.as_deref();
            push_optional_element(&mut rendered, "shell_version", shell_version);
        }
        let date_element = if self.current_date_is_utc {
            "current_date_utc"
        } else {
            "current_date"
        };
        if self.current_date_removed {
            rendered.push_str(&format!("  <{date_element} status=\"unavailable\" />\n"));
        } else {
            push_optional_element(&mut rendered, date_element, self.current_date.as_deref());
        }
        push_optional_element(&mut rendered, "timezone", self.timezone.as_deref());
        if let Some(network) = &self.network {
            rendered.push_str("  ");
            rendered.push_str(network);
            rendered.push('\n');
        }
        if let Some(filesystem) = &self.filesystem {
            rendered.push_str("  ");
            rendered.push_str(&filesystem.render());
            rendered.push('\n');
        }
        rendered
    }
}

fn push_environment_values(rendered: &mut String, environment: &EnvironmentState, indent: &str) {
    rendered.push_str(indent);
    rendered.push_str("<cwd>");
    push_xml_escaped_text(rendered, &environment.cwd.inferred_native_path_string());
    rendered.push_str("</cwd>\n");
    if environment.status != EnvironmentStatus::Available {
        rendered.push_str(indent);
        rendered.push_str("<status>");
        rendered.push_str(environment.status.as_str());
        rendered.push_str("</status>\n");
    }
    if let Some(error) = &environment.error {
        rendered.push_str(indent);
        rendered.push_str("<error>");
        push_xml_escaped_text(rendered, error);
        rendered.push_str("</error>\n");
    }
    if let Some(shell) = &environment.shell {
        rendered.push_str(indent);
        rendered.push_str("<shell>");
        push_xml_escaped_text(rendered, shell);
        rendered.push_str("</shell>\n");
    }
    if let Some(access) = environment.network_access {
        rendered.push_str(indent);
        rendered.push_str(&format!("<network access=\"{access}\" />\n"));
    }
    if let Some(filesystem) = &environment.filesystem {
        rendered.push_str(indent);
        rendered.push_str(&filesystem.render());
        rendered.push('\n');
    }
}

fn push_optional_element(rendered: &mut String, name: &str, value: Option<&str>) {
    let Some(value) = value else {
        return;
    };
    rendered.push_str("  <");
    rendered.push_str(name);
    rendered.push('>');
    push_xml_escaped_text(rendered, value);
    rendered.push_str("</");
    rendered.push_str(name);
    rendered.push_str(">\n");
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EnvironmentState {
    cwd: PathUri,
    status: EnvironmentStatus,
    shell: Option<String>,
    error: Option<String>,
    legacy_designation: bool,
    filesystem: Option<Arc<FileSystemContext>>,
    network_access: Option<NetworkAccess>,
}

impl EnvironmentState {
    pub(crate) fn for_lookup(selection: &TurnEnvironmentState) -> Self {
        let mut info = project_environment(
            selection,
            /*per_environment*/ true,
            /*legacy_environment*/ None,
            FileSystemFormat::Full,
        );
        info.include_readiness(selection, &mut ErrorContextBudget::default());
        info
    }

    fn include_readiness(
        &mut self,
        selection: &TurnEnvironmentState,
        budget: &mut ErrorContextBudget,
    ) {
        let readiness = selection.readiness();
        self.status = readiness.unwrap_or(EnvironmentStatus::Failed);
        self.error = readiness
            .err()
            .map(|error| budget.take(error))
            .filter(|detail| !detail.is_empty())
            .map(str::to_owned);
    }
}

fn display_name(
    registered: &RegisteredEnvironmentId,
    model_id: Option<ModelEnvironmentId>,
) -> String {
    model_id.map_or_else(|| registered.to_string(), |id| id.to_string())
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct EnvironmentsSnapshot {
    // Remember the window's naming mode even after the last executor detaches.
    // TODO(anp): Once registered-only windows are retired, require model_id and drop this flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    uses_model_ids: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    roster: Option<BTreeSet<String>>,
    // Keep the registered keys stable for legacy rollouts and their merge patches.
    environments: BTreeMap<RegisteredEnvironmentId, EnvironmentSnapshot>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    per_environment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell_version: Option<String>,
    current_date: Option<String>,
    // Changing the time basis must emit an update even when the date stays the same.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    current_date_is_utc: bool,
    timezone: Option<String>,
    network: Option<String>,
    filesystem: Option<String>,
    subagents: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct EnvironmentSnapshot {
    // Removals must use the recorded name even when the executor is no longer selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_id: Option<ModelEnvironmentId>,
    cwd: String,
    status: EnvironmentStatus,
    shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    // Retain the wire name so older readers can resume the shared layout.
    #[serde(
        default,
        rename = "is_primary",
        skip_serializing_if = "std::ops::Not::not"
    )]
    legacy_designation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filesystem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network_access: Option<NetworkAccess>,
}

impl EnvironmentSnapshot {
    fn has_same_diff_value(&self, other: &Self, mode: EnvironmentStatusMode) -> bool {
        let same_status_and_shell = match mode {
            EnvironmentStatusMode::Inline => {
                self.status == other.status
                    && self.error == other.error
                    && self
                        .shell
                        .as_ref()
                        .zip(other.shell.as_ref())
                        .is_none_or(|(current, previous)| current == previous)
            }
            // Ignore readiness in older checkpoints, but publish a newly discovered shell.
            EnvironmentStatusMode::OnUse => self
                .shell
                .as_ref()
                .is_none_or(|shell| Some(shell) == other.shell.as_ref()),
        };
        self.model_id == other.model_id
            && self.cwd == other.cwd
            && self.legacy_designation == other.legacy_designation
            && self.filesystem == other.filesystem
            && self.network_access == other.network_access
            && same_status_and_shell
    }
}

async fn powershell_version(shell_path: &Path) -> Option<String> {
    if let Some(version) = {
        let versions = POWERSHELL_VERSIONS.lock().await;
        versions.get(shell_path).cloned()
    } {
        return version;
    }

    let mut command = powershell_version_command(shell_path);
    let version = tokio::time::timeout(Duration::from_secs(2), command.output())
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(parse_powershell_version);
    POWERSHELL_VERSIONS
        .lock()
        .await
        .insert(shell_path.to_owned(), version.clone());
    version
}

fn powershell_version_command(shell_path: &Path) -> Command {
    let mut command = Command::new(shell_path);
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$PSVersionTable.PSVersion.ToString()",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
}

fn parse_powershell_version(output: Output) -> Option<String> {
    if !output.status.success() || output.stdout.len() > 64 {
        return None;
    }
    let mut components = std::str::from_utf8(&output.stdout).ok()?.trim().split('.');
    let major = components.next()?.parse::<u16>().ok()?;
    let minor = components.next()?.parse::<u16>().ok()?;
    Some(format!("{major}.{minor}"))
}

/// Project every selection in order, so either set of IDs can be paired with the result.
fn environment_states<'a>(
    snapshot: &'a TurnEnvironmentSnapshot,
    per_environment: bool,
    legacy_environment: Option<&'a TurnEnvironment>,
    filesystem_format: FileSystemFormat,
) -> impl Iterator<Item = EnvironmentState> + 'a {
    let mut error_budget = ErrorContextBudget::default();
    snapshot.registrations().map(move |state| {
        let mut info = project_environment(
            state,
            per_environment,
            legacy_environment,
            filesystem_format,
        );
        if snapshot.status_mode == EnvironmentStatusMode::Inline {
            info.include_readiness(state, &mut error_budget);
        }
        info
    })
}

fn project_environment(
    state: &TurnEnvironmentState,
    per_environment: bool,
    legacy_environment: Option<&TurnEnvironment>,
    filesystem_format: FileSystemFormat,
) -> EnvironmentState {
    // Available omits the status element. Inline prompts and explicit lookups
    // add live readiness after projecting the captured metadata.
    match state.resolved() {
        Some(environment) => {
            let permissions = environment.permission_profile();
            EnvironmentState {
                cwd: environment.cwd().clone(),
                status: EnvironmentStatus::Available,
                error: None,
                shell: environment
                    .shell
                    .as_ref()
                    .map(|shell| shell.name().to_string()),
                legacy_designation: legacy_environment.is_some_and(|legacy| {
                    legacy.selection.environment_id == environment.selection.environment_id
                }),
                filesystem: per_environment.then(|| {
                    Arc::new(FileSystemContext::from_permission_profile(
                        permissions,
                        environment.workspace_roots(),
                        filesystem_format,
                    ))
                }),
                network_access: per_environment.then(|| {
                    if permissions.network_sandbox_policy().is_enabled() {
                        NetworkAccess::Enabled
                    } else {
                        NetworkAccess::Restricted
                    }
                }),
            }
        }
        None => EnvironmentState {
            cwd: state.selection().cwd.clone(),
            status: EnvironmentStatus::Available,
            error: None,
            shell: None,
            legacy_designation: false,
            filesystem: None,
            network_access: None,
        },
    }
}

fn is_legacy_single(environments: &Environments, mode: EnvironmentStatusMode) -> bool {
    let Environments::Registered(entries) = environments else {
        return false;
    };
    let [(_, state)] = entries.as_slice() else {
        return false;
    };
    match mode {
        EnvironmentStatusMode::Inline => state.status == EnvironmentStatus::Available,
        EnvironmentStatusMode::OnUse => state.legacy_designation,
    }
}

fn environment_context_markers() -> (&'static str, &'static str) {
    (
        codex_protocol::protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
        codex_protocol::protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG,
    )
}

pub(crate) fn network_from_turn_context(turn_context: &TurnContext) -> Option<NetworkContext> {
    let network = turn_context
        .config
        .config_layer_stack
        .requirements()
        .network
        .as_ref()?;

    Some(NetworkContext::new(
        network
            .domains
            .as_ref()
            .and_then(codex_config::NetworkDomainPermissionsToml::allowed_domains)
            .unwrap_or_default(),
        network
            .domains
            .as_ref()
            .and_then(codex_config::NetworkDomainPermissionsToml::denied_domains)
            .unwrap_or_default(),
    ))
}

#[cfg(test)]
#[path = "environment_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "environment_render_tests.rs"]
mod render_tests;

pub(crate) fn format_agent_paths(paths: impl Iterator<Item = AgentPath>) -> String {
    const MAX_AGENTS: usize = 8;
    const MAX_BYTES: usize = 1_024;
    let mut lines = Vec::new();
    let mut rendered_bytes = "  <subagents>\n  </subagents>\n".len();
    for path in paths {
        if lines.len() == MAX_AGENTS {
            break;
        }
        let line = format!(r#"<agent name="{path}" />"#);
        let line_bytes = "    \n".len() + line.len();
        if rendered_bytes + line_bytes <= MAX_BYTES {
            rendered_bytes += line_bytes;
            lines.push(line);
        }
    }
    lines.join("\n")
}
