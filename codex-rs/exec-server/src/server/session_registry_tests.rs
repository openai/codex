#![cfg(test)]

use std::pin::pin;
use std::sync::Arc;
use std::sync::Weak;
use std::task::Poll;

use codex_exec_server_protocol::JSONRPCErrorError;
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::SessionHandle;
use super::SessionRegistry;
use crate::ExecServerRuntimeOptions;
use crate::noise_channel::NoiseChannelIdentity;
use crate::noise_channel::NoiseChannelPublicKey;
use crate::noise_relay::stream_handler::DirectNoiseAttachment;
use crate::rpc::RpcNotificationSender;
use crate::rpc::SESSION_ALREADY_ATTACHED_ERROR_CODE;
use crate::telemetry::ExecServerTelemetry;

#[tokio::test]
async fn newest_pending_direct_resume_wins() {
    let fixture = DirectResumeFixture::new();
    let original = fixture
        .attach(/*session_id*/ None)
        .await
        .expect("attach original connection");
    let session_id = original.session_id().to_string();
    let mut older = pin!(fixture.attach(Some(session_id.clone())));
    let mut newer = pin!(fixture.attach(Some(session_id.clone())));
    assert!(futures::poll!(older.as_mut()).is_pending());
    assert!(futures::poll!(newer.as_mut()).is_pending());

    original.detach().await;

    let Poll::Ready(Err(error)) = futures::poll!(older.as_mut()) else {
        panic!("older pending resume should be rejected even when polled first");
    };
    assert_eq!(error.code, SESSION_ALREADY_ATTACHED_ERROR_CODE);
    let Poll::Ready(Ok(newer)) = futures::poll!(newer.as_mut()) else {
        panic!("newest pending resume should attach after the original detaches");
    };
    assert_eq!(newer.session_id(), session_id);
    assert!(newer.is_session_attached());
}

#[tokio::test]
async fn newer_direct_resume_replaces_pending_claim_after_detach() {
    for winner_detaches in [false, true] {
        let fixture = DirectResumeFixture::new();
        let original = fixture
            .attach(/*session_id*/ None)
            .await
            .expect("attach original connection");
        let session_id = original.session_id().to_string();
        let mut older = pin!(fixture.attach(Some(session_id.clone())));
        assert!(futures::poll!(older.as_mut()).is_pending());

        original.detach().await;

        let mut newer = pin!(fixture.attach(Some(session_id.clone())));
        let Poll::Ready(Ok(newer)) = futures::poll!(newer.as_mut()) else {
            panic!("newer resume should replace the pending claim after detachment");
        };
        assert_eq!(newer.session_id(), session_id);
        assert!(newer.is_session_attached());
        if winner_detaches {
            newer.detach().await;
        }

        let Poll::Ready(Err(error)) = futures::poll!(older.as_mut()) else {
            panic!("the displaced claim should be rejected");
        };
        assert_eq!(error.code, SESSION_ALREADY_ATTACHED_ERROR_CODE);
    }
}

#[tokio::test]
async fn canceled_resume_releases_the_claim_without_reviving_a_losing_waiter() {
    let fixture = DirectResumeFixture::new();
    let original = fixture.attach(/*session_id*/ None).await.expect("attach");
    let id = original.session_id().to_string();
    let mut first = pin!(fixture.attach(Some(id.clone())));
    assert!(futures::poll!(first.as_mut()).is_pending());
    {
        let mut latest = pin!(fixture.attach(Some(id.clone())));
        assert!(futures::poll!(latest.as_mut()).is_pending());
    }
    original.detach().await;
    let Poll::Ready(Err(error)) = futures::poll!(first.as_mut()) else {
        panic!("a displaced waiter must retry explicitly");
    };
    assert_eq!(error.code, SESSION_ALREADY_ATTACHED_ERROR_CODE);
    // A different harness can resume only after the pending claim is gone.
    let standby = DirectResumeFixture {
        registry: Arc::clone(&fixture.registry),
        runtime_paths: fixture.runtime_paths.clone(),
        harness_key: NoiseChannelIdentity::generate()
            .expect("standby identity")
            .public_key(),
    };
    let retry = standby
        .attach(Some(id.clone()))
        .await
        .expect("fresh resume");
    assert_eq!(retry.session_id(), id);
}

struct DirectResumeFixture {
    registry: Arc<SessionRegistry>,
    runtime_paths: ExecServerRuntimeOptions,
    harness_key: NoiseChannelPublicKey,
}

impl DirectResumeFixture {
    fn new() -> Self {
        Self {
            registry: SessionRegistry::new(ExecServerTelemetry::default()),
            runtime_paths: ExecServerRuntimeOptions::new(
                std::env::current_exe().expect("current exe"),
                /*codex_linux_sandbox_exe*/ None,
            )
            .expect("runtime paths"),
            harness_key: NoiseChannelIdentity::generate()
                .expect("generate harness identity")
                .public_key(),
        }
    }

    async fn attach(&self, session_id: Option<String>) -> Result<SessionHandle, JSONRPCErrorError> {
        let (outgoing, _outgoing_rx) = mpsc::channel(1);
        self.registry
            .attach(
                session_id,
                RpcNotificationSender::new(outgoing),
                self.runtime_paths.clone(),
                Some(DirectNoiseAttachment {
                    harness_key: self.harness_key.clone(),
                    detached: CancellationToken::new(),
                    disconnect: Weak::new(),
                }),
            )
            .await
    }
}
