//! Check Windows launcher identity and pipe selection against real local listeners.

use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::windows::named_pipe::ServerOptions;

fn local_binding() -> serde_json::Value {
    // SAFETY: GetCurrentProcess returns a borrowed pseudo-handle for this test process.
    let created = creation_time(unsafe { GetCurrentProcess() }).unwrap();
    json!({
        "path": format!(r"\\.\pipe\codex-mcp-{}", Uuid::new_v4()),
        "pid": std::process::id(),
        "creation_time": created.to_string(),
    })
}

#[test]
fn launcher_must_be_the_immediate_parent() {
    let parent = parent_pid().expect("test process has a parent");
    assert!(ParentSocket::is_launcher(parent));
    assert!(!ParentSocket::is_launcher(std::process::id()));
    assert!(!ParentSocket::is_launcher(0));
}

#[tokio::test]
async fn rejects_other_devices_and_remote_or_nested_pipes() {
    let mut socket: ParentSocket = serde_json::from_value(local_binding()).unwrap();
    let id = Uuid::new_v4();
    for path in [
        format!(r"\\server\pipe\codex-mcp-{id}"),
        format!(r"\\?\pipe\codex-mcp-{id}"),
        format!(r"\\.\pipe\codex-mcp-{id}\..\other"),
        format!(r"\\.\pipe\other-{id}"),
        format!(r"\\.\pipe\codex-mcp-{}", Uuid::nil()),
        format!("\\\\.\\pipe\\codex-mcp-{id}\0"),
    ] {
        socket.path = path.into();
        assert_eq!(
            socket.connect().await.err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
    }
}

#[tokio::test]
async fn rechecks_pipe_owner_before_returning_a_stream() -> io::Result<()> {
    let mut socket: ParentSocket = serde_json::from_value(local_binding())?;
    let mut listener = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&socket.path)?;
    let mut client = socket.connect().await?;
    listener.connect().await?;
    client.write_all(b"mcp").await?;
    let mut bytes = [0; 3];
    listener.read_exact(&mut bytes).await?;
    assert_eq!(&bytes, b"mcp");
    drop(client);
    drop(listener);
    let _replacement = ServerOptions::new().create(&socket.path)?;
    socket.host.pid += 1;
    assert_eq!(
        socket.connect().await.err().map(|error| error.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
    Ok(())
}

#[tokio::test]
async fn malformed_endpoint_keeps_the_binding_but_rejects_the_connection() -> io::Result<()> {
    let binding = local_binding();
    for (field, value) in [
        ("pid", None),
        ("pid", Some(json!(null))),
        ("pid", Some(json!("invalid"))),
        ("pid", Some(json!(u64::MAX))),
        ("pid", Some(json!(0))),
        ("pid", Some(json!(-1))),
        ("path", None),
        ("path", Some(json!(null))),
        ("path", Some(json!(42))),
    ] {
        let mut invalid = binding.clone();
        if let Some(value) = value {
            invalid[field] = value;
        } else {
            invalid.as_object_mut().unwrap().remove(field);
        }
        let socket: ParentSocket = serde_json::from_value(invalid)?;
        assert_eq!(
            socket.connect().await.err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
    }
    Ok(())
}

#[tokio::test]
async fn matching_pipe_pid_requires_the_original_creation_time() -> io::Result<()> {
    let mut binding = local_binding();
    let _listener = ServerOptions::new().create(binding["path"].as_str().unwrap())?;
    let ticks: u64 = binding["creation_time"].as_str().unwrap().parse().unwrap();
    binding.as_object_mut().unwrap().remove("creation_time");
    let missing = binding.clone();
    binding["creation_time"] = json!(ticks);
    let numeric = binding.clone();
    binding["creation_time"] = json!((ticks - 1).to_string());

    for invalid in [missing, numeric, binding] {
        let socket: ParentSocket = serde_json::from_value(invalid)?;
        assert!(socket.host.handle.is_none());
        assert_eq!(
            socket.connect().await.err().map(|error| error.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
    }
    Ok(())
}
