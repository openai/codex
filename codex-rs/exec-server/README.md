# codex-exec-server

`codex-exec-server` is the library backing `codex exec-server` and the standalone
`codex-exec-server` executable, a small
JSON-RPC server for spawning and controlling subprocesses through
`codex-utils-pty`.

It provides:

- CLI entrypoints: `codex exec-server` and `codex-exec-server`
- a Rust client: `ExecServerClient`
- a small protocol module with shared request/response types

This crate owns the transport, protocol, and filesystem/process handlers. The
`codex-exec-server-cli` crate shares startup between the two executables. Both
use `codex-arg0` for hidden filesystem, process, and platform sandbox dispatch.
The standalone executable accepts the same executor arguments and `-c` config
overrides, including `--listen stdio`. Build it with
`cargo build -p codex-exec-server-cli --bin codex-exec-server`.
Canonical packages place it in `bin/` beside the entrypoint, with platform
sandbox resources in `codex-resources/`.

## Command metadata

Launches expose `metadata.threadId` as `CODEX_THREAD_ID` and `metadata.toolCallId`
as `CODEX_TOOL_CALL_ID` in the initial child environment. `exec_command` supplies
the originating execution call ID, unchanged by later input. Code-mode uses the
nested execution call ID, not the outer cell ID.

These reserved labels override inherited values, policy settings, overlays, and
cached snapshots. Present metadata clears omitted fields; absent metadata preserves
thread-only context and unsets the call ID. Snapshot capture and validation helpers
keep available thread context but omit the call ID; newly captured snapshots exclude
both ID exports.
Call IDs are copied unchanged, including empty values; NUL-containing IDs are
omitted. Platform process-environment size limits apply.

Labels support correlation, not authorization. Shell startup, commands, and
descendants can change or remove them; consumers must handle missing or unusable
labels. These guarantees require an updated executor: older executors may ignore
metadata or restore stale snapshot values.

## Transport

The server speaks the exec-specific `codex-exec-server-protocol` message
envelope on the wire.

The CLI entrypoint supports:

- `ws://IP:PORT` (default)
- `--remote URL --environment-id ID [--name NAME]`
- `forward --connect ws://HOST:PORT --remote URL --environment-id ID`

## Authentication

Direct WebSocket listeners support app-server's opt-in auth flags, including `--ws-auth capability-token --ws-token-sha256 HEX`, token files, and signed bearer tokens; clients send `Authorization: Bearer TOKEN` on each connection.
Use a protected transport or TLS proxy for remote access; authentication is checked at connection time and these flags do not apply to stdio, remote registration, or forwarding.

App-server clients can supply the raw token through `environment/add.authBearerToken` or `auth_bearer_token` in an `environments.toml` URL entry; omission preserves unauthenticated behavior.
Tokens require `wss://` or a loopback destination, are redacted in diagnostics, and are reused on reconnect without automatic refresh.

## Remote connections

Remote mode registers the local exec-server with the environment registry,
then reconnects to the service-provided rendezvous websocket as the environment.
To supply registration credentials independently of Codex login, pass
`--registration-bearer-stdin` and write one newline-terminated bearer to the
executor's stdin. Exec-server reads it once and requires an HTTPS registry URL
or an HTTP loopback address. For rotating credentials, use
`--executor-credential-stdin`. Local configuration
and plugins still come from the usual Codex home.
Remote communication uses the Noise relay contract; the registry and harness
must support it.
Forward mode uses the same registration and Noise relay, but opens an independent
WebSocket connection to the destination exec-server for each authenticated
harness stream. Complete message payloads pass unchanged in both directions;
the forwarder does not parse RPCs, initialize sessions, or execute requests.
The destination owns session IDs, processes, and session resumption.
Disconnecting either side closes its peer and resets the remote stream. The
existing harness reconnect flow can then resume a retained destination session.
The forwarder does not replay requests or persist execution state, so recovery
is limited by the destination's session and process-output retention.
It uses the standard Codex ChatGPT sign-in state; run `codex login` first when
remote registration needs authentication. Containerized callers that receive an
Agent Identity JWT in `CODEX_ACCESS_TOKEN` can opt into that auth path with
`--use-agent-identity-auth`; Codex then registers an Agent task and sends the
derived AgentAssertion headers on the registry request.

Alternatively, API users can instead use `CODEX_API_KEY`;
Codex sends it as a bearer token on the registration request. For example:

```sh
CODEX_API_KEY="$OPENAI_API_KEY" \
codex exec-server \
  --remote ... \
  --environment-id "$ENVIRONMENT_ID"
```

AWS-hosted registries can use SigV4 for registry requests and the executor
WebSocket handshake. Select the transport and authentication with executor
arguments rather than `config.toml` settings:

```sh
codex exec-server \
  --remote https://example.com \
  --environment-id "$ENVIRONMENT_ID" \
  --remote-transport direct \
  --aws-sigv4 \
  --aws-profile development \
  --aws-region us-west-2 \
  --aws-service bedrock-mantle
```

Noise remains the default transport. Direct requires `--aws-sigv4`, which
conflicts with `--use-agent-identity-auth` and is not supported for Noise.
The AWS options require `--aws-sigv4`; Direct forwarding remains unsupported.
The AWS SDK default credential and region chains are used when `--aws-profile`
or `--aws-region` is omitted. The signing service defaults to `execute-api`.
Direct mode registers `direct_jsonrpc_v1` through the AWS-owned
`/cloud/environment/{environment_id}/direct/register` endpoint and carries plain
exec-server JSON-RPC over the authenticated WebSocket. The existing Codex Noise
registration endpoint remains unchanged. Production deployments must use TLS
(`https`/`wss`).

Direct registration URLs must remain reusable across disconnects and temporary
connection failures. The executor only refreshes its registration when the
WebSocket handshake returns `409 Conflict`. Handshake `408`, `429`, and `5xx`
responses retry with backoff using the current registration; other `4xx` responses
stop the executor. A backend that issues single-use connection URLs must adapt to
this contract. If the initial registration or a registration refresh fails, the
executor returns the error without retrying registration, matching Noise.

Wire framing:

- local websocket: one JSON-RPC message per websocket message
- direct remote websocket: one JSON-RPC message per websocket message
- Noise remote websocket: binary protobuf relay frames carrying encrypted payloads

## Remote Relay Message Format

In remote mode, the harness and environment communicate through rendezvous using
`codex.exec_server.relay.v1.RelayMessageFrame`; the checked-in schema is in
`src/proto/codex.exec_server.relay.v1.proto`. The relay frame carries stream
identity plus endpoint-owned reliability metadata:

```text
version
stream_id
traceparent       // optional W3C parent on the first frame of a traced request
tracestate        // optional W3C vendor state paired with traceparent
body              // handshake | data | ack_frame | resume | reset | heartbeat
ack               // highest contiguous peer segment seq received
ack_bits          // bitset for peer segment seqs after ack
seq               // data only: segment sequence number
segment_index     // data only: 0-based index within message
segment_count     // data only: number of segments in message
payload           // handshake bytes or encrypted data record
next_seq          // resume only: next sender seq
reason            // reset only: reset reason
```

`stream_id` identifies one virtual harness/environment JSON-RPC session on the
environment websocket. The harness generates a UUIDv4 `stream_id`; the environment
demuxes frames by `stream_id` and runs an independent `ConnectionProcessor` per
stream.

Use segment-level sequence numbers for reliability:

```text
seq = 0, 1, 2, 3, ...
```

Use contiguous segment sequence ranges to identify and stitch a segmented
application message:

```text
message_start_seq = seq - segment_index
segment_index = 0
segment_count = 1
```

`message_start_seq` is derived by the receiver, not sent on the wire. For
unsplit messages, `message_start_seq == seq`, `segment_index == 0`, and
`segment_count == 1`.

Use cumulative `ack` plus fixed-size `ack_bits` instead of variable ack ranges:

```text
ack = highest contiguous received segment seq
bit i in ack_bits acknowledges seq = ack + 1 + i
```

Send `ack` and `ack_bits` redundantly on every outbound frame. Acks are not
themselves acked. Acks, retries, duplicate suppression, segmentation, and
reassembly are endpoint responsibilities; rendezvous only routes relay frames
by `stream_id`.

## Lifecycle

Each connection follows this sequence:

1. Send `initialize`.
2. Wait for the `initialize` response.
3. Send `initialized`.
4. Call process or filesystem RPCs.

The CLI defaults to `--concurrent-requests 32` per connection. Pass
`--concurrent-requests 1` for sequential processing.

Filesystem mutations on the same connection run in arrival order, including
`fs/open` in `replace` mode and individual `fs/writeBlock` requests. Reads and
`fs/close` can still run concurrently. Wait for a write to finish before reading
back its contents.

If the websocket connection closes, the server terminates any remaining managed
processes for that client connection.

## Binary RPC responses

A method must explicitly support binary responses on this connection.
Currently only [streaming `fs/readFile`](#streaming-an-fsreadfile-response)
does. An unknown notification closes the connection, so check the capability
before sending stream controls.

Binary frames share the encrypted length framing with JSON-RPC messages.
They carry the numeric ID of the request. Integers are big-endian.

| Frame        | Tag | Request ID | Body length | Payload                                          |
| ------------ | --- | ---------- | ----------- | ------------------------------------------------ |
| First        | `0` | i64        | u64         | Up to 512 KiB, empty only for a zero-length body |
| Continuation | `1` | i64        | Omitted     | 1 byte to 512 KiB                                |

The receiver can forward each complete block. When the reader has spare
slots, the sender starts at 8 KiB. Each following block matches the number
of bytes already sent, up to 512 KiB. The sender switches to full blocks
if a shorter one could require an extra window.
For example, a single 8 MiB response already needs all 16 slots, so the
sender uses full blocks throughout. Readers must accept any valid block size.

Send `rpc/streamControl` with `{"consumed": id}` for each consumed block or
`{"cancel": id}` to stop. Never reuse a stream ID on this connection, even
after cancellation. Discard late frames and replies for canceled IDs.

The writer queues at most 16 blocks across four readers. Each reader can send
while it has fewer than `floor(16 / active readers)` unacknowledged blocks.
Joining readers cannot recall blocks already sent. Allow up to 16 blocks per
reader on receipt. A response times out after 30 seconds waiting for capacity or
ten minutes total, including the final reply. If the reply cannot enter the
shared writer queue in the remaining time (at most 30 seconds), the executor
closes the connection. Require exactly the
advertised length and a final JSON-RPC `null` result for success.

## API

### `initialize`

Initial handshake request.

Request params:

```json
{
  "clientName": "my-client"
}
```

Response:

```json
{
  "sessionId": "00000000-0000-4000-8000-000000000001",
  "environmentInfo": {
    "shell": { "name": "bash", "path": "/bin/bash" },
    "executorVersion": "1.2.3-alpha.4",
    "providerId": "sha256:fb4f62da3e84f6864dcec8ede7bc66f1c96ecaeaf55f8a786b85df994057c8ac",
    "cwd": "file:///workspace"
  }
}
```

`environmentInfo` contains the same executor metadata returned by
`environment/info`, so clients can use it without a second request.

`executorVersion` is the executor's package release version, or `0.0.0` when unknown.

The executor caches optional `providerId` at startup using
`codex_build_info::build_id(commit, target)`, which CI can also call for an
explicit build target. This opaque compatibility key excludes package version
and requires no manifest. It identifies a standard build configuration, not exact
executable bytes. Unstamped and legacy executors may omit it.

Rust clients cache this metadata for the client's lifetime, including session
resumption. If initialization omits it, the first metadata request fetches and
caches `environment/info`. The streaming capability is checked again on each
connection, including after session resumption.

### `initialized`

Handshake acknowledgement notification sent by the client after a successful
`initialize` response.

The server ignores the parameters of this notification.

### `plugin/reconcile`

Executors registered with `--remote` using local ChatGPT auth advertise
`environmentInfo.capabilities.pluginReconcile` when plugins are enabled, required
managed configuration is loaded, and Plugin Service authentication is configured.
Reconciliation uses account settings and ignores the launch directory's project config.
Startup and DiscoveryV2 do not fetch plugins.

The RPC accepts no credentials. Inventory and signing-key requests use
the configured residency requirement and registration account. On managed CaaS
containers, the proxy can supply credentials for the local placeholder.
By default, Plugin Service receives the ChatGPT bearer and account ID.
When runtime authentication applies, `dual_header` adds a signed assertion and
`assertion_only` replaces the bearer with the assertion. A failed assertion
never falls back to the bearer. Bundle downloads omit these credentials.

Both outbound and inbound Noise connections use the registration account.
Restart and register again after switching accounts.
Standalone stdio and WebSocket listeners and other registration credentials
do not expose this RPC. Forwarding delegates to the destination server.

An executor registration serializes reconciliation across its connections.
App-server coordinates its remote writers independently. Both stage a complete
plugin directory with its receipt, move the old entry aside, and publish only
if the destination is still absent. Cleanup touches only the detached entry.
A reader can briefly miss a plugin. A crash during replacement can leave it
missing until a later successful reconcile. Concurrent updates can leave an
older version active. Older clients that prune live versions can still race.

Send `{}`. The executor reads the full installed inventory for the account and
product. An explicit `release.requires_executor: false` leaves cached files
untouched. If the flag is true or omitted, the shared reconciler reuses a
matching remote ID and version or downloads and verifies the bundle. Release
metadata can omit an implicit `.mcp.json`.

Both servers assume local and image-baked plugins have distinct `name@marketplace`
IDs from remote plugins. For an eligible release with a matching ID and no
receipt, they write the receipt if the version matches and download the bundle
if it differs. In remote marketplaces, both servers prune unlisted bundles with
valid or malformed receipts and preserve unlisted bundles without receipts.
Config and hook trust are left alone.
The result is `{ "changed": true, "failedRemotePluginIds": [] }`. A listing
error fails the RPC before changing installed bundles. Bundle failures are reported by ID.
For the same marketplace and plugin name, the last successfully prepared
executor bundle in service order wins. A required bundle with a malformed
receipt is reinstalled even if the version matches.

On explicit refresh, invalidate DiscoveryV2 after `Environment::reconcile_plugins()`
even if it returns `changed: false`.
Discovery continues while inventory and bundles are downloaded and staged.
It waits across sessions while the executor commits cache changes. Use concurrent
request dispatch for unrelated work on the same connection during reconciliation.

### `process/start`

Starts a new managed process.

Request params:

```json
{
  "processId": "proc-1",
  "argv": ["bash", "-lc", "printf 'hello\\n'"],
  "cwd": "file:///absolute/working/directory",
  "env": {
    "PATH": "/usr/bin:/bin"
  },
  "tty": true,
  "pipeStdin": false,
  "arg0": null
}
```

Field definitions:

- `processId`: caller-chosen stable id for this process within the connection.
- `argv`: command vector. It must be non-empty.
- `cwd`: `file:` URI for the child process working directory.
- `env`: environment variables passed to the child process.
- `tty`: when `true`, spawn a PTY-backed interactive process.
- `pipeStdin`: when `true`, keep non-PTY stdin writable via `process/write`.
- `arg0`: optional argv0 override forwarded to `codex-utils-pty`.

Response:

```json
{
  "processId": "proc-1"
}
```

Behavior notes:

- Reusing an existing `processId` is rejected.
- PTY-backed processes accept later writes through `process/write`.
- Non-PTY processes reject writes unless `pipeStdin` is `true`.
- Output is streamed asynchronously via `process/output`.
- Exit is reported asynchronously via `process/exited`.

### `process/read`

Reads buffered output and terminal state for a managed process.

Request params:

```json
{
  "processId": "proc-1",
  "afterSeq": null,
  "maxBytes": 65536,
  "waitMs": 1000
}
```

Field definitions:

- `processId`: managed process id returned by `process/start`.
- `afterSeq`: optional sequence number cursor; when present, only newer chunks
  are returned.
- `maxBytes`: optional response byte budget.
- `waitMs`: optional long-poll timeout in milliseconds.

Response:

```json
{
  "chunks": [],
  "nextSeq": 1,
  "exited": false,
  "exitCode": null,
  "closed": false,
  "failure": null
}
```

### `process/write`

Writes raw bytes to a running process stdin.

Request params:

```json
{
  "processId": "proc-1",
  "chunk": "aGVsbG8K"
}
```

`chunk` is base64-encoded raw bytes. In the example above it is `hello\n`.

Response:

```json
{
  "status": "accepted"
}
```

Behavior notes:

- Writes to an unknown `processId` are rejected.
- On one connection, writes to the same process run in arrival order, even with concurrent dispatch.
- Writes to a non-PTY process are rejected unless it started with `pipeStdin`.

### `process/terminate`

Terminates a running managed process immediately by default. On Unix, set
`graceful` to `true` to send the process group `SIGTERM` and give it 50 ms to
clean up before sending `SIGKILL`. The server can handle other requests during
that wait, even with sequential dispatch. It replies after the final kill
attempt. Older servers ignore `graceful` and terminate immediately.

Request params:

```json
{
  "processId": "proc-1"
}
```

Response:

```json
{
  "running": true
}
```

If the process is already unknown or already removed, the server responds with:

```json
{
  "running": false
}
```

## Notifications

### `process/output`

Streaming output chunk from a running process.

Params:

```json
{
  "processId": "proc-1",
  "seq": 1,
  "stream": "stdout",
  "chunk": "aGVsbG8K"
}
```

Fields:

- `processId`: process identifier
- `seq`: per-process output sequence number
- `stream`: `"stdout"`, `"stderr"`, or `"pty"`
- `chunk`: base64-encoded output bytes

### `process/exited`

Final process exit notification.

Params:

```json
{
  "processId": "proc-1",
  "seq": 2,
  "exitCode": 0,
  "sandboxDenied": false
}
```

`sandboxDenied` lets streaming clients preserve executor-side sandbox denial
detection without issuing a final `process/read` request. Clients recover it
with `process/read` when an older server omits the field.

### `process/closed`

Notification emitted after process output is closed and the process handle is
removed.

Params:

```json
{
  "processId": "proc-1",
  "seq": 3
}
```

## Filesystem RPCs

Filesystem methods require valid `file:` URI strings and return JSON-RPC errors
for invalid or unavailable paths. Native absolute path strings are rejected;
callers must convert them to `file:` URIs before sending requests:

- `fs/readFile`
- `fs/open`, `fs/readBlock`, `fs/writeBlock`, and `fs/close` (file handles;
  reads also back `ExecutorFileSystem::read_file_stream`)
- `fs/writeFile`
- `fs/createDirectory`
- `fs/getMetadataBatch` (requires `fsMetadataBatch`, returns metadata or an error for each input path in the same order)
- `fs/getMetadata`
- `fs/canonicalize`
- `fs/readDirectory`
- `fs/remove`
- `fs/copy`

### Streaming an `fs/readFile` response

The default response is unchanged (`dataBase64`). To stream a file, check
`checkedBinaryFileRead` on every `initialize` reply, including after a session resume.
Only concurrent Noise connections advertise it. Ignore cached
`environment/info` when selecting a transport. Older peers may ignore
unknown fields and buffer the entire file. If the capability is absent, use
legacy handles only if following symlinks is acceptable. Never retry a failed
stream with a new open.

Send `fs/readFile` with a fresh numeric ID, `path`, `sandbox`, `followSymlinks: false`
and `streamResponse: true`. For the download, the executor opens a regular
file once in the sandbox without following symlinks. It gets the length and
first bytes from that descriptor and returns them together in a
[binary response](#binary-rpc-responses).
The executor fails the read if it detects a change in file length.

A caller that needs executor-local settings to authorize the download can include
`checkConfig` with the same fields as `environmentConfig/read`. Use this
only on a connection that advertised `checkedBinaryFileRead`. Other
versions may ignore a condition they do not understand.

The executor resolves the file and `checkConfig.cwd` on its own filesystem
and reads the requested config and requirements from the resolved directory.
Supply a sandbox only if the caller has authorized the exact file assuming
those projections are empty. The executor streams under that sandbox only
when both names are unchanged, the file is under the sandbox working
directory, the home directory matches and both projections are empty.

Otherwise, including when the caller omitted the sandbox, the executor
returns a single JSON result with `path`, `root` and `config`. It does not
open the download stream or send binary file data. Settings discovery can
itself read the requested file, for example `$CODEX_HOME/config.toml`.
A failure to resolve paths or load settings is an error.

The caller can evaluate those inputs and issue an authorized read on the
same connection. In Rust, inspect `PendingFileRead::context` and consume
the pending read with `open` after approval. It fails if the physical
connection changes, including on session resume. Once a binary frame
arrives, only the normal stream completion is valid.

### File handles and sandboxing

`fs/open.mode` is `read` (default) or `replace` (create or truncate for writing).
Writable handles require `fileWriteStreaming`; `fs/writeBlock` writes a nonempty
base64 `chunk` of up to 1 MiB at an explicit `offset`.

`fs/writeFile` requires a regular file. On Unix, `fs/copy` checks for an
existing FIFO destination before starting a file copy.

Path-based filesystem requests accept an optional `sandbox` object. When `sandbox`
contains a `ReadOnly` or `WorkspaceWrite` policy, the operation runs in a
hidden helper process launched from the top-level `codex` executable and
prepared through the shared sandbox transform path. Helper requests and
responses are passed over stdin/stdout.

## Errors

The server returns JSON-RPC errors with these codes:

- `-32600`: invalid request
- `-32602`: invalid params
- `-32603`: internal error

Typical error cases:

- unknown method
- malformed params
- empty `argv`
- duplicate `processId`
- writes to unknown processes
- writes to non-PTY processes
- sandbox-denied filesystem operations

## Rust surface

The crate exports:

- `ExecServerClient`
- `ExecServerError`
- `ExecServerClientConnectOptions`
- `RemoteExecServerConnectArgs`
- protocol request/response structs for process and filesystem RPCs
- `DEFAULT_LISTEN_URL` and `ExecServerListenUrlParseError`
- `ExecServerRuntimeOptions`
- `run_main()` for embedding the websocket server
- `RemoteEnvironmentConfig` and `run_remote_environment()` for embedding remote
  registration mode

Callers must pass `ExecServerRuntimeOptions` and an explicitly configured
`HttpClientFactory` to `run_main()`. The top-level `codex exec-server` command
builds the runtime options from the `codex` arg0 dispatch state and startup flags,
and resolves its HTTP client factory from the effective Codex configuration.
`RemoteEnvironmentConfig::new(...)` also takes the auth provider and HTTP client
factory that remote registration mode should use; the CLI builds the auth
provider from Codex auth state before starting remote mode.

`--proxy-private-ips-via-upstream` (or
`CODEX_EXEC_SERVER_PROXY_PRIVATE_IPS_VIA_UPSTREAM=true`) allows permitted private IP
destinations to use an inherited upstream proxy. If no valid proxy configuration
applies to the request protocol, routing falls back to a direct connection. This
includes unset, malformed, or unsupported proxy settings. Setting
`allow_upstream_proxy=false` also keeps routing direct; loopback always stays local.
Destination policy still applies to every route. Enforcing mandatory upstream routing
would require a separate fail-closed mode. A connection failure after selecting an
upstream proxy is returned as an error, without retrying directly.

### Transparent TCP

In managed `requirements.toml`, set `enabled = true` and `transparent_tcp = true` in the
network policy table you already use (`[permissions.network]`, `[network_proxy]`, or
`[experimental_network]`). Use one table. Managed SOCKS5 must be enabled.

Capture defaults to off. When requested through configuration, the controller requires a Linux
executor advertising `networkProxyTransparentTcp`. If the sandbox cannot open or configure
`/dev/net/tun`, the launch fails before the command runs. To opt in at executor startup:

```sh
codex exec-server --linux-sandbox-transparent-tcp --tcp-upstream-proxy proxy:8088
```

The executor chooses the mandatory plaintext HTTP CONNECT next hop for opaque SOCKS traffic.
HTTP clients retain their existing proxy configuration. A failed CONNECT never retries directly.
The upstream resolves hostnames; named tunnels are refused if local binding is disabled or
an IP deny/review rule requires local resolution. Private IP literals additionally require
`--proxy-private-ips-via-upstream`; loopback, link-local and the upstream itself are rejected.
The upstream must enforce policy on the address it dials. See the [Linux host requirements](../linux-sandbox/README.md#transparent-tcp).

## Example session

Initialize:

```json
{"id":1,"method":"initialize","params":{"clientName":"example-client"}}
{"id":1,"result":{"sessionId":"00000000-0000-4000-8000-000000000001","environmentInfo":{"shell":{"name":"bash","path":"/bin/bash"},"cwd":"file:///tmp"}}}
{"method":"initialized","params":{}}
```

Start a process:

```json
{"id":2,"method":"process/start","params":{"processId":"proc-1","argv":["bash","-lc","printf 'ready\\n'; while IFS= read -r line; do printf 'echo:%s\\n' \"$line\"; done"],"cwd":"file:///tmp","env":{"PATH":"/usr/bin:/bin"},"tty":true,"pipeStdin":false,"arg0":null}}
{"id":2,"result":{"processId":"proc-1"}}
{"method":"process/output","params":{"processId":"proc-1","seq":1,"stream":"stdout","chunk":"cmVhZHkK"}}
```

Write to the process:

```json
{"id":3,"method":"process/write","params":{"processId":"proc-1","chunk":"aGVsbG8K"}}
{"id":3,"result":{"status":"accepted"}}
{"method":"process/output","params":{"processId":"proc-1","seq":2,"stream":"stdout","chunk":"ZWNobzpoZWxsbwo="}}
```

Terminate it:

```json
{"id":4,"method":"process/terminate","params":{"processId":"proc-1"}}
{"id":4,"result":{"running":true}}
{"method":"process/exited","params":{"processId":"proc-1","seq":3,"exitCode":0,"sandboxDenied":false}}
{"method":"process/closed","params":{"processId":"proc-1","seq":4}}
```
