//! Prepare macOS process scratch paths and their read exclusions.
//! The shared filesystem resolver applies write restrictions across all grants.

use super::SeatbeltAccessRoot;
use super::SeatbeltPreparationError;
use codex_protocol::permissions::ResolvedFileSystemPermissions;
use codex_utils_absolute_path::AbsolutePathBuf;

pub(super) fn paths() -> Result<Vec<AbsolutePathBuf>, SeatbeltPreparationError> {
    // Use the physical paths: /tmp and /var are trusted system aliases, and
    // the normal lowerer binds both roots and exclusions in that namespace.
    ["/private/tmp", "/private/var/tmp"]
        .into_iter()
        .map(AbsolutePathBuf::from_absolute_path)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| SeatbeltPreparationError::FileSystem(error.to_string()))
}

pub(super) fn read_roots(
    scratch_paths: Vec<AbsolutePathBuf>,
    filesystem: &ResolvedFileSystemPermissions,
) -> Vec<SeatbeltAccessRoot> {
    scratch_paths
        .into_iter()
        .map(|root| SeatbeltAccessRoot {
            path_match: super::SeatbeltPathMatch::Subpath,
            root,
            excluded_subpaths: filesystem.unreadable_roots.clone(),
            protected_metadata_names: Vec::new(),
        })
        .collect()
}
