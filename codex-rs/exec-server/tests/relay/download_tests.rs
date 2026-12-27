#![cfg(test)]
//! Exercise the real encrypted transport and sandbox while the file changes.

use anyhow::Context;
use anyhow::Result;
use codex_exec_server::CheckedFileRead;
use codex_exec_server::EnvironmentConfigReadParams;
use codex_exec_server::ExecServerError;
use codex_exec_server::ExecServerRuntimeOptions;
use codex_exec_server::FileSystemReadStream;
use codex_exec_server::FileSystemSandboxContext;
use codex_exec_server::RequestDispatchMode;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use futures::TryStreamExt;
use pretty_assertions::assert_eq;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

use crate::common;
use crate::relay_support::RelayTest;
use crate::relay_support::TEST_TIMEOUT;

// Exercise one change at a time so slow encrypted transports cannot make
// the cancellation and mutation checks depend on earlier transfers.
#[derive(Clone, Copy)]
enum Change {
    Replace,
    Truncate,
    Grow,
    Cancel,
    Concurrent,
    CheckPolicy,
}

#[test_case::test_case(Change::CheckPolicy; "conditional reads use fresh executor settings")]
#[test_case::test_case(Change::Replace; "keeps the descriptor on rename")]
#[test_case::test_case(Change::Truncate; "rejects truncation")]
#[test_case::test_case(Change::Grow; "rejects growth even at a block boundary")]
#[test_case::test_case(Change::Cancel; "cancellation keeps the connection usable")]
#[test_case::test_case(Change::Concurrent; "three paused readers cannot stall a fourth")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandboxed_download(change: Change) -> Result<()> {
    let relay = RelayTest::new().await?;
    let (exe, sandbox) = common::current_test_binary_helper_paths()?;
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut config = relay.config()?;
    config.request_dispatch_mode = RequestDispatchMode::DEFAULT_CONCURRENT_REQUESTS.parse()?;
    let mut runtime = ExecServerRuntimeOptions::new(exe, sandbox)?;
    if matches!(change, Change::CheckPolicy) {
        runtime.prefer_mxc = Some(false);
    }
    let server = AbortOnDropHandle::new(tokio::spawn(
        codex_exec_server::run_remote_environment_until_shutdown(config, runtime, async move {
            let _ = stopped.await;
        }),
    ));
    let connection = relay.connect().await?;
    let client = &connection.client;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let folder = root.join("folder");
    std::fs::create_dir(&folder)?;
    let file = folder.join("download.bin");
    let path = PathUri::from_host_native_path(&file)?;
    let permissions = PermissionProfile::from_runtime_permissions(
        &FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
            path: AbsolutePathBuf::from_absolute_path(&file)?.into(),
            access: FileSystemAccessMode::Read,
            missing_path_behavior: None,
        }]),
        NetworkSandboxPolicy::Restricted,
    );
    let mut policy = FileSystemSandboxContext::from_permission_profile(
        permissions,
        PathUri::from_host_native_path(&root)?,
    );
    policy.user_home_dir = client.environment_info().await?.user_home_dir.clone();
    let start = || async {
        timeout(TEST_TIMEOUT, client.fs_read_file_stream(&path, &policy))
            .await??
            .context("missing download capability")
    };
    if matches!(change, Change::Replace) {
        let denied = root.join("download.bin");
        std::fs::write(&denied, b"restricted")?;
        assert!(
            client
                .fs_read_file_stream(&PathUri::from_host_native_path(&denied)?, &policy)
                .await
                .is_err()
        );
        std::os::unix::fs::symlink(&denied, &file)?;
        assert!(start().await.is_err());
        std::fs::remove_file(&file)?;
        std::fs::remove_dir(&folder)?;
        std::os::unix::fs::symlink(&root, &folder)?;
        assert!(start().await.is_err());
        std::fs::remove_file(&folder)?;
        std::fs::create_dir(&folder)?;
    }

    // One block past the 8 MiB window so the sender cannot finish before
    // we replace or modify the file. Use an exact block boundary to exercise
    // the final length probe without a separate EOF request.
    let contents: Vec<u8> = (0..17 * 512 * 1024).map(|i| (i % 251) as u8).collect();
    std::fs::write(&file, &contents)?;
    let download = if matches!(change, Change::CheckPolicy) {
        let check = EnvironmentConfigReadParams {
            cwd: policy.cwd.clone(),
            config_paths: vec![vec!["features".to_owned(), "prefer_mxc".to_owned()]],
            requirements_paths: Vec::new(),
        };
        let expected = client.read_environment_config(check.clone()).await?;
        assert!(!expected.config.layers.is_empty());
        let reply = client
            .fs_read_file_stream_checked(&path, check.clone(), Some(&policy))
            .await?;
        let Some(CheckedFileRead::NeedsPolicy(pending)) = reply else {
            anyhow::bail!("the projected startup option must prevent an open");
        };
        let context = pending.context();
        assert_eq!(context.path, path);
        assert_eq!(context.root, policy.cwd);
        assert_eq!(context.config, expected);
        let approved = pending.open(&policy).await?;
        assert_eq!(approved.size, contents.len() as u64);
        check_contents(approved.stream, &contents).await?;

        // Use an empty projection over the same connection. A caller that
        // still has to authorize the path must never receive a file body.
        let empty = EnvironmentConfigReadParams {
            config_paths: vec![vec!["absent_test_setting".to_owned()]],
            ..check
        };
        assert!(matches!(
            client
                .fs_read_file_stream_checked(&path, empty.clone(), /*sandbox*/ None)
                .await?,
            Some(CheckedFileRead::NeedsPolicy(_))
        ));
        let reply = client
            .fs_read_file_stream_checked(&path, empty, Some(&policy))
            .await?;
        let Some(CheckedFileRead::Stream(file)) = reply else {
            anyhow::bail!("expected one checked stream");
        };
        file
    } else {
        start().await?
    };
    assert_eq!(download.size, contents.len() as u64);
    let mut stream = download.stream;
    match change {
        Change::CheckPolicy => check_contents(stream, &contents).await?,
        Change::Concurrent => {
            let paused = [stream, start().await?.stream, start().await?.stream];
            let fourth = start().await?;
            let fifth = timeout(TEST_TIMEOUT, client.fs_read_file_stream(&path, &policy)).await?;
            assert!(matches!(
                fifth,
                Err(ExecServerError::Protocol(message)) if message.contains("limit of 4")
            ));
            // The last reader must replenish its smaller share of the window
            // several times while the other three readers are paused.
            check_contents(fourth.stream, &contents).await?;
            // EOF returns the fourth slot even while the first three stay open.
            drop(start().await?);
            drop(paused);
            client.force_environment_info().await?;
        }
        Change::Replace | Change::Cancel => {
            std::fs::rename(&file, root.join("original"))?;
            std::fs::write(&file, [])?;
            // Another read can finish while the first stream has no credit.
            let mut empty = start().await?;
            assert_eq!(empty.size, 0);
            assert_eq!(empty.stream.try_next().await?, None);
            if matches!(change, Change::Cancel) {
                drop(stream);
                client.force_environment_info().await?;
            } else {
                check_contents(stream, &contents).await?;
            }
        }
        Change::Truncate | Change::Grow => {
            let len = if matches!(change, Change::Grow) {
                download.size + 1
            } else {
                0
            };
            std::fs::OpenOptions::new()
                .write(true)
                .open(&file)?
                .set_len(len)?;
            loop {
                match timeout(TEST_TIMEOUT, stream.next()).await? {
                    Some(Ok(_)) => continue,
                    Some(Err(_)) => break,
                    None => anyhow::bail!("changed file reported as complete"),
                }
            }
        }
    }
    connection.assert_encrypted()?;
    connection.close().await;
    let _ = stop.send(());
    timeout(TEST_TIMEOUT, server).await???;
    Ok(())
}

async fn check_contents(mut stream: FileSystemReadStream, contents: &[u8]) -> Result<()> {
    let mut received = 0;
    while let Some(bytes) = timeout(TEST_TIMEOUT, stream.try_next()).await?? {
        assert!(contents[received..].starts_with(&bytes));
        received += bytes.len();
    }
    assert_eq!(received, contents.len());
    Ok(())
}
