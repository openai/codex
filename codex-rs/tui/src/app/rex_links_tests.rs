#![cfg(test)]
use super::*;
use pretty_assertions::assert_eq;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;

#[test]
fn rex_transcript_validates_the_open_file() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let cwd = PathUri::from_host_native_path(&root)?;
    let workspace = workspace(cwd.clone());
    let resolve = |name| candidate(&cwd, name);
    let path = root.join("note 1.md");
    let target = resolve("./note 1.md").expect("relative Markdown link");
    assert_eq!(target.to_path_buf(), path);
    assert_eq!(resolve(path.to_str().unwrap()), Some(target.clone()));
    assert!(target.to_url().as_str().ends_with("/note%201.md"));
    for name in [
        "../outside.md",
        "/elsewhere.md",
        ".env.txt",
        "a/.git/file.txt",
        "bad.html",
        "a\\b.md",
        "https://example.org/a.md",
    ] {
        assert!(resolve(name).is_none(), "{name}");
    }
    std::fs::write(&path, "hello")?;
    let identity =
        |file: &Path| LocalFile::from_metadata(file, &file.symlink_metadata().unwrap()).unwrap();
    let original = identity(&path);
    assert_eq!(validate(&workspace, &path, original), Ok(true));
    let other = root.join("new.md");
    std::fs::write(&other, "new")?;
    std::fs::rename(other, &path)?;
    assert_eq!(validate(&workspace, &path, original), Err(Retry));
    std::fs::write(&path, b"bad\0text")?;
    assert_eq!(validate(&workspace, &path, identity(&path)), Ok(false));
    std::fs::write(&path, "safe")?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    assert_eq!(validate(&workspace, &path, identity(&path)), Ok(false));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    let alias = root.join("alias.md");
    symlink(&path, &alias)?;
    assert_eq!(validate(&workspace, &alias, identity(&path)), Err(Retry));
    symlink(&root, root.join("dir"))?;
    assert_eq!(
        validate(&workspace, &root.join("dir/note 1.md"), identity(&path)),
        Err(Retry)
    );
    let image = root.join("card.png");
    std::fs::write(&image, "not a PNG")?;
    assert_eq!(validate(&workspace, &image, identity(&image)), Ok(false));
    image::RgbaImage::new(2, 2).save(&image).unwrap();
    assert_eq!(validate(&workspace, &image, identity(&image)), Ok(true));
    std::fs::File::create(&path)?.set_len(MAX_BYTES + 1)?;
    assert_eq!(validate(&workspace, &path, identity(&path)), Ok(false));
    Ok(())
}

#[test]
fn rex_transcript_discards_only_the_changed_target_and_rejects_late_results() -> std::io::Result<()>
{
    let root = tempfile::tempdir()?;
    let path = PathUri::from_host_native_path(root.path().join("guide.md"))?;
    let id = Uuid::new_v4();
    let (tx, target) = watch::channel(Some(path.to_url()));
    let mut links = RexLinks::default();
    links.visible.insert(path.clone(), Link { id, target });
    let changed = codex_utils_absolute_path::AbsolutePathBuf::try_from(path.to_path_buf())?;
    assert!(!links.invalidate(Uuid::new_v4(), std::slice::from_ref(&changed)));
    assert!(!links.invalidate(id, &[]));
    assert!(links.invalidate(id, &[changed]));
    assert!(tx.send(Some(path.to_url())).is_err());
    assert!(links.visible.is_empty());
    Ok(())
}

fn workspace(cwd: PathUri) -> Workspace {
    Workspace {
        key: BackendId::new().thread(codex_protocol::ThreadId::new()),
        cwd,
        frames: FrameRequester::test_dummy(),
        root: OnceLock::new(),
    }
}

#[test]
fn rex_transcript_rejects_a_replaced_workspace() -> std::io::Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("project");
    let sibling = base.join("sibling");
    let scope = workspace(PathUri::from_host_native_path(&root)?);
    let path = root.join("guide.md");
    assert!(scope.parent(&path).is_none());
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&sibling)?;
    assert!(scope.parent(&path).is_some());
    std::fs::rename(&root, base.join("original"))?;
    symlink(&sibling, &root)?;
    assert!(scope.parent(&path).is_none());
    assert!(workspace(scope.cwd.clone()).parent(&path).is_none());
    std::fs::remove_file(&root)?;
    std::fs::rename(&sibling, &root)?;
    assert!(scope.parent(&path).is_none());
    Ok(())
}

fn seed(links: &mut RexLinks, scope: Workspace) -> watch::Sender<Option<Url>> {
    let path = candidate(&scope.cwd, "guide.md").unwrap();
    let (tx, target) = watch::channel(Some(path.to_url()));
    links.scope = Some(Arc::new(scope));
    links.visible.insert(
        path,
        Link {
            id: Uuid::new_v4(),
            target,
        },
    );
    tx
}

#[tokio::test]
async fn rex_transcript_backend_change_only_retires_owned_links() -> color_eyre::Result<()> {
    let mut registry = crate::app::backend_registry::BackendRegistry::default();
    let root = tempfile::tempdir()?;
    let (draw, mut frames) = tokio::sync::broadcast::channel(1);
    let mut scope = workspace(PathUri::from_host_native_path(root.path())?);
    scope.frames = FrameRequester::new(draw);
    let owner = scope.key.backend_id;
    let tx = seed(&mut registry.rex_links, scope);
    registry.disconnect(BackendId::new());
    assert!(!tx.is_closed());
    registry.disconnect(owner);
    tokio::time::timeout(Duration::from_secs(2), frames.recv()).await??;
    assert!(tx.is_closed());
    Ok(())
}

#[tokio::test]
async fn rex_transcript_environment_removal_retires_links() -> color_eyre::Result<()> {
    use crate::app::tests::make_test_app_with_channels;
    use crate::app::tests::next_thread_settings_updated;
    use codex_app_server_client::AppServerEvent;
    use codex_app_server_protocol::ServerNotification;
    use codex_app_server_protocol::ThreadSettingsUpdateParams;
    let (mut app, _events, _ops) = make_test_app_with_channels().await;
    let root = tempfile::tempdir()?;
    app.config.cwd =
        codex_utils_absolute_path::AbsolutePathBuf::try_from(root.path().canonicalize()?)?;
    let mut server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
    let id = server.start_thread(&app.config).await?.session.thread_id;
    let key = server.backend_id().thread(id);
    let fs = AppServerFileSystem {
        request_handle: server.request_handle(),
    };
    let cwd = fs.preview_workspace(id).await?;
    let tx = seed(
        &mut app.backend_registry.rex_links,
        Workspace {
            key,
            ..workspace(cwd)
        },
    );
    server
        .thread_settings_update(ThreadSettingsUpdateParams {
            thread_id: id.to_string(),
            environments: Some(Vec::new()),
            ..Default::default()
        })
        .await?;
    let settings = next_thread_settings_updated(&mut server, id).await;
    assert!(fs.preview_workspace(id).await.is_err());
    Box::pin(app.handle_app_server_event(
        &server,
        AppServerEvent::ServerNotification(Box::new(ServerNotification::ThreadSettingsUpdated(
            settings,
        ))),
    ))
    .await;
    server.shutdown().await?;
    assert!(tx.is_closed());
    Ok(())
}

#[tokio::test]
async fn rex_transcript_retries_failed_workspace_checks() -> color_eyre::Result<()> {
    // Fail once before watching, before opening, or before publishing the unchanged file.
    for fail_at in 1..=3 {
        check_workspace_retry(Failure::Request(fail_at)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn rex_transcript_retries_transient_file_errors() -> color_eyre::Result<()> {
    // Temporarily hide the parent before opening or before the final identity check.
    for fail_at in [2, 3] {
        check_workspace_retry(Failure::Directory(fail_at)).await?;
    }
    Ok(())
}

#[derive(PartialEq)]
enum Failure {
    Request(usize),
    Directory(usize),
}

async fn check_workspace_retry(failure: Failure) -> color_eyre::Result<()> {
    use codex_app_server_client::AppServerRequestHandle;
    use codex_app_server_client::RemoteAppServerClient;
    use codex_app_server_client::RemoteAppServerConnectArgs;
    use codex_app_server_client::RemoteAppServerEndpoint;
    use futures::SinkExt;
    use futures::StreamExt;
    use serde_json::json;
    use tokio_tungstenite::tungstenite::Message;
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let root = base.join("project");
    std::fs::create_dir(&root)?;
    let cwd = PathUri::from_host_native_path(&root)?;
    let path = candidate(&cwd, "demo.md").unwrap();
    std::fs::write(root.join("demo.md"), "synthetic")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let websocket_url = format!("ws://{}", listener.local_addr()?);
    let rpc = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut count = 0;
        let hidden = base.join("hidden");
        while let Some(Ok(Message::Text(msg))) = socket.next().await {
            let req: serde_json::Value = serde_json::from_str(&msg).unwrap();
            let result = match req["method"].as_str() {
                Some("initialize") => json!({"userAgent":"rex-test","codexHome":root}),
                Some("thread/read") => {
                    count += 1;
                    if failure == Failure::Directory(count) {
                        std::fs::rename(&root, &hidden).unwrap();
                    }
                    if failure == Failure::Request(count) {
                        let error = json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "error": {"code": -32603, "message": "temporary"}
                        });
                        socket
                            .send(Message::Text(error.to_string().into()))
                            .await
                            .unwrap();
                        continue;
                    }
                    json!({"thread": {"environments": [{
                        "environmentId": codex_exec_server::LOCAL_ENVIRONMENT_ID,
                        "cwd": root,
                        "runtimeWorkspaceRoots": []
                    }]}})
                }
                Some("fs/watch") => json!({"path":root}),
                Some("fs/unwatch") => {
                    // Restore the exact same directory once the failed attempt releases its watch.
                    if hidden.exists() {
                        std::fs::rename(&hidden, &root).unwrap();
                    }
                    json!({})
                }
                _ => continue,
            };
            let reply = json!({"jsonrpc":"2.0", "id":req["id"], "result":result});
            socket
                .send(Message::Text(reply.to_string().into()))
                .await
                .unwrap();
        }
    });
    let remote = RemoteAppServerClient::connect(RemoteAppServerConnectArgs {
        required_human_approval: false,
        endpoint: RemoteAppServerEndpoint::WebSocket {
            websocket_url,
            auth_token: None,
        },
        client_name: "rex-test".into(),
        client_version: "test".into(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: 8,
    })
    .await?;
    let validation = Validation {
        fs: AppServerFileSystem {
            request_handle: AppServerRequestHandle::Remote(remote.request_handle()),
        },
        workspace: Arc::new(workspace(cwd)),
        path: path.clone(),
        id: Uuid::new_v4(),
        decoder: Arc::new(Semaphore::new(1)),
    };
    let (tx, mut rx) = watch::channel(None);
    let task = tokio::spawn(validation.run(tx));
    let expected = path.to_url();
    tokio::time::timeout(Duration::from_secs(10), rx.wait_for(Option::is_some)).await??;
    assert_eq!(*rx.borrow(), Some(expected));
    drop(rx);
    task.await?;
    rpc.abort();
    Ok(())
}
