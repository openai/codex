//! Path-based Seatbelt restrictions for explicitly configured credential files.
//!
//! The caller must launch with controlled stdio and an explicit descriptor
//! allowlist. Path rules cannot revoke a descriptor inherited by the child.

use super::MACOS_PATH_TO_SEATBELT_EXECUTABLE;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

/// Adds late pathname restrictions to a generated sandbox-exec command.
///
/// Existing files must be regular files with a single hardlink. Protected
/// sessions also deny all `file-link` and `file-clone` operations to stop the
/// sandbox from creating alternate names or clones. Host-created aliases and
/// host moves of the original inode outside the configured path are not
/// protected. A replacement at the configured path remains denied.
/// Non-system symlink ancestors are rejected because blocking their traversal
/// would also block unrelated files beneath them.
///
/// This function does not close inherited file descriptors or validate stdio;
/// the caller must use a launch path that guarantees those properties.
pub fn protect_credential_files(
    command: &mut Vec<String>,
    paths: &[PathBuf],
) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    if command.first().map(String::as_str) != Some(MACOS_PATH_TO_SEATBELT_EXECUTABLE)
        || command.get(1).map(String::as_str) != Some("-p")
    {
        return Err("credential file protection requires a Seatbelt command".to_string());
    }
    let separator = command
        .iter()
        .position(|arg| arg == "--")
        .filter(|index| *index > 2)
        .ok_or_else(|| "invalid Seatbelt command".to_string())?;
    if paths.len() > 16 {
        return Err("too many protected credential files".to_string());
    }

    let mut params = Vec::new();
    let mut policy = String::from("\n(deny file-link file-clone)\n");
    for path in paths {
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(
                "credential file path must be absolute without parent components".to_string(),
            );
        }
        let canonical = path
            .canonicalize()
            .map_err(|_| "cannot resolve credential file path".to_string())?;
        let metadata = std::fs::metadata(&canonical)
            .map_err(|_| "cannot inspect credential file".to_string())?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err("credential file must be a regular file with one hardlink".to_string());
        }
        // Seatbelt sees /private/tmp/alias when /tmp/alias is a leaf symlink.
        // Keep that name protected even if the host later changes its target.
        let logical = AbsolutePathBuf::from_absolute_path(path)
            .and_then(|path| path.normalize_system_aliases())
            .map_err(|_| "cannot normalize credential file path".to_string())?;
        for spelling in BTreeSet::from([path.as_path(), logical.as_path(), canonical.as_path()]) {
            for (index, ancestor) in spelling.ancestors().enumerate() {
                if index > 256 {
                    return Err("credential file path has too many components".to_string());
                }
                let metadata = std::fs::symlink_metadata(ancestor)
                    .map_err(|_| "cannot inspect credential file ancestor".to_string())?;
                let standard_alias = if index > 0 && metadata.file_type().is_symlink() {
                    let target = match ancestor.to_str() {
                        Some("/var") => Some("/private/var"),
                        Some("/tmp") => Some("/private/tmp"),
                        Some("/etc") => Some("/private/etc"),
                        _ => None,
                    };
                    if metadata.uid() != 0
                        || !target.is_some_and(|target| {
                            ancestor.canonicalize().ok().as_deref() == Some(Path::new(target))
                        })
                    {
                        return Err("credential file has a symlink ancestor".to_string());
                    }
                    true
                } else {
                    false
                };
                let path = ancestor
                    .to_str()
                    .ok_or_else(|| "credential file path is not UTF-8".to_string())?;
                let name = format!("CODEX_CREDENTIAL_FILE_{}", params.len());
                if command[3..separator]
                    .iter()
                    .any(|arg| arg.starts_with(&format!("-D{name}=")))
                {
                    return Err("credential file Seatbelt parameter already exists".to_string());
                }
                params.push(format!("-D{name}={path}"));
                if !standard_alias {
                    policy.push_str(&format!(
                        "(deny file-read* (require-all (literal (param \"{name}\")) (vnode-type SYMLINK)))\n"
                    ));
                }
                if index == 0 {
                    policy.push_str(&format!(
                        "(deny file-read* file-write* (literal (param \"{name}\")))\n"
                    ));
                } else {
                    policy.push_str(&format!(
                        "(deny file-write-unlink (literal (param \"{name}\")))\n"
                    ));
                }
            }
        }
    }

    command[2].push_str(&policy);
    command.splice(separator..separator, params);
    Ok(())
}

#[cfg(test)]
#[path = "seatbelt_credential_files_tests.rs"]
mod tests;
