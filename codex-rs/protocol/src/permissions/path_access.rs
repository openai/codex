//! Match lexical policy paths against one executor context.
//! Resolve symbolic roots, precedence depths, and metadata paths once within an operation.

use super::FileSystemAccessMode;
use super::FileSystemSandboxKind;
use super::FileSystemSandboxPolicy;
use super::FileSystemSandboxPolicyContext;
use super::ProtectedMetadata;
use codex_utils_path_uri::PathUri;
use std::borrow::Cow;
use std::sync::OnceLock;

pub(crate) struct PathAccessMatcher<'a> {
    pub(crate) policy: Cow<'a, FileSystemSandboxPolicy>,
    pub(crate) context: FileSystemSandboxPolicyContext<'a>,
    paths: OnceLock<ResolvedPaths>,
    full_disk_write_access: OnceLock<bool>,
}

struct ResolvedPaths {
    entries: Vec<PathAccessEntry>,
    has_ambiguous_root: bool,
    protected_metadata: OnceLock<Vec<(PathUri, ProtectedMetadata)>>,
}

struct PathAccessEntry {
    root: PathUri,
    access: FileSystemAccessMode,
    depth: Option<usize>,
}

impl<'a> PathAccessMatcher<'a> {
    pub(crate) fn new(
        policy: Cow<'a, FileSystemSandboxPolicy>,
        context: FileSystemSandboxPolicyContext<'a>,
    ) -> Self {
        Self {
            policy,
            context,
            paths: OnceLock::new(),
            full_disk_write_access: OnceLock::new(),
        }
    }

    fn paths(&self) -> &ResolvedPaths {
        self.paths.get_or_init(|| {
            let entries: Vec<_> = self
                .policy
                .resolved_entries(&self.context)
                .into_iter()
                .map(|(root, access)| PathAccessEntry {
                    depth: root.lexical_depth(),
                    root,
                    access,
                })
                .collect();
            let has_ambiguous_root = entries
                .iter()
                .any(|entry| entry.depth.is_none() && !entry.root.is_opaque());
            ResolvedPaths {
                entries,
                has_ambiguous_root,
                protected_metadata: OnceLock::new(),
            }
        })
    }

    pub(crate) fn resolve_access(&self, path: &PathUri) -> FileSystemAccessMode {
        match self.policy.kind {
            FileSystemSandboxKind::Unrestricted | FileSystemSandboxKind::ExternalSandbox => {
                return FileSystemAccessMode::Write;
            }
            FileSystemSandboxKind::Restricted => {}
        }
        let convention = self.context.cwd.infer_path_convention();
        if convention.is_none()
            || path.infer_path_convention() != convention
            || path.lexical_depth().is_none()
            || self.context.cwd.lexical_depth().is_none()
        {
            return FileSystemAccessMode::Deny;
        }

        let paths = self.paths();
        if paths.has_ambiguous_root {
            return FileSystemAccessMode::Deny;
        }
        self.matching_rule(path)
            .map(|(_, access)| access)
            .unwrap_or(FileSystemAccessMode::Deny)
    }

    fn matching_rule(&self, path: &PathUri) -> Option<(usize, FileSystemAccessMode)> {
        self.paths()
            .entries
            .iter()
            .filter_map(|entry| {
                let depth = entry.depth?;
                path.starts_with(&entry.root)
                    .then_some((depth, entry.access))
            })
            .max()
    }

    pub(crate) fn has_full_disk_write_access(&self) -> bool {
        *self.full_disk_write_access.get_or_init(|| {
            self.policy
                .has_full_disk_write_access_with_context(&self.context)
        })
    }

    pub(crate) fn can_write_path(&self, path: &PathUri) -> bool {
        self.resolve_access(path).can_write()
            && (self.has_full_disk_write_access() || self.metadata_write_denial(path).is_none())
    }

    pub(crate) fn writable_paths(&self) -> impl Iterator<Item = &PathUri> {
        self.paths()
            .entries
            .iter()
            .filter(|entry| entry.access.can_write())
            .map(|entry| &entry.root)
    }

    pub(crate) fn metadata_write_denial(&self, path: &PathUri) -> Option<ProtectedMetadata> {
        if !matches!(self.policy.kind, FileSystemSandboxKind::Restricted) {
            return None;
        }
        let paths = self.paths();
        let protected_metadata = paths.protected_metadata.get_or_init(|| {
            self.writable_paths()
                .flat_map(|root| {
                    ProtectedMetadata::ALL.into_iter().filter_map(|metadata| {
                        root.join_descendant(metadata.as_str())
                            .ok()
                            .map(|protected| (protected, metadata))
                    })
                })
                .collect()
        });
        let (protected, metadata) = protected_metadata
            .iter()
            .find(|(root, _)| path.starts_with(root))?;
        (!self
            .writable_paths()
            .any(|root| path.starts_with(root) && root.starts_with(protected)))
        .then_some(*metadata)
    }
}

#[cfg(target_os = "linux")]
impl FileSystemSandboxPolicy {
    /// A physical deny found through a link or glob can only be reopened
    /// by a more specific rule at the target. An alias grant alone never suffices.
    pub fn allows_reopening(
        &self,
        cwd: &std::path::Path,
        target: &std::path::Path,
        denied: &std::path::Path,
        requested: FileSystemAccessMode,
    ) -> bool {
        let Ok(denied) = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(denied)
        else {
            return false;
        };
        let denied = PathUri::from(denied);
        super::with_local_policy_context(target, cwd, |path, ctx| {
            let matcher = PathAccessMatcher::new(Cow::Borrowed(self), *ctx);
            if !path.starts_with(&denied)
                || !matcher.matching_rule(path).is_some_and(|(depth, _)| {
                    denied.lexical_depth().is_some_and(|parent| depth > parent)
                })
            {
                return false;
            }
            match requested {
                FileSystemAccessMode::Read => matcher.resolve_access(path).can_read(),
                FileSystemAccessMode::Write => {
                    matcher.metadata_write_denial(path).is_none()
                        && self.can_write_local_path_with_cwd(target, cwd)
                }
                FileSystemAccessMode::Deny => false,
            }
        })
        .unwrap_or(false)
    }
}
