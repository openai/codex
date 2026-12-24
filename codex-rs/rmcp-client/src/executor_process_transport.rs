//! rmcp transport adapter for an executor-managed MCP stdio process.
//!
//! This module owns the lower-level byte translation after
//! `stdio_server_launcher` has already started a process through
//! `ExecBackend::start`. It does not choose where the MCP server runs and it
//! does not implement MCP lifecycle behavior. MCP protocol ownership stays in
//! `RmcpClient` and rmcp:
//!
//! 1. rmcp serializes a JSON-RPC message and calls [`Transport::send`].
//! 2. This transport appends the stdio newline delimiter and writes those bytes
//!    to executor `process/write`.
//! 3. The executor writes the bytes to the child process stdin.
//! 4. The child writes newline-delimited JSON-RPC messages to stdout.
//! 5. The executor reports stdout bytes through pushed process events.
//! 6. This transport buffers stdout until it has one full line, deserializes
//!    that line, and returns the rmcp message from [`Transport::receive`].
//!    Oversized replies are drained and replaced with a per-request error
//!    only if we can still identify the response and the next line boundary.
//!
//! Stderr is deliberately not part of the MCP byte stream. It is logged for
//! diagnostics only, matching the local stdio implementation.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::BytesMut;
use codex_exec_server::ExecOutputStream;
use codex_exec_server::ExecProcess;
use codex_exec_server::ExecProcessEvent;
use codex_exec_server::ExecProcessEventReceiver;
use codex_exec_server::ExecProcessFuture;
use codex_exec_server::ProcessId;
use codex_exec_server::ProcessOutputChunk;
use codex_exec_server::ReadResponse;
use codex_exec_server::WriteStatus;
use memchr::memchr;
use rmcp::service::RoleClient;
use rmcp::service::RxJsonRpcMessage;
use rmcp::service::TxJsonRpcMessage;
use rmcp::transport::Transport;
use serde_json::to_vec;
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::sync::broadcast;
use tracing::debug;
use tracing::info;
use tracing::warn;

mod oversized_reply;
use oversized_reply::OversizedReply;

static PROCESS_COUNTER: AtomicUsize = AtomicUsize::new(1);
// Tool results can make valid MCP responses large, so keep the protocol
// ceiling well above ordinary messages while still bounding hostile input.
const MAX_MCP_STDOUT_LINE_BYTES: usize = 8 * 1024 * 1024;
// Stderr is diagnostic only and does not need the protocol stream's allowance.
const MAX_MCP_STDERR_LINE_BYTES: usize = 1024 * 1024;

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
struct LineBuffer {
    bytes: BytesMut,
    /// Prefix already scanned and known not to contain a newline.
    scanned_len: usize,
    /// Bytes after the last buffered newline.
    pending_line_bytes: usize,
    max_line_bytes: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct LineTooLong<'a> {
    prefix: BytesMut,
    remaining: &'a [u8],
}

impl Default for LineBuffer {
    fn default() -> Self {
        Self::new(MAX_MCP_STDOUT_LINE_BYTES)
    }
}

impl LineBuffer {
    fn new(max_line_bytes: usize) -> Self {
        Self {
            bytes: BytesMut::new(),
            scanned_len: 0,
            pending_line_bytes: 0,
            max_line_bytes,
        }
    }

    fn extend_from_slice<'a>(&mut self, mut remaining: &'a [u8]) -> Result<(), LineTooLong<'a>> {
        while !remaining.is_empty() {
            let newline = memchr(b'\n', remaining);
            let len = newline.unwrap_or(remaining.len());
            if len > self.max_line_bytes - self.pending_line_bytes {
                // Move the rejected prefix out, rather than letting a small
                // queued reply keep the oversized allocation alive.
                let mut prefix = std::mem::take(&mut self.bytes);
                let complete = prefix.len() - self.pending_line_bytes;
                self.bytes.extend_from_slice(&prefix.split_to(complete));
                self.scanned_len = self.scanned_len.min(complete);
                self.pending_line_bytes = 0;
                return Err(LineTooLong { prefix, remaining });
            }
            let consumed = len + usize::from(newline.is_some());
            self.bytes.extend_from_slice(&remaining[..consumed]);
            self.pending_line_bytes = if newline.is_some() {
                0
            } else {
                self.pending_line_bytes + len
            };
            remaining = &remaining[consumed..];
        }
        Ok(())
    }

    fn take_line(&mut self) -> Option<BytesMut> {
        let Some(relative_index) = memchr(b'\n', &self.bytes[self.scanned_len..]) else {
            self.scanned_len = self.bytes.len();
            return None;
        };

        let newline_index = self.scanned_len + relative_index;
        let mut line = self.bytes.split_to(newline_index + 1);
        line.truncate(newline_index);
        self.scanned_len = 0;
        Some(line)
    }

    fn take_remaining(&mut self) -> Option<BytesMut> {
        if self.bytes.is_empty() {
            return None;
        }

        self.scanned_len = 0;
        self.pending_line_bytes = 0;
        Some(self.bytes.split())
    }

    fn clear(&mut self) {
        self.bytes = BytesMut::new();
        self.scanned_len = 0;
        self.pending_line_bytes = 0;
    }
}

// Remote public implementation.

/// A client-side rmcp transport backed by an executor-managed process.
///
/// The orchestrator owns this value and calls rmcp on it. The process it wraps
/// may be local or remote depending on the `ExecBackend` used to create it, but
/// for remote MCP stdio the process lives on the executor and all interaction
/// crosses the executor process RPC boundary.
pub(super) struct ExecutorProcessTransport {
    /// Logical process handle returned by the executor process API.
    ///
    /// `write` forwards stdin bytes. `terminate` stops the child when rmcp
    /// closes the transport.
    process: Arc<dyn ExecProcess>,

    /// Prevents concurrent rmcp send futures from issuing overlapping stdin writes.
    /// The single-slot semaphore gives mutex semantics while its permit can safely cross `.await`.
    stdin_write_semaphore: Arc<Semaphore>,

    /// Pushed output/lifecycle stream for the process.
    ///
    /// The executor process API still supports retained-output reads, but MCP
    /// stdio is naturally streaming. This receiver lets rmcp wait for stdout
    /// chunks without issuing `process/read` after each output notification.
    events: ExecProcessEventReceiver,

    /// Human-readable program name used only in diagnostics.
    program_name: String,

    /// Buffered child stdout bytes that have not yet formed a complete
    /// newline-delimited JSON-RPC message.
    stdout: LineBuffer,

    // rmcp can cancel receive() at any await. Never resume in the middle
    // of a discarded response or skip a pending replay after cancellation.
    draining: Option<Box<OversizedReply>>,
    replay: Option<ExecProcessFuture<'static, ReadResponse>>,

    /// Buffered stderr bytes for diagnostic logging.
    stderr: LineBuffer,

    /// Whether the executor has reported process closure or a terminal
    /// subscription failure. Once closed, any remaining partial stdout line is
    /// flushed once and then rmcp receives EOF.
    closed: bool,

    /// Whether this transport already asked the executor to terminate the MCP
    /// server process.
    terminated: bool,

    /// Highest executor process event sequence observed by this transport.
    ///
    /// When the pushed event stream lags, use this as the retained-output read
    /// cursor to recover missed stdout/stderr chunks from the executor.
    last_seq: u64,
}

impl ExecutorProcessTransport {
    pub(super) fn new(process: Arc<dyn ExecProcess>, program_name: String) -> Self {
        // Subscribe before returning the transport to rmcp. Some test servers
        // can emit output or exit quickly after `process/start`, and the
        // process event log will replay anything that landed before this
        // subscriber was attached.
        let events = process.subscribe_events();
        Self {
            process,
            stdin_write_semaphore: Arc::new(Semaphore::new(1)),
            events,
            program_name,
            stdout: LineBuffer::default(),
            draining: None,
            replay: None,
            stderr: LineBuffer::new(MAX_MCP_STDERR_LINE_BYTES),
            closed: false,
            terminated: false,
            last_seq: 0,
        }
    }

    pub(super) fn next_process_id() -> ProcessId {
        // Process IDs are logical handles scoped to the executor connection,
        // not OS pids. A monotonic client-side id is enough to avoid
        // collisions between MCP servers started in the same session.
        let index = PROCESS_COUNTER.fetch_add(1, Ordering::Relaxed);
        ProcessId::from(format!("mcp-stdio-{index}"))
    }
}

impl Transport<RoleClient> for ExecutorProcessTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send + 'static {
        let process = Arc::clone(&self.process);
        let stdin_write_semaphore = Arc::clone(&self.stdin_write_semaphore);
        async move {
            let _stdin_write_permit = stdin_write_semaphore
                .acquire()
                .await
                .map_err(io::Error::other)?;
            // rmcp hands us a structured JSON-RPC message. Stdio transport on
            // the wire is JSON plus one newline delimiter.
            let mut bytes = to_vec(&item).map_err(io::Error::other)?;
            bytes.push(b'\n');
            let response = process.write(bytes).await.map_err(io::Error::other)?;
            match response.status {
                WriteStatus::Accepted => Ok(()),
                WriteStatus::UnknownProcess => {
                    Err(io::Error::new(io::ErrorKind::BrokenPipe, "unknown process"))
                }
                WriteStatus::StdinClosed => {
                    Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdin closed"))
                }
                WriteStatus::Starting => Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "process is starting",
                )),
            }
        }
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.receive_message()
    }

    async fn close(&mut self) -> std::result::Result<(), Self::Error> {
        self.process.terminate().await.map_err(io::Error::other)?;
        self.terminated = true;
        Ok(())
    }
}

impl ExecutorProcessTransport {
    async fn receive_message(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        loop {
            // rmcp stdio framing is line-oriented JSON. We first drain any
            // complete line already buffered from an earlier process event.
            if let Some(message) = self.take_stdout_message(/*allow_partial*/ self.closed) {
                return Some(message);
            }
            if self.closed {
                self.flush_stderr();
                return None;
            }

            self.receive_event().await;
        }
    }

    async fn receive_event(&mut self) {
        if self.replay.is_none() {
            match self.events.recv().await {
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(
                        "Remote MCP server output stream lagged ({}): skipped {skipped} events",
                        self.program_name
                    );
                }
                Ok(ExecProcessEvent::Output(chunk)) => {
                    self.push_process_output_if_new(chunk);
                    return;
                }
                Ok(ExecProcessEvent::Exited { seq, .. }) => {
                    // Wait for Closed so that we decode any final stdout.
                    self.note_seq(seq);
                    return;
                }
                Ok(ExecProcessEvent::Closed { seq }) => {
                    self.note_seq(seq);
                    self.closed = true;
                    return;
                }
                Ok(ExecProcessEvent::Failed(message)) => {
                    warn!(
                        "Remote MCP server process failed ({}): {message}",
                        self.program_name
                    );
                    self.closed = true;
                    return;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    self.closed = true;
                    return;
                }
            }
        }
        if let Err(error) = self.recover_lagged_events().await {
            warn!(
                "Failed to recover remote MCP server output stream ({}): {error}",
                self.program_name
            );
            self.closed = true;
        }
    }

    fn note_seq(&mut self, seq: u64) {
        self.last_seq = self.last_seq.max(seq);
    }

    fn should_accept_seq(&mut self, seq: u64) -> bool {
        if seq <= self.last_seq {
            return false;
        }
        self.last_seq = seq;
        true
    }

    async fn recover_lagged_events(&mut self) -> io::Result<()> {
        let read = self.replay.get_or_insert_with(|| {
            let process = Arc::clone(&self.process);
            let last_seq = self.last_seq;
            Box::pin(async move {
                process
                    .read(
                        Some(last_seq),
                        /*max_bytes*/ None,
                        /*wait_ms*/ Some(0),
                    )
                    .await
            })
        });
        let response = read.await;
        self.replay = None;
        let response = response.map_err(io::Error::other)?;
        for chunk in response.chunks {
            let expected_seq = self.last_seq.saturating_add(1);
            if chunk.seq > expected_seq {
                return Err(self.close_for_lost_output(expected_seq, chunk.seq));
            }
            self.push_process_output_if_new(chunk);
            if self.closed {
                return Ok(());
            }
        }
        // Process reads include output chunks but not the sequenced `Exited`
        // and `Closed` events. Account for those terminal events without
        // allowing an evicted output chunk to be silently spliced into MCP.
        let terminal_event_count = u64::from(response.exited) + u64::from(response.closed);
        let next_output_seq = response.next_seq.saturating_sub(terminal_event_count);
        let expected_seq = self.last_seq.saturating_add(1);
        if next_output_seq > expected_seq {
            return Err(self.close_for_lost_output(expected_seq, next_output_seq));
        }
        self.last_seq = self.last_seq.max(response.next_seq.saturating_sub(1));
        if let Some(message) = response.failure {
            warn!(
                "Remote MCP server process failed ({}): {message}",
                self.program_name
            );
            self.closed = true;
        } else if response.closed {
            self.closed = true;
        }
        Ok(())
    }

    fn close_for_lost_output(&mut self, expected_seq: u64, received_seq: u64) -> io::Error {
        self.stdout.clear();
        self.stderr.clear();
        self.closed = true;
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "remote MCP server output stream lost process events: expected sequence {expected_seq}, received {received_seq}"
            ),
        )
    }

    fn push_process_output_if_new(&mut self, chunk: ProcessOutputChunk) {
        if !self.should_accept_seq(chunk.seq) {
            return;
        }
        self.push_process_output(chunk);
    }

    fn push_process_output(&mut self, chunk: ProcessOutputChunk) {
        let bytes = chunk.chunk.as_ref();
        match chunk.stream {
            // MCP stdio uses stdout as the protocol stream. PTY output is
            // accepted defensively because the executor process API has a
            // unified stream enum, but remote MCP starts with `tty=false`.
            ExecOutputStream::Stdout | ExecOutputStream::Pty => {
                if let Err(error) = self.push_stdout(bytes) {
                    warn!(
                        "Cannot recover oversized MCP reply ({}): {error}; closing transport",
                        self.program_name
                    );
                    self.stderr.clear();
                    self.closed = true;
                }
            }
            // Stderr is intentionally out-of-band. It should help debug server
            // startup failures without entering rmcp framing.
            ExecOutputStream::Stderr => {
                self.push_stderr(bytes);
            }
        }
    }

    fn push_stdout(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        loop {
            let mut reply = if let Some(reply) = self.draining.take() {
                reply
            } else {
                let Err(LineTooLong { prefix, remaining }) = self.stdout.extend_from_slice(bytes)
                else {
                    return Ok(());
                };
                bytes = remaining;
                Box::new(OversizedReply::new(&prefix)?)
            };
            let Some(end) = memchr(b'\n', bytes) else {
                reply.push(bytes)?;
                self.draining = Some(reply);
                return Ok(());
            };
            reply.push(&bytes[..end])?;
            // Queue the error in place: one chunk may also contain complete
            // replies before and after the discarded one.
            self.stdout
                .bytes
                .extend_from_slice(&reply.into_error_line()?);
            bytes = &bytes[end + 1..];
        }
    }

    fn take_stdout_message(&mut self, allow_partial: bool) -> Option<RxJsonRpcMessage<RoleClient>> {
        // A normal MCP stdio server emits one JSON-RPC message per newline.
        // If the process has already closed, accept a final unterminated line
        // so EOF after a complete JSON object behaves like local rmcp's
        // `decode_eof` handling.
        loop {
            let line = match self.stdout.take_line() {
                Some(line) => line,
                None if allow_partial => self.stdout.take_remaining()?,
                None => return None,
            };
            let line = Self::trim_trailing_carriage_return(line);
            match serde_json::from_slice(&line) {
                Ok(message) => return Some(message),
                Err(error) => {
                    debug!(
                        "Failed to parse remote MCP server message ({}): {error}",
                        self.program_name
                    );
                }
            }
        }
    }

    fn push_stderr(&mut self, bytes: &[u8]) {
        // Keep stderr line-oriented in logs so a chatty MCP server does not
        // produce one log record per byte chunk.
        if self.stderr.extend_from_slice(bytes).is_err() {
            warn!(
                "Remote MCP server stderr line exceeds {MAX_MCP_STDERR_LINE_BYTES} bytes ({}); closing transport",
                self.program_name
            );
            self.stdout.clear();
            self.stderr.clear();
            self.closed = true;
            return;
        }
        while let Some(line) = self.stderr.take_line() {
            let line = Self::trim_trailing_carriage_return(line);
            info!(
                "MCP server stderr ({}): {}",
                self.program_name,
                String::from_utf8_lossy(&line)
            );
        }
    }

    fn flush_stderr(&mut self) {
        let Some(line) = self.stderr.take_remaining() else {
            return;
        };
        info!(
            "MCP server stderr ({}): {}",
            self.program_name,
            String::from_utf8_lossy(&line)
        );
    }

    fn trim_trailing_carriage_return(mut line: BytesMut) -> BytesMut {
        if line.last() == Some(&b'\r') {
            line.truncate(line.len() - 1);
        }
        line
    }
}

#[cfg(test)]
#[path = "executor_process_transport_tests.rs"]
mod tests;

impl Drop for ExecutorProcessTransport {
    fn drop(&mut self) {
        if self.terminated {
            return;
        }

        let process = Arc::clone(&self.process);
        let program_name = self.program_name.clone();
        let Ok(handle) = Handle::try_current() else {
            warn!(
                "Could not schedule remote MCP server process termination on drop ({}): no Tokio runtime is available",
                self.program_name
            );
            return;
        };

        std::mem::drop(handle.spawn(async move {
            if let Err(error) = process.terminate().await {
                warn!(
                    "Failed to terminate remote MCP server process on drop ({program_name}): {error}"
                );
            }
        }));
    }
}
