//! Opens private databases and their journals without automatic backups or recovery.
//! On Unix, the caller must keep the parent of the private directory trusted.

use super::DEFAULT_BUSY_TIMEOUT;
use super::DatabaseKind;
use super::JournalModePolicy;
use super::SqliteConfig;
#[cfg(windows)]
use codex_utils_path::windows_private;
use sqlx::SqlitePool;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Access {
    Read,
    Write,
    Create,
    Export,
}

/// Keep this guard with the database pool to prevent directory replacement on Windows.
pub(super) struct PrivateDbPath {
    path: PathBuf,
    #[cfg(windows)]
    _directory: std::os::windows::io::OwnedHandle,
}

impl PrivateDbPath {
    /// Checks the database and any existing journals, optionally creating a private directory
    /// and empty database file. Existing permissions are never changed.
    pub(super) fn open(path: PathBuf, create: bool) -> io::Result<Self> {
        let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        #[cfg(windows)]
        let (directory, guard) = if create {
            windows_private::prepare_private_directory(directory)?
        } else {
            windows_private::open_private_directory(directory)?
        };
        // Ancestor junctions can change while SQLite is opening additional connections.
        // Validate and open every file under the same directory pinned by the guard.
        #[cfg(windows)]
        let path = codex_utils_path::normalize_for_native_workdir(
            directory.join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?),
        );
        #[cfg(unix)]
        {
            if create
                && let Err(err) = fs::DirBuilder::new().mode(0o700).create(directory)
                && err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(err);
            }
            let metadata = fs::symlink_metadata(directory)?;
            if !metadata.is_dir() || metadata.mode() & 0o077 != 0 {
                return Err(io::Error::other("SQLite directory must be private"));
            }
            #[cfg(target_os = "macos")]
            check_acl(directory, AclPolicy::DenyOnly)?;
        }
        if create
            && fs::symlink_metadata(&path).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            #[cfg(windows)]
            let created = windows_private::create_private_file(&path);
            // Close the creation descriptor before publishing the 0600 file. Closing it
            // after another connection opens the database can release that connection's
            // process-wide POSIX locks.
            #[cfg(not(windows))]
            let created = tempfile::NamedTempFile::new_in(directory)?
                .into_temp_path()
                .persist_noclobber(&path)
                .map_err(io::Error::from);
            if let Err(err) = created
                && err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(err);
            }
        }

        // Another connection may remove a journal at any point during these checks.
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut candidate = path.clone();
            candidate.as_mut_os_string().push(suffix);
            let metadata = match fs::symlink_metadata(&candidate) {
                Err(err) if !suffix.is_empty() && err.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if !metadata.is_file() {
                return Err(io::Error::other("expected a regular SQLite file"));
            }
            #[cfg(unix)]
            if metadata.mode() & 0o077 != 0 || metadata.nlink() > 1 {
                return Err(io::Error::other("SQLite file must be private"));
            }
            #[cfg(target_os = "macos")]
            check_acl(&candidate, AclPolicy::DenyOnly)?;
            #[cfg(windows)]
            if suffix.is_empty() {
                windows_private::open_private_file(&candidate)?;
            } else if let Err(err) = windows_private::check_private_sidecar(&candidate)
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err);
            }
        }
        Ok(Self {
            path,
            #[cfg(windows)]
            _directory: guard,
        })
    }

    /// Check NFS before opening even a reader. Never migrate a private database
    /// automatically, since that would leave a backup behind after deletion.
    pub(super) async fn open_pool(
        &self,
        sqlite: &SqliteConfig,
        access: Access,
    ) -> anyhow::Result<SqlitePool> {
        let path = &self.path;
        let policy = if access == Access::Export {
            // Exports must replay as a single file, including on NFS.
            JournalModePolicy::RequireDelete
        } else if sqlite.database_is_on_nfs(path).await? {
            if tokio::fs::metadata(path).await?.len() != 0
                && crate::NfsDbMigration::needs_migration(path).await?
            {
                anyhow::bail!(
                    "Private SQLite database {} requires DELETE journaling on NFS. Close all clients and convert it to DELETE on a local filesystem.",
                    path.display()
                );
            }
            JournalModePolicy::RequireDelete
        } else {
            JournalModePolicy::InitializeWal
        };
        if access == Access::Read {
            return Ok(sqlite
                .open_read_only_pool(path, Some(DEFAULT_BUSY_TIMEOUT))
                .await?);
        }
        sqlite
            .connect_read_write_pool(
                path,
                policy,
                DatabaseKind::PrivateImages,
                /*recover_spec*/ None,
                /*telemetry_override*/ None,
            )
            .await
    }
}

#[cfg(target_os = "macos")]
pub(super) enum AclPolicy {
    DenyOnly,
    NoEntries,
}

/// macOS ACLs can grant access independently of Unix mode bits and propagate to journals.
/// Inspect the path without opening a second descriptor on a live SQLite file.
#[cfg(target_os = "macos")]
pub(super) fn check_acl(path: &std::path::Path, policy: AclPolicy) -> io::Result<()> {
    use std::ffi::CString;
    use std::ffi::c_char;
    use std::ffi::c_int;
    use std::ffi::c_uint;
    use std::ffi::c_void;
    use std::os::unix::ffi::OsStrExt;

    // macOS <sys/acl.h>.
    const ACL_TYPE_EXTENDED: c_uint = 0x100;
    const ACL_EXTENDED_DENY: c_uint = 2;
    unsafe extern "C" {
        fn acl_get_link_np(path: *const c_char, kind: c_uint) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_uint) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is NUL-terminated. The returned ACL is freed below.
    let acl = unsafe { acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        // macOS reports ENOENT for files without extended ACLs.
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(error)
        };
    }

    let mut index = 0;
    let result = loop {
        let mut entry = std::ptr::null_mut();
        // SAFETY: acl remains live and entry is writable.
        if unsafe { acl_get_entry(acl, index, &mut entry) } != 0 {
            let error = io::Error::last_os_error();
            // On macOS the first out-of-bounds index returns EINVAL.
            break if error.kind() == io::ErrorKind::InvalidInput {
                Ok(())
            } else {
                Err(error)
            };
        }
        if matches!(policy, AclPolicy::NoEntries) {
            break Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "automatic migration cannot preserve extended ACLs. Restrict access to the database directory before explicit migration and restore the ACLs before reopening access",
            ));
        }
        let mut tag = 0;
        // SAFETY: entry is borrowed from the live ACL and tag is writable.
        if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 {
            break Err(io::Error::last_os_error());
        }
        if tag != ACL_EXTENDED_DENY {
            break Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private SQLite paths must not grant access through an ACL",
            ));
        }
        index += 1;
    };
    // SAFETY: acl is owned and no borrowed entries are used after this call.
    unsafe { acl_free(acl) };
    result
}

#[cfg(all(test, unix))]
#[path = "private_tests.rs"]
mod tests;
