//! Claim a fresh directory on the local filesystem. Only an explicitly named prefix
//! may be redirected. Every operation below it uses no-follow traversal.

use super::map_fs_error;
use codex_app_server_protocol::FsCreateUniqueDirectoryParams;
use codex_app_server_protocol::FsCreateUniqueDirectoryResponse;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::GetMetadataOptions;
use codex_utils_path_uri::PathUri;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use uuid::Uuid;

const EXCLUSIVE: CreateDirectoryOptions = CreateDirectoryOptions {
    recursive: false,
    follow_symlinks: false,
};

pub(super) async fn create(
    fs: &dyn ExecutorFileSystem,
    params: FsCreateUniqueDirectoryParams,
) -> Result<FsCreateUniqueDirectoryResponse, JSONRPCErrorError> {
    let FsCreateUniqueDirectoryParams {
        path,
        resolve_symlinks_through,
        subdirectories,
    } = params;
    let children = subdirectories.unwrap_or_default();
    let (parent, base_name) = prepare(fs, &path, resolve_symlinks_through.as_deref(), &children)
        .await
        .map_err(|err| {
            // Ancestors may already exist, but no candidate has been attempted.
            let mut error = map_fs_error(err);
            error.data = Some(serde_json::json!({ "directoryClaimAttempted": false }));
            error
        })?;
    claim(fs, &parent, base_name, children)
        .await
        .map_err(map_fs_error)
}

async fn prepare<'a>(
    fs: &dyn ExecutorFileSystem,
    path: &'a Path,
    resolve_symlinks_through: Option<&Path>,
    children: &[String],
) -> io::Result<(PathBuf, &'a str)> {
    let (parent, base_name) = validate_input(path, resolve_symlinks_through, children)?;
    let parent = if let Some(prefix) = resolve_symlinks_through {
        let prefix = PathUri::from_host_native_path(prefix)?;
        fs.create_directory(
            &prefix,
            CreateDirectoryOptions {
                recursive: true,
                follow_symlinks: true,
            },
            /*sandbox*/ None,
        )
        .await?;
        let resolved = fs
            .canonicalize(&prefix, /*sandbox*/ None)
            .await?
            .to_abs_path()?;
        // The resolved path must be representable in the JSON response before we claim a name.
        validate_path(resolved.as_path())?;
        resolved.as_path().join(parent)
    } else {
        parent.to_path_buf()
    };
    fs.create_directory(
        &PathUri::from_host_native_path(&parent)?,
        CreateDirectoryOptions {
            recursive: true,
            follow_symlinks: false,
        },
        /*sandbox*/ None,
    )
    .await?;

    Ok((parent, base_name))
}

async fn claim(
    fs: &dyn ExecutorFileSystem,
    parent: &Path,
    base_name: &str,
    children: Vec<String>,
) -> io::Result<FsCreateUniqueDirectoryResponse> {
    let candidates = std::iter::once(base_name.to_owned())
        .chain((2..=100).map(|number| format!("{base_name}-{number}")))
        .chain((0..5).map(|_| format!("{base_name}-{}", Uuid::new_v4())));
    for name in candidates {
        let path = parent.join(name);
        let directory = PathUri::from_host_native_path(&path)?;
        // Exclusive mkdir is the claim. Only an existing entry advances to the next name.
        match fs
            .create_directory(&directory, EXCLUSIVE, /*sandbox*/ None)
            .await
        {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            result => result?,
        }
        let subdirectories_created = create_children(fs, &path, children).await?;
        verify_directory(fs, &directory).await?;
        return Ok(FsCreateUniqueDirectoryResponse {
            path: directory.to_abs_path()?,
            subdirectories_created,
        });
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "unable to create a unique directory",
    ))
}

async fn create_children(
    fs: &dyn ExecutorFileSystem,
    path: &Path,
    children: Vec<String>,
) -> io::Result<bool> {
    let mut complete = true;
    for child in children {
        let child = PathUri::from_host_native_path(path.join(child))?;
        if fs
            .create_directory(&child, EXCLUSIVE, /*sandbox*/ None)
            .await
            .is_err()
            || verify_directory(fs, &child).await.is_err()
        {
            complete = false;
        }
    }
    Ok(complete)
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Returns the parent and preferred name. The parent is relative to `prefix` when supplied.
fn validate_input<'a>(
    path: &'a Path,
    prefix: Option<&Path>,
    children: &[String],
) -> io::Result<(&'a Path, &'a str)> {
    let raw_path = validate_path(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid_input("path must have a parent directory"))?;
    // Reserve room for a hyphen and a 36-byte UUID within a 255-byte component.
    let base_name = raw_path
        .trim_end_matches(std::path::is_separator)
        .rsplit(std::path::is_separator)
        .next()
        .filter(|name| name.len() <= 218 && valid_name(name))
        .ok_or_else(|| invalid_input("path must end in a directory name of up to 218 bytes"))?;
    if children.len() > 16
        || children
            .iter()
            .enumerate()
            .any(|(i, name)| name.len() > 255 || !valid_name(name) || children[..i].contains(name))
    {
        return Err(invalid_input(
            "subdirectories must contain at most 16 distinct directory names of up to 255 bytes",
        ));
    }
    let parent = if let Some(prefix) = prefix {
        validate_path(prefix)?;
        parent
            .strip_prefix(prefix)
            .map_err(|_| invalid_input("path must be below resolveSymlinksThrough"))?
    } else {
        parent
    };
    Ok((parent, base_name))
}

fn validate_path(path: &Path) -> io::Result<&str> {
    let raw = path
        .to_str()
        .ok_or_else(|| invalid_input("expected a UTF-8 path"))?;
    // Windows namespace normalization can turn '/' into a separator.
    if !path.is_absolute()
        || raw.split(std::path::is_separator).any(|part| part == "..")
        || raw.contains('\0')
    {
        return Err(invalid_input(
            "expected an absolute path without parent traversal",
        ));
    }
    #[cfg(windows)]
    for part in path.components() {
        use std::path::Component;
        use std::path::Prefix;
        match part {
            Component::Prefix(prefix)
                if !matches!(
                    prefix.kind(),
                    Prefix::Disk(_)
                        | Prefix::UNC(..)
                        | Prefix::VerbatimDisk(_)
                        | Prefix::VerbatimUNC(..)
                ) =>
            {
                return Err(invalid_input("unsupported path prefix"));
            }
            Component::Normal(name) if !name.to_str().is_some_and(valid_name) => {
                return Err(invalid_input("invalid path component"));
            }
            _ => {}
        }
    }
    Ok(raw)
}

fn valid_name(name: &str) -> bool {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\\', ':', '\0']) {
        return false;
    }
    #[cfg(windows)]
    {
        if name.ends_with([' ', '.'])
            || name.contains(['<', '>', '"', '|', '?', '*'])
            || name.bytes().any(|b| b < 32)
        {
            return false;
        }
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|port| {
                matches!(port.as_bytes(), [b'1'..=b'9']) || matches!(port, "¹" | "²" | "³")
            })
        {
            return false;
        }
    }
    true
}

async fn verify_directory(fs: &dyn ExecutorFileSystem, path: &PathUri) -> io::Result<()> {
    let metadata = fs
        .get_metadata(
            path,
            GetMetadataOptions {
                follow_symlinks: false,
            },
            /*sandbox*/ None,
        )
        .await?;
    if !metadata.is_directory || metadata.is_symlink {
        return Err(io::Error::other("expected a real directory"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "unique_directory_tests.rs"]
mod tests;
