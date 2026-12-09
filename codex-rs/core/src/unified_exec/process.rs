#![allow(clippy::module_inception)]

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use codex_exec_server::ExecOutputStream;
use codex_exec_server::ExecProcess;
use codex_exec_server::ExecProcessEvent;
use codex_exec_server::ProcessSignal as ExecServerProcessSignal;
use codex_exec_server::ReadResponse as ExecReadResponse;
use codex_exec_server::StartedExecProcess;
use codex_exec_server::WriteStatus;
use codex_protocol::exec_output::ExecToolCallOutput;
use codex_protocol::exec_output::StreamOutput;
use codex_protocol::protocol::TruncationPolicy;
use codex_sandboxing::SandboxType;
use codex_sandboxing::is_likely_sandbox_denied;
use codex_sandboxing::record_filesystem_sandbox_violation;
use codex_utils_head_tail_buffer::HeadTailBuffer;
use codex_utils_output_truncation::formatted_truncate_text;
use codex_utils_pty::ExecCommandSession;
use codex_utils_pty::ProcessSignal as PtyProcessSignal;
use codex_utils_pty::SpawnedPty;

use super::UNIFIED_EXEC_OUTPUT_MAX_BYTES;
use super::UNIFIED_EXEC_OUTPUT_MAX_TOKENS;
use super::UnifiedExecError;
use super::process_state::ProcessState;
use crate::shell_snapshot::ShellSnapshotFile;

const EARLY_EXIT_GRACE_PERIOD: Duration = Duration::from_millis(150);
const REMOTE_OUTPUT_DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Output pending model polling and the retained completion transcript.
/// Append both under the same lock so cancellation cannot split an update.
#[derive(Default)]
pub(crate) struct OutputBuffers<const MAX_BYTES: usize = UNIFIED_EXEC_OUTPUT_MAX_BYTES> {
    pub(super) pending: HeadTailBuffer<MAX_BYTES>,
    pub(super) transcript: HeadTailBuffer<MAX_BYTES>,
}

impl<const MAX_BYTES: usize> OutputBuffers<MAX_BYTES> {
    pub(super) fn push_chunk(&mut self, _stream: ExecOutputStream, chunk: &[u8]) {
        self.pending.push_chunk(chunk);
        self.transcript.push_chunk(chunk);
    }
}

/// Shared output state exposed to polling and streaming consumers.
#[derive(Clone)]
pub(crate) struct OutputHandles<const MAX_BYTES: usize = UNIFIED_EXEC_OUTPUT_MAX_BYTES> {
    pub(crate) output_buffer: Arc<Mutex<OutputBuffers<MAX_BYTES>>>,
    pub(crate) output_notify: Arc<Notify>,
    /// Cancelled once the producer can no longer append or broadcast output.
    pub(crate) output_closed: CancellationToken,
    pub(crate) cancellation_token: CancellationToken,
    pub(super) drain_policy: OutputDrainPolicy,
    /// The initial exec call returned or was cancelled, so background draining may begin.
    pub(crate) collection_finished: CancellationToken,
}

/// Controls whether process exit can start the collectors' bounded output drain.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OutputDrainPolicy {
    /// Match direct local execution when descendants retain inherited output pipes.
    BoundedAfterExit,
    /// Remote foreground output may still be buffered or in transit after exit.
    WaitForOutputClosure,
}

/// Transport-specific process handle used by unified exec.
enum ProcessHandle {
    Local(Box<ExecCommandSession>),
    ExecServer(Arc<dyn ExecProcess>),
}

/// Before handoff, dropping the caller must abandon a live process, including
/// during the early-exit grace period.
enum StartupHandoff {
    Managed,
    Abandoned,
}

/// Unified wrapper over directly spawned PTY sessions and exec-server-backed
/// processes.
pub(crate) struct UnifiedExecProcess {
    process_handle: ProcessHandle,
    startup_handoff: OnceLock<StartupHandoff>,
    output_tx: broadcast::Sender<Vec<u8>>,
    output: OutputHandles,
    output_drained: Arc<Notify>,
    interaction_lock: Arc<Mutex<()>>,
    state_tx: watch::Sender<ProcessState>,
    state_rx: watch::Receiver<ProcessState>,
    output_task: Option<JoinHandle<()>>,
    sandbox_type: Option<SandboxType>,
    timed_out: AtomicBool,
    /// Explicit termination overrides retention of remote output after exit.
    pub(super) termination_requested: AtomicBool,
    // The shell may still need to replay this file after process startup returns.
    pub(crate) _shell_snapshot: Option<Arc<ShellSnapshotFile>>,
}

impl std::fmt::Debug for UnifiedExecProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnifiedExecProcess")
            .field("has_exited", &self.has_exited())
            .field("exit_code", &self.exit_code())
            .field("sandbox_type", &self.sandbox_type)
            .finish_non_exhaustive()
    }
}

impl UnifiedExecProcess {
    fn new(
        process_handle: ProcessHandle,
        sandbox_type: Option<SandboxType>,
        drain_policy: OutputDrainPolicy,
    ) -> Self {
        let output = OutputHandles {
            output_buffer: Arc::new(Mutex::new(OutputBuffers::default())),
            output_notify: Arc::new(Notify::new()),
            output_closed: CancellationToken::new(),
            cancellation_token: CancellationToken::new(),
            drain_policy,
            collection_finished: CancellationToken::new(),
        };
        let output_drained = Arc::new(Notify::new());
        let (output_tx, _) = broadcast::channel(64);
        let (state_tx, state_rx) = watch::channel(ProcessState::default());

        Self {
            process_handle,
            startup_handoff: OnceLock::new(),
            output_tx,
            output,
            output_drained,
            interaction_lock: Arc::new(Mutex::new(())),
            state_tx,
            state_rx,
            output_task: None,
            sandbox_type,
            timed_out: AtomicBool::new(false),
            termination_requested: AtomicBool::new(false),
            _shell_snapshot: None,
        }
    }

    pub(super) async fn write(&self, data: &[u8]) -> Result<(), UnifiedExecError> {
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => process_handle
                .writer_sender()
                .send(data.to_vec())
                .await
                .map_err(|_| UnifiedExecError::WriteToStdin),
            ProcessHandle::ExecServer(process_handle) => {
                match process_handle.write(data.to_vec()).await {
                    Ok(response) => match response.status {
                        WriteStatus::Accepted => Ok(()),
                        WriteStatus::UnknownProcess | WriteStatus::StdinClosed => {
                            self.state_tx.send_modify(|state| state.has_exited = true);
                            self.output.cancellation_token.cancel();
                            Err(UnifiedExecError::WriteToStdin)
                        }
                        WriteStatus::Starting => Err(UnifiedExecError::WriteToStdin),
                    },
                    Err(err) => Err(UnifiedExecError::process_failed(err.to_string())),
                }
            }
        }
    }

    pub(super) fn output_handles(&self) -> &OutputHandles {
        &self.output
    }

    pub(super) fn output_receiver(&self) -> tokio::sync::broadcast::Receiver<Vec<u8>> {
        self.output_tx.subscribe()
    }

    pub(super) fn cancellation_token(&self) -> CancellationToken {
        self.output.cancellation_token.clone()
    }

    pub(super) fn output_drained_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.output_drained)
    }

    pub(super) fn interaction_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.interaction_lock)
    }

    pub(super) fn has_exited(&self) -> bool {
        let has_exited = self.state_rx.borrow().has_exited;
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => has_exited || process_handle.has_exited(),
            ProcessHandle::ExecServer(_) => has_exited,
        }
    }

    pub(super) fn exit_code(&self) -> Option<i32> {
        if self.timed_out() {
            return Some(124);
        }
        let exit_code = self.state_rx.borrow().exit_code;
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => {
                exit_code.or_else(|| process_handle.exit_code())
            }
            ProcessHandle::ExecServer(_) => exit_code,
        }
    }

    pub(super) fn exit_reported(&self) -> bool {
        match &self.process_handle {
            ProcessHandle::Local(handle) => handle.has_exited(),
            ProcessHandle::ExecServer(handle) => {
                self.state_rx.borrow().exit_code.is_some() || handle.exit_reported()
            }
        }
    }

    pub(super) fn mark_timed_out(&self) {
        self.timed_out.store(true, Ordering::Release);
    }

    pub(super) fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Acquire)
    }

    fn finish_termination(&self) {
        self.termination_requested.store(true, Ordering::Release);
        self.output.cancellation_token.cancel();
        if let Some(output_task) = &self.output_task {
            output_task.abort();
        }
    }

    pub(super) async fn terminate_gracefully(self: &Arc<Self>) {
        match &self.process_handle {
            ProcessHandle::Local(handle) => {
                handle.terminate_gracefully().await;
                self.complete_termination(Ok(()));
            }
            ProcessHandle::ExecServer(handle) => {
                // Keep the process alive until the executor replies. Ending collection early
                // can make a one-shot command time out and kill the group during cleanup.
                let process = Arc::clone(self);
                let handle = Arc::clone(handle);
                tokio::spawn(async move {
                    let result = handle.terminate_gracefully().await;
                    process.complete_termination(result.map_err(|err| err.to_string()));
                });
            }
        }
    }

    pub(super) async fn wait_for_graceful_termination(&self) {
        // Exec-server waits before publishing the exit.
        if let ProcessHandle::Local(handle) = &self.process_handle {
            handle.wait_for_graceful_termination().await;
        }
    }

    pub(super) fn terminate(&self) {
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => process_handle.terminate(),
            ProcessHandle::ExecServer(process_handle) => {
                let process_handle = Arc::clone(process_handle);
                tokio::spawn(async move {
                    let _ = process_handle.terminate().await;
                });
            }
        }
        self.finish_termination();
    }

    pub(super) fn mark_managed(&self) {
        self.startup_handoff.get_or_init(|| StartupHandoff::Managed);
    }

    pub(super) fn abandon_start(&self) {
        if self.startup_handoff.set(StartupHandoff::Abandoned).is_err() {
            return;
        }
        match &self.process_handle {
            ProcessHandle::Local(handle) => handle.terminate(),
            ProcessHandle::ExecServer(handle) => Arc::clone(handle).abandon_start(),
        }
        self.finish_termination();
    }

    pub(super) async fn terminate_confirmed(&self) -> Result<(), UnifiedExecError> {
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => process_handle.terminate(),
            ProcessHandle::ExecServer(process_handle) => {
                process_handle
                    .terminate()
                    .await
                    .map_err(|err| UnifiedExecError::process_failed(err.to_string()))?;
            }
        }
        self.complete_termination(Ok(()));
        Ok(())
    }

    fn complete_termination(&self, result: Result<(), String>) {
        // Keep any exit code the collector received while termination was in flight.
        self.state_tx.send_modify(|state| {
            state.has_exited = true;
            state.cleanup_complete = true;
            if let Err(message) = result {
                state.failure_message.get_or_insert(message);
            }
        });
        self.finish_termination();
    }

    pub(super) async fn interrupt(&self) -> Result<(), UnifiedExecError> {
        match &self.process_handle {
            ProcessHandle::Local(process_handle) => process_handle
                .signal(PtyProcessSignal::Interrupt)
                .map_err(|err| UnifiedExecError::process_failed(err.to_string())),
            ProcessHandle::ExecServer(process_handle) => process_handle
                .signal(ExecServerProcessSignal::Interrupt)
                .await
                .map_err(|err| UnifiedExecError::process_failed(err.to_string())),
        }
    }

    pub(super) fn fail_and_terminate(&self, message: String) {
        self.state_tx.send_if_modified(|state| {
            if state.failure_message.is_some() {
                return false;
            }
            state.failed(message);
            true
        });
        self.terminate();
    }

    async fn snapshot_output(&self) -> Vec<u8> {
        let guard = self.output.output_buffer.lock().await;
        guard.pending.to_bytes()
    }

    pub(crate) fn sandbox_type(&self) -> Option<SandboxType> {
        self.sandbox_type
    }

    pub(super) fn failure_message(&self) -> Option<String> {
        self.state_rx.borrow().failure_message.clone()
    }

    pub(super) async fn check_for_sandbox_denial(&self) -> Result<(), UnifiedExecError> {
        tokio::select! {
            _ = self.output.output_closed.cancelled() => {}
            _ = self.output.output_notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }

        let aggregated = self.snapshot_output().await;
        let aggregated_text = String::from_utf8_lossy(&aggregated);
        self.check_for_sandbox_denial_with_text(aggregated_text.as_ref())
            .await?;

        Ok(())
    }

    pub(super) async fn check_for_sandbox_denial_with_text(
        &self,
        text: &str,
    ) -> Result<(), UnifiedExecError> {
        let executor_reported_denial = self.state_rx.borrow().sandbox_denied;
        let sandbox_type = self.sandbox_type().unwrap_or(SandboxType::None);
        if !self.has_exited() || (!executor_reported_denial && sandbox_type == SandboxType::None) {
            return Ok(());
        }

        let exit_code = self.exit_code().unwrap_or(-1);
        // The heuristic only considers failed commands. Explicit executor denials still win.
        if exit_code == 0 && !executor_reported_denial {
            return Ok(());
        }
        let exec_output = ExecToolCallOutput {
            exit_code,
            stderr: StreamOutput::new(text.to_string()),
            aggregated_output: StreamOutput::new(text.to_string()),
            ..Default::default()
        };
        let likely_sandbox_denial = is_likely_sandbox_denied(sandbox_type, &exec_output);
        if likely_sandbox_denial {
            record_filesystem_sandbox_violation(sandbox_type, &exec_output);
        }
        if executor_reported_denial || likely_sandbox_denial {
            let snippet = formatted_truncate_text(
                text,
                TruncationPolicy::Tokens(UNIFIED_EXEC_OUTPUT_MAX_TOKENS),
            );
            let message = if snippet.is_empty() {
                format!("Process exited with code {exit_code}")
            } else {
                snippet
            };
            return Err(UnifiedExecError::sandbox_denied(message, exec_output));
        }
        Ok(())
    }

    pub(super) async fn from_spawned(
        spawned: SpawnedPty,
        sandbox_type: SandboxType,
    ) -> Result<Self, UnifiedExecError> {
        let SpawnedPty {
            session: process_handle,
            stdout_rx,
            stderr_rx,
            mut exit_rx,
        } = spawned;
        let mut managed = Self::new(
            ProcessHandle::Local(Box::new(process_handle)),
            Some(sandbox_type),
            OutputDrainPolicy::BoundedAfterExit,
        );
        managed.output_task = Some(Self::spawn_local_output_task(
            stdout_rx,
            stderr_rx,
            managed.output_handles().clone(),
            managed.output_tx.clone(),
        ));

        match exit_rx.try_recv() {
            Ok(exit_code) => {
                managed.signal_exit(Some(exit_code));
                managed.check_for_sandbox_denial().await?;
                return Ok(managed);
            }
            Err(TryRecvError::Closed) => {
                managed.signal_exit(/*exit_code*/ None);
                managed.check_for_sandbox_denial().await?;
                return Ok(managed);
            }
            Err(TryRecvError::Empty) => {}
        }

        if let Ok(exit_result) = tokio::time::timeout(EARLY_EXIT_GRACE_PERIOD, &mut exit_rx).await {
            managed.signal_exit(exit_result.ok());
            managed.check_for_sandbox_denial().await?;
            return Ok(managed);
        }

        tokio::spawn({
            let state_tx = managed.state_tx.clone();
            let cancellation_token = managed.output.cancellation_token.clone();
            async move {
                let exit_code = exit_rx.await.ok();
                state_tx.send_modify(|state| state.exited(exit_code));
                cancellation_token.cancel();
            }
        });

        Ok(managed)
    }

    pub(super) async fn from_exec_server_started(
        started: StartedExecProcess,
        output_drain_policy: OutputDrainPolicy,
    ) -> Result<Self, UnifiedExecError> {
        let process_handle = ProcessHandle::ExecServer(Arc::clone(&started.process));
        // Older peers do not report this field. In that case, skip local
        // classification rather than attributing a violation to a guessed backend.
        let sandbox_type = started.sandbox_type;
        let mut managed = Self::new(process_handle, sandbox_type, output_drain_policy);
        let output_handles = managed.output_handles().clone();
        managed.output_task = Some(Self::spawn_exec_server_output_task(
            started,
            output_drain_policy,
            output_handles,
            managed.output_tx.clone(),
            managed.state_tx.clone(),
            managed.interaction_lock(),
        ));

        let mut state_rx = managed.state_rx.clone();
        if tokio::time::timeout(EARLY_EXIT_GRACE_PERIOD, async {
            loop {
                let has_exited = {
                    let state = state_rx.borrow();
                    state.has_exited || state.failure_message.is_some()
                };
                if has_exited {
                    break;
                }
                if state_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .is_ok()
        {
            managed.check_for_sandbox_denial().await?;
        }

        Ok(managed)
    }

    fn spawn_exec_server_output_task(
        started: StartedExecProcess,
        output_drain_policy: OutputDrainPolicy,
        output_handles: OutputHandles,
        output_tx: broadcast::Sender<Vec<u8>>,
        state_tx: watch::Sender<ProcessState>,
        interaction_lock: Arc<Mutex<()>>,
    ) -> JoinHandle<()> {
        let OutputHandles {
            output_buffer,
            output_notify,
            output_closed,
            cancellation_token,
            collection_finished,
            ..
        } = output_handles;
        let process = started.process;
        let mut events = process.subscribe_events();
        let mut state_rx = state_tx.subscribe();
        let close_output = output_closed.drop_guard();
        tokio::spawn(async move {
            let drain = async {
                collection_finished.cancelled().await;
                let _ = state_rx.wait_for(|state| state.has_exited).await;
                tokio::time::sleep(REMOTE_OUTPUT_DRAIN_GRACE).await;
                // An active poll keeps its own deadline, including transport recovery.
                interaction_lock.lock_owned().await
            };
            tokio::pin!(drain);
            let mut final_drain = false;
            let mut last_seq: u64 = 0;
            loop {
                let received = tokio::select! {
                    received = events.recv() => Some(received),
                    guard = &mut drain, if output_drain_policy == OutputDrainPolicy::WaitForOutputClosure
                        && !final_drain => {
                        // Later polls must remain able to collect output while this read recovers.
                        drop(guard);
                        final_drain = true;
                        None
                    }
                };
                let event = match received {
                    Some(Ok(event)) => Some(event),
                    Some(Err(broadcast::error::RecvError::Lagged(_))) | None => None,
                    Some(Err(broadcast::error::RecvError::Closed)) => {
                        state_tx.send_modify(|state| {
                            state.failed("exec-server process event stream closed".to_string());
                        });
                        break;
                    }
                };
                let event_seq = event.as_ref().and_then(|event| match event {
                    ExecProcessEvent::Output(chunk) => Some(chunk.seq),
                    ExecProcessEvent::Exited { seq, .. } | ExecProcessEvent::Closed { seq } => {
                        Some(*seq)
                    }
                    ExecProcessEvent::Failed(_) => None,
                });
                let missing_sandbox_denial = matches!(
                    event.as_ref(),
                    Some(ExecProcessEvent::Exited {
                        sandbox_denied: None,
                        ..
                    })
                );
                if event.is_none()
                    || event_seq.is_some_and(|seq| seq > last_seq.saturating_add(1))
                    || missing_sandbox_denial
                {
                    // The final drain read waits for transport recovery and collects retained
                    // output before closing an idle session with inherited pipes still open.
                    let response = match process
                        .read(
                            Some(last_seq),
                            /*max_bytes*/ None,
                            /*wait_ms*/ Some(0),
                        )
                        .await
                    {
                        Ok(response) => response,
                        Err(err) => {
                            state_tx.send_modify(|state| state.failed(err.to_string()));
                            break;
                        }
                    };
                    let ExecReadResponse {
                        chunks,
                        next_seq,
                        exited,
                        exit_code,
                        closed,
                        failure,
                        sandbox_denied,
                    } = response;
                    for chunk in chunks.into_iter().filter(|chunk| chunk.seq > last_seq) {
                        let bytes = chunk.chunk.into_inner();
                        let mut guard = output_buffer.lock().await;
                        guard.push_chunk(chunk.stream, &bytes);
                        drop(guard);
                        let _ = output_tx.send(bytes);
                        output_notify.notify_waiters();
                    }
                    last_seq = last_seq.max(next_seq.saturating_sub(1));
                    if let Some(message) = failure {
                        state_tx.send_modify(|state| state.failed(message));
                        break;
                    }
                    if sandbox_denied || exited {
                        state_tx.send_modify(|state| {
                            state.sandbox_denied |= sandbox_denied;
                            if exited {
                                state.exited(exit_code);
                            }
                        });
                    }
                    if closed || final_drain {
                        break;
                    }
                    if exited && output_drain_policy == OutputDrainPolicy::BoundedAfterExit {
                        cancellation_token.cancel();
                    }
                    continue;
                }

                let Some(event) = event else {
                    continue;
                };
                match event {
                    ExecProcessEvent::Output(chunk) => {
                        if chunk.seq <= last_seq {
                            continue;
                        }
                        last_seq = chunk.seq;
                        let bytes = chunk.chunk.into_inner();
                        let mut guard = output_buffer.lock().await;
                        guard.push_chunk(chunk.stream, &bytes);
                        drop(guard);
                        let _ = output_tx.send(bytes);
                        output_notify.notify_waiters();
                    }
                    ExecProcessEvent::Exited {
                        seq,
                        exit_code,
                        sandbox_denied,
                    } => {
                        if seq <= last_seq {
                            continue;
                        }
                        last_seq = seq;
                        state_tx.send_modify(|state| {
                            state.sandbox_denied |= sandbox_denied.unwrap_or(false);
                            state.exited(Some(exit_code));
                        });
                        if output_drain_policy == OutputDrainPolicy::BoundedAfterExit {
                            cancellation_token.cancel();
                        }
                    }
                    ExecProcessEvent::Closed { seq } => {
                        if seq <= last_seq {
                            continue;
                        }
                        break;
                    }
                    ExecProcessEvent::Failed(message) => {
                        state_tx.send_modify(|state| state.failed(message));
                        break;
                    }
                }
            }
            drop(close_output);
            cancellation_token.cancel();
            if final_drain {
                tokio::spawn(async move {
                    let _ = process.terminate().await;
                });
            }
        })
    }

    fn spawn_local_output_task(
        mut stdout: tokio::sync::mpsc::Receiver<Vec<u8>>,
        mut stderr: tokio::sync::mpsc::Receiver<Vec<u8>>,
        output_handles: OutputHandles,
        output_tx: broadcast::Sender<Vec<u8>>,
    ) -> JoinHandle<()> {
        let OutputHandles {
            output_buffer,
            output_notify,
            output_closed,
            ..
        } = output_handles;
        let close_output = output_closed.drop_guard();
        tokio::spawn(async move {
            let _close_output = close_output;
            let mut stdout_open = true;
            let mut stderr_open = true;
            while stdout_open || stderr_open {
                let (stream, chunk) = tokio::select! {
                    chunk = stdout.recv(), if stdout_open => (ExecOutputStream::Stdout, chunk),
                    chunk = stderr.recv(), if stderr_open => (ExecOutputStream::Stderr, chunk),
                };
                if let Some(chunk) = chunk {
                    output_buffer.lock().await.push_chunk(stream, &chunk);
                    let _ = output_tx.send(chunk);
                    output_notify.notify_waiters();
                } else if stream == ExecOutputStream::Stdout {
                    stdout_open = false;
                } else {
                    stderr_open = false;
                }
            }
        })
    }

    fn signal_exit(&self, exit_code: Option<i32>) {
        self.state_tx.send_modify(|state| state.exited(exit_code));
        self.output.cancellation_token.cancel();
    }
}

impl Drop for UnifiedExecProcess {
    fn drop(&mut self) {
        if self.state_rx.borrow().cleanup_complete {
            return;
        }
        match self.startup_handoff.get() {
            Some(StartupHandoff::Abandoned) => {}
            None if !self.exit_reported() => self.abandon_start(),
            None | Some(StartupHandoff::Managed) => self.terminate(),
        }
    }
}
