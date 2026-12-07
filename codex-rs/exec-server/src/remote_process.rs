use std::sync::Arc;

use tokio::sync::watch;
use tracing::trace;

use crate::ExecBackend;
use crate::ExecBackendFuture;
use crate::ExecProcess;
use crate::ExecProcessEventReceiver;
use crate::ExecProcessFuture;
use crate::ExecStartOptions;
use crate::StartedExecProcess;
use crate::client::LazyRemoteExecServerClient;
use crate::client::Session;
use crate::process::sandbox_type_from_protocol;
use crate::protocol::ExecParams;
use crate::protocol::ProcessSignal;
use crate::protocol::ReadResponse;
use crate::protocol::WriteResponse;

#[derive(Clone)]
pub(crate) struct RemoteProcess {
    client: LazyRemoteExecServerClient,
}

struct RemoteExecProcess {
    session: Session,
}

impl RemoteProcess {
    pub(crate) fn new(client: LazyRemoteExecServerClient) -> Self {
        trace!("remote process new");
        Self { client }
    }

    async fn start(
        &self,
        params: ExecParams,
        options: ExecStartOptions,
    ) -> Result<StartedExecProcess, crate::ExecServerError> {
        let client = self.client.get().await?;
        let session = client.start_process(params, options).await?;
        let sandbox_type = sandbox_type_from_protocol(session.sandbox_type());

        Ok(StartedExecProcess {
            process: Arc::new(RemoteExecProcess { session }),
            sandbox_type,
        })
    }
}

impl ExecBackend for RemoteProcess {
    fn start(&self, params: ExecParams) -> ExecBackendFuture<'_> {
        self.start_with_options(params, ExecStartOptions::default())
    }

    fn start_with_options(
        &self,
        params: ExecParams,
        options: ExecStartOptions,
    ) -> ExecBackendFuture<'_> {
        Box::pin(RemoteProcess::start(self, params, options))
    }
}

impl RemoteExecProcess {
    async fn read(
        &self,
        after_seq: Option<u64>,
        max_bytes: Option<usize>,
        wait_ms: Option<u64>,
    ) -> Result<ReadResponse, crate::ExecServerError> {
        self.session.read(after_seq, max_bytes, wait_ms).await
    }

    async fn write(&self, chunk: Vec<u8>) -> Result<WriteResponse, crate::ExecServerError> {
        trace!("exec process write");
        self.session.write(chunk).await
    }

    async fn signal(&self, signal: ProcessSignal) -> Result<(), crate::ExecServerError> {
        trace!("exec process signal");
        self.session.signal(signal).await
    }

    async fn terminate(&self) -> Result<(), crate::ExecServerError> {
        trace!("exec process terminate");
        self.session.terminate().await
    }
}

impl ExecProcess for RemoteExecProcess {
    fn exit_reported(&self) -> bool {
        self.session.exit_reported()
    }

    fn process_id(&self) -> &crate::ProcessId {
        self.session.process_id()
    }

    fn subscribe_wake(&self) -> watch::Receiver<u64> {
        self.session.subscribe_wake()
    }

    fn subscribe_events(&self) -> ExecProcessEventReceiver {
        self.session.subscribe_events()
    }

    fn read(
        &self,
        after_seq: Option<u64>,
        max_bytes: Option<usize>,
        wait_ms: Option<u64>,
    ) -> ExecProcessFuture<'_, ReadResponse> {
        Box::pin(RemoteExecProcess::read(self, after_seq, max_bytes, wait_ms))
    }

    fn write(&self, chunk: Vec<u8>) -> ExecProcessFuture<'_, WriteResponse> {
        Box::pin(RemoteExecProcess::write(self, chunk))
    }

    fn signal(&self, signal: ProcessSignal) -> ExecProcessFuture<'_, ()> {
        Box::pin(RemoteExecProcess::signal(self, signal))
    }

    fn terminate(&self) -> ExecProcessFuture<'_, ()> {
        Box::pin(RemoteExecProcess::terminate(self))
    }

    fn terminate_gracefully(&self) -> ExecProcessFuture<'_, ()> {
        Box::pin(self.session.terminate_gracefully())
    }

    fn abandon_start(self: Arc<Self>) {
        tokio::spawn(async move { self.session.abandon_start().await });
    }
}

impl Drop for RemoteExecProcess {
    fn drop(&mut self) {
        self.session.cancel_network_policy_decisions();
        let session = self.session.clone();
        tokio::spawn(async move {
            session.unregister().await;
        });
    }
}
