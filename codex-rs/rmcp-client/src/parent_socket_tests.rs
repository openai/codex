#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tokio::io::AsyncReadExt;
use tokio::net::UnixListener;

fn private_dir() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

#[tokio::test]
async fn only_the_expected_listener_receives_an_mcp_stream() -> io::Result<()> {
    let dir = private_dir()?;
    let path = dir.path().join("mcp");
    let listener = UnixListener::bind(&path)?;
    let pid = std::process::id().cast_signed();
    let mut socket = ParentSocket { path, pid: pid + 1 };
    assert_eq!(
        socket.connect().await.err().map(|error| error.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
    let (mut peer, _) = listener.accept().await?;
    assert_eq!(peer.read(&mut [0]).await?, 0);

    socket.pid = pid;
    socket.connect().await?;
    Ok(())
}

#[tokio::test]
async fn rechecks_directory_permissions_before_connecting() -> io::Result<()> {
    let dir = private_dir()?;
    let socket = ParentSocket {
        path: dir.path().join("mcp"),
        pid: std::process::id().cast_signed(),
    };
    let listener = std::os::unix::net::UnixListener::bind(&socket.path)?;
    listener.set_nonblocking(true)?;
    socket.connect().await?;
    listener.accept()?;

    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750))?;
    assert_eq!(
        socket.connect().await.err().map(|error| error.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[tokio::test]
async fn rejects_a_symlink_as_the_socket_directory() -> io::Result<()> {
    let dir = private_dir()?;
    let _listener = UnixListener::bind(dir.path().join("mcp"))?;
    let link = dir.path().join("alias");
    std::os::unix::fs::symlink(dir.path(), &link)?;
    let socket = ParentSocket {
        path: link.join("mcp"),
        pid: std::process::id().cast_signed(),
    };
    assert_eq!(
        socket.connect().await.err().map(|error| error.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
    Ok(())
}

#[tokio::test]
async fn rejects_relative_socket_path() {
    let socket = ParentSocket {
        path: "mcp".into(),
        pid: std::process::id().cast_signed(),
    };
    assert_eq!(
        socket.connect().await.err().map(|error| error.kind()),
        Some(io::ErrorKind::InvalidInput)
    );
}
