//! Exercise directory claims and redirect boundaries over the app-server protocol.

use super::DEFAULT_READ_TIMEOUT;
use super::initialized_mcp;
use anyhow::Result;
use app_test_support::TestAppServer;
use codex_app_server_protocol::FsCreateUniqueDirectoryResponse;
use codex_app_server_protocol::RequestId;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::fs;
use std::path::Path;
use tempfile::TempDir;
use tokio::time::timeout;
use uuid::Uuid;

const METHOD: &str = "fs/createUniqueDirectory";

fn params(root: &Path) -> Value {
    json!({
        "path": root.join("group/batch/café notes"),
        "resolveSymlinksThrough": root,
        "subdirectories": ["data", "logs"],
    })
}

async fn response(server: &mut TestAppServer, id: i64) -> Result<FsCreateUniqueDirectoryResponse> {
    timeout(DEFAULT_READ_TIMEOUT, server.read_response(id)).await?
}

async fn error(server: &mut TestAppServer, params: Value) -> Result<i64> {
    let id = server.send_request(METHOD, Some(params)).await?;
    let error = timeout(
        DEFAULT_READ_TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert_eq!(
        error.error.data,
        Some(json!({"directoryClaimAttempted": false}))
    );
    Ok(error.error.code)
}

fn canonical(path: &Path) -> Result<AbsolutePathBuf> {
    Ok(AbsolutePathBuf::from_absolute_path(path)?.canonicalize()?)
}

#[tokio::test]
async fn concurrent_requests_claim_separate_directories() -> Result<()> {
    let home = TempDir::new()?;
    let root = home.path().join("runs");
    let mut server = initialized_mcp(&home).await?;
    let first = server.send_request(METHOD, Some(params(&root))).await?;
    let second = server.send_request(METHOD, Some(params(&root))).await?;
    let mut replies = [
        response(&mut server, first).await?,
        response(&mut server, second).await?,
    ];
    replies.sort_by(|left, right| left.path.cmp(&right.path));
    let parent = canonical(&root)?.join("group/batch");
    for (reply, name) in replies.into_iter().zip(["café notes", "café notes-2"]) {
        let path = parent.join(name);
        assert!(path.join("data").is_dir());
        assert!(path.join("logs").is_dir());
        assert_eq!(
            reply,
            FsCreateUniqueDirectoryResponse {
                path,
                subdirectories_created: true
            }
        );
    }
    Ok(())
}

#[tokio::test]
async fn uses_uuid_suffix_after_numbered_collisions_without_optional_fields() -> Result<()> {
    let home = TempDir::new()?;
    let parent = canonical(home.path())?.join("test");
    fs::create_dir(&parent)?;
    fs::write(parent.join("run"), "existing file")?;
    for number in 2..=100 {
        fs::create_dir(parent.join(format!("run-{number}")))?;
    }
    let mut server = initialized_mcp(&home).await?;
    let id = server
        .send_request(METHOD, Some(json!({"path":parent.join("run")})))
        .await?;
    let reply = response(&mut server, id).await?;
    let suffix = reply
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("run-"))
        .expect("run prefix");
    Uuid::parse_str(suffix)?;
    assert!(reply.subdirectories_created);
    assert_eq!(fs::read_dir(&reply.path)?.count(), 0);
    assert_eq!(fs::read_to_string(parent.join("run"))?, "existing file");
    Ok(())
}

#[tokio::test]
async fn validates_all_inputs_before_creating_ancestors() -> Result<()> {
    let home = TempDir::new()?;
    let root = canonical(home.path())?.join("valid").into_path_buf();
    let mut server = initialized_mcp(&home).await?;
    for (field, invalid) in [
        ("path", json!("relative")),
        ("path", json!(root.join("foo/../bar"))),
        ("path", json!(root.join("foo/."))),
        ("path", json!(root)),
        (
            "path",
            json!(root.with_file_name("valid-neighbor").join("child")),
        ),
        ("path", json!(root.join("..\\escape"))),
        ("path", json!(root.join("c:escape"))),
        ("path", json!(root.join("a\0b"))),
        ("path", json!(root.join("x".repeat(219)))),
        ("resolveSymlinksThrough", json!("relative")),
        ("resolveSymlinksThrough", json!(root.join("foo/.."))),
        ("subdirectories", json!(["valid", ".."])),
        ("subdirectories", json!(["child/escape"])),
        ("subdirectories", json!(["..\\escape"])),
        ("subdirectories", json!(["c:escape"])),
        ("subdirectories", json!(["a", "a"])),
        (
            "subdirectories",
            json!((0..17).map(|n| n.to_string()).collect::<Vec<_>>()),
        ),
    ] {
        let mut request = params(&root);
        request[field] = invalid;
        assert_eq!(error(&mut server, request).await?, -32600);
    }
    #[cfg(windows)]
    {
        let path = format!(r"\\?\{}\foo/../bar", root.display());
        assert_eq!(error(&mut server, json!({"path": path})).await?, -32600);
    }
    assert!(!root.exists());
    assert!(!home.path().join("valid-neighbor").exists());
    Ok(())
}

#[tokio::test]
async fn treats_tilde_as_a_literal_name() -> Result<()> {
    let home = TempDir::new()?;
    let parent = canonical(home.path())?;
    let mut server = initialized_mcp(&home).await?;
    let id = server
        .send_request(
            METHOD,
            Some(json!({
                "path": parent.as_path().join("~"),
                "resolveSymlinksThrough": parent,
                "subdirectories": ["~"],
            })),
        )
        .await?;
    let reply = response(&mut server, id).await?;
    assert_eq!(reply.path.as_path(), parent.as_path().join("~"));
    assert!(reply.subdirectories_created);
    assert!(parent.as_path().join("~/~").is_dir());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn resolves_only_explicitly_permitted_redirects() -> Result<()> {
    use std::os::unix::fs::symlink;
    let home = TempDir::new()?;
    let root = canonical(home.path())?.join("alias");
    let target = TempDir::new()?;
    let outside = TempDir::new()?;
    symlink(target.path(), &root)?;
    let mut server = initialized_mcp(&home).await?;
    let mut request = params(&root);
    request["resolveSymlinksThrough"] = Value::Null;
    error(&mut server, request).await?;
    assert_eq!(fs::read_dir(target.path())?.count(), 0);

    let group = root.join("group");
    symlink(outside.path(), &group)?;
    error(&mut server, params(&root)).await?;
    fs::remove_file(&group)?;
    let batch = group.join("batch");
    fs::create_dir_all(&batch)?;
    symlink(outside.path(), batch.join("café notes"))?;
    let id = server.send_request(METHOD, Some(params(&root))).await?;
    assert_eq!(
        response(&mut server, id).await?,
        FsCreateUniqueDirectoryResponse {
            path: canonical(target.path())?.join("group/batch/café notes-2"),
            subdirectories_created: true,
        }
    );
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn rejects_non_utf8_redirect_before_claiming_a_directory() -> Result<()> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let home = TempDir::new()?;
    let target = home.path().join(OsStr::from_bytes(b"bad\xffbytes"));
    fs::create_dir(&target)?;
    let alias = home.path().join("alias");
    symlink(&target, &alias)?;
    let mut server = initialized_mcp(&home).await?;

    assert_eq!(error(&mut server, params(&alias)).await?, -32600);
    assert_eq!(fs::read_dir(target)?.count(), 0);
    Ok(())
}
