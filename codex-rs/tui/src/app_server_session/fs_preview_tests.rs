#![cfg(test)]

use super::*;
use crate::app_server_session::ThreadParamsMode;
use crate::backend_id::BackendId;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::JSONRPCMessage;
use futures::SinkExt;
use futures::StreamExt;
use pretty_assertions::assert_eq;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn snapshot_stops_at_the_first_byte_over_the_limit() -> Result<()> {
    let exact = tokio::io::repeat(0).take(MAX_SNAPSHOT_BYTES);
    assert_eq!(
        read_snapshot_bytes(exact).await?.len() as u64,
        MAX_SNAPSHOT_BYTES
    );

    let mut growing = tokio::io::repeat(0).take(MAX_SNAPSHOT_BYTES + 2);
    let error = read_snapshot_bytes(&mut growing).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<ManualOpen>(),
        Some(&ManualOpen::TooLarge)
    );
    assert_eq!(growing.limit(), 1);
    Ok(())
}

#[tokio::test]
async fn remote_preview_validates_workspace_text_and_file_size() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = crate::resolve_remote_addr(&format!("ws://{}", listener.local_addr()?))?;
    let source = ThreadId::new();
    let text = "\tfirst\r\nsecond\n".repeat(80_000);
    let responses = [
        json!({"result": {"dataBase64": STANDARD.encode(&text)}}),
        json!({"error": {
            "code": -32603,
            "message": "No such file or directory (os error 2)",
            "data": {"detail": "private diagnostic marker"}
        }}),
        json!({"result": {"dataBase64": STANDARD.encode([0xff])}}),
        json!({"result": {"dataBase64": STANDARD.encode(b"bad\0")}}),
        json!({"result": {"dataBase64": STANDARD.encode("stale")}}),
    ];
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let mut workspace = "/workspace";
        let mut responses = responses.into_iter();
        let metadata = |size: Option<u64>| {
            let mut result = json!({
                "isFile": true, "isDirectory": false, "isSymlink": false,
                "createdAtMs": 0, "modifiedAtMs": 0,
            });
            if let Some(size) = size {
                result["sizeBytes"] = json!(size);
            }
            json!({"result": result})
        };
        let mut notes_size = Some(MAX_SOCKET_PREVIEW_BYTES + 1);
        let read = json!({"result": {"dataBase64": STANDARD.encode("image")}});
        let mut image_requests = [
            ("fs/getMetadata", metadata(Some(MAX_SOCKET_PREVIEW_BYTES))),
            ("fs/readFile", read.clone()),
            ("fs/getMetadata", metadata(Some(120_295_818))),
            ("fs/getMetadata", metadata(None)),
            ("fs/readFile", read.clone()),
            (
                "fs/getMetadata",
                json!({"error": {"code": -32601, "message": "Method not found"}}),
            ),
            ("fs/readFile", read),
        ]
        .into_iter();
        while let Some(Ok(Message::Text(wire))) = socket.next().await {
            let JSONRPCMessage::Request(request) = serde_json::from_str(&wire)? else {
                continue;
            };
            let mut reply = match request.method.as_str() {
                "initialize" => json!({"result": {"userAgent": "reader-test/1"}}),
                "thread/read" => {
                    let params: codex_app_server_protocol::ThreadReadParams =
                        serde_json::from_value(request.params.expect("thread params"))?;
                    assert_eq!(
                        params,
                        codex_app_server_protocol::ThreadReadParams {
                            thread_id: source.to_string(),
                            include_turns: false,
                        }
                    );
                    json!({"result": {"thread": {"environments": [
                        {"environmentId": "local", "cwd": workspace, "runtimeWorkspaceRoots": []}
                    ]}}})
                }
                method if request.params == Some(json!({"path": "/workspace/collage.jpg"})) => {
                    let (expected, reply) =
                        image_requests.next().expect("unexpected image request");
                    assert_eq!(method, expected);
                    reply
                }
                method if request.params == Some(json!({"path": "/workspace/docs"})) => {
                    assert_eq!(method, "fs/getMetadata");
                    json!({"result": {
                        "isFile": false, "isDirectory": true, "isSymlink": false,
                        "createdAtMs": 0, "modifiedAtMs": 0,
                    }})
                }
                "fs/getMetadata" => {
                    assert_eq!(request.params, Some(json!({"path": "/workspace/notes.md"})));
                    metadata(notes_size.take())
                }
                "fs/readFile" => {
                    assert_eq!(request.params, Some(json!({"path": "/workspace/notes.md"})));
                    let reply = responses.next().expect("one preview request per case");
                    if responses.len() == 0 {
                        workspace = "/other";
                    }
                    reply
                }
                method => panic!("unexpected RPC: {method}"),
            };
            reply["id"] = json!(request.id);
            socket.send(Message::Text(reply.to_string().into())).await?;
        }
        assert!(responses.next().is_none());
        assert!(image_requests.next().is_none());
        Ok::<_, color_eyre::Report>(())
    });
    let session = AppServerSession::new(
        BackendId::new(),
        crate::connect_remote_app_server(endpoint).await?,
        ThreadParamsMode::Remote,
    );
    let path = AppServerPath::from_app_server("notes.md");
    let fs = session.file_system();
    #[cfg(windows)]
    {
        // Even a locally readable file must never be treated as this remote workspace's file.
        let dir = tempfile::tempdir()?;
        let local = dir.path().join("notes.md");
        std::fs::write(&local, "local only")?;
        let uri = PathUri::from_host_native_path(&local)?;
        let file = LocalFile::inspect(&uri).await.expect("regular local file");
        let (_tab, changes) = tokio::sync::watch::channel(());
        let error = windows_preview::WindowsPreview::new(changes)
            .read(&session, source, &path, &uri, Some(file))
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PreviewUnavailable>(),
            Some(PreviewUnavailable::Windows)
        ));
    }
    // The local daemon also uses a socket. Only its paths refer to this machine.
    // The mock has no bounded read RPC and rejects unexpected filesystem requests.
    #[cfg(unix)]
    {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), "local snapshot")?;
        let path = AppServerPath::from_app_server(file.path().to_string_lossy().into_owned());
        let resolved = fs.resolve_thread_file(source, &path).await?;
        let mut local_file = None;
        let error = session
            .read_model_snapshot(source, &path, &resolved, &mut local_file)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ManualOpen>(),
            Some(&ManualOpen::Remote)
        );
        assert_eq!(local_file, None);

        let mut local_daemon = session.request_view();
        local_daemon.thread_params_mode = ThreadParamsMode::Embedded;
        assert_eq!(
            local_daemon
                .read_model_snapshot(source, &path, &resolved, &mut local_file)
                .await?,
            b"local snapshot"
        );
        file.as_file().set_len(MAX_SNAPSHOT_BYTES + 1)?;
        let error = local_daemon
            .read_model_snapshot(source, &path, &resolved, &mut local_file)
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ManualOpen>(),
            Some(&ManualOpen::TooLarge)
        );
    }
    let folder = AppServerPath::from_app_server("docs");
    let resolved_folder = fs.resolve_thread_file(source, &folder).await?;
    let error = session
        .read_preview_file(source, &folder, &resolved_folder)
        .await
        .unwrap_err();
    insta::assert_snapshot!(error.to_string(), @"Folder previews require a local workspace");
    let mut daemon = session.request_view();
    daemon.thread_params_mode = ThreadParamsMode::Embedded;
    let error = daemon
        .read_preview_file(source, &folder, &resolved_folder)
        .await
        .unwrap_err();
    insta::assert_snapshot!(error.to_string(), @"Previews busy. Try again.");
    let image = AppServerPath::from_app_server("collage.jpg");
    let resolved_image = fs.resolve_thread_file(source, &image).await?;
    let read_image = || session.read_preview_file(source, &image, &resolved_image);
    assert_eq!(read_image().await?, b"image");
    insta::assert_snapshot!(
        read_image().await.unwrap_err().to_string(),
        @"This 114.7 MiB file is too large to preview."
    );
    assert_eq!(read_image().await?, b"image");
    assert_eq!(read_image().await?, b"image");
    let resolved = fs.resolve_thread_file(source, &path).await?;
    let read_text = async || {
        AppServerSession::preview_text(session.read_preview_file(source, &path, &resolved).await?)
    };
    insta::assert_snapshot!(
        read_text().await.unwrap_err().to_string(),
        @"This 96.0 MiB file is too large to preview."
    );
    assert_eq!(read_text().await?, text);
    let error = read_text().await.unwrap_err();
    let Some(TypedRequestError::Server {
        method,
        source: rpc_error,
    }) = error.downcast_ref::<TypedRequestError>()
    else {
        panic!("expected a typed filesystem error: {error:#}");
    };
    assert_eq!(method, "fs/readFile");
    assert_eq!(
        rpc_error,
        &JSONRPCErrorError {
            code: -32603,
            message: "No such file or directory (os error 2)".into(),
            data: None,
        }
    );
    assert!(!error.to_string().contains("private diagnostic marker"));
    for expected in [
        "Not a UTF-8 text file",
        "Not a text file",
        "Workspace changed",
    ] {
        let error = read_text().await.unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
    // No fs/watch should reach the server for a path its client can't decode in fs/changed.
    let foreign = if cfg!(windows) {
        "/workspace"
    } else {
        r"C:\workspace"
    };
    let watch = session
        .file_system()
        .watch_document(&AppServerPath::from_app_server(foreign), Uuid::new_v4())
        .await;
    assert!(watch.is_err());
    session.shutdown().await?;
    server.await??;
    Ok(())
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn windows_preview_pins_outlive_the_ui_timeout() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.txt");
    let moved = dir.path().join("moved.txt");
    std::fs::write(&path, "original")?;
    let uri = PathUri::from_host_native_path(&path)?;
    let file = LocalFile::inspect(&uri).await.expect("text file");
    let handles = file.pin_text_preview(&uri).await.expect("pinned file");
    let (release, pending) = tokio::sync::oneshot::channel();
    let (finished, result) = tokio::sync::oneshot::channel();
    let original = path.clone();
    let (tab, changes) = tokio::sync::watch::channel(());
    let preview = windows_preview::WindowsPreview::new(changes);
    let read = preview.read_pinned(handles, async move {
        pending.await?;
        let bytes = std::fs::read(original)?;
        finished.send(bytes.clone()).unwrap();
        Ok(bytes)
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), read)
            .await
            .is_err()
    );
    assert!(!preview.can_start());
    assert!(std::fs::rename(&path, &moved).is_err());
    release.send(()).unwrap();
    assert_eq!(result.await?, b"original");
    std::fs::rename(&path, &moved)?;
    assert!(preview.can_start());

    // A close after inspection but before the worker starts must skip dispatch.
    drop(tab);
    let error = preview
        .read_pinned(Vec::new(), async { panic!("closed tab sent a read") })
        .await
        .unwrap_err();
    assert!(error.is::<windows_preview::PreviewError>());
    Ok(())
}
