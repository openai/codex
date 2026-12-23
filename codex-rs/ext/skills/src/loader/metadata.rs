use std::io;

use codex_exec_server::EnvironmentAccess;
use codex_skills::ParsedSkillMetadata;
use codex_skills::SkillDependencies;
use codex_skills::SkillInterface;
use codex_skills::SkillInterfaceAssetPolicy;
use codex_skills::SkillParseError;
use codex_skills::SkillPolicy;
use codex_skills::parse_skill_metadata;
use codex_skills::resolve_skill_interface;
use codex_utils_absolute_path::AbsolutePathBuf;

use super::SKILLS_METADATA_FILENAME;
use super::discovery::SkillMetadataDiscovery;
use super::discovery::get_discovery_metadata;
use super::discovery::read_discovery_file;

#[derive(Default)]
pub(super) struct LoadedSkillMetadata {
    pub(super) interface: Option<SkillInterface>,
    pub(super) dependencies: Option<SkillDependencies>,
    pub(super) policy: Option<SkillPolicy>,
}

pub(super) async fn load_host_skill_metadata(
    file_system: &dyn EnvironmentAccess,
    skill_path: &AbsolutePathBuf,
    metadata: &SkillMetadataDiscovery,
    plugin_root: Option<&AbsolutePathBuf>,
) -> Result<LoadedSkillMetadata, String> {
    let Some(skill_dir) = skill_path.parent() else {
        return Ok(LoadedSkillMetadata::default());
    };
    let ParsedSkillMetadata {
        interface,
        dependencies,
        policy,
    } = load_skill_metadata(file_system, metadata).await?;
    let asset_policy = match plugin_root {
        Some(plugin_root) => SkillInterfaceAssetPolicy::PluginShared { plugin_root },
        None => SkillInterfaceAssetPolicy::LocalOnly,
    };
    Ok(LoadedSkillMetadata {
        interface: resolve_skill_interface(interface, &skill_dir, asset_policy),
        dependencies,
        policy,
    })
}

/// Keep optional metadata best-effort, but never drop a skill's policy on timeout.
pub(super) async fn load_skill_metadata(
    file_system: &dyn EnvironmentAccess,
    metadata: &SkillMetadataDiscovery,
) -> Result<ParsedSkillMetadata, String> {
    let metadata_path = match metadata {
        SkillMetadataDiscovery::Present(path) => path,
        SkillMetadataDiscovery::Absent => return Ok(ParsedSkillMetadata::default()),
        SkillMetadataDiscovery::Probe(path) => {
            match get_discovery_metadata(file_system, path).await {
                Ok(metadata) if metadata.is_file => {}
                Ok(_) => return Ok(ParsedSkillMetadata::default()),
                Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                    return Err(format!("timed out reading {SKILLS_METADATA_FILENAME}"));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(ParsedSkillMetadata::default());
                }
                Err(error) => {
                    tracing::warn!(
                        "ignoring {path}: failed to stat {label}: {error}",
                        label = SKILLS_METADATA_FILENAME
                    );
                    return Ok(ParsedSkillMetadata::default());
                }
            }
            path
        }
    };

    let contents = match read_discovery_file(file_system, metadata_path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            return Err(format!("timed out reading {SKILLS_METADATA_FILENAME}"));
        }
        Err(error) => {
            tracing::warn!(
                "ignoring {metadata_path}: failed to read {label}: {error}",
                label = SKILLS_METADATA_FILENAME
            );
            return Ok(ParsedSkillMetadata::default());
        }
    };

    match parse_skill_metadata(&contents) {
        Ok(parsed) => Ok(parsed),
        Err(error) => {
            tracing::warn!(
                "ignoring {metadata_path}: invalid {label}: {error}",
                label = SKILLS_METADATA_FILENAME
            );
            Ok(ParsedSkillMetadata::default())
        }
    }
}

pub(super) fn sanitize_single_line(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn validate_len(
    value: &str,
    max_len: usize,
    field_name: &'static str,
) -> Result<(), SkillParseError> {
    if value.is_empty() {
        return Err(SkillParseError::MissingField(field_name));
    }
    if value.chars().count() > max_len {
        return Err(SkillParseError::InvalidField {
            field: field_name,
            reason: format!("exceeds maximum length of {max_len} characters"),
        });
    }
    Ok(())
}
