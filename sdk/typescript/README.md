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

### Queue context for the next prompt

Use `thread.queueContext(text)` to collect parts of a prompt from the user without starting a turn.
The SDK sends the entries and the question as one user message, separated by blank lines.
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

For saved threads, App Server stores the tool names, descriptions and schemas. Start a new thread
to change them. On each later turn, including after `resumeThread()`, pass the definitions and callbacks
you want to enable again. App Server restores the original definitions by name. It can still show an
omitted tool to the model, but a call to that tool fails without running a previous callback.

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

### Structured output

The Codex agent can produce a JSON response that conforms to a specified schema. The schema can be provided for each turn as a plain JSON object.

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

You can also create a JSON schema from a [Zod schema](https://github.com/colinhacks/zod) using the [`zod-to-json-schema`](https://www.npmjs.com/package/zod-to-json-schema) package and setting the `target` to `"openAi"`.

```typescript
const schema = z.object({
  summary: z.string(),
  status: z.enum(["ok", "action_required"]),
});

const turn = await thread.run("Summarize repository status", {
  outputSchema: zodToJsonSchema(schema, { target: "openAi" }),
});
console.log(turn.finalResponse);
```

### Attaching images

Provide structured input entries when you need to include images alongside text. The SDK joins the text entries into one prompt and sends local image paths alongside it.

```typescript
const turn = await thread.run([
  { type: "text", text: "Describe these screenshots" },
  { type: "local_image", path: "./ui.png" },
  { type: "local_image", path: "./diagram.jpg" },
]);
```

### Resuming an existing thread

By default, Codex saves threads in `~/.codex/sessions`. If you lose the in-memory `Thread` object, reconstruct it with `resumeThread()` and keep going.

```typescript
const savedThreadId = process.env.CODEX_THREAD_ID!;
const thread = codex.resumeThread(savedThreadId);
await thread.run("Implement the fix");
```

Save `thread.id` after the first turn. A title can become ambiguous after a rename.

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

If `workingDirectory` is a symlink, the SDK uses the path you supplied to resolve relative
write permissions. If the link and its target load different project settings or different
`.codex` directories, the SDK stops before starting the thread. Even an empty config file
can sit next to command rules. Set `workingDirectory` directly to the intended project.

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
that variable. If you omit `apiKey`, the provider uses the inherited value. A resumed thread
keeps its custom provider even if you switch the default to OpenAI. If you switch from
OpenAI to a custom provider, pass `apiKey` when resuming an OpenAI thread to avoid
using the saved login.

Shell commands can read keys in the CLI environment. The CLI can also save them in shell
snapshots under `CODEX_HOME`. If jobs must keep credentials private from each other,
give each job its own `CODEX_HOME` and restrict access to that directory.

If you set `baseUrl`, the SDK passes it as a `--config openai_base_url=...` override.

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

## Upgrading from `codex exec`

You can keep using `run()` and `runStreamed()`. Check these settings when you switch to App Server.

- **Custom executables.** If you set `codexPathOverride`, the binary or wrapper must support
  `codex app-server --listen stdio://` and exchange JSON-RPC messages over standard input and output.
- **Saved threads.** Pass the saved ID to `resumeThread()`. If a title is ambiguous, the SDK
  rejects the turn before sending your prompt. If no title matches, it starts a new thread.
- **Stream errors.** After `turn.failed`, the next read throws with the turn's error message.
  Use the event type to identify a failed turn instead of matching the old CLI exit message.
- **Nullable fields.** A running command has `exit_code: null`. MCP calls use `null` for unavailable
  `result` and `error` values. Earlier versions could also emit null. The types now reflect
  that behavior, so strict TypeScript can reject code that checks only `!== undefined`.
  Use `!= null` before reading any of these three values. This works with both versions.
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

From `sdk/typescript`, run `pnpm typecheck` to check the source, tests, and samples
without building the SDK. It uses `tsrs`, the Rust port of TypeScript 7.1.
`pnpm build` uses Microsoft's native TypeScript 7.1 compiler to check and emit
the bundled declarations. `pnpm lint` runs Oxlint. To run a sample, build the
SDK first and use the repository's Node.js 24 runtime.

`pnpm test` checks types once before starting Jest so each worker only transpiles
the files it loads. For continuous type checking, run `pnpm typecheck --watch`
alongside `pnpm test:watch`.
