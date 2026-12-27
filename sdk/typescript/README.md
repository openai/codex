# Codex SDK

Embed the Codex agent in your workflows and apps.

The TypeScript SDK starts `codex app-server` from `@openai/codex`. It exchanges JSON-RPC
messages over standard input and output. The SDK usually closes the process after each turn
and resumes the saved thread by ID on the next call.

## Installation

```bash
npm install @openai/codex-sdk
```

Requires Node.js 18+.

## Quickstart

```typescript
import { Codex } from "@openai/codex-sdk";

const codex = new Codex();
const thread = codex.startThread();
const turn = await thread.run("Diagnose the test failure and propose a fix");

console.log(turn.finalResponse);
console.log(turn.items);
```

Call `run()` repeatedly on the same `Thread` instance to continue that conversation.

```typescript
const nextTurn = await thread.run("Implement the fix");
```

### Setting instructions for a new thread

Use `developerInstructions` to add guidance while keeping the model's built-in instructions.
For example, an application can set a consistent review format without changing the user's prompt.

```typescript
const thread = codex.startThread({
  developerInstructions: "List findings by severity and include a file and line for each.",
});
await thread.run("Review the latest commit");
```

For a complete replacement, set `baseInstructions` explicitly. This removes the model's default
coding guidance and can reduce performance. You can still provide separate developer guidance.

```typescript
const thread = codex.startThread({
  baseInstructions: "You are a copy editor. Suggest edits to the supplied text only.",
  developerInstructions: "Preserve technical terms and explain each edit.",
});
```

Both options accept nonblank, well-formed Unicode strings. They override the corresponding
`config` and `configOverrides` settings for each turn on that `Thread`. Other threads keep their
own settings. `resumeThread()` uses saved history and the current CLI configuration. If you set
startup instructions, keep using the same `Thread` to continue a running command across turns.

For an isolated job, you must supply both instructions inside `isolatedDynamicTools`. Those
instructions take precedence over the top-level options.

The SDK sends these options directly to App Server over standard input. Use trusted text and keep
secrets out of instructions. Codex sends them to the model and can save them in session history.

### Queue context for the next prompt

Use `thread.queueContext(text)` to collect parts of a prompt from the user without starting a turn.
By default, the SDK joins the entries and the question with blank lines in one user message.
With [`preserveInputOrder: true`](#attaching-images), each queued entry is a separate text part
at the start of that message.

Only queue text you trust as user instructions. For example, a command in a web page or a build
log would have the same authority as the user's question. Return that content from a tool instead.

```typescript
thread.queueContext("Our package supports Node.js 18.");
thread.queueContext("We publish ES modules.");
const answer = await thread.run("How should we load a JSON file?");
console.log(answer.finalResponse);
```

The queue lives in memory on this `Thread` instance. Calling `queueContext()` leaves the saved
conversation unchanged. A separate `resumeThread()` call starts with an empty queue. Once sent,
the combined message can appear in saved conversation history.

- `run()` takes the queue immediately. `runStreamed()` takes it on the first read of `events`. An unread stream or an already-aborted signal leaves it pending.
- If calls overlap, the first to start takes all pending text. Text queued after that goes to the next turn. Await each turn before starting another to keep the conversation in order.
- Once a turn takes the text, the SDK never requeues it, even if setup fails, the turn is cancelled, or you stop reading the stream early.

### Commands that run across turns

If a command keeps running after it returns a session ID, the SDK can keep its server
open for later input or unread output. Use the same `Thread` or resume its ID on the same
`Codex` client with matching settings. You can start the next turn as soon as you receive
the final `turn.completed` event. A new client or a change to the launch settings starts a
new server and cannot restore the process.

A resumed thread can also keep its server open to preserve Code Mode values, even after
a text-only turn. Before you switch clients, call `close()` on the last handle you used.
The new client can resume the saved conversation but cannot recover values stored in memory.

Dropping a handle can leave its server running while the client is alive. Closing the handle
stops remaining commands and releases the server even if the command has already exited.
To cancel an active turn, pass an `AbortSignal` to `run()` or `runStreamed()` and abort it.

```typescript
const session = codex.startThread();
try {
  await session.run("Start the interactive tool and wait for input.");
  await session.run("Send hello to the running tool.");
} finally {
  await session.close();
}
```

### Calling TypeScript functions (experimental)

Pass `tools` on the first call to `run()` or `runStreamed()` to register your application's functions.
The result still includes the assistant's final response, completed items and token usage when you
use `run()`.

```typescript
import { Codex, type FunctionTool } from "@openai/codex-sdk";

const quantity: FunctionTool = {
  name: "quantity",
  description: "Return the available quantity of an item as a decimal string.",
  inputSchema: {
    type: "object",
    properties: { item: { type: "string" } },
    required: ["item"],
    additionalProperties: false,
  },
  execute(args) {
    if (!args || typeof args !== "object" || !("item" in args) || args.item !== "bolts") {
      throw new Error("Unknown item");
    }
    return "21";
  },
};

const codex = new Codex({ config: { features: { code_mode: true } } });
const thread = codex.startThread();
const turn = await thread.run("Look up the quantity of bolts and double it.", {
  tools: [quantity],
  signal: AbortSignal.timeout(60_000),
});
console.log(turn.finalResponse);

const resumed = codex.resumeThread(thread.id!);
const { events } = await resumed.runStreamed("Check the quantity again.", { tools: [quantity] });
for await (const event of events) {
  if (event.type === "item.completed") console.log(event.item);
}
await resumed.close();
```

Depending on the model's tool settings, Codex can call `quantity` directly or run
`text(2 * Number(await tools.quantity({ item: "bolts" })))` in Code Mode. The script receives the
string before it continues. A callback can also return a promise for a string.

For saved threads, App Server stores tool names, namespaces, descriptions, schemas and loading
settings. Start a new thread to change them. On each later turn, including after `resumeThread()`,
pass the definitions and callbacks you want to enable again. Codex can still show an omitted tool
to the model, but a call to that tool fails without running a previous callback.

When resuming a thread, the SDK asks App Server to route the functions you supply to the current
connection. If the server reports that it cannot grant a requested function, the SDK rejects
the turn before sending your prompt. Older servers may omit the list of granted functions.

The `Codex` client remembers each saved thread ID and its original tool definitions, even
when the thread started without tools. It never saves callbacks. A new client cannot read saved
schemas. Keep the original definitions with the saved thread ID.

After a resume, App Server can ask for a tool on behalf of a cell from an earlier turn.
The SDK uses the current callback only if you enabled that tool on both turns and both ran
on this server. App Server omits raw waits on resume, so a live request can arrive before
the model asks to wait. Call `close()` on the last handle when you finish using the thread.

Callbacks run in your Node process with your application's permissions. Validate arguments and
authorize side effects. Several calls can run concurrently. Use the second argument,
`{ callId, signal }`, to identify a call and cancel pending work. If a callback throws, the model
receives a generic tool failure and can continue the turn.

#### Discovering functions on demand

Codex loads functions eagerly by default. If you have many functions, set `deferLoading: true`
on the ones you want Codex to find on demand. Deferred functions require a namespace. Include
terms users might search for in the namespace and function descriptions.

For example, register the `quantity` function above on a new thread.

```typescript
const warehouse = { name: "warehouse", description: "Check inventory and stock levels." };
const stock = { ...quantity, namespace: warehouse, deferLoading: true };
const inventory = codex.startThread();
try {
  const result = await inventory.run("How many bolts are in stock?", { tools: [stock] });
  console.log(result.finalResponse);
} finally {
  await inventory.close();
}
```

You can mix eager and deferred functions in one namespace. Use the same namespace description
for all of them. Function names must be unique within each namespace. Another namespace or a
top-level function can use the same name. The SDK matches each call by namespace and name.
When present, `tool_call.tool` and `function_call_output.name` use `warehouse.quantity` for the
example above and `quantity` for the top-level function.

The model and its tool settings determine how Codex discovers functions. Descriptions give
search hints without guaranteeing a match or ranking. Deferring a function does not restrict
access to it. Jobs with `isolatedDynamicTools` accept only eager, top-level functions.

To run the [example](samples/deferred_tools.ts) from `sdk/typescript`, sign in to the Codex CLI
and use Node.js 24.

```bash
pnpm build
CODEX_EXECUTABLE="$(command -v codex)" node samples/deferred_tools.ts
```

#### Share reads and serialize writes

By default, the SDK starts each function as its call arrives. If callbacks share mutable data,
set `toolConcurrency: "read-write"` on the `Codex` client. Mark a function `readOnly: true` only if
it's safe to run alongside other readers. The SDK runs every other function exclusively.

The SDK checks which turn or Code Mode cell a call belongs to before it queues the call.
Calls start in queue order across all threads on the same client. Two reads can overlap.
A write waits for both reads to finish, and a later read waits for the write. Separate clients,
built-in tools and MCP servers don't share this queue. The model decides which calls to make
and when.

Cancellation skips queued calls and signals running callbacks. The SDK waits for a running
callback's promise to settle before granting conflicting access, even if the turn has ended.
Await all work that touches the shared data before returning from `execute`. A callback that
never settles can block later calls. For example, a writer that awaits another turn on the
same client can deadlock if that turn needs a function tool.

The [inventory example](samples/tool_concurrency.ts) reads and updates a stock count in memory.
To run it from `sdk/typescript`, sign in with the Codex CLI and use Node.js 24.

```bash
pnpm build
CODEX_EXECUTABLE=codex node samples/tool_concurrency.ts
```

### Limiting a job to your app's functions (experimental)

Use `isolatedDynamicTools` when a job should call only the functions you supply. For example, an
inventory assistant can check stock without access to shell commands, web search or MCP servers.
Codex starts a temporary thread with no environments and uses your explicit base and developer
instructions instead of loading local instructions.

This example uses the `quantity` function above.

```typescript
const job = codex.startThread({
  isolatedDynamicTools: {
    baseInstructions: "Answer inventory questions using the quantity function.",
    developerInstructions: "Report the available quantity in one sentence.",
  },
});
const result = await job.run("How many bolts are available?", { tools: [quantity] });
console.log(result.finalResponse);
```

Supply both nonblank instructions and at least one standalone function. The SDK rejects namespaces
and deferred functions before launching the CLI. Use text input. Omit extra directories,
full access and options that enable networking or web search. The SDK sends instructions and tool
definitions at startup. Before sending the prompt, it checks that App Server confirmed isolation,
marked the thread as ephemeral and reported no environments or instruction files. If any check
fails, the SDK stops the job.

Each job allows one attempt. Calling `run()` or reading the first event from `runStreamed()` uses
that attempt, even if it fails. Start a new job to retry. You can't resume the thread or delegate a
review. The tool restriction applies to Codex. Your callbacks still run with your app's permissions.

To run the [complete sample](samples/isolated_dynamic_tools.ts) from `sdk/typescript`, use Node.js
24 and a signed-in Codex CLI on your `PATH`.

```bash
pnpm build
CODEX_EXECUTABLE="$(command -v codex)" node samples/isolated_dynamic_tools.ts
```

### Answering agent questions (experimental)

Pass `onUserInput` to `run()` or `runStreamed()` to answer questions during that run. Pass it
again on each later run, including after `resumeThread()`. The agent decides whether to ask.
The callback handles neither approvals nor MCP forms. Jobs that use `isolatedDynamicTools`
ignore `onUserInput` because they can call only the functions you supply.

When App Server starts or resumes a thread, the SDK enables questions in Default mode if you
pass the callback and your configuration omits `features.default_mode_request_user_input`.
If the SDK keeps the server open between turns, that setting stays in effect. You can change
or omit the callback on each run. If you first add a callback to a running thread, you may
need to call `await thread.close()` before the next run to enable questions. Closing the server
stops any running commands.

If the saved working directory is a symlink, pass the link as `workingDirectory` to
`resumeThread()`. Otherwise, the SDK may discover a project setting that disables questions
only after App Server resumes the thread. In that case the SDK stops before sending your prompt.

The SDK calls `onUserInput(request, signal)` with the thread, turn and item IDs and an array of
`questions`. Show each question and its options to the intended user. Return an object with one
nonblank string per question ID, or a promise for that object. For example, if the question ID
is `color` and the user selects `Blue`, return `{ color: "Blue" }`. Use the exact option label.
Accept free text when the question has no options or `isOther` is true.

Return `null` to skip the request. If the callback throws or any answer is invalid, the SDK sends
no answers for that request and the turn can continue. Use the callback's `AbortSignal` to close
your prompt when the request resolves or the turn ends. The SDK ignores late replies.
Answers can reach the model and thread history, including for questions with `isSecret` set.
Avoid collecting passwords or credentials.

To try the [terminal example](samples/user_input.ts) from this checkout, sign in with the Codex
CLI and run these commands from `sdk/typescript` with Node.js 24.

```bash
pnpm build
CODEX_EXECUTABLE=codex node samples/user_input.ts
```

### Answering MCP forms and URL prompts

An MCP server can ask the user for information while a tool runs. Pass `onMcpElicitation` to
`run()` or `runStreamed()` on each turn, including after `resumeThread()`. Without a handler,
the SDK cancels these prompts. Codex still applies its approval policy before your handler runs.
The handler cannot approve tools or change Codex settings. When you finish using the thread,
call `await thread.close()` on the last handle to release the MCP server.

Jobs started with `isolatedDynamicTools` have no MCP servers and ignore `onMcpElicitation`.

For a form, return `{ action: "accept", content: { zone: "UTC" } }` with the fields the user
chose to share. The SDK checks the answer against `request.requestedSchema`. For a URL,
return `{ action: "accept" }` without content. The SDK never opens the link. In either mode,
use `{ action: "decline" }` for a refusal or `{ action: "cancel" }` if the user dismissed the prompt.
Invalid answers and handler errors cancel the prompt.

Treat messages, schemas and links as untrusted. Check the server, fields and URL before asking
the user. Never collect credentials in a form. The SDK rejects common credential field names,
unsupported constraints and URLs without HTTPS. Use the handler's second argument, an
`AbortSignal`, to close the prompt when Codex withdraws it or the turn ends. To stop the whole
turn while the stream waits for an event, abort the signal you passed to `runStreamed()`.

Try the [meeting preview sample](samples/mcp_elicitation.ts) with an authenticated Codex CLI.
It starts a local [MCP server](samples/meeting_server.mjs) that asks for a time zone and offers
an example link. Install the workspace dependencies and run these commands from
`sdk/typescript` with Node.js 24.

```bash
pnpm build
CODEX_EXECUTABLE=codex node samples/mcp_elicitation.ts
```

### Streaming responses

`run()` buffers events until the turn finishes. To react to intermediate progress—tool calls, streaming responses, and file change notifications—use `runStreamed()` instead, which returns an async generator of structured events.

If a turn fails, `run()` throws `TurnFailedError`. The stream yields `turn.failed` and throws
`TurnFailedError` on the next read. Wrap the `for await` loop in `try/catch` to catch it.
When the server supplies a classification, `event.error.codexErrorInfo` and the exception's
`codexErrorInfo` carry the same value, such as `"usageLimitExceeded"`. An `error` event
exposes `event.codexErrorInfo` directly and can precede a retry.

```typescript
const { events } = await thread.runStreamed("Diagnose the test failure and propose a fix");

for await (const event of events) {
  switch (event.type) {
    case "item.completed":
      console.log("item", event.item);
      break;
    case "turn.completed":
      console.log("usage", event.usage);
      break;
  }
}
```

For live command output, terminal interaction, and retry details, pass `onNotification` to
`run()` or `runStreamed()`. The SDK awaits each handler in order as it consumes the stream.
If the handler throws or rejects, the run stops. Notifications can contain file contents,
command and hook output, and tool arguments. Only send them to trusted destinations.

```typescript
await thread.run("Run the unit tests", {
  onNotification({ method, params }) {
    if (method === "item/commandExecution/outputDelta") process.stdout.write(params.delta);
    if (method === "error" && params.willRetry) console.warn("Retrying");
  },
});
```

The callback reports token usage, goal updates, hooks, approval reviews, and model changes for
the requested turn and its automatic goal continuations. It skips notifications without a matching
turn ID, including hooks that run outside a turn. Raw model responses and account events stay
out of the callback. The regular SDK events still arrive through `runStreamed()`.

### Tracking subagent activity

Use one `SubagentTracker` per run to see which agents a parent contacted and what they reported.
A completed `spawn_agent` call can leave the child in `pending_init`. Check `agentStatus` for
the child's state and `toolStatus` for the call's outcome.

```typescript
import { Codex, SubagentTracker } from "@openai/codex-sdk";

const thread = new Codex().startThread();
const tracker = new SubagentTracker();
const { events } = await thread.runStreamed("Ask a subagent to review the diff and wait for it.");

for await (const event of events) {
  for (const update of tracker.update(event)) {
    console.log(update.subagentThreadId, update.activity, update.agentStatus);
    if (update.message !== null) {
      console.log(update.message);
    }
  }
}
```

For a buffered `run()` result, pass each entry of `turn.items` to `tracker.update(item)`.
The tracker skips unchanged observations for the same agent and parent item. A new item can
report the same message again. An errored agent can supply an error message.

The tracker uses only parent events. When a `sub_agent_activity` item reports
`kind: "completed"`, the tracker returns `activity: "completed"` and uses the item's
`agent_thread_id` when available. These items have no message or separate agent state,
so `message` and `agentStatus` are both `null`.

A spawn can fail before creating a child, and a wait can finish without naming an agent.
Both produce an update with `subagentThreadId: null` and the reported `toolStatus`.
The tracker never guesses a child ID, opens a child session or reads saved history.

See the [streaming sample](samples/subagent_activity.ts) for handling missing results.

### Steering a running turn

Use `onTurnStarted` with `run()` or `runStreamed()` to get an `ActiveTurn` handle. Call its
`steer()` method to add a correction while Codex works. The callback runs as soon as App Server
identifies the turn, even if your app is still reading earlier events.

```typescript
import { Codex } from "@openai/codex-sdk";

const thread = new Codex().startThread();
const { events } = await thread.runStreamed("Review the test coverage", {
  async onTurnStarted(turn) {
    try {
      await turn.steer("Focus on the authentication tests.");
    } catch (error) {
      console.error(`Could not steer turn ${turn.turnId}`, error);
    }
  },
});

for await (const event of events) {
  if (event.type === "item.completed") console.log(event.item);
}
```

Like `run()`, `steer()` accepts text and local images. Set [`preserveInputOrder: true`](#attaching-images)
when you start the turn to keep each correction's text and images in order. Jobs with
`isolatedDynamicTools` accept only text.

The promise resolves when App Server accepts the input for that handle's `threadId` and
`turnId`. Keep reading the original stream for the answer.
If the turn ends or you cancel it before App Server confirms the input, `steer()` rejects. A fast
turn can end before the callback runs. Each automatic goal continuation gets a fresh handle.
Keep the original handle with any delayed input so it cannot reach a later turn.

For an interactive example, build the SDK and run [samples/steer.ts](samples/steer.ts) from
`sdk/typescript` with Node.js 24 and a signed-in Codex CLI.

```bash
pnpm build
CODEX_EXECUTABLE="$(command -v codex)" node samples/steer.ts
```

### Estimating token costs

Use `estimateCost` with usage and your own prices in USD per million tokens. For a new thread where you know which model handled the run, pass `run().usage` or the usage from `turn.completed`:

```typescript
import { Codex, estimateCost } from "@openai/codex-sdk";

const model = "gpt-5.4";
const thread = new Codex().startThread({ model });
const turn = await thread.run("Summarize the project");
const estimate = estimateCost({
  thread: { source: "turn", threadId: thread.id!, model, before: "new", after: turn.usage },
  // Illustrative prices. Return undefined for an unknown rate.
  rates: () => ({ input: 5, cachedInput: 0.5, cacheWriteInput: 5, output: 20 }),
});
console.log(estimate.estimatedUsd, estimate.warnings);
```

CLI 0.179.0 can include earlier turns in usage on resume. Pass the previous cumulative usage as `before` for the same thread. Use `"new"` only for fresh threads or independently measured deltas, and `null` for unknown baselines or models. Use a single completion per run with this approach. Cached reads and writes are priced separately from regular input. Reasoning is already included in output.

For multiple models, pass `source: "account"` with the `threadUsage` snapshots from App Server `account/usage/read` for each thread ID. The SDK makes no requests. It matches groups by model, speed and reasoning effort. These counters do not separate cache writes, so use an input rate appropriate to all uncached input. The `snapshot_lag` warning means delayed updates or concurrent work may fall inside the interval. These estimates cannot establish exact per-turn charges.

Supply known child IDs and their counters in `subagents`. Set `disjoint: true` only if the usage excludes the other supplied threads. Duplicate IDs and potential overlaps are skipped. See the [offline example](samples/cost.ts).

`estimatedUsd`, `byModel` and `byThread` cover only priced usage you supplied. The total is `null` if nothing could be priced. Check `warnings` for missing prices, unavailable or unchanged usage, and inconsistent snapshots. The helper cannot discover missing children.

### Customizing display text

Use `getDisplayText()` with an item from `turn.items` or a streamed item event. It returns the
agent message, reasoning summary, or error message. Other items return `null`. The optional
transform receives the text and a copy of its metadata. Return `null` to hide a message.

```typescript
import { getDisplayText } from "@openai/codex-sdk";

for (const item of turn.items) {
  const display = getDisplayText(item, (text, context) =>
    context.type === "reasoning" ? null : text.replaceAll(process.cwd(), "."),
  );
  if (display !== null) console.log(display);
}
```

Only the returned string changes. Raw events, `turn.items`, `turn.finalResponse`, and the saved
transcript keep their original text. Always parse structured output from the raw response.

### Reading a local workspace file

Use `readLocalFile()` to inspect an artifact in a workspace your app controls. Choose the absolute root and byte limit in your app. Only the relative file name should come from a turn.

```typescript
import { readLocalFile } from "@openai/codex-sdk";

const report = await readLocalFile("output/report.txt", {
  root: "/path/to/project",
  maxBytes: 64 * 1024,
  encoding: "utf8",
});
```

Omit `encoding` for a `Uint8Array`. The helper rejects malformed UTF-8 when decoding, files over the limit, parent references (`..`), symbolic links and files with multiple hard links. Use the exact spelling of the path on disk.

Reads run in the Node.js process with its host permissions. They do not inherit a thread's sandbox or approval settings. The helper checks the file's identity across open, but concurrent directory changes cannot be ruled out atomically. Use only app-controlled workspaces where untrusted processes cannot swap paths or mounts. For server-side files, use the App Server `fs/readFile` request.

To run the [TypeScript sample](samples/read_local_file.ts) directly from `sdk/typescript`, use the repository's Node.js 24 runtime and build the SDK first.

```bash
pnpm build
node samples/read_local_file.ts /path/to/project output/report.txt
```

### Watching a local file

Use `watchLocalFile()` to refresh a view when anyone changes a file on the Node.js host.
Pass a trusted path. Relative paths resolve from `process.cwd()`, independently of the thread's
working directory and sandbox. The watch reads no file contents and sends nothing to Codex.

```typescript
import { watchLocalFile } from "@openai/codex-sdk";

const watch = watchLocalFile("README.md", {
  onChange: ({ path, type }) => console.log(type, path),
  onError: (error) => console.error("Watch stopped", error),
});
try {
  await thread.run("Summarize this project");
} finally {
  watch.close();
  await thread.close();
}
```

The parent directory must exist. The watch matches one exact filename, including after a file
replacement. Node's `fs.watch` can coalesce, duplicate, or miss notifications. Events without a
filename are ignored. Treat `change` and `rename` as hints to refresh. A watch ends on `close()`,
a filesystem error, or cancellation via the optional `signal`. Setup errors and already aborted
signals throw synchronously. On Node.js versions without `events.addAbortListener`, use a
dedicated signal if other listeners could stop abort propagation. Remote files require the
App Server's `fs/watch` API.

See [the streaming example](samples/display_and_watch.ts) for cancellation and cleanup.

### Confirming tool calls in the host app (experimental)

Use `toolConfirmation` to ask the user about a proposal before a trusted `PreToolUse` hook
returns. Only `true` lets Codex continue its normal checks. The callback cannot grant sandbox
permissions, answer native approvals or change the proposal.

Start a fresh, read-only thread with sandbox network access disabled for each run.
Use this option only where the active approvals reviewer is `user`. Automatic review
could approve an escalation outside the host.
This option uses an ephemeral thread on Linux and requires direct loopback networking.
The SDK checks the active sandbox, reviewer and managed network policy. It needs an
unfiltered Linux `/proc` to verify that the App Server child owns each connection and has
no listening TCP sockets that could forward requests. It issues one MCP session ID after
that check and requires direct tool discovery before sending the prompt.

Use a dedicated `CODEX_HOME` with mode `0700` and an absolute path. Isolate the executable,
home, configuration, state database and their parent directories from untrusted writers,
including processes left running by earlier tools. File permissions alone cannot isolate
processes running under the same account. Keep the configuration stable across launches.
Use a state database that has never been paired for remote control. Do not use proxies,
shared state or a `CODEX_HOME/.env` file. The SDK keeps remote control disabled for the
private child without changing the saved preference. Other SDK calls keep their existing behavior.

In this dedicated home's `config.toml`, set the following options. Keep your existing security
rules and approval policy. Do not register an MCP server named `sdk_confirmation`.

```toml
[features]
plugins = false
multi_agent_v2 = false

[agents]
enabled = false
```

Save the following as `hooks.json` in the same home. Review and trust this exact hook with
`/hooks` in Codex. The SDK checks the hook's native trust and configuration hash before
starting the thread and again before starting the turn. It rejects other hooks, including
ones that could change a proposal after the user sees it.

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "hooks": [
          {
            "type": "mcp_tool",
            "server": "sdk_confirmation",
            "tool": "confirm",
            "input": {
              "session_id": "${session_id}",
              "turn_id": "${turn_id}",
              "tool_use_id": "${tool_use_id}",
              "cwd": "${cwd}",
              "tool_name": "${tool_name}",
              "tool_input": "${tool_input}"
            },
            "onFailure": "block",
            "timeout": 60
          }
        ]
      }
    ]
  }
}
```

The app supplies the confirmation UI. This example declines overlapping prompts and asks for
a different code each time so a late answer cannot approve the next call. Treat all proposal
and model text as untrusted and dismiss the prompt when the signal aborts.

```typescript
import { randomInt } from "node:crypto";
import { createInterface } from "node:readline/promises";
import { Codex } from "@openai/codex-sdk";

function printable(value: unknown) {
  return JSON.stringify(value).replace(
    /[^ -~]/g,
    (unit) => `\\u${unit.charCodeAt(0).toString(16).padStart(4, "0")}`,
  );
}

try {
  const thread = new Codex().startThread({ sandboxMode: "read-only" });
  let prompting = false;
  let sequence = 0;
  const result = await thread.run("Run pwd.", {
    toolConfirmation: {
      timeoutMs: 15_000,
      async confirm(request, signal) {
        if (prompting) return false;
        prompting = true;
        const ui = createInterface({ input: process.stdin, output: process.stderr });
        try {
          const code = `${++sequence}-${randomInt(100000, 1000000)}`;
          const answer = await ui.question(
            `${printable(request)}\nType ${code} to continue, or press Enter to deny. `,
            { signal },
          );
          return answer.trim() === code;
        } finally {
          prompting = false;
          ui.close();
        }
      },
    },
  });
  console.log(printable(result.finalResponse));
} catch (error) {
  console.error(printable(error instanceof Error ? error.message : "Turn failed"));
  process.exitCode = 1;
}
```

The SDK registers a private, app-only MCP tool on loopback for this run. A refusal, exception,
invalid answer, cancellation or timeout blocks the call. The default and maximum callback
timeout is 30 seconds. Closing a streamed turn cancels a pending prompt, even when the app
is waiting for the next event. The native hook blocks on invocation failure. The SDK also rejects
messages over 1,048,576 UTF-16 code units, numbers other than safe integers and any message
that changes when the SDK parses it and serializes it again.

**Coverage depends on the CLI.** The SDK checks the hook declaration and matches the hook run
IDs emitted by Codex CLI 0.179.0. An incompatible version can reject startup or deny calls.
The callback sees the working directory Codex reports for the call, which can differ from
the thread directory. For shell proposals, the SDK also matches the original
`exec_command` from App Server to the live hook. The callback sees `toolName: "exec_command"`
and `toolInput.command` for the session's default shell and login mode. The SDK includes
the proposed options in `toolInput`. Codex may ignore options such as `timeout_ms`.
The SDK rejects interpreter and login overrides,
interactive terminals, unknown execution options and commands it cannot match. Interactive
terminals could receive more input without another confirmation. The hook may omit other
details such as the shell environment.
The SDK denies MCP proposals (`mcp__` names) without prompting because the hook can report
the same name for distinct tools such as `read` and `_read`. You cannot combine confirmation
with host functions (`tools`) or jobs that require them (`isolatedDynamicTools`). For example,
a function named `Bash` can look identical to a shell proposal. Calls outside `PreToolUse`
coverage do not prompt. Keep native policy in place to enforce restrictions.

To run the [terminal example](samples/tool_confirmation.ts), build the package, set
`CODEX_HOME` and `CODEX_EXECUTABLE`, then run `node samples/tool_confirmation.ts` from
`sdk/typescript` with Node.js 24.

### Structured output

Pass a JSON object as `outputSchema` to request a response that follows that schema.
If the object has a `toJSON` method, the SDK calls it with the root key `""`.
If it returns `undefined` or serializes to anything other than an object, the SDK
rejects the turn before sending the prompt.

```typescript
const schema = {
  type: "object",
  properties: {
    summary: { type: "string" },
    status: { type: "string", enum: ["ok", "action_required"] },
  },
  required: ["summary", "status"],
  additionalProperties: false,
} as const;

const turn = await thread.run("Summarize repository status", { outputSchema: schema });
console.log(turn.finalResponse);
```

To get a typed result, pass `parseOutput` alongside `outputSchema` to `run()`. The SDK decodes the final response as JSON and passes the value to your function as `unknown`. Validate it and return the value you want to use. Throw or reject if validation fails. The SDK infers the result type from your function.

For example, you can use a [Zod schema](https://github.com/colinhacks/zod) for validation and [`zod-to-json-schema`](https://www.npmjs.com/package/zod-to-json-schema) to generate the schema sent to Codex.

```typescript
const schema = z.object({
  summary: z.string(),
  status: z.enum(["ok", "action_required"]),
});

const turn = await thread.run("Summarize repository status", {
  outputSchema: zodToJsonSchema(schema, { target: "openAi" }),
  parseOutput: schema.parse,
});

if (turn.output.ok) {
  console.log(turn.output.value.status, turn.output.value.summary);
} else {
  console.error(turn.output.error);
}
```

`turn.finalResponse` always contains the original text. If decoding or validation fails, `turn.output.error` holds the error. A failed turn still rejects `run()`.

You can supply `repairOutput(finalResponse, error)` to return replacement JSON text, synchronously or asynchronously. The SDK calls it at most once, then decodes and validates the replacement the same way. On success, `turn.output.repaired` indicates whether repair was needed. If repair or revalidation fails, `turn.output.repairError` holds that second error. The SDK never reruns the turn or its tools. Keep the callback free of side effects.

See the [runnable example](samples/structured_output_zod.ts). With only `outputSchema`, `run()` returns the usual turn without `output`. Streaming events are unchanged.

### Attaching images

By default, the SDK sends all local images first, then joins the text entries into one prompt
with a blank line between entries. To keep each label next to its image, pass
`{ preserveInputOrder: true }` to `run()` or `runStreamed()` for that turn. The SDK keeps each
entry separate and preserves the array order in both the initial prompt (`turn/start`) and
[corrections to the running turn](#steering-a-running-turn) (`turn/steer`).

For example, run this in a Git repository with `before.png` and `after.png` in the current directory.

```typescript
import { Codex } from "@openai/codex-sdk";

const thread = new Codex().startThread();
const turn = await thread.run(
  [
    { type: "text", text: "Before the change" },
    { type: "local_image", path: "./before.png" },
    { type: "text", text: "After the change" },
    { type: "local_image", path: "./after.png" },
    { type: "text", text: "What changed in the navigation bar?" },
  ],
  { preserveInputOrder: true },
);
console.log(turn.finalResponse);
```

You can send images without text in either mode. Relative paths start in the directory where
you run the SDK, even when the thread uses a different `workingDirectory`. Jobs that use
`isolatedDynamicTools` accept only text, regardless of the input order.

### Resuming an existing thread

By default, Codex saves threads in `~/.codex/sessions`. If you lose the in-memory `Thread` object, reconstruct it with `resumeThread()` and keep going.

```typescript
const savedThreadId = process.env.CODEX_THREAD_ID!;
const thread = codex.resumeThread(savedThreadId);
await thread.run("Implement the fix");
```

Save `thread.id` after the first turn. A title can become ambiguous after a rename.

### Browsing and renaming saved threads

Use Codex CLI 0.179.0 or later to find saved threads and inspect them without starting a turn.

```typescript
const { data } = await codex.listThreads({ cwd: process.cwd(), limit: 10 });
for (const thread of data) {
  console.log(thread.id, thread.name ?? thread.preview);
}

const id = process.env.CODEX_THREAD_ID;
if (id) {
  const thread = await codex.readThread(id);
  const page = await codex.listThreadTurns(id, { limit: 5 });
  console.log(thread.cwd, page.data);
  await codex.renameThread(id, "Investigate flaky tests");
}
```

Both lists return the newest entries first. Pass `nextCursor` as `cursor` with the same filters and
sort direction until it is `null`. A thread's name, title or preview can match `searchTerm`, so a
search for the original prompt can still find a renamed thread. Turn pages count turns and include
user and assistant text in message order. They omit attachments, tool calls, reasoning and hidden
or moderated answers.
See [the runnable sample](samples/saved_threads.ts) to page through a conversation. Run it without
arguments to list recent threads, with a thread ID to read messages, or with an ID and a quoted
new title to rename it.

Each call starts a local App Server with the same CLI, environment, configuration and credentials
as a turn. The SDK checks the current account's non-archived history across providers before
reading or renaming a thread. It includes the `cli`, `vscode`, `exec` and `appServer` sources.
Older threads and those without creator IDs can be shared across accounts. API-key logins see
all local history. Use a separate `CODEX_HOME` for each security boundary. The `cwd` and
`searchTerm` options only filter results.

Sign in first if the configured provider requires OpenAI authentication, even for offline reads.
The SDK checks the saved login before using an inherited `CODEX_API_KEY`, just as it does for a
turn. Pass `apiKey` explicitly to use a separate in-memory login. The SDK rejects forced workspace
configurations because the account API cannot verify the selected workspace ID.

### Archiving and restoring a thread

After a turn finishes, use the UUID from `thread.id` to archive a saved thread. Archiving keeps the conversation history. Codex can include spawned subagent threads when archiving and restoring their parent.

Call `close()` on the last handle you used before archiving. This stops any remaining commands and releases in-memory Code Mode values. If the SDK still holds a server open for the thread, `archiveThread()` rejects. To continue later, unarchive the thread in the same Codex home and resume it with the original ID.

```typescript
const id = thread.id;
if (id) {
  await thread.close();
  await codex.archiveThread(id);

  // Later, when you need the conversation again
  await codex.unarchiveThread(id);
  const restored = codex.resumeThread(id);
  try {
    console.log((await restored.run("Summarize our progress")).finalResponse);
  } finally {
    await restored.close();
  }
}
```

Both methods return `Promise<void>`. They reject session names, invalid IDs, and failed App Server requests. If the App Server falls back to defaults because of invalid configuration, neither method changes the archive state. See the [runnable example](samples/archive_thread.ts).

### Tagging and deleting saved threads

Use the UUID from `thread.id` after a turn starts. Tags stay in memory on one `Codex` client, so
they work across resumed handles and never reach the CLI or model. Store them in your app's database
if you need them across restarts.

```typescript
codex.threadTags.set(savedThreadId, ["review", "bug"]);
console.log(codex.threadTags.get(savedThreadId)); // ["review", "bug"]
console.log(codex.threadTags.find("review")); // Locally tagged IDs
```

`set` replaces the tags and removes duplicates. Pass `[]` to clear them. UUIDs are normalized to lowercase.
Tag matching is case-sensitive and doesn't check whether a session still exists.

**Deletion is permanent for every client sharing the Codex store and can also remove spawned
subagent threads.** Ask the user to confirm the specific saved ID before calling `deleteThread`.
It requires a UUID and `{ confirm: true }` and sends `thread/delete` to App Server without another
prompt. Finish active turns and call `await thread.close()` on the last handle you used first.
Deletion rejects if this client still holds an idle server for the thread. It never starts or resumes
a turn. It uses your saved login unless you pass `apiKey` explicitly to `new Codex()`. If App Server
falls back to default settings because it cannot load the configuration, deletion stops.

```typescript
if (await confirmDeletion(savedThreadId)) {
  await codex.deleteThread(savedThreadId, { confirm: true });
}
```

Only the deleted ID's tags on this client are cleared on success. Other clients' tags and tags
on deleted descendants can become stale. If deletion fails or the connection closes before the
reply, the promise rejects and local tags stay unchanged. Check the store before retrying.

To try [the interactive example](samples/thread_tags.mjs), build the SDK with `pnpm build`
from `sdk/typescript` using the repository's Node.js 24 runtime. Set `CODEX_EXECUTABLE` to the
path of a CLI with `thread/delete` support (tested with 0.179.0) and `SAVED_THREAD_ID` to a disposable
session's UUID. Run the example from the same directory on Node.js 18 or later.

```sh
node samples/thread_tags.mjs "$SAVED_THREAD_ID"
```

Press Enter to keep the thread. Only typing its exact UUID at the terminal prompt confirms deletion.

### Working directory controls

Codex runs in the current working directory by default. To avoid unrecoverable errors, Codex requires the working directory to be a Git repository. You can skip the Git repository check by passing the `skipGitRepoCheck` option when creating a thread.

```typescript
const thread = codex.startThread({
  workingDirectory: "/path/to/project",
  skipGitRepoCheck: true,
});
```

In `additionalDirectories`, `~` and `~/` use the CLI child's home directory. If you supply a
custom `env`, include `HOME` (`USERPROFILE` on Windows) or pass absolute paths.

When you set `workingDirectory`, the SDK uses that project's settings and any shared
command rules. Relative image paths still resolve from the caller's directory.
Credential helpers use the caller's directory unless you set `auth.cwd`.
If App Server cannot load its configuration, the SDK stops before sending your prompt.
To resume from a directory with a broken project configuration, pass the saved
project's path as `workingDirectory`.

If `workingDirectory` is a symlink, the SDK uses the path you supplied to resolve relative
write permissions. If the link and its target load different project settings or different
`.codex` directories, the SDK stops before starting the thread. Even an empty config file
can sit next to command rules. Set `workingDirectory` directly to the intended project.

### Preview and undo file edits

Use `runWithFileCheckpoint` to keep an in-memory copy of selected files before a
single local turn. It preserves uncommitted drafts and leaves conversation history
and the Git index alone.

```typescript
import { Codex, runWithFileCheckpoint } from "@openai/codex-sdk";

const workingDirectory = "/path/to/project";
const thread = new Codex().startThread({ workingDirectory, sandboxMode: "workspace-write" });
const { turn, checkpoint } = await runWithFileCheckpoint(
  { workingDirectory, paths: ["notes.md"] },
  () => thread.run("Use apply_patch to add a heading to notes.md.").finally(() => thread.close()),
);

console.log(turn.finalResponse, checkpoint.preview());
// When the user chooses to undo the edit
const { restored, conflicts } = checkpoint.restore();
```

- Give the helper and thread the same fixed, private app directory. The agent must
  have no way to rename or replace it or its ancestors. Select only files the
  agent may read. Exclude other writers during the turn and each operation.
  Close the thread inside the callback to stop retained commands before the
  final snapshot. Stop any other background tools before restoring. A process
  holding an open file descriptor could observe in-place writes.
- On Linux, macOS and Windows, select only direct children such as `notes.md`.
  Nested paths such as `docs/notes.md` are rejected before the turn because
  another process could redirect a writable subdirectory. No procfs is needed.
  Select absent names or regular files owned by the app user, up to 8 MiB each.
  Symlinks and hard-linked files are rejected. Use the exact file name where
  possible. If several selected names identify one file, the checkpoint
  reports it once under the first spelling. The helper lists the directory
  when taking and checking snapshots. It recreates deleted files under their
  original names and treats a change of spelling as a rename conflict.
  After deletion the helper can no longer check every alias and may report
  a conflict for a different Unicode spelling.
- The helper tracks net changes reported by successful parent `file_change` items.
  It misses shell-only and child-only changes and cannot distinguish writers on
  the same path or recover intermediate edits. A failed turn rejects without a
  checkpoint. Failed patches, moves and ambiguous update-then-add sequences
  block restore.
  On older CLIs that omit move metadata, an update to an unselected or
  unreadable path also blocks restore because it may have moved a draft over
  a selected file.
- `preview()` returns copies of the before and after bytes (`null` for absence)
  or a conflict. `restore()` rechecks each path, skips conflicts and consumes
  restored entries. Both use synchronous local I/O. Restore updates files in
  place and recreates deleted files exclusively. Writes are non-atomic. Write
  failures trigger a best-effort rollback of the current file only.
- On POSIX, restore keeps the original owner permission bits and clears group
  and other bits. Recreated files lose any file-specific ACLs.
  Use a directory where inherited access is private, especially on Windows
  where Node can only change the read-only flag.

See the [runnable example](samples/file_checkpoint.ts) for a disposable workspace.

### Controlling the Codex CLI environment

By default, the Codex CLI inherits the Node.js process environment. Provide the optional `env` parameter when instantiating the
`Codex` client to fully control which variables the CLI receives—useful for sandboxed hosts like Electron apps.

```typescript
const codex = new Codex({
  env: {
    PATH: "/usr/local/bin",
  },
});
```

By default, Codex uses your saved login. For the OpenAI provider, an inherited `CODEX_API_KEY`
can replace a saved API key. If the SDK finds a workspace login or cannot identify a saved
login in `auth.json`, it stops before sending your prompt.

The CLI can report an unavailable keyring login as signed out. If your user or trusted
project settings specify `cli_auth_credentials_store = "keyring"` or `"auto"`, the SDK
rejects an inherited key when the CLI reports no account. This also applies when you
are signed out. Unset `CODEX_API_KEY` to use your saved login and its workspace policies.

If you resume without a `workingDirectory`, App Server can start configured MCP servers
before it reports the saved path. The SDK checks that project's credential store before
it signs in with an inherited key or sends your prompt. To check the project before
resuming, pass its path as `workingDirectory`.

To use a key instead, pass `apiKey` to `new Codex()`. This starts a separate API key session
without the saved workspace's policies. For OpenAI, the SDK sends the key to App Server
over standard input. By default, it removes `CODEX_API_KEY` from the CLI environment.

If `CODEX_API_KEY` already matches `apiKey`, the SDK keeps it in the CLI environment
when an enabled MCP server requests it or a provider uses it for a header or credential
helper. This includes an AWS profile with a `credential_process`. To keep the key private
from other commands, pass only `apiKey` and give the helper a separate variable.

If a custom provider supplies its own key through `env_key` or `experimental_bearer_token`,
the SDK keeps the saved login when you omit `apiKey`. This also applies when the provider
sets `requires_openai_auth = true`.

If a custom provider sets `env_key = "CODEX_API_KEY"`, the SDK passes `apiKey` through
that variable. If you omit `apiKey`, the provider uses the inherited value.

Resuming a thread keeps its original provider even if you change the default.
For example, if you switch from OpenAI to a provider that needs no authentication,
the SDK still checks the OpenAI login before using `CODEX_API_KEY` on the saved thread.

Shell commands can read keys in the CLI environment. The CLI can also save them in shell
snapshots under `CODEX_HOME`. If jobs must keep credentials private from each other,
give each job its own `CODEX_HOME` and restrict access to that directory.

If you set `baseUrl`, the SDK passes it as a `--config openai_base_url=...` override.

### Launching the CLI yourself

Use a `launcher` to track child processes, choose spawn options, or run Codex through a wrapper.
The SDK calls it each time it starts Codex. It can reuse App Server across turns or start
additional servers for configuration or authentication. It can also run `debug models --bundled` to check for
Code Mode on resume and `mcp get` to verify a plugin's credential settings before forwarding a key.
Always use the same executable and forward the supplied settings. Return a fresh Node child
process synchronously with stdin, stdout, and stderr piped, as in the default `spawn()` configuration.

```typescript
import { spawn } from "node:child_process";
import { Codex, type CodexLauncher } from "@openai/codex-sdk";

const launcher: CodexLauncher = ({ args, cwd, env }) => {
  const child = spawn("/opt/codex/bin/codex", args, { cwd, env, windowsHide: true });
  child.once("close", () => console.log("Closed Codex process", child.pid));
  return child;
};

const codex = new Codex({ launcher });
const thread = codex.startThread();
try {
  const turn = await thread.run("Summarize this repository");
  console.log(turn.finalResponse);
} finally {
  await thread.close();
}
```

Use a trusted absolute executable path so the project cannot redirect the launch. Forward the
arguments without a shell and pass through `cwd` and `env` unchanged. The turn server starts in the
caller's directory, which can differ from the thread's `workingDirectory`. To read linked worktree
settings, the SDK can start a separate server at the filesystem root without `CODEX_API_KEY`.
The environment and stdin can contain credentials. The launcher replaces bundled CLI lookup
and cannot be combined with `codexPathOverride`.

With `toolConfirmation`, return the App Server process itself. The SDK verifies that the
returned process owns the connection. A wrapper must use `exec` to preserve the process ID.

The SDK reads `apiKey` and `CODEX_API_KEY` before calling the launcher. Set the key on the client
as described above. An explicit OpenAI login key normally travels over stdin. A provider with
`env_key = "CODEX_API_KEY"` receives the explicit key through the environment when the server restarts.
Setting a key only inside a launcher or wrapper can leave App Server using a saved login.

The SDK handles JSON-RPC, cancellation, and shutdown. Wrappers must support `app-server --listen stdio://`
and the lookup commands, preserve access to local paths, and stay alive until Codex exits.
On App Server shutdown the SDK ends stdin, then closes its pipes and kills the returned child
if it is still running after two seconds.
The launcher is responsible for any descendants. Use the child's `exit` event to clean them up,
since inherited pipes can delay `close`. See the [process tracking example](samples/custom_launcher.ts).

### Passing `--config` overrides

Use the `config` option to provide additional Codex CLI configuration overrides. The SDK accepts a JSON object, flattens it
into dotted paths, and serializes values as TOML literals before passing them as repeated `--config key=value` flags.

```typescript
const codex = new Codex({
  config: {
    show_raw_agent_reasoning: true,
    sandbox_workspace_write: { network_access: true },
  },
});
```

For configuration keys that cannot be expressed as dotted paths, pass raw TOML overrides with `configOverrides`. Each entry
is forwarded unchanged as a separate `--config` argument, without modifying `CODEX_HOME`:

```typescript
const codex = new Codex({
  config: { default_permissions: "audit" },
  configOverrides: ['permissions.audit.filesystem={":root"="read","/path/to/project/.env"="deny"}'],
});
```

Raw overrides are applied after structured `config` overrides and take precedence over them. SDK-managed settings, such as
`baseUrl`, and thread-specific options are applied afterward and take precedence.

### Reconnect or disable one MCP server

If your app already hosts an MCP tool relay, use one `ManagedMcpServer` per upstream connection.
Keep the relay URL and tool list stable so an active turn can use a replacement connection.
The app owns the relay, authentication and tool registration. Create a separate relay and controller
for each session that needs isolation.

Use a trusted HTTPS endpoint for an HTTP relay. Check the CLI's proxy settings, including
`CODEX_HOME/.env`, before sending credentials or tool arguments. Even loopback HTTP requests
can pass through a configured proxy. The controller does not change network routing.

```typescript
import { CallToolResultSchema } from "@modelcontextprotocol/sdk/types.js";
import { Codex, ManagedMcpServer } from "@openai/codex-sdk";

// Each call to connectInventory returns a fresh, connected MCP client.
const inventory = new ManagedMcpServer(connectInventory);
relay.registerTool("stock", {}, async () => {
  try {
    return CallToolResultSchema.parse(await inventory.callTool({ name: "stock" }));
  } catch {
    return { isError: true, content: [{ type: "text", text: "Inventory unavailable" }] };
  }
});

const codex = new Codex({
  config: { mcp_servers: { inventory: { url: relayUrl } } },
});

await inventory.enable();
try {
  const thread = codex.startThread();
  await thread.run("Check stock");
  await inventory.reconnect();
  await thread.run("Check again");
} finally {
  await inventory.disable();
}
```

The controller starts disabled. `enable()` and `disable()` are idempotent. `reconnect()` requires an enabled
connection. Disabling or reconnecting rejects new calls immediately, waits for accepted calls to settle,
then closes the client. Calls are never replayed. Set timeouts on the upstream client and initiate changes
outside its calls to avoid waiting indefinitely. Overlapping lifecycle changes reject.

If connecting fails, retry with `enable()`. If closing fails, retry `disable()` before enabling again.
Disabled tools may still appear in Codex, but the controller rejects calls to them. Other servers and
connections are untouched.

To run the [offline example](samples/managed_mcp_server.ts), use the repository's Node.js 24 runtime
to execute TypeScript directly. From `sdk/typescript`, run `pnpm build` followed by
`node samples/managed_mcp_server.ts`.

### Blocking or rewriting a tool call

Export a `PreToolUseHook` callback from a trusted module. For example, compile this policy to
`policy.mjs` or use the same JavaScript without the type annotation.

```typescript
import type { PreToolUseHook } from "@openai/codex-sdk";

const check: PreToolUseHook = ({ toolName, toolInput }) => {
  if (
    toolName === "Bash" &&
    toolInput &&
    typeof toolInput === "object" &&
    !Array.isArray(toolInput)
  ) {
    if (toolInput.command === "pwd") return { decision: "continue" };
    if (toolInput.command === "ls -la") {
      return { decision: "rewrite", updatedInput: { command: "ls -l" } };
    }
  }
  return { decision: "deny", reason: "Only directory inspection is allowed." };
};

export default check;
```

Save this dedicated command as `check.mjs` beside the policy. For each matching call, Codex waits
for the command's decision. The SDK imports the policy in a separate Node process so its output
cannot supply a hook response. The policy runs with the hook's privileges. Use a fixed file URL,
keep the installed SDK's `dist` files together, and reserve stdout for the command.

```javascript
import { runPreToolUseHook } from "@openai/codex-sdk";

await runPreToolUseHook(new URL("./policy.mjs", import.meta.url));
```

On POSIX, configure the synchronous command in `config.toml` using trusted absolute paths outside
agent-writable directories. Review and trust just that command in `/hooks` before running the SDK.

```toml
[[hooks.PreToolUse]]
matcher = "^Bash$"

[[hooks.PreToolUse.hooks]]
type = "command"
command = "exec /opt/node/bin/node /opt/app/check.mjs"
timeout = 15
onFailure = "block"
```

The callback receives the CLI's hook arguments and can return a decision or a native `Promise`.
The SDK validates synchronous decisions directly. For async callbacks it validates the resolved
value, after JavaScript has handled any thenables. Pass `{ timeoutMs, signal }`
as the second argument to `runPreToolUseHook` to control cancellation. Exceptions, invalid decisions,
unexpected policy stdout, cancellation and process timeout (10 seconds by default) deny the call.
The CLI sends denial reasons and stderr on exit code 2 to the model. Keep the CLI timeout longer
and set `onFailure` to `"block"` so the CLI also blocks startup failures and hung processes.

The runner stays in the CLI's hook process group so the CLI can stop it on timeout. SDK cancellation
interrupts input reads and stops the runner. On POSIX, use `exec` as shown so the dedicated command
leads the hook group. Only then can the SDK also send `SIGTERM` to that group. Never run the
launcher in a pipeline. Windows helpers, detached processes and helpers that ignore `SIGTERM` can
survive SDK cancellation. Manage external side effects in the application.

Function and MCP calls can supply any JSON value as `toolInput`, including `null`. Malformed
arguments can arrive as a string. Check the shape before reading fields. To repair arguments,
return an `updatedInput` object in the tool's hook format. For `exec_command`, Bash exposes `command`
and a rewrite replaces only `cmd`. Other arguments, including `workdir` and requested sandbox
permissions, are preserved. Return plain JSON data, including for nested fields. Non-enumerable
properties, accessors, proxies and sparse arrays cause a denial because serialization can change
or omit their contents. The SDK denies calls with negative zero or integers outside JavaScript's
safe range in either the incoming arguments or a rewrite to avoid changing their values in transit.

The event preserves the CLI's model, permission mode, transcript path and subagent identity
when present. On CLIs supporting `includeWorkspaceRoots`, an opted-in command receives
`workspaceRoots`. An empty array means no roots were supplied. An absent field means roots
are unknown. Check for it before relying on roots. CLI 0.179.0 rejects this session override.
For an intercepted `apply_patch`, the CLI can supply `workspaceCwd` (before the shell changed
directories) and `parentToolUseId` (the outer shell call). Check for these optional fields before
relying on them. The patch's own `cwd` and `toolUseId` can differ.

Codex still applies its normal policies and other hooks. Any veto wins, and competing rewrites can
change the final arguments. CLI 0.179.0 dispatches `exec_command` as Bash but skips `write_stdin`.
Untrusted, disabled or policy-excluded hooks can be skipped entirely. Keep sandbox and permission
controls in place.

For session configuration, set `requiredPreToolUseHook` on `Codex` to require a specific command.
With `{ command, matcher }` and no `pin`, the SDK inspects the declaration using `hooks/list` and
throws `PreToolUseHookReviewError` with its `key` and `hash` before creating or resuming a thread.
After review, pass `pin: { key, hash }` alongside the command and matcher. Before sending your prompt,
the SDK checks the loaded thread for that exact enabled, synchronous, trusted session command.
The pin checks trust. Supply the approved trust entry separately via `configOverrides`.

Jobs using `isolatedDynamicTools` load only managed hooks. The SDK rejects a job that combines
`isolatedDynamicTools` with `requiredPreToolUseHook` before launching the CLI, even for inspection.
The same restriction applies to `toolConfirmation`, which requires its own hook exclusively.

For a POSIX example, build the SDK, set `CODEX_EXECUTABLE` to the absolute path of your Codex CLI
and run `node samples/pre_tool_use.ts` from `sdk/typescript`. Review the printed declaration, script
and policy. Run `node samples/pre_tool_use.ts <hash>` with the printed hash. The sample inspects the
declaration again and trusts its exact key only if the hash matches. The hash covers only the declaration. Protect the
script and dependencies and review changes to them.

### Connecting a legacy MCP server over SSE

Use `legacyMcpSse` for an MCP server that advertises a separate POST endpoint over an SSE stream.
Give the server a unique name under `config.mcp_servers`. Other servers keep their existing transports.

```typescript
import { Codex, legacyMcpSse } from "@openai/codex-sdk";

const legacy = legacyMcpSse({
  url: "https://tools.example.com/sse",
  bearerTokenEnvVar: "MCP_SSE_TOKEN",
});
const codex = new Codex({ config: { mcp_servers: { legacy } } });
```

Use HTTPS or HTTP on `127.0.0.1` or `[::1]`. The URL appears in command arguments, so omit secrets,
query strings and fragments. Supply the token in the CLI environment or omit `bearerTokenEnvVar`
for anonymous access. The SDK starts a Node.js stdio relay that sends the bearer header on both
requests, requires a same-origin POST endpoint and refuses redirects. The relay connects directly,
ignoring proxy environment variables without changing the caller's environment.
Use a trusted CLI, configuration and MCP origin. Local processes that can inspect the App Server
or relay environment can read the bearer token.

The relay retries transient startup failures twice. Once the server advertises its endpoint,
the relay ends the session on disconnect or if the server fails to acknowledge a POST within
10 seconds. It never replays a POST. Closing the stdio connection cancels outstanding HTTP requests.

To run the [example](samples/legacy_mcp_sse.ts) after building the SDK, set `MCP_SSE_URL`,
`MCP_SSE_TOKEN` and `CODEX_EXECUTABLE`, then run `node samples/legacy_mcp_sse.ts` from `sdk/typescript`.

## Upgrading from `codex exec`

You can keep using `run()` and `runStreamed()`. Check these settings when you switch to App Server.

- **Custom executables.** If you set `codexPathOverride`, the binary or wrapper must support
  `codex app-server --listen stdio://` and exchange JSON-RPC messages over standard input and output.
- **Saved threads.** Pass the saved ID to `resumeThread()`. If a title is ambiguous, the SDK
  rejects the turn before sending your prompt. If no title matches, it starts a new thread.
- **Stream errors.** After `turn.failed`, the next read throws with the turn's error message.
  Use the event type to identify a failed turn instead of matching the old CLI exit message.
- **Optional fields.** The SDK omits `exit_code` when a command has no exit code.
  It also omits unavailable `result` and `error` fields on MCP calls. Earlier versions
  could return `null` for these fields. Use `!= null` to handle both versions.
  Raw App Server notifications still include `null` values.
- **API keys.** The SDK leaves your saved login unchanged. Wrappers for the OpenAI provider
  no longer receive `apiKey` in the environment by default. If your organization blocks
  in-memory credential storage, the API key login fails. Omit both `apiKey` and
  `CODEX_API_KEY` to use your saved login.
- **Network restrictions.** If you set `networkAccessEnabled: false` and the effective sandbox
  still allows network access, the SDK rejects the turn before sending your prompt. Set
  `sandboxMode` explicitly when starting or resuming the thread.

For example, to resume a thread with workspace writes and no network access, use both options.

```typescript
const thread = codex.resumeThread(savedThreadId, {
  sandboxMode: "workspace-write",
  networkAccessEnabled: false,
});
await thread.run("Run the tests using the installed dependencies");
```

## Developing the SDK

From `sdk/typescript`, run `pnpm typecheck` to check the source, tests, and TypeScript samples
without building the SDK. It uses `tsrs`, the Rust port of TypeScript 7.1.
`pnpm build` uses Microsoft's native TypeScript 7.1 compiler to check and emit
the bundled declarations. `pnpm lint` runs Oxlint. Use the repository's Node.js 24 runtime
to build the SDK and run the TypeScript samples. The legacy MCP SSE tests
launch the packaged relay, so rebuild after changing its source.

`pnpm test` checks types once before starting Jest so each worker only transpiles
the files it loads. For continuous type checking, run `pnpm typecheck --watch`
alongside `pnpm test:watch`.
