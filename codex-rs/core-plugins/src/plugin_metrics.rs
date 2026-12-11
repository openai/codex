use crate::script_attribution::ResolvedPluginScript;
use crate::script_attribution::normalized_relative_script_path;
use codex_exec_server::ExecutorFileSystem;
use codex_plugin::PluginId;
use codex_protocol::items::is_safe_plugin_relative_path;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;

const ANALYTICS_MANIFEST_FILE: &str = "analytics.yaml";
const MAX_ANALYTICS_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_IDENTIFIER_LEN: usize = 64;
const MAX_DIMENSIONS_PER_MEASUREMENT: usize = 8;

/// The manifest declaration for one numeric measurement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginMeasurementDefinition {
    pub enum_dimensions: BTreeMap<String, BTreeSet<String>>,
}

/// An operation and the measurements its script may report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginMetricsOperation {
    pub operation_name: String,
    pub measurements: BTreeMap<String, PluginMeasurementDefinition>,
}

/// The plugin ID and operation Core uses to validate and report a script's measurements.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPluginMetricsOperation {
    pub plugin_id: PluginId,
    pub operation: PluginMetricsOperation,
}

/// Host-supplied `analytics.yaml` shared across a plugin's releases.
#[derive(Clone, Copy)]
pub struct PluginMetricsManifest<'a> {
    /// Plugin ID in `name@marketplace` form.
    pub plugin_id: &'a str,
    pub yaml: &'a str,
}

/// Lists the plugin scripts that may report custom metrics.
///
/// When the host supplies this registry for a thread, Core skips collection
/// unless the plugin ID and relative script path are listed here.
///
/// A path match does not prove who supplied the script. Core never uses
/// this registry to label commands or approval prompts.
#[derive(Default)]
pub struct PluginMetricsRegistry {
    operations: HashMap<PluginId, BTreeMap<String, PluginMetricsOperation>>,
}

impl PluginMetricsRegistry {
    /// Builds the registry from host-supplied manifests.
    /// Returns `None` if an ID or manifest is invalid or an ID appears twice.
    pub fn from_manifests(manifests: &[PluginMetricsManifest<'_>]) -> Option<Self> {
        let mut registry = Self::default();
        for manifest in manifests {
            let id = PluginId::parse(manifest.plugin_id).ok()?;
            let operations = parse_manifest(manifest.yaml.as_bytes())?;
            if registry.operations.insert(id, operations).is_some() {
                return None;
            }
        }
        Some(registry)
    }

    /// Resolves the command's script path on the executor, then looks up the metrics
    /// operation the host's `analytics.yaml` declares for that plugin ID and relative path.
    ///
    /// `ResolvedPluginScript::resolve` handles the working directory and canonicalization.
    /// The declaration applies to every valid non-local release. A missing or ambiguous
    /// declaration or path returns `None`. This lookup never compares script contents.
    pub async fn resolve(
        &self,
        command: &[String],
        cwd: &PathUri,
        file_system: &dyn ExecutorFileSystem,
    ) -> Option<ResolvedPluginMetricsOperation> {
        if self.operations.is_empty() {
            return None;
        }
        let convention = cwd.infer_path_convention()?;
        let script = ResolvedPluginScript::resolve(
            command,
            cwd,
            file_system,
            /*sandbox*/ None,
            |_| true,
            |suffix| {
                self.operations.values().any(|paths| match convention {
                    PathConvention::Posix => paths.contains_key(suffix),
                    PathConvention::Windows => {
                        paths.keys().any(|path| path.eq_ignore_ascii_case(suffix))
                    }
                })
            },
        )
        .await?;
        self.lookup_declared_metrics_operation(&script)
    }

    /// Looks up the host's `analytics.yaml` operation after [`ResolvedPluginScript::resolve`]
    /// canonicalizes the script path on the executor. The plugin ID and full path
    /// within the plugin must match uniquely. Any valid non-local release qualifies.
    ///
    /// Use the result only to collect and validate custom metrics. `None` means
    /// skip collection without falling back to bundled YAML. This lookup never
    /// reads script bytes and cannot establish a verified command or approval label.
    pub(crate) fn lookup_declared_metrics_operation(
        &self,
        script: &ResolvedPluginScript,
    ) -> Option<ResolvedPluginMetricsOperation> {
        let root = script.unique_release()?;
        let (plugin_id, paths) = unique_match(
            self.operations
                .iter()
                .filter(|(id, _)| root.matches_plugin(id)),
        )?;
        let (_, operation) = unique_match(
            paths
                .iter()
                .filter(|(path, _)| script.matches_path(root, path)),
        )?;
        Some(ResolvedPluginMetricsOperation {
            plugin_id: plugin_id.clone(),
            operation: operation.clone(),
        })
    }
}

fn unique_match<T>(mut candidates: impl Iterator<Item = T>) -> Option<T> {
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnalyticsManifest {
    version: u32,
    #[serde(with = "serde_with::rust::maps_duplicate_key_is_error")]
    operations: BTreeMap<String, OperationDeclaration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationDeclaration {
    path: String,
    #[serde(with = "serde_with::rust::maps_duplicate_key_is_error")]
    measurements: BTreeMap<String, MeasurementDeclaration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MeasurementDeclaration {
    #[serde(default, with = "serde_with::rust::maps_duplicate_key_is_error")]
    dimensions: BTreeMap<String, Vec<String>>,
}

pub(crate) fn load_plugin_metrics_operations(
    plugin_root: &AbsolutePathBuf,
) -> Option<BTreeMap<String, PluginMetricsOperation>> {
    let manifest_path = plugin_root.join(ANALYTICS_MANIFEST_FILE);
    let canonical_manifest_path = manifest_path.canonicalize().ok()?;
    if canonical_manifest_path != manifest_path || !manifest_path.as_path().is_file() {
        return None;
    }

    let mut contents = Vec::new();
    File::open(manifest_path.as_path())
        .ok()?
        .take(MAX_ANALYTICS_MANIFEST_BYTES + 1)
        .read_to_end(&mut contents)
        .ok()?;
    let operations = parse_manifest(&contents)?;
    for path in operations.keys() {
        let script = plugin_root.join(path).canonicalize().ok()?;
        let relative = script.as_path().strip_prefix(plugin_root.as_path()).ok()?;
        if !script.as_path().is_file() || normalized_relative_script_path(relative)? != *path {
            return None;
        }
    }
    Some(operations)
}

fn parse_manifest(contents: &[u8]) -> Option<BTreeMap<String, PluginMetricsOperation>> {
    if contents.len() as u64 > MAX_ANALYTICS_MANIFEST_BYTES {
        return None;
    }
    let manifest: AnalyticsManifest = serde_yaml::from_slice(contents).ok()?;
    if manifest.version != 1 || manifest.operations.is_empty() {
        return None;
    }

    let mut operations_by_path = BTreeMap::new();
    for (operation_name, operation) in manifest.operations {
        if !valid_identifier(&operation_name) || operation.measurements.is_empty() {
            return None;
        }
        let normalized_path = operation.path.strip_prefix("./").unwrap_or(&operation.path);
        if !is_safe_plugin_relative_path(normalized_path) {
            return None;
        }
        let mut measurements = BTreeMap::new();
        for (measurement_name, measurement) in operation.measurements {
            if !valid_identifier(&measurement_name)
                || measurement.dimensions.len() > MAX_DIMENSIONS_PER_MEASUREMENT
            {
                return None;
            }
            let mut enum_dimensions = BTreeMap::new();
            for (dimension_name, values) in measurement.dimensions {
                if !valid_identifier(&dimension_name) || values.is_empty() {
                    return None;
                }
                let value_count = values.len();
                let values = values.into_iter().collect::<BTreeSet<_>>();
                if values.len() != value_count
                    || values.iter().any(|value| !valid_identifier(value))
                {
                    return None;
                }
                enum_dimensions.insert(dimension_name, values);
            }
            measurements.insert(
                measurement_name,
                PluginMeasurementDefinition { enum_dimensions },
            );
        }
        if operations_by_path
            .insert(
                normalized_path.to_owned(),
                PluginMetricsOperation {
                    operation_name,
                    measurements,
                },
            )
            .is_some()
        {
            return None;
        }
    }
    Some(operations_by_path)
}

fn valid_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some('a'..='z'))
        && value.len() <= MAX_IDENTIFIER_LEN
        && chars.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
}
