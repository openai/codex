//! Projects filesystem permissions for each sandbox, preserving mutable paths where the backend binds them.

use super::FileSystemAccessMode;
use super::FileSystemSandboxEntry;
use super::FileSystemSandboxPolicy;
use super::LocalPolicyContext;
use super::normalize_effective_absolute_path;
use crate::protocol::WritableRoot;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::io;
use std::path::Path;

/// How a sandbox binds filesystem roots after access and precedence are resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileSystemPolicyProjection {
    /// Resolve roots and carveouts to their effective native paths.
    Native,
    /// Normalize trusted system aliases, leaving mutable components for the sandbox to bind.
    PreserveMutableRoots,
    /// Inherit root metadata writes from the root mount and retain literal paths for read denials.
    LinuxMounts,
    /// Only configured restrictions can make a host executable eligible to run before confinement.
    PreSandboxExecutable,
}

impl FileSystemPolicyProjection {
    pub(super) fn resolve_writable_path(self, path: AbsolutePathBuf) -> AbsolutePathBuf {
        match self {
            Self::Native | Self::LinuxMounts | Self::PreSandboxExecutable => {
                normalize_effective_absolute_path(path)
            }
            Self::PreserveMutableRoots => path.normalize_system_aliases().unwrap_or(path),
        }
    }
}

/// Compatibility queries keep configured roots. Enforcement also considers the
/// process scratch grants supplied by Seatbelt.
#[derive(Clone, Copy)]
pub(super) enum RootResolution<'a> {
    Compatibility(FileSystemPolicyProjection),
    Policy {
        projection: FileSystemPolicyProjection,
        scratch: &'a [AbsolutePathBuf],
    },
    PrepareLinuxMounts {
        implicit_tmpdir_root: Option<&'a Path>,
    },
}

impl<'a> RootResolution<'a> {
    pub(super) fn projection(self) -> FileSystemPolicyProjection {
        match self {
            Self::Compatibility(p) | Self::Policy { projection: p, .. } => p,
            Self::PrepareLinuxMounts { .. } => FileSystemPolicyProjection::LinuxMounts,
        }
    }

    pub(super) fn scratch(self) -> &'a [AbsolutePathBuf] {
        match self {
            Self::Policy { scratch, .. } => scratch,
            Self::Compatibility(_) | Self::PrepareLinuxMounts { .. } => &[],
        }
    }
}

/// Filesystem permissions resolved on the host that will enforce them.
///
/// Roots retain policy order. Deny globs remain patterns for the sandbox to enforce or expand.
/// Resolving these paths does not pin their targets; the sandbox still binds them at launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFileSystemPermissions {
    pub has_full_disk_read_access: bool,
    pub has_full_disk_write_access: bool,
    pub include_platform_defaults: bool,
    pub readable_roots: Vec<AbsolutePathBuf>,
    pub writable_roots: Vec<WritableRoot>,
    pub unreadable_roots: Vec<AbsolutePathBuf>,
    pub unreadable_globs: Vec<String>,
    pub glob_scan_max_depth: Option<usize>,
}

impl FileSystemSandboxPolicy {
    /// Resolve the roots for one enforcement operation after binding executor-owned paths.
    /// Returns an error if a protected metadata target cannot be resolved safely.
    pub fn resolve_for_enforcement(
        &self,
        cwd: &Path,
        projection: FileSystemPolicyProjection,
    ) -> io::Result<ResolvedFileSystemPermissions> {
        // Legacy workspace policies encode discovered gitdirs as optional read entries. A
        // repository cannot use one of those carveouts to authorize its own host-side helper.
        let mut policy = std::borrow::Cow::Borrowed(self);
        let optional_read = |entry: &FileSystemSandboxEntry| {
            entry.access == FileSystemAccessMode::Read && entry.skips_missing_path()
        };
        if projection == FileSystemPolicyProjection::PreSandboxExecutable
            && self.entries.iter().any(optional_read)
        {
            // Resume may have replaced a whole writable grant with an optional Read.
            // Treat it as writable only for host helper selection, never for launch.
            for entry in &mut policy.to_mut().entries {
                if optional_read(entry) {
                    entry.access = FileSystemAccessMode::Write;
                }
            }
        }
        policy.resolve_roots(
            cwd,
            RootResolution::Policy {
                projection,
                scratch: &[],
            },
        )
    }

    /// Resolve Linux mounts with the literal path that was granted only by the launch's `:tmpdir` rules.
    pub fn resolve_for_linux_mounts(
        &self,
        cwd: &Path,
        implicit_tmpdir_root: Option<&Path>,
    ) -> io::Result<ResolvedFileSystemPermissions> {
        self.resolve_roots(
            cwd,
            RootResolution::PrepareLinuxMounts {
                implicit_tmpdir_root,
            },
        )
    }

    /// Include process scratch defaults in the same projection as project grants.
    #[cfg(target_os = "macos")]
    pub fn resolve_for_seatbelt(
        &self,
        cwd: &Path,
        scratch: &[AbsolutePathBuf],
    ) -> io::Result<ResolvedFileSystemPermissions> {
        self.resolve_roots(
            cwd,
            RootResolution::Policy {
                projection: FileSystemPolicyProjection::PreserveMutableRoots,
                scratch,
            },
        )
    }

    fn resolve_roots(
        &self,
        cwd: &Path,
        resolution: RootResolution<'_>,
    ) -> io::Result<ResolvedFileSystemPermissions> {
        let projection = resolution.projection();
        let implicit_tmpdir_root = if let RootResolution::PrepareLinuxMounts {
            implicit_tmpdir_root,
        } = resolution
        {
            implicit_tmpdir_root
        } else {
            None
        };
        let mut resolved = ResolvedFileSystemPermissions {
            has_full_disk_read_access: self.has_full_disk_read_access(),
            has_full_disk_write_access: self.has_full_disk_write_access(),
            include_platform_defaults: self.include_platform_defaults(),
            readable_roots: Vec::new(),
            writable_roots: Vec::new(),
            unreadable_roots: Vec::new(),
            unreadable_globs: self.get_unreadable_globs_with_cwd(cwd),
            glob_scan_max_depth: self.glob_scan_max_depth,
        };
        if resolved.has_full_disk_read_access && resolved.has_full_disk_write_access {
            return Ok(resolved);
        }
        let entries = self.resolved_entries_with_bound_tmpdir(cwd, implicit_tmpdir_root);
        if entries.is_empty() && resolution.scratch().is_empty() {
            return Ok(resolved);
        }

        let context = LocalPolicyContext::new(cwd);
        let matching = context
            .as_ref()
            .and_then(|context| self.prepare_local_matching(&context.as_context()).ok());
        if let Some(matching) = &matching {
            if !resolved.has_full_disk_read_access {
                resolved.readable_roots = Self::readable_roots(&entries, matching);
            }
            if !resolved.has_full_disk_write_access
                && (!resolution.scratch().is_empty()
                    || entries.iter().any(|entry| entry.access.can_write()))
            {
                resolved.writable_roots =
                    self.writable_roots(cwd, &entries, matching, resolution)?;
            }
        }
        // If the matcher couldn't be prepared, withhold grants but keep explicit denials.
        resolved.unreadable_roots =
            Self::unreadable_roots(cwd, &entries, matching.as_ref(), projection);
        Ok(resolved)
    }
}
