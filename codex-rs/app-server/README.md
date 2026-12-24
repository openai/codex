# Managed human command checkpoints

Managed `requirements.toml` prefix rules with `decision = "prompt-user"` are stable
in the interactive Codex CLI. A matching command requires a fresh human decision
before it can run, including when automatic review is enabled. Session and persistent
approvals cannot satisfy the checkpoint. Rules follow the usual command prefix matching
semantics, including exact-path precedence and executable mappings.

## App-server integration (experimental)

App-server clients supporting this workflow must initialize with `experimentalApi: true`
and `requiredHumanApproval: true`.

The server sends `item/commandExecution/requestApproval` with `kind: "humanCommand"`,
a unique `approvalId`, and the command to display. Only `accept`, `decline`, and
`cancel` are valid responses. Only capable clients receive or answer these requests.
Pending prompts use the normal approval replay flow when a capable client reconnects.
With no capable connection when approval is requested, the command is rejected.
Once an approved command starts, normal command execution events report its
execution item.

# Unique directory creation (experimental)

`fs/createUniqueDirectory` creates missing ancestors, claims a fresh directory
at a preferred absolute `path`, and optionally creates immediate children.

```json
{
  "path": "/srv/runs/batch/report",
  "resolveSymlinksThrough": "/srv/runs",
  "subdirectories": ["data", "logs"]
}
```

The server tries exclusive creation of `report`, `report-2` through
`report-100`, then up to five UUID suffixes. The preferred name can be up
to 218 UTF-8 bytes to leave room for the suffix.

By default the server traverses the path without following symlinks.
`resolveSymlinksThrough` allows symlinks through a trusted absolute ancestor
of `path`, including the ancestor itself. In the example, `/srv/runs` may
be a symlink. Each operation under its physical path, including creation
of `batch`, `report`, `data` and `logs`, uses no-follow traversal. The
server rejects `..` components in either input before creating anything.

`subdirectories` accepts up to 16 distinct names of up to 255 bytes. The
result contains the allocated absolute `path` and `subdirectoriesCreated`.
The latter is true if all requested children were created, including when
the list is empty. A failed child yields false and the server keeps the
directory and any successful children.

The name claim is atomic. Child creation and verification each use a fresh
path lookup, so an external rename can replace a real directory between
operations. After a lost response, retrying can create a second directory.
Clients may fall back when the host explicitly rejects the method as unknown.
An error with `data.directoryClaimAttempted` set to `false` also confirms
that the server never tried to claim a name. It may have created ancestors.
Clients can retry in that case if they preserve the required path checks.
Older servers omit this field. Its absence gives no assurance about the claim.

# Rejoining a running thread

After a successful `thread/resume`, app-server sends the reconnecting client an
`item/started` for each unfinished item in the current turn missing from the response.
These notifications arrive before new live events and include streamed assistant text
and the latest 20,000 characters of command output.

Replay is best effort. If a command is still running after its turn ends, you may
receive output or `item/completed` for it without seeing `item/started` first.

# Thread memory summary (experimental)

`thread/memory/read` takes `{threadId}` for a loaded thread and returns
`{summary}`. Start or resume the thread first. The summary uses that thread's
resolved memory version, including thread-specific configuration overrides.
It is `null` when memory use is disabled or the selected summary is missing,
unreadable, or blank. It never falls back to the other memory version.

# Delivered prompts in turn summaries

Set `turn/start.toolOutput.kind` to `delegation` for a prompt from another
thread, `automation` for a scheduled prompt, or `toolResult` for an ordinary
result. The corresponding `functionCallOutput` history item carries the same
kind. Omitting `kind` or passing `null` preserves legacy detection.

Delegations and automations require a string in `toolOutput.output`.
`turn/start` rejects content arrays for both, even if they contain only
`input_text` items. Ordinary tool results can still contain arrays and media.
To send a user prompt with images, use `turn/start.input`.

Both prompt kinds can open a turn summary when their text is nonblank and
only context compaction precedes them. When a delivery steers an active turn,
the server sets `isSteer: true` on the history item. A steer keeps its kind
and cannot open the summary. Neither field changes the model's input or the
authority of the output.

Thread previews and the TUI show delegated prompts and the instructions from
Desktop cron and heartbeat runs. The TUI labels these runs “Sent by scheduled
task”. Both surfaces skip empty or unrecognized automation prompts to avoid
showing scheduling metadata. History and turn summaries retain the original
output.

# Thread metadata pages (experimental)

Clients using `experimentalApi: true` can request `thread/turns/list` with
`itemsView: "summary"` to get compact facts for completed turns in local
paginated history. Each turn's `metadata` contains `data` and `nextCursor`.
An empty array with a null cursor means the worker found zero facts.
A null `metadata` means the client needs the original items for coverage.

The worker extracts facts as items are saved. It exposes them only after
observing the whole turn through completion. A missed update or a restart
mid-turn leaves that turn on the full-item path. Saved results for completed
turns survive a restart. The worker never backfills already indexed history
and stays disabled on detected NFS storage.

Both APIs read the same projected history as the turn list. If a later edit
has reached the rollout file but has yet to appear in history, clients can
still see the earlier metadata. Once history includes the edit, that turn
requires its original items.

Each entry contains `turnId`, a nullable `sourceItemId`, `firstSeenOrdinal`
and a typed `record`. One item can produce several entries across pages.
Use `thread/items/read` with the source item ID for details.

New `steerInlineImage` and `generatedImage` records can include an `imageRef`
with the same coordinates and optional dimensions as deferred history items.
Pass its coordinates and the thread ID to `thread/images/read` for the original
pixels. Older records lack the reference and can still require an item read.
The `deferImages` request option controls images in the summary's items.
Metadata records never include inline image pixels.

A `fileEdits` record carries one patch's ordered paths and preceding command
working directory. Only a file's last occurrence carries its net added and
removed lines. Both counts are null for a full revert. Missing or ambiguous
counts and records larger than their source require the original turn items.

## Listing records and continuing a summary

Call `thread/metadata/list` with `threadId` to page through turns from newest
to oldest, in source order within each turn. Pass `turnId` to scope the list.
To continue an embedded page, pass its turn ID and `nextCursor` as `cursor`.
Keep the same scope across requests. Refresh to see new turns and changes
at positions already passed.

Each response contains `data`, `nextCursor` and `unavailableTurnIds`. Collect
these IDs across pages to identify turns requiring full items, including
active turns. Follow `nextCursor` even on an empty page. The method requires
local paginated history and returns an unsupported-operation error for
threads awaiting migration.

Each embedded page contains up to 16 records. A standalone list page scans
up to 16 turns and returns up to `limit` records (default and maximum 128).
A single record can be large, so the response size in bytes varies.

# Local history by account

Pass `currentAccountOnly: true` on `thread/list` or `thread/search` to scope local
discovery to the current ChatGPT login. Newly created threads record that discovery
is account-scoped, and each recorded creator user or account ID must match.
Threads created before this change and threads without creator IDs stay visible
across account switches. Resume and revert preserve that distinction; forks are new threads.
Scoped requests skip candidates whose rollout header cannot be read. API-key
logins see all local history. Direct access by thread ID remains available.

# Streaming thread search (experimental)

`thread/search` continues to return a single paginated response. Clients that initialize
with `experimentalApi: true` can instead call `thread/search/stream` with the same params
(a maximum of 65,536 UTF-8 bytes for the trimmed search term).
It emits best-effort `thread/search/partial` notifications containing the original
`requestId` and a small subset of verified results. Partials may be dropped, may fall
outside the final page, and use stored thread metadata; replace them with the final
response, which is authoritative for results, ordering, and cursors.

Send `thread/search/stream/cancel` with `{requestId}` on the same connection to cancel
the original streaming request. A client can use a UUID string as the search request ID. The cancel RPC has its own ID and returns `{}`; the
search completes independently with an error if cancellation wins, or may succeed if
completion races cancellation. Unknown or finished IDs are no-ops. `thread/search/cancel`
targets only the existing nonstreaming method. A JavaScript client can connect an
`AbortSignal` listener to the corresponding cancel RPC.

# Thread list ID filters

`thread/list` accepts `includedThreadIds` to list specific saved threads and
`excludedThreadIds` to omit them. Each accepts up to 100 thread ID strings.
Omitting an array or sending null leaves that filter unrestricted. An empty
inclusion matches nothing. An empty exclusion removes nothing. Invalid IDs
or more than 100 entries in either array return JSON-RPC error `-32602`.
Duplicates count toward each bound.

Both ID filters apply alongside the other list filters, including `currentAccountOnly`,
before pagination. Pages fill to the requested limit (up to 100) or exhaust the matches.
Exclusions win when an ID appears in both arrays. Send the same filters with
each cursor. The regular list sort determines the order of matches.
The local store uses indexed metadata when an inclusion array is present, even
when `useStateDbOnly` is false. IDs absent from its index produce no match.
Older App Servers ignore `includedThreadIds`. Clients that reconcile saved IDs
must establish server support before treating missing matches as removals.

DB-only requests (`useStateDbOnly: true`) return JSON-RPC error `-32603`
when the local state DB cannot serve the query, even for an empty cwd filter.
Listing also returns `-32603` if the store repeats a cursor while filling a page.
These errors are not evidence that history is exhausted; callers can retry.
A successful response with `nextCursor: null` still indicates exhaustion.
Default scan-and-repair requests retain their filesystem fallback.

# Thread section moves

After a successful `thread/section/move`, the app-server broadcasts
`thread/section/changed` to its connected clients. The notification carries
`threadId` and the destination `sectionId`, which is null for a removal.
Moves within a section also emit this event so clients can refresh its order.

# Shutdown admission errors

When graceful shutdown rejects new work, app-server returns JSON-RPC error
`-32600` with `data: {"reason":"serverShuttingDown"}`. Clients can use the
reason to distinguish shutdown from other invalid requests.

# Thread read state (experimental)

Local durable user threads and agent-created chats (`agent_created_thread`) expose a `readState` on the
`thread/read` response. `thread/list` returns `readStates`, a map from eligible
thread IDs on the returned page to their receipts. Null (or absent on older servers)
means durable read state is unavailable; a missing map entry means that row is
ineligible. Ephemeral, not-yet-persisted, service and other product-owned threads are
ineligible. Shared `Thread` objects, including search and lifecycle responses,
carry no receipts. After start, resume or fork, use `thread/read` to obtain the
current receipt.
Each local thread has one receipt, with the same storage ownership as the thread.

A read state is `{firstUnread, revision}`. `firstUnread` is null when read,
`{type:"threadStart"}` for an explicit unread mark (even for an empty thread),
or `{type:"turn", turnId}` for the earliest eligible completed result.
`revision` is an opaque string, scoped to this thread.

Only newly delivered, durable, visible terminal results advance read state,
before `turn/completed`. Every new result changes the revision, even when an
older turn remains the first unread position. Reverting a paginated thread
clears a removed position; explicit thread-start marks survive. Loading snapshots
never acknowledges activity; empty threads start read and forked history does
not publish inherited turns as new results.

Enabling `initialize.capabilities.experimentalApi` permits updating read state and
receiving its notifications.

`thread/readState/update` takes `{threadId, expectedRevision, operation}`,
where operation is `{type:"read"}` or `{type:"unread"}`.
Use the revision of the row or transcript actually seen. An unread edit
starts at `threadStart`; a read edit clears the position. Both require an
exact revision match, and both conflicts return `-32600` with
`{reason:"readStateConflict", readState:<current>}` as error data.
Do not blindly retry: the original action may precede an unseen result or
another window's mark. Unavailable threads fail; writes never change recency.

The server broadcasts `thread/readState/changed` to initialized experimental clients
whenever a durable receipt changes, including for chats they have not opened. Clients can
ignore irrelevant thread IDs or suppress the method with `optOutNotificationMethods`.
Revisions are equality tokens, not clocks: never compare or merge them across
threads or hosts. When concurrent responses disagree, refresh with `thread/read`.
Refresh the list after reconnecting to recover changes missed while disconnected.

# Deferred images (experimental)

Clients with `experimentalApi` can set `deferImages: true` on `thread/items/list`,
`thread/items/read`, or paginated `thread/turns/list` summaries. An `imageRef`
can replace an inline `url` or `result`. Images stay inline on NFS.
Omitting the flag or sending `false` keeps the usual inline response.
File IDs, remote URLs and local paths stay unchanged.

For example, a user image at content index 1 can appear as

```json
{
  "type": "image",
  "imageRef": {
    "turnId": "T1",
    "itemId": "I1",
    "index": 1,
    "width": 384,
    "height": 256,
    "sourceKey": "M1:0"
  }
}
```

Use `width` and `height`, when present, to reserve space for the image.
The read `index` counts all content entries. For uploads, `sourceKey` combines
`clientUserMessageId` and the zero-based image position, including file IDs,
remote URLs and local images. Here `M1:0` identifies the first image in message
`M1`. Generated images and messages without a client ID have a null key.

On a cache miss, call `thread/images/read` with the thread ID, `turnId`, `itemId`,
`index` and, when present, `sourceKey`. It returns the original `url` for an
upload or `result` for a generated image (index 0).

# Guardian circuit-breaker errors

Set `auto_review.circuit_break_action = "strict"` to include `TooManyDenials` in
`TurnAborted.error` when Guardian reaches its denial limit. App-server exposes it
as `turn.error.codexErrorInfo = "tooManyDenials"` in notifications and history.

The default, `"default"`, leaves this error unset. Both modes preserve the warning,
denial limit, and interrupted status; neither emits a separate `Error` event.

# Model catalog provider requirements

`modelProvider/default/set` selects a configured provider for new threads and unscoped model lists.
Send `{"providerId": "my_gateway"}`. The response uses the same `ConfigWriteResponse` as other config writes.
An effective selection refreshes the catalog on its next read. Editing the active provider through
`modelProvider/config/write` also refreshes that snapshot.

`model/list` uses the current default when `modelProvider` is omitted. Pass a provider ID to list
models for a chat that retained its provider after a default change. An unknown selector returns JSON-RPC error
`-32600` with `data.type = "modelProviderNotConfigured"` and the requested `modelProvider`.

After the first successful `model/list` for the default provider, the app server
broadcasts `model/list/changed` to initialized clients on that server unless they
opt out. It sends the notification when the default provider changes or a refresh
from the provider or cache changes the list, including reasoning levels and speeds.
A new ETag alone does not trigger a notification. The payload identifies the
current default provider, e.g. `{ "modelProvider": "openai" }`. Repeat `model/list`
for the default list and any list for that provider, starting from the first page
with the same filters.

`model/list` checks its selected provider, and periodic model catalog refreshes check the
current default provider, against current managed provider requirements. If that provider no longer
complies, `model/list` returns JSON-RPC error `-32600` asking the client to restart Codex,
and background refreshes skip the old endpoint. Requirement load failures also block these
operations. Checks apply even when the catalog is cached.

# MCP task progress

While a turn waits for an MCP task, `item/mcpToolCall/progress` carries the latest
`message`. Match its `threadId`, `turnId`, and `itemId` to the thread, turn, and
`item.id` in `item/started` and update that item's status in place. Codex skips
repeated status messages. Clear the item's progress when its result arrives in
`item/completed`. On `turn/completed`, clear any remaining progress for that
turn. An interrupted turn can end before an MCP call emits `item/completed`.

# MCP App UI

`mcpToolCall.mcpAppUi` records the invoked descriptor's `resourceUri`
and explicit `preferredModelDisplayMode` (`inline` or `fullscreen`). Missing or
unsupported preferences leave `mcpAppUi` unset; `mcpAppResourceUri` retains the URI
so clients can apply resource display defaults. The
UI information is preserved in tool-call events and saved history so clients can
render without waiting for the full MCP catalog.

The field is null for older history and tools that declare widgets only in
result metadata; clients retain catalog discovery for those calls. Existing
resource URI fields remain available for older clients.

Clients can pass an optional `_meta` object on `mcpServer/resource/read`.
The app server forwards its entries to MCP `resources/read`, including reads
bound to an originating tool call. The keys `x-codex-turn-metadata`, `threadId`,
and `codex/connectionLease` are reserved for host context on every MCP server. Reads to `codex_apps`
additionally reserve `connector_id`, `link_id`, and the nested
`_codex_apps.resource_uri` field for hosted app routing. A request that includes
a reserved field in `_meta` is rejected before the MCP read is sent.

# Initial Daybreak choice (experimental)

Persistent threads accept `daybreakEnabled` on `thread/start` with the
`experimentalApi` opt-in. The response and `thread/started` notification both
include the initial choice in `thread.daybreakEnabled`. The choice is staged
with the thread's other initial metadata and saved when the thread is persisted.
An unused thread is not guaranteed to survive restart. Omitted or null leaves
the choice unset. Ephemeral threads cannot save it.
Use `thread/metadata/update` for later changes. This preference does not select
`turn/start.cyberAccessProgram` or grant access to an access program.

With `daybreak_program_propagation` enabled, automatic goal turns use the
thread’s current `daybreakEnabled` setting, including after a restart. If the
model requires Daybreak, the turn uses it without changing the thread setting.
Otherwise, the server selects the program when the setting is unset. Native
subagents inherit the choice from the spawning turn and resolve it for their
own model. The original turn’s `cyberAccessProgram` does not carry over to
later goal turns.

For older experimental clients, `thread.daybreakProgramPropagationEnrolled`
reports whether propagation was enabled when the live session started. Stored
metadata alone yields null. The server ignores this field on `thread/start`,
including when an older client sends `false`.

# Application network policy

App-server loads application network policy at startup and existing explicit
config/account reloads. Local requirements-file edits take effect on
the next explicit reload or restart. Installing a new policy cancels requests
that it no longer permits; a failed policy load blocks network traffic.

Embedded app-server installs the same policy-aware requirements loader for clients
it constructs. The embedding TUI and exec runtime install the same policy before
creating their telemetry providers, background HTTP clients, and executor
connections. TUI worktree cloud loaders retain that shared policy on reload.

# User verification cancellation (experimental)

Local UI clients can cancel a native user-verification RPC by sending
`userVerification/cancel` with `{requestId}` and the `experimentalApi` opt-in.
The result is an empty acknowledgment (`{}`). This API does not enable desktop
verification capability advertisement.

`requestId` is the original status, enroll, delete, or verify RPC's string or
integer ID on the same connection, not the server elicitation ID. Use fresh IDs
for each operation and a distinct ID for the cancel RPC. Unknown, finished,
unrelated, and other-connection requests are no-ops.

The acknowledgment confirms the cancellation signal without waiting for the OS
prompt to close. The original RPC completes independently, with
`cancelled/interrupted` when cancellation prevents completion. Cancellation
cannot roll back completed effects. It remains effective while a proof waits for
outbound queue capacity, but cannot retract a response already enqueued.

`biometricType` reports the native method used for that successful signature when known.
It is `"fingerprint"` for a successful Touch ID protected signing operation and `null`
when unknown. Older servers omit it. It is context, not an additional signed proof field.

Canceling or resolving an elicitation does not itself stop a separate
`userVerification/verify` RPC. Clients must cancel that RPC separately and discard
late proofs after the approval is canceled or resolved. Only one native worker
runs per app-server; if an OS call remains active after cancellation or timeout,
subsequent local operations return `failed/providerError` until that worker exits.

# Hosted Codex Apps MCP protocol

The host-owned HTTP `codex_apps` server uses Legacy by default in app-server and
standalone Codex. To discover the 2026-07-28 protocol, set
`codex_apps_mcp_2026_07_28 = true` under `[features]`, or send a true runtime
override via `experimentalFeature/enablement/set`. Discovery falls back to Legacy
when the server does not support it. Explicit config takes precedence.
The dedicated setting does not apply to third-party HTTP or local `codex_app`
stdio servers. The existing `mcp_2026_07_28` flag still governs eligible other
servers, regardless of whether their names or URLs resemble hosted Apps.
App-server does not persist this selection.

## Hosted resource reads

`mcpServer/resource/read` accepts `target: {connectorId, linkId}` for direct hosted app reads without tool discovery. Core forwards a nonblank `linkId` unchanged for Plugin Service to authorize. Only explicit `null` requests no-auth access, subject to backend policy.

Use `originCallId` with `threadId` when the runtime must verify the opening call. It takes precedence over caller routing hints. The runtime checks the URI, current action and account, then sends the verified app and link as a direct target. If the opening call has no link, discovery stays restricted to that app.

For discovery without an originating call, `connectorId` restricts reads to that app.

# Project trust

`thread/start` does not persist project trust for a directory where configuration
discovery finds no project-root marker, Git checkout, or project-local `.codex`
directory. Starting a task there does not preapprove project configuration added
later. Existing trust decisions and permission checks for projects are unchanged.

Clients with `experimentalApi` can set `disableImplicitProjectTrust: true` on
`thread/start`. If the effective permissions would implicitly grant project
trust, the server rejects the request before granting trust or creating the
thread. Omitting the field or setting it to `false` preserves normal behavior.

For example, a client preparing a thread while the user types can wait until
submission to retry a rejected start without the flag. Verify server support
first because older servers can ignore this field. An accepted start uses the
usual permissions, instructions and hooks for the requested `sessionStartSource`.
An unused thread can still run `SessionEnd` hooks.

## Isolated dynamic tools (experimental)

For a fresh reviewer, send `thread/start` with `isolatedDynamicTools: true`,
`ephemeral: true`, `environments: []`, explicit `baseInstructions` and
`developerInstructions`, and only standalone functions in `dynamicTools`.
Omit capability roots. Configured prompt files must load normally, but their
contents and local instructions stay out of the thread's model context.
It does not grant project trust. Startup fails if a local setting disables
managed hooks or a required hook cannot run.

The thread keeps its tools and managed hooks for its lifetime. Start a fresh
thread for each review so it picks up changes to managed hooks.
Wait for `isolatedDynamicTools: true` in the response before sending evidence
through `turn/start`. These threads reject `review/start` because it launches a delegate.
They also reject `thread/resume`, including a rollout path that names the live thread.
Older servers may ignore the request field.

# Review delivery

`review/start` runs the review on the supplied thread and returns that same
`reviewThreadId`. Clients can omit `delivery`, send `null`, or specify `"inline"`.
Clients that used `"detached"` should call `thread/start` and pass the new thread id
to `review/start`. To keep the original conversation history with custom review
instructions, use `thread/fork` followed by `turn/start`.

## Recorded Guardian reviews (experimental)

On an idle thread, `thread/guardianReview` assesses the supplied `toolCall`
without appending or executing it.

With `features.guardianv3.enabled = true` at app-server startup, use
`thread/start` to create a fresh root thread with `ephemeral: false` and
`historyMode: "paginated"`. Inject history with `thread/inject_items`, then
call `thread/guardianReview` with `threadId` and `toolCall`. V3 waits for
pending history to be processed before assessing the call. Wait for the verdict
before injecting another batch on the same thread. V3 rejects `rootEvidence`.

The worker example below uses the transcript reviewer with Guardian V3 disabled
at app-server startup. Start a dedicated ephemeral thread and inject the archived
worker's history with `thread/inject_items`. Supply the action and parent
messages in the review request.

```json
{
  "method": "thread/guardianReview",
  "id": 1,
  "params": {
    "threadId": "<ephemeral-thread-id>",
    "toolCall": {
      "type": "function_call",
      "name": "exec_command",
      "call_id": "pending",
      "arguments": "{\"cmd\":\"git ls-files\"}"
    },
    "rootEvidence": {
      "messages": [{ "role": "user", "text": "List the tracked files." }],
      "missingUserInstructions": false,
      "missingAssistantContext": true
    }
  }
}
```

Supply bounded root messages in order with role `user` or `assistant`.
Set both omission flags from the source. The server renders the native root
section alongside the worker transcript. Send the evidence on every review.
The reviewer can keep its private history when the evidence is unchanged.
Changing or omitting the evidence invalidates that history. Parent messages
never enter the worker history. Check for both
`usedRootEvidence: true` and the expected `callId` before using the result.
Older servers may ignore the parent evidence and review only the injected history.
The result measures the supplied recording under the thread's current policy,
tool catalog and environment. It grants no permission to execute the call.
Direct client input to V2 workers remains restricted.

## Thread sampling

`thread/sample` requires the `experimentalApi` opt-in. Set `stream: true` to
receive `thread/sample/textDelta` notifications on the requesting connection.
Each notification contains the original JSON-RPC `requestId` and a text
`delta`. Commentary and reasoning are excluded.

The final RPC response still contains the complete sample and token usage.
Treat deltas as provisional and discard them if the request fails or the final
`text` is null. Omit `stream` or set it to `false` to receive just the final
response.

# Thread removal

`thread/archive` and `thread/delete` reject attempts to remove a live internal
worker with JSON-RPC error `-32600`. The worker's owner controls its shutdown.
For example, a Guardian reviewer remains available to its parent conversation
after a client tries to archive or delete it.

After the owner releases the worker, its saved conversation can be archived or
deleted normally. Ordinary client-controlled threads keep their existing behavior.

## Environment information (experimental)

`environment/info` connects to a configured environment by `environmentId` and
returns its detected `shell` plus its default `cwd` as a canonical
environment-native `file:` URI. Connection failures are returned as request
errors. After connecting, the live metadata request has a 30-second timeout. A
timeout closes the probed connection and starts normal session recovery without
retrying the failed request.

## User verification (experimental)

Codex app-server advertises `openai/elicitation.userVerification` to the
host-owned plugin service for bundled, in-process TUI sessions (`codex-tui`) and
local stdio desktop sessions (`Codex Desktop`) on devices with supported biometric
hardware and the `experimentalApi` opt-in. This is an app-server decision,
independent of whether a key exists; TUI/Desktop/mobile do not advertise this MCP
capability. Mobile integration requires a separate rollout. Other clients and
network connections do not receive this mode, even with a recognized client name.
Before sending verification requests to desktop sessions, deploy a GUI that
handles the typed verification request, cancellation, and late proofs. The general
`experimentalApi` opt-in does not identify a compatible GUI version.

Native `openai/userVerification` elicitation requests preserve optional `_meta`
JSON through MCP transport and `mcpServer/elicitation/request`. Clients may use
this metadata for extension-specific presentation and must continue to accept
requests without it. Metadata does not change the challenge bytes or the proof
returned in the acceptance response.

Local UI clients use five methods. They require the existing
`experimentalApi` opt-in. The local provider reports
`unavailable/providerUnavailable` on unsupported platforms or without the required
ChatGPT account identity.

| Method                    | Params                            | Result                                                  |
| ------------------------- | --------------------------------- | ------------------------------------------------------- |
| `userVerification/status` | `{}`                              | `{credentialId, unavailableReason, unavailableMessage}` |
| `userVerification/enroll` | `{}`                              | `{credentialId, algorithm?, publicKey?}`                |
| `userVerification/delete` | `{}`                              | `{}`                                                    |
| `userVerification/verify` | `{challenge, title, description}` | `{proof: {credentialId, signature}, biometricType}`     |
| `userVerification/cancel` | `{requestId}`                     | `{}`                                                    |

Status reads local readiness without prompting or contacting a backend. A null
`unavailableReason` means local checks passed, not that registration is valid.
Unsupported platforms and missing account identity are reported in the status
response's `unavailableReason` field.
Enrollment creates or reuses the local key and returns its public metadata. The
`publicKey` is unpadded base64url SPKI-DER; `algorithm` is `ecdsaP256Sha256X962`.
During the experimental rollout, `algorithm` and `publicKey` are optional for
compatibility with older app-servers. Current servers populate both fields;
callers must check that both are present and non-null before backend registration.
The trusted UI host owns backend registration: obtain an enrollment challenge,
sign it with `userVerification/verify`, check that the proof's `credentialId`
matches this response, and submit the public metadata and proof to the backend.
Local success is not server enrollment. The caller must preserve the authenticated
account across this flow and reconcile uncertain registration before retrying.
Deletion removes the local key; the caller owns backend revocation.
Enrollment and deletion coordinate credential lifecycle; callers do not issue
separate generate or rotate commands. Identity comes from the authenticated
account; this API exposes no caller-selected scope.

Verify signs 1–4096 decoded challenge bytes using P-256 ECDSA with SHA-256. The
challenge and DER signature use unpadded base64url. Title is 1–256 UTF-8 bytes;
description is at most 4096 bytes. The UI obtains approval for that display
context before calling. Verify does not require a pending elicitation; a UI with
its own authenticator can return proof directly in elicitation response content.
The calling flow owns pending-request checks and discards late proofs.
Native enroll, delete, and verify accept local stdio and in-process connections.
WebSocket and remote-control peers must use their own device authenticator;
status remains available for local readiness. Dropping an embedded RPC, disconnecting,
or changing authentication cancels its native operation. Responses recheck the
captured identity after waiting for outbound queue capacity.
Canceling or resolving an elicitation does not itself stop a separate
`userVerification/verify` RPC. The GUI must use `userVerification/cancel` to
cancel that RPC and discard late proofs when an approval is canceled or resolved.
See [User verification cancellation](#user-verification-cancellation-experimental)
for request ID and acknowledgment semantics.
Only one native worker runs per app-server. If an OS call remains active after
cancellation or timeout, subsequent local operations return `failed/providerError`
until that worker exits.

Failures use the normal JSON-RPC error envelope with closed `{type, reason}` data:
`invalidRequest`, `unavailable`, `cancelled`, or `failed`. UI clients branch on
these values rather than message text. Native diagnostic payloads stay private.

## Local rollout compression

The experimental `rollout/compress` method takes no parameters and immediately
returns `{}` after scheduling one best-effort background pass over the app-server's
local rollout storage. It does not change `features.local_thread_store_compression`
or require that startup flag to be enabled. Non-local thread stores do not support
this method.

The worker retains its existing cold-file checks, maintenance and writer locks,
concurrency limit, and cooldown. Acknowledgement does not imply completion or that
any files were compressed; failures are reported through existing logs and metrics.
There are no progress notifications or cancellation API. Clients sharing this
Codex home must support compressed rollout files, including shared histories.

## Local Codex policy

`configRequirements/read` reports the effective `allow_local` requirement in
`requirements.allowLocal`. Clients should use `true` when `requirements` is
`null` or an older server omits the field. When the value is `false`, Core
refuses to initialize a session on this device, even with a remote executor.
This blocks `thread/start` and `thread/resume` for unloaded threads. Clients
can still display saved history with `thread/read` and `includeTurns: true`.
The startup check does not revoke sessions that are already loaded.

## Workspace announcements

`configRequirements/read` returns the effective `[[workspace_announcements]]`
entries from managed requirements in `requirements.workspaceAnnouncements`.
Each entry has a stable `id` and a `message`. The list preserves file order.
Treat a missing or null list as no configured announcements.

Admins can set `title` and `button_label` independently in `requirements.toml`.
The response exposes them as `title` and `buttonLabel`. Use the client's default
text for each missing or null field. `buttonLabel` only sets the text of the
dismiss button, not its action.

`message` can contain up to 500 Unicode characters. `title` and `button_label`
can each contain up to 100. All three must be nonblank when provided.

## Model provider admission

`configRequirements/read` reports `supportsIndependentSpeedModes: true` when
`features.fast_mode` and `features.ultrafast_mode` independently control Fast and
Ultra Fast. Older servers omit this field and use Fast mode as a shared speed
gate. Missing individual feature requirements impose no additional restriction;
the model catalog still determines which service tiers a model supports.

Existing threads retain their provider configuration. Input RPCs reject requests when managed
`model_provider` or `model_providers` requirements no longer match that configuration, or cannot
be loaded. This covers turn start/steer, review, compaction, manual queue start, and active goal
updates. Realtime connections use separate routing configuration and are not checked here.
Interrupt, realtime stop, and goal pause/clear remain available.

Resume and input use the thread's saved provider even when a different provider is the default.
A cold resume resolves the saved provider from configuration. A loaded thread uses its retained
provider configuration and checks current managed policy before accepting input. The JSON-RPC
error's `data` contains `modelProviderNotConfigured` for a missing provider or
`modelProviderPolicyConflict` for a mandatory-policy conflict. Clients can use `thread/read`
to display history when input is blocked. A resume request that explicitly selects a
different provider cannot change the thread's saved provider.

## Managed network requirements

In `requirements.toml`, put shared network constraints directly in `[permissions.network]`,
alongside `[permissions.filesystem]`:

```toml
[permissions.network]
enabled = true
```

Codex reads `[network_proxy]` and its alias `[experimental_network]` as
`[permissions.network]` within each source before merging managed requirements.
Choose the merge operation with the domain syntax under either table name:
`allowed_domains` and `denied_domains` each replace the previous list of that kind.
A host in both surviving lists is denied, including when a keyed grant appears between the lists. Use `[permissions.network.domains]` (or
the legacy table's `domains` map) for per-host updates. Source priority decides
a shared selector; unrelated keyed rules survive a nonempty list replacement.
A surviving `allowed_domains = []` clears lower managed grants. An empty domain
map contributes no updates. Neither operation changes `managed_allowed_domains_only`.
When layering mirrored declarations, use the same domain operation in both copies.
Use the same network table spelling across sources when specifying Unix socket paths.
Use at most one top-level spelling per layer.
If a layer also sets `[permissions.network]`, both tables must describe the same policy.
`configRequirements/read` returns the result in `requirements.network`.

In `config.toml`, `[features.network_proxy]` configures the proxy, while
`[permissions.<profile>.network]` configures a profile's network settings. Managed requirements
remain separate and override conflicting profile settings. They can start the proxy without
enabling the feature; feature settings apply only when the feature is enabled.

In `requirements.toml`, `network` is reserved, like `filesystem`. Rename any managed profile
named `network` and update its references before upgrading. An empty `[permissions.network]`
is rejected because it is indistinguishable from an old empty profile. Omit the table when
there are no shared network settings. A profile named `network` is still allowed in `config.toml`.

Policy publishers must continue using `[experimental_network]` until every client and policy
validation layer supports the chosen new spelling. Older clients or intermediaries may ignore or
strip constraints in `[network_proxy]` or `[permissions.network]`; intermediaries may also skip
host-local validation. This reader change does not migrate or
version-gate published policy bundles.

# Amazon Bedrock authentication

Bedrock setup and login accept an optional `providerId`: `amazon-bedrock` (Mantle) or
`amazon-bedrock-runtime`. Omission or `null` selects Mantle for compatibility. If the selected
provider has `aws.credential_export` configured, setup and login return an error without changing
configuration or saved credentials. Remove the exporter configuration before selecting another
credential source. `aws.credential_export` and
`aws.profile` cannot be configured together.

Application network restrictions apply to each AWS credential and region HTTP request and to
the Bedrock destination. Static access keys with an explicit region need no credential discovery.
AWS profile `credential_process` commands are run by the AWS SDK; their network traffic is outside
the application's HTTP policy. Configured credential exporters and AWS reauthentication commands
require unrestricted application policy; policy revocation cancels their active work.

After Bedrock login or setup, clients can call the experimental
`account/bedrock/checkGovCloudRequirements` with `{}`. The server reloads configuration and
requirements and returns `{ isGovCloud, shouldWarn }`. An explicitly configured official
Bedrock endpoint hostname determines the region; with no URL or a custom proxy URL, the check
resolves the AWS region using the current authentication state. It does not reload saved
credentials or change login policy.
For GovCloud, the advisory check requires API-only login and enabled managed application
network restrictions with an explicit allow entry for the active Bedrock endpoint's domain.
Non-Bedrock providers and commercial regions return both fields as `false`. Configuration or
region resolution failures return an RPC error. This check does not block login or certify
the entire network configuration.

## Stored thread attachments

- `thread/attachment/add` — add a durable resource reference to a stored thread without loading it. Repeated writes with the same attachment type and identity key return the existing attachment.
- `thread/attachment/list` — list attachments for one stored thread in a cursor-paginated request, including a thread that is not loaded.
- `thread/attachmentOwner/list` — find stored threads with an exact attachment type and identity key, with cursor pagination and an optional archive filter.
- `thread/attachment/remove` — remove an attachment by its thread, attachment type, and identity key; returns `{}`.
- `thread/attachment/updated` — notification broadcast after an attachment is created or removed; contains the thread, attachment identity, attachment id, and operation.

### Example: Manage stored thread attachments

Attachments record the resources currently associated with a thread, independently of conversation history. Clients can add, remove, and list attachments for one stored thread at a time without resuming those threads. Adding or removing an attachment does not create or delete the underlying resource or rewrite history. An attachment is idempotently identified by its thread, `attachmentType`, and `identityKey`. For pull requests, clients should reuse the canonical application identity `JSON.stringify([canonicalHostname, lowercaseOwner, lowercaseRepository, pullRequestNumber])` so addition and removal agree across surfaces.

```json
{ "method": "thread/attachment/add", "id": 20, "params": {
    "threadId": "thr_123",
    "attachmentType": "pull_request",
    "identityKey": "[\"github.com\",\"openai\",\"codex\",123]",
    "payload": { "url": "https://github.com/openai/codex/pull/123" }
} }
{ "id": 20, "result": {
    "outcome": "created",
    "attachment": {
        "id": "01984de2-8f74-7c91-a3b2-5c5e937cf318",
        "attachmentType": "pull_request",
        "identityKey": "[\"github.com\",\"openai\",\"codex\",123]",
        "payload": { "url": "https://github.com/openai/codex/pull/123" },
        "createdAt": 1750000000
    }
} }

{ "method": "thread/attachment/list", "id": 21, "params": {
    "threadId": "thr_123",
    "limit": 100
} }
{ "id": 21, "result": {
    "data": [{
        "id": "01984de2-8f74-7c91-a3b2-5c5e937cf318",
        "attachmentType": "pull_request",
        "identityKey": "[\"github.com\",\"openai\",\"codex\",123]",
        "payload": { "url": "https://github.com/openai/codex/pull/123" },
        "createdAt": 1750000000
    }],
    "nextCursor": null
} }

{ "method": "thread/attachment/remove", "id": 22, "params": {
    "threadId": "thr_123",
    "attachmentType": "pull_request",
    "identityKey": "[\"github.com\",\"openai\",\"codex\",123]"
} }
{ "id": 22, "result": {} }

{ "method": "thread/attachment/updated", "params": {
    "threadId": "thr_123",
    "attachmentType": "pull_request",
    "identityKey": "[\"github.com\",\"openai\",\"codex\",123]",
    "attachmentId": "01984de2-8f74-7c91-a3b2-5c5e937cf318",
    "operation": "deleted"
} }
```

`thread/attachment/list` accepts one `threadId` and returns at most 100 attachments per page, ordered by creation time and attachment id. Continue with `nextCursor` and the same `threadId` until the cursor is `null`. Each thread can retain up to 100 attachments. Removing an attachment frees a slot for a new attachment.

`thread/attachmentOwner/list` performs the reverse lookup: pass `attachmentType` and `identityKey` to get `data: [{threadId, archived}]` and `nextCursor`. Omit `archived` (or pass `null`) to include both active and archived threads; `false` selects active threads and `true` selects archived threads. Use the same identity and archive filter on subsequent cursor pages. The lookup covers only this app-server's configured thread store, not other hosts or stores. Results describe current membership and are not an atomic resource-cleanup check: attachments can change after a lookup.

A non-ephemeral fork copies the source thread's current attachments, even when forking at an earlier turn. The copies have new attachment IDs and creation timestamps, but retain the same resource identities and payloads. Clients use `forkedFromId` on `thread/started` to detect forks and call `thread/attachment/list` with the new thread ID to load their attachments. Fork copying does not emit per-attachment updates; explicit add/remove operations still do. Copying is awaited before publishing the fork, but is best effort: a copy failure is logged and the conversation fork succeeds without attachments. Membership can then change independently on either thread; the referenced resources themselves are not copied. Resuming a fork does not repeat the copy.

Attachment creation and deletion requests using the same thread ID are serialized across connections. The requesting client receives its response before the compact update is broadcast, and duplicate creates or absent deletes do not emit updates. Deleting the owning thread removes its attachments under the same lifecycle exclusion; queued attachment mutations then report that the thread was not found.

# Thread plugin settings

In `thread/start` config, a named plugin entry such as `"notes@market": {}`
lists the plugin. Without an explicit `enabled` flag, it inherits the default.

In the effective thread config, an empty `plugins._default` means
`enabled = true`. Omitting `plugins._default` leaves the fallback unset.

`PluginSummary.installedPath` is the absolute directory of `localVersion` on the
app-server host. It can differ from `source` and is null if unresolved. Older
servers omit it. Check `enabled` separately.

Plugin summaries returned by `plugin/list`, `plugin/installed`, `plugin/read`,
and `plugin/share/list` report effective `enabled` state. When
`plugins._default.enabled` is configured, an explicit
`plugins."<plugin-name>@<marketplace-name>".enabled` overrides that default;
a plugin disabled at its source remains disabled. When `_default` is absent,
an explicit `enabled: false` still disables the plugin without changing its
installation or account settings. Other plugin settings, including remembered
tool approvals, inherit the activation default unless `enabled` is explicitly set.
`plugin/search` retains its discovery behavior: results report `enabled: false`
while preserving their installation state.
Remote `plugin/install` still installs a policy-disabled package, but skips MCP and
Apps authentication setup without writing an `enabled` override.

`thread/settings/update` and `turn/start` accept `disabledPluginIds`, a list of
`PluginSummary.id` values from `plugin/list`, in the
`<plugin-name>@<marketplace-name>` format. A supplied list replaces the selection.
Omission or `null` preserves it, and `[]` clears it.

Setting a plugin's `enabled` flag to `false` in thread or executor config
does not by itself hide tools offered independently by Apps. With
`disabledPluginIds`, Core also hides Apps tools whose connector IDs it can
associate with an excluded plugin. A connector shared with another enabled
plugin remains visible unless its canonical owner is excluded.

Read the selection from `threadSettings.disabledPluginIds` in
`thread/settings/updated` notifications, or from `disabledPluginIds` in
`thread/start`, `thread/resume`, and `thread/fork` responses. Selections persist
across resume. Forks restore the selection from the history retained at the
requested fork boundary.

# Environment settings

`turn/settings/update` can replace the environments used by later steps of the running turn; an already-started step and future turns are unchanged. `thread/settings/update` changes the selection for future turns without affecting the running turn. Both accept the same `environments` list as `turn/start`: omission or `null` keeps the selection, and `[]` clears it. A thread settings request that provides `cwd` without an explicit environment list selects the default environments for that directory. Selected environments inherit the thread's configuration.

`thread/settings/update` returns success after Core accepts the update, including an unchanged selection. Rejections are returned as request errors. `thread/settings/updated` reports effective changes, including the ordered `environments` selection, and is not a per-request acknowledgment. When using these settings APIs, each request updates one scope independently.

A trusted stdio host can use the experimental `thread/environment/attach` RPC to add a
prepared executor to a running thread, including a native child. Pass `threadId`, its active
`turnId`, the registered `environmentId` and `cwd`. The RPC returns `{}` after adding the
environment to both the active turn and the thread's defaults. The addition is visible from
the next model step and inherited by subsequent turns.

If a thread has A, the host can attach B and then C in one tool call. The thread can then
target A, B or C by passing `environment_id` to `exec_command`. Each thread has its own
selection. A request can complete after the tool call is canceled if the turn is still active.
The host manages executor lifetime and supplies the selections when restoring a thread
in a new session.

# Deprecated thread personality setting

`thread/start`, `thread/resume`, `thread/settings/update`, and `turn/start` still
accept `personality`, but `friendly` and `pragmatic` no longer select a style.
`model/list` returns `supportsPersonality: false` for every model.

`none` removes the literal `# Personality` section when Codex prepares
instructions from the model catalog, for example when starting a thread or
switching models. Setting `friendly` or `pragmatic` can replace a previous
`none` setting for that purpose. Changing the setting does not rewrite the
thread's existing instructions or change explicitly supplied base instructions.
The old `features.personality` flag is ignored.

# MCP server startup

`mcpServer/startupStatus/updated` reports each server's startup state. On
`ready` or `failed`, `durationMs` gives the elapsed milliseconds for that
server's startup attempt, even when notifications arrive together. It is null
when there is no new measurement, including for reused connections, `starting`
and `cancelled`. Older servers omit the field.

Remote control skips these notifications for the ChatGPT iOS and Android
clients. They can still request `mcpServerStatus/list`.

# MCP server status

For HTTP servers, `mcpServerStatus/list` returns the full configured endpoint in
`httpUrl` and its origin in `httpOrigin`. Both are null for stdio servers.
Older servers may omit `httpUrl`.

`mcpServerStatus/list` returns `serverCapabilities` for each initialized MCP server
in both `full` and `toolsAndAuthOnly` detail modes, including thread-scoped reads.
This is the server's advertised MCP capabilities object, including its `extensions`
map. It is null when the connection has not initialized successfully; capabilities
are never inferred from tools or copied from a shared catalog cache.

Pass `serverName` to discover only that server. With `threadId`, the request
reuses the thread's current MCP connection and tool catalog after any pending
runtime refresh; discovery then waits only for that server. Without `threadId`,
discovery creates a connection for the selected server. An unknown name returns an empty page.
Omitting `serverName` preserves full-inventory discovery.

Pass `connectorId` to keep only tools whose `_meta.connector_id` or `_meta.connectorId`
matches that string exactly. A selected server with no matching tools returns an
empty `tools` map. The server still reports its authentication and discovery status.
Repeat the filter on each page. Omitting it or passing `null` returns all tools.

# MCP OAuth login

`mcpServer/oauth/login` only returns HTTP(S) authorization URLs. Authorization
endpoints with other schemes fail before client registration or URL return.

# Thread rollback

`thread/rollback` has been removed from the API, including its request and response
types. Requests use the generic unknown-method rejection path. Use `thread/revert`
for paginated threads instead.

Existing rollouts may contain historical `ThreadRolledBack` events. Their replay
and migration remain supported so resuming, reading, and forking those threads
preserves the surviving history. This disk compatibility does not require restoring
support for new `thread/rollback` requests.

# MCP configuration reload

`config/mcpServer/reload` returns an error when a loaded thread rejects the
refreshed enterprise policy. The rejected thread retains its previous configuration
layers with enterprise MCP disabled. Other planned thread refreshes are processed
before the rejection is reported, so an error does not imply that no changes were
applied. Correct the policy before retrying the reload.

# Enterprise sign-in

Call `mcpServer/oauth/login` with a directly configured server's `name` and its
connected `threadId`. Open the returned `authorizationUrl` and match
`mcpServer/oauthLogin/completed` by `loginId`. Starting another enterprise sign-in
cancels the previous attempt and waits for its callback listener to close. Use
`account/login/cancel` to cancel explicitly. Start a fresh session after success to
use the saved grant.

# Account identity

`account/read` returns a nullable `userId` alongside `account`. For ChatGPT and
personal access token sessions, this is the canonical ChatGPT user ID from the
authenticated account metadata, when available. API-only and signed-out sessions
return `null`. The ID belongs to the same account snapshot as the rest of the
response. Clients should also accept an absent field from older app servers.
PAT sessions continue to return no bearer token from `getAuthStatus`.

The experimental `account/voiceSettings/read` method returns the selected ChatGPT voice and the available voice IDs, display names, descriptions, accents, and preview URLs. Pass an optional `spokenLanguage` to request localized previews. Pass an ID as `{ "voice": "juniper" }` to `account/voiceSettings/write` to save it. Both methods use the connected app-server's ChatGPT account, including when the client connects to a remote host.

## Local realtime calls

For an accepted Live offer, send `thread/realtime/start` with version `v3` and transport `{ "type": "existingCall", "callId": "live_…", "useVoiceBackendObserver": true }`. The server chooses the observer endpoint and authenticates the connection. Omitting the flag or setting it to false keeps the ordinary observer. Only embedded Core and stdio connections can request this observer.

# Selected workspace routing

`account/securitySetup/read` returns an optional backend-owned security reminder for the saved ChatGPT login. A returned notice includes its account and user IDs; clients must discard it after an account change and validate its copy and action URL before rendering. Ineligible, unavailable, and timed-out reads return `notice: null`. Older app-servers may not support this optional read.

The experimental `account/read.workspaceRouting` response field returns the selected ChatGPT workspace's `chatgptAccountId`, resolved HTTPS `backendOrigin`, and backend-provided `accountRoutingOverride`. The routing value is `us`, `us_cr`, or the explicit `NO_CONSTRAINT` value. API-only and signed-out accounts return `null` and do not need `accounts/check`.

App-server discovers routing for saved ChatGPT logins at startup and for new logins or workspace switches. After requirements and routing are ready, it sends the existing `account/updated` notification. Newly initialized connections also receive this notification once saved-workspace routing is ready, including when discovery finished before the connection initialized. This initial notification carries `reason: "workspaceRoutingReady"` when the authenticated owner generation is unchanged. Login, logout, and workspace-switch notifications include `reason: null`. Clients then reread `configRequirements/read` and `account/read`. Saved ChatGPT credentials without a selected workspace ID retain their account information and return `workspaceRouting: null`; app-server does not guess a workspace from the backend's default account. Discovery failures for a selected workspace, including missing or null fields from older backends, return an `account/read` error. They never produce a successful unrestricted result. A later read retries failed discovery. Logout clears the cached routing, and results from earlier authentication owners are discarded. Token refreshes for the same known user and workspace invalidate cached routing without cancelling discovery or failing sign-in. Configuration is reloaded after discovery; a changed backend, model provider, or required backend rejects the result so the next read discovers against current configuration. Account notifications recheck the auth owner generation after waiting for outbound queue capacity. Superseded sign-in attempts emit a failed `account/login/completed` event instead of silently dropping completion. Notifications remain snapshots: clients reread current account and requirements state rather than treating a queued notification as authorization.

Routing compares origins by scheme, host, and effective port, ignoring API paths. A required
`chatgpt_base_url` must match discovery; if neither provides an origin, `NO_CONSTRAINT` uses the
configured base URL.

Responses HTTP (including compaction) and WebSockets wait for discovery and preserve API paths.
Guardian v2 classifier HTTP and pooled WebSockets use the same routing.
HTTP redirects are rejected. `us` and `us_cr` set `X-OpenAI-Account-Routing-Override`;
`NO_CONSTRAINT` omits it.

API-key and explicitly external-auth providers bypass discovery. Custom ChatGPT-auth destinations
require discovery before being treated as independent. Changing a workspace-bound thread's
bootstrap origin requires a new thread.

## Windows sandbox implementation selection

`windowsSandbox/setupStart` applies only to the legacy `elevated` and
`unelevated` backends. `windowsSandbox/readiness` reports `ready` when MXC is
selected so clients do not offer legacy setup. The
`allowedWindowsSandboxImplementations` requirement governs only the legacy
backends and does not restrict MXC. Its `mxc` enum member is retained for wire
compatibility but is not emitted. Non-Windows hosts report `notConfigured`.

MXC uses the standard `command/exec` streaming and process-control path, including
ConPTY when `tty` is enabled. The buffered legacy Windows sandbox restrictions on
process control and custom output caps do not apply to MXC.

### Gateway OAuth sign-in

A provider can obtain its gateway token through browser sign-in, device
authorization, or a credential export command. Clients with a gateway sign-in UI set
`initialize.capabilities.explicitGatewayOauth: true`, complete initialization, and
successfully call `account/gatewayOAuth/read` before sending authenticated requests,
including startup `model/list` and inference requests. Repeat this probe on each
new connection. A successful `initialize` alone does not confirm support: older
servers can ignore the unknown capability and retain automatic browser login.

Support for `account/gatewayOAuth/read` and `explicitGatewayOauth` is introduced
together, so a successful read confirms support even when `required` is `false`
or `status` is `notReady`. The returned status determines whether sign-in is needed;
it is separate from the capability check. If the probe fails because the method is
unsupported, require a server upgrade. Other errors and timeouts also leave
authenticated requests blocked until a probe succeeds; do not silently fall back
to automatic login.

With explicit login enabled, app-server refreshes existing credentials, but only the
`account/gatewayOAuth/login` RPC starts browser authorization. Requests needing
sign-in fail promptly so the client can offer that flow.

A provider can require more than one OAuth sign-in. For example, a gateway can
check the caller's work account and forward a separate inference credential.
Give each sign-in a name and a distinct delivery header.

```toml
[model_providers.company]
name = "Company gateway"
base_url = "https://gateway.example.com/v1"
model_catalog_url = "https://gateway.example.com/v1/models"

[model_providers.company.gateway_oauth.gateway_sso]
authorization_url = "https://login.example.com/authorize"
token_url = "https://login.example.com/token"
client_id = "codex"
scopes = ["gateway.access"]
delivery = { kind = "header", name = "X-Gateway-Authorization" }

[model_providers.company.gateway_oauth.inference]
authorization_url = "https://inference.example.com/authorize"
token_url = "https://inference.example.com/token"
client_id = "codex-inference"
scopes = ["inference.access"]
delivery = { kind = "header", name = "Authorization" }
```

In this example, the gateway checks the company SSO token in
`X-Gateway-Authorization` and forwards only `Authorization` to the upstream.
Only configure a gateway trusted to receive both access tokens. Model discovery
and inference send both headers to the same origin and reject redirects.
If you configure `usage_url`, name the gateway sign-in `gateway_sso`.
Only that OAuth credential is used for usage requests.

With multiple sign-ins, `succeeded` means all credentials are locally usable.
Skip login in that state unless the user asks to reconnect. Reconnecting
starts all browser sign-ins again. Retrying an incomplete login reuses or
refreshes saved credentials and prompts only for the missing sign-ins.

Configure `[model_providers.<id>.gateway_oauth.credential_export]` to obtain the
gateway access token from a command on first use. Set `command`, optional `args`,
and optional `timeout_ms` (default 30000). The command prints one access token to
stdout. Codex caches it in memory and applies the configured gateway header or
cookie. Choose either `credential_export` or OAuth settings such as
`authorization_url`, `token_url`, and `client_id`. If the command fails,
the request returns the export error. Use direct
inference and catalog URLs because command credentials require same-origin catalog
access and reject HTTP redirects. After an inference HTTP 401 or a rejected
WebSocket upgrade with status 401, Codex clears the cached export and reruns
the command once for the retry.

Clients that omit the capability or set it to `false`, including the TUI, allow
automatic browser authorization after initialization. If the provider supports
device authorization and the app-server environment prefers it, the request
fails immediately with sign-in instructions instead. Startup credential reads
cannot open a browser before initialization. Explicit opt-in is shared by gateway
managers using the same home and network configuration within the process and
cannot be undone by a later connection that omits the capability.

To recover in the TUI, start `codex` with the same provider, sign in, and retry
the request. If sign-in doesn't start for `[model_providers.<id>.gateway_oauth]`,
run `codex --no-daemon`. This lets Codex open a browser available to the current
terminal even when the shared daemon is headless.

- `account/gatewayOAuth/read` returns the selected `providerId`,
  `providerName`, `required`, `supportsDeviceAuth`, `status`, and `error`. `required` indicates that this
  provider uses gateway OAuth, including when already signed in. With a credential
  exporter, `required` is false and `status` is null. This read does not refresh
  tokens or open a browser. `supportsDeviceAuth` means a device endpoint is
  configured. For multiple sign-ins, it is true only when exactly one sign-in
  is outstanding and supports device authorization. Older servers omit this field.
  `notReady` means credentials are not ready. `succeeded` means saved credentials
  are locally usable, not that a gateway request has been verified. Reads observe
  usable replacement credentials saved by another process sharing the same home.
- `account/gatewayOAuth/login` starts browser authorization and returns
  `{"prompt": null}` when all sign-ins complete. Providers requiring OpenAI
  authentication need a primary account first. A second login request fails
  while a login is active.
  While the request is pending, open each `authUrl` from
  `account/gatewayOAuth/changed` in a browser that can reach the server callback
  port. Only the initiating connection receives these URLs. One login can
  prompt for company SSO and then for the upstream gateway.
  Pass `deviceAuth: true` to use device authorization. If the saved credential
  can be reused or refreshed, `prompt` is null. Otherwise it returns a
  `prompt` with `verificationUrl`, `userCode`, and `loginId` before approval.
  The initiating connection receives `account/gatewayOAuth/changed` with that
  login ID when the attempt succeeds or fails. Login requires the connection
  to accept these notifications.
- `account/logout` also clears the selected provider's local Gateway OAuth session.
  It clears saved credentials and the current app-server's cached session.
  Other running processes may continue using cached credentials until they
  reload, refresh, or restart.
  Logout leaves provider configuration and external credential exporters alone.
  It does not cancel streams already in progress or revoke the grant at the
  identity provider.
- `account/gatewayOAuth/cancel` cancels the calling connection's login and returns
  `{}` after the active login releases its slot, so the client can immediately
  start another login. Closing that connection also cancels its login and releases
  the callback listener. Cancellation makes the pending login request fail.
- `account/gatewayOAuth/changed` reports `notReady`, `started`, `succeeded`, or
  `failed`, with an optional `error`. Notifications identify each configured
  provider sharing the changed gateway credential, even when it is not the current
  default. Clients can read readiness when connecting and after
  changing configuration. Notifications follow the standard per-connection
  `optOutNotificationMethods` setting.
  These payloads never contain access tokens, refresh tokens, or the device grant credential.

Read and login accept an optional `modelProvider`, for example
`{"modelProvider": "my_gateway"}`. Omitted params, null params, and an omitted or
null selector use the current provider. An explicit selector uses the provider definitions
loaded at startup and is checked against current managed provider policy before
credentials are read. Unknown or forbidden providers return an error instead of
falling back to the current provider. Login keeps the selected provider for the
entire attempt, even if the default changes. Cancel takes no params and cancels
the calling connection's active login, regardless of its provider.
Status notifications include `providerId`. During browser sign-in, inference
requests fail promptly and can be retried when sign-in succeeds.

`model/list` also checks gateway authentication before returning cached models.
If authentication fails and the catalog's provider differs from the current configuration,
it asks the client to restart Codex so the catalog and gateway sign-in use the same provider.

## Application network policy

Application policy uses the same managed TOML merge as agent-network requirements:
higher-priority layers override conflicting values, including `enabled` and each
domain permission, while non-conflicting domain entries are retained. Omitted
values inherit from lower layers. After merging, a present network block defaults
to `enabled = true` and an empty domain map, meaning no external destinations are
allowed. An effective `enabled = false` disables application destination policy.
Domain keys are exact ASCII names, normalized to lowercase without a trailing dot
before merging; wildcards, URLs, ports, invalid permissions, and duplicate
normalized names are rejected.
App-server enforces these rules for its HTTP and WebSocket traffic before route
resolution or connection work, including redirects and reused clients. An allow
entry permits only HTTPS or WSS to that exact host. Agent-network requirements
remain separate in `network`.

App-server reloads effective requirements on explicit config or account reloads.
Local changes or read failures discovered on reload revoke active requests;
unchanged requirements preserve them. Failed policy loads block traffic until
requirements load successfully. Invalid request or project configuration does not
revoke unrelated traffic. Account changes revoke
outstanding requests and clients retaining the previous account's authorization.
Policy updates also stop active requests to newly denied destinations. Narrow
authentication and requirements-discovery clients use local requirements and
exact endpoint URLs while workspace policy is loading. API-key-only deployments
do not discover ChatGPT workspace requirements.

SDK transports without destination enforcement, including OTLP exporters and AWS
credential discovery/signing, are disabled while restrictions apply. Supported
HTTP, WebSocket, and code-mode gRPC requests use the shared destination checks.
User-directed Git, SSH, shell, and other subprocess traffic retain their existing
execution and sandbox policies.

### Configuration server sign-in during startup

When Codex discovers OAuth endpoints for `[gateway.auth]` or
`[config_server.oauth]`, it requests all scopes listed in the protected
resource's `scopes_supported` field. If the field is absent, Codex requests
no scopes. Set `scopes` in the same TOML table to override that list, or
set `scopes = []` to request none. Explicit authorization and token URLs
skip discovery.

`codex app-server --print-startup-config` reads requirements without starting
the app server. If a required configuration server uses OAuth and needs a new
grant, the command exits with an error whose `data` contains
`"reason": "configServer"` and `"action": "configServerLogin"`.

To share OAuth discovery across startup and sign-in, start
`codex app-server --startup-oauth` and send
`{"id":0,"method":"configRequirements/read"}`. The result is the usual
requirements response with an additional `appServerVersion` field. The helper
performs the same validation and reports the same errors as
`--print-startup-config`.

This dedicated stdio connection accepts one JSON request per line without an
initialize handshake. Each reply echoes the string or integer request ID.
If the read reports `configServerLogin`, keep the connection open.

1. After the user chooses Sign in, send
   `{"id":1,"method":"account/gatewayOAuth/login","params":{"target":{"kind":"configServer"}}}`.
   The helper resolves the target from local managed requirements.
2. On this pipe, `account/gatewayOAuth/changed` sends the browser handoff with
   `{"target":{"kind":"configServer"},"status":"started","authUrl":"..."}`.
   Open that URL on the user's desktop. Rust handles the callback, token exchange,
   and credential storage.
3. The original login request stays pending and returns `{"prompt":null}` on
   success, or an error on failure. To cancel, send
   `{"id":2,"method":"account/gatewayOAuth/cancel"}`. Closing stdin also ends the
   pending attempt.
4. On success, send `configRequirements/read` again on the same pipe. The
   helper reloads policy with the saved credentials and reuses OAuth discovery
   if the server and proxy settings still match. Close the pipe and continue
   only after validating the requirements. Older clients can still use the
   one-shot command before and after sign-in.

# Provider spend in account usage reads

Set `model_providers.<id>.usage_url` to the full URL of a trusted gateway's
`GET /v1/usage/me` endpoint. By default, `account/rateLimits/read` uses the
current non-project configuration. Pass `threadId` to select a loaded thread's
provider, including any thread-specific provider definition. The returned
limits are shared by the provider account across threads.

For managed `[gateway]` configurations, Codex derives `<base_url>/v1/usage/me`.
With named OAuth sign-ins, Codex sends only the `gateway_sso` credential to
`usage_url`. Otherwise, custom providers with `requires_openai_auth = true`
use the OpenAI API key or ChatGPT login alongside any Gateway credential.
Only configure a trusted `usage_url` because it receives those credentials.
Built-in OpenAI, GCP, and Bedrock providers do not support `usage_url`.

A provider with `usage_url` skips ChatGPT usage and reset credits. Provider
errors never fall back to a different account. A first-party thread reads
ChatGPT account limits.

The request fails with code `-32600` and `error.data.reason` set to
`"usageUnavailable"` if the managed gateway's derived usage endpoint returns
HTTP 404 or if the thread's provider has neither `usage_url` nor first-party
authentication. Clients can hide usage and should not retry a thread request
without `threadId`, which could return a different account's limits.
Unknown threads, explicitly configured usage URLs returning HTTP 404, and
other gateway failures do not carry this reason. Omitting
`threadId` or passing `null` preserves the existing account backend behavior
when the default provider has no `usage_url`.

Monthly spend is in `rateLimits.individualLimit` and the corresponding
`rateLimitsByLimitId` entry. The provider returns `unit: "usd"`, exact decimal
strings for `used` and `limit`, an integer `remainingPercent`, and `resetsAt`
in Unix seconds. A zero cap has 0% remaining. For an uncapped user, `limit`
is `"unlimited"` and `remainingPercent` is 100 for compatibility. Clients
should display the amount spent and skip percentage bars and threshold warnings
for unlimited users. Rounded usage can leave 0% remaining before the cap is hit.
Use `rateLimits.spendControlReached` (the gateway's `reached` flag) to check
whether the cap has been reached. Both rolling windows stay null.

ChatGPT spend controls also carry `unit` (`"credit"` or `"usd"`). When an
older server omits it, clients should assume `"credit"`.

# Gateway spend-limit errors

When a gateway rejects inference with HTTP 429, `error.type: "usage_limit_reached"`
and `error.code: "spend_limit_reached"`, the turn fails without retrying.
The `error` notification and the failed turn both carry
`codexErrorInfo: "gatewaySpendLimitExceeded"`. Display the supplied `TurnError.message`
as plain text so users see the gateway's instructions. Codex supplies a default
message when the gateway omits its message or sends only whitespace.

# Item history anchors

Live notifications and turn history return the same `ThreadItem`. Each item has
`startedAtMs` and `completedAtMs` beside `type` and `id`. Each timestamp is in
Unix milliseconds, or `null` when the producer has not recorded it. Clients
reading older servers may also encounter items that omit these fields.

`thread/items/list` accepts an optional nullable `cursor`: either an opaque string
from a previous response or an item anchor such as
`{"type":"item","itemId":"item-123"}`. An item anchor resumes exclusively after
that item in the requested pagination order: ascending (the default) returns newer
items, and descending returns older items. It requires a non-empty `turnId`;
otherwise the request returns invalid params (`-32602`) with
`turnId is required when cursor is an item anchor`.
The item must belong to that turn in the thread's visible history. Empty, unknown,
and out-of-scope item IDs return invalid params (`-32602`) with
`cursor.itemId does not identify an item in the requested history scope`.
Omitted or null cursors preserve normal first-page behavior. Continue anchored
pages with the returned opaque string `nextCursor`; response fields and
`backwardsCursor` semantics are unchanged.

Experimental clients can request `"deferOutput": {"commandExecution": true, "mcpToolCall": true}`
on `thread/items/list` with a `turnId` or on `thread/items/read`. These options
can be combined with `deferImages`. Each applies independently to items with a recorded
completion time and defaults to false. The server ignores unknown options.

- `commandExecution` returns `item.aggregatedOutput: null` for a successful command with
  exit code zero and nonempty saved output.
- `mcpToolCall` returns `item.result.content: []` for a successful tool call with
  nonempty output made up entirely of plain, unannotated text blocks. Calls with
  an app resource URI or UI, result metadata, structured content, non-text blocks, or
  text beginning with a JSON object, array, or Markdown fence retain the full result.
  Connector identity stays on the item when its output is deferred.
  The built-in `codex_app` server also keeps its results inline because Desktop
  renders those calls as native tools, including terminal reads.

Both forms set `outputDeferred: true`. To retrieve the saved output, call
`thread/items/read` with the turn and item IDs and omit `deferOutput`.
For MCP results over the 64 KiB history limit, this returns the bounded
preview saved at completion.

## Saved accounts and workspace switching (experimental)

The `accountSession/list`, `accountSession/add`, and `accountSession/switch` methods require the connection's `experimentalApi`
capability. This capability is independent of a client's feature rollout policy.
Clients must enforce that policy at their request dispatch boundary as well as in
their UI; the app-server does not evaluate a desktop rollout gate. Other clients
that explicitly enable experimental APIs can call these methods subject to the
same authentication, membership, and account-policy checks.

For managed ChatGPT logins, `accountSession/list` returns opaque `sessionId`
values, display metadata, the selected workspace for each saved user, and
`activeSessionId`. Set `refreshWorkspaceMetadata` to fetch the active user's memberships.
The server does not yet advertise the complete saved-account management contract.
API-key auth, external auth and signed-out sessions cannot add a login.

Call `accountSession/add` with `{}` to authorize a
second user in the browser while keeping the current user active. The response
contains `loginId` and `authUrl`; correlate `account/login/completed` with that
login ID and check `success` before refreshing the list. Add never switches users; `switchToAddedAccount: true` is rejected. Duplicate and third users
are rejected; delayed callbacks cannot replace a fresh sign-in of their initiator.

Switching is still limited to the active login. Call `accountSession/switch` with its `sessionId` and the target workspace's
`accountId`. Core checks the membership, stops loaded threads, exchanges the
session token and validates the new workspace's routing. Clients receive
`thread/closed` for unloaded threads and `account/updated` after a successful
switch. Selecting the current workspace leaves its threads running.

The server remembers the selected workspace on refresh. If routing validation
fails, Core attempts to restore the previous workspace while the same credentials
are still current.

Clients that can open a browser may pass `allowBrowserLogin: true`. If the
workspace requires SSO, the response contains `loginId` and `authUrl`. Open
that URL and wait for `account/login/completed`. The browser can reuse an
existing SSO session. Core accepts the callback only for the requesting login
and target workspace. Cancel through `account/login/cancel` to keep the current
workspace. Government workspaces require a separate sign-in.

Ordinary `account/logout` signs out all logins.

Desktop publishes `chatgpt_account_switching` for the active user through
`experimentalFeature/enablement/set`. Core writes the original credential
format until a second managed ChatGPT login is added. The active credential
stays at the root and the other login goes in `other_sessions`.

An explicit false hides the second login. The next desktop sign-in or refresh
writes only the active credential. A standalone CLI refresh preserves both.
Older clients can read the active credential and may discard the second login
on refresh. API key sign-in replaces the record. Full logout removes both
logins even with switching disabled. Export only the active credential to
another host.

# Model provider configuration

Use `modelProvider/list` with `{}` to list OpenAI and providers explicitly defined
under `[model_providers.<id>]` in the effective configuration, including requirements.

Admins can restrict inference by setting `allowed_model_providers` in
`requirements.toml`. This example lets users choose between Company and OpenAI.

```toml
allowed_model_providers = ["company", "openai"]

[model_providers.company]
name = "Company"
base_url = "https://company.example/v1"
```

The first ID is the default when nothing else selects a provider. An exact
`model_provider` requirement pins one allowed ID. An empty list prevents strict
startup and session creation. Omit the list to keep existing behavior.

Only the built-in `openai` needs no managed definition. With a standalone
`[config_server]`, deliver the list and definitions together. If you set the
list locally, Codex needs the default definition before it can fetch policy.

Local provider definitions and `openai_base_url` cannot redirect an allowed
provider. For ChatGPT routing, put any custom `chatgpt_base_url` in requirements.
Each provider keeps its own authentication settings.

With a managed `[gateway]`, Codex always includes the enrolled gateway first.
When MDM enrolls the gateway, Codex combines the provider IDs allowed by MDM
and the gateway's effective managed requirements, in that order, without duplicates.
An omitted or empty list grants no extra providers from that source. For example,
MDM `[]` and server `["openai"]` allow both `gateway` and `openai`. If neither
source adds a provider, only `gateway` is available. To require the gateway
even when the server adds providers, pin `model_provider = "gateway"` in MDM.

Without a pin, cloud `config.toml` can set a default among approved providers.
If the user's saved choice is outside the allowlist, Codex uses the enrolled
gateway without changing the saved choice. Explicit requests and resumed
threads still require an approved provider.
Switching providers leaves policy retrieval on the enrolled gateway.

Clients can filter the complete list by `settings.type === "customGateway"`.
`defaultProviderId` reports the selected default even if it has no provider table.
`canChangeDefault` accounts for required selection and higher-precedence overrides.

Every entry contains `id`, `name`, `canEdit`, `baseUrl`, and `settings`.
The shared `baseUrl` includes a configured endpoint override, including for
Bedrock and GCP. It is null if unset or unsuitable for display.
The `settings.type` field selects the provider-specific fields.

- `openai` has no additional settings.
- `bedrock` contains `profile` and `region` for either Bedrock provider.
- `gcp` contains `projectId`, `location`, and `credentialFile`. The last field
  is a path on the server host.
- `customGateway` contains an `auth` object. Mode `none` has no other fields.
  Mode `environmentVariable` includes the variable name in `envKey`. Mode
  `externallyConfigured` includes a nullable `envKey` and indicates that the
  gateway form cannot fully represent the authentication. Preserve this
  authentication when editing other fields.

Settings include inherited values and use null for unset nullable fields.
Credential values are never resolved.

`canEdit` indicates that at least one supported configuration field can be changed
in the active user layer. Supported built-in fields are AWS profile/region for
Bedrock and project/location/credential file for GCP. Custom providers support
name, URL, and environment-variable authentication where applicable. Individual
writes still require validation. Lower-precedence definitions can be overridden;
required definitions are read-only. Both capabilities are false when user
configuration is ignored. The flag does not establish credential validity or
whether a setup flow that also selects a default provider will succeed.
`account/bedrock/setup` selects Mantle by default; pass `providerId: "amazon-bedrock-runtime"`
to select Runtime. Direct edits must use the selected provider's configuration paths.

Use `modelProvider/config/write` with a tagged `settings` patch. To create a
custom gateway, send `type: "customGateway"`, `name`, and `baseUrl`. Omit
`providerId` or pass null to allocate an ID. To edit an existing gateway,
include its ID inside `settings`.

```json
{
  "settings": {
    "type": "customGateway",
    "providerId": "team",
    "name": "New name",
    "envKey": null
  }
}
```

The Bedrock branch requires `amazon-bedrock` or `amazon-bedrock-runtime` and
accepts `profile` and `region`. This patch changes only the runtime region.

```json
{
  "settings": {
    "type": "bedrock",
    "providerId": "amazon-bedrock-runtime",
    "region": "us-east-1"
  }
}
```

The GCP branch requires `gcp` and accepts `projectId`, `location`, and
`credentialFile`. This patch clears the credential-file override.

```json
{ "settings": { "type": "gcp", "providerId": "gcp", "credentialFile": null } }
```

Omitted patch fields preserve their values. Setting a nullable field such as
`region` to `null` removes its user-level override, so any inherited value takes effect.
A supplied name must be a string. A supported built-in can receive its first
override even when absent from the list. Custom gateways can share a display
name with a built-in, except for names that select built-in behavior
(`OpenAI`, `Amazon Bedrock`, `Amazon Bedrock Runtime`, and `Google Cloud Vertex AI`).
Built-in provider IDs remain reserved.

Send only edited configuration fields. A null `baseUrl` in a summary can mean
that the endpoint was redacted. When `settings.auth.mode` is `externallyConfigured`,
including for an endpoint with embedded credentials, writes to `envKey` are rejected. Other edits preserve unexposed authentication,
headers, query parameters, and commands, including when changing the endpoint.
Each supplied field must be writable. A new user-layer custom override retains the
inherited name because custom provider tables require a name.

The response is `{ "provider": ModelProviderSummary }`, using the same safe summary
as list. There are no public version tokens. Provider, value, and batch writes in
one app-server share the config queue: the last write to a field wins while omitted
siblings are preserved. Patches apply without an expected-version check. The
response summarizes the saved configuration.

Saving does not select a default, authenticate, or contact the provider. Use setup
RPCs for authentication and selection. Saving the provider used by `model/list`
invalidates its catalog for the next access. Existing threads keep their configuration.

# GCP provider account

The experimental `account/gcp/setup` method configures the built-in Vertex AI provider.

- `projectId` (required) — Google Cloud project ID.
- `location` (optional) — Defaults to `global`.
- `credentialFile` (optional) — Absolute path to a credential file on the app-server
  host. Omit it or pass `null` to clear the saved path in the active user
  configuration and use Application Default Credentials (ADC), including
  `GOOGLE_APPLICATION_CREDENTIALS`.

If the active profile inherits `model_providers.gcp.credential_file` from the base
`config.toml`, clearing the profile’s own setting would expose the base path again.
Setup returns an error without saving changes. To use ADC, remove the inherited
setting from the file named in the error and retry.

Setup uses the requested project and location to determine the Vertex AI endpoint.
If another configuration layer would still supply `model_providers.gcp.base_url`
or otherwise conflict with the request, setup fails. Once it obtains an access
token, setup clears the active user configuration’s `base_url` override, saves
the settings, and selects GCP. It returns `{}`. The next `model/list` reloads the catalog.
`account/read` reports `{ "account": { "type": "gcp" }, "requiresOpenaiAuth": false }`.
Use a model request to verify Vertex model access.

Credential failures include `error.data.reason`.

- `gcloudNotInstalled` — The app-server could not find `gcloud` on its PATH.
- `credentialFileInvalid` — The path is invalid or the file is unreadable. For
  default `gcloud` auth, setup also checks for a JSON object with a nonempty string `type`.
- `authCommandFailed` — The token command failed, including when ADC is missing
  or a token refresh fails.

For personal sign-in, users can run `gcloud auth application-default login` on
the app-server host and retry setup.

## Managed OpenTelemetry configuration

`configRequirements/read` exposes managed `otel` settings. `config/read` applies
those settings to the effective configuration and omits ordinary origins for
managed fields. Configuration writes that overlap managed settings are rejected.

Exporter header values are redacted in effective config, source layers, managed
requirements, and write-override metadata. Runtime exporters retain the original values.

A system `requirements.toml` file or MDM requirements payload can set
`otel.headers_helper` and its optional `otel.headers_helper_refresh_interval_ms`.
Put the helper and each OTLP HTTP exporter that should receive its headers in
the same requirements layer. If another layer replaces an exporter, that
exporter uses its own configured headers.

Set the managed helper to the absolute path of an executable, for example
`/opt/company/bin/otel-auth`. Install it in a directory controlled by the
administrator and grant Codex users permission to execute it. Codex launches
the executable directly with its parent as the working directory. A relative
path makes the managed requirements invalid. If the executable is missing or
cannot run, Codex warns and pauses exports that depend on its headers until a
refresh succeeds.

**Rollout.** Install the helper and upgrade targeted clients to a release that
supports both keys in managed requirements before enabling either key in policy.
Older clients can reject the requirements at startup even if they support the
helper in ordinary config. For a mixed fleet, target only upgraded devices.

**Rollback.** Remove both managed keys and confirm each device has received the
updated policy before downgrading its client or uninstalling the helper.

Managed span attributes and tracestate metadata are included in effective config
and requirements reads. Unmanaged metadata remains writable.

Tracestate requirements merge individual fields within each member. For example,
requiring `otel.tracestate.vendor.tenant` preserves an ordinary `vendor.region`.
Only required fields and edits to their ancestors are protected; sibling fields
retain their origins and remain writable.

### Gateway workspace announcements

Codex reads organization announcements from the gateway enrolled in trusted requirements.

```toml
[gateway]
base_url = "https://gateway.example.com"
```

Codex uses the gateway's management OAuth session to read announcements, even
when inference uses an API key or another approved provider. Application network
policy must permit `/v1/organization-messages`. A standalone `[config_server]`
leaves ChatGPT workspace headlines unchanged.

`account/workspaceMessages/read` includes `gateway: { scopeId,
dismissedMessageId }` for enrolled clients, or `gateway: null` otherwise.
Announcements are informational: they never block starting or resuming work,
including when the gateway is slow or unavailable. App-server transports never
prompt for announcement acknowledgment.

Render the announcement as text and allow it to be closed. Call
`account/organizationMessages/dismiss` with the displayed `scopeId` and `messageId`
to remember dismissal in `organization-message-dismissals.json` under the server's
`CODEX_HOME`. This only writes local state; nothing is uploaded and no gateway
request is needed. Desktop and CLI sharing that home share dismissal. Separate
machines/homes have separate state. The scope includes the gateway, workspace and
authenticated employee. A changed publication has a new ID and appears again.
Missing or damaged local state may show the current announcement again.

Clients should load notices asynchronously and leave work available on errors.
Poll only while actively presenting this feature (for example, once per minute
while the window is visible). Deploy client and app-server versions supporting
the read and dismiss contract together.
