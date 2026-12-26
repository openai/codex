import { realpath } from "node:fs/promises";
import path from "node:path";
import { createInterface } from "node:readline";
import { Readable } from "node:stream";
import { isDeepStrictEqual, types } from "node:util";

import type { InitializeResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/InitializeResponse";
import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";
import type { ServerRequest } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerRequest";
import type { ConfigReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigReadResponse";
import type { SandboxPolicy } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/SandboxPolicy";
import type { ThreadReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadReadResponse";
import {
  appServerApiKey,
  authenticateAppServer,
  checkCredentialStore,
  configuredProvider,
  isApiKeyVariable,
  providerKeyConfig,
  requireEphemeralStore,
  needsEnvironmentLogin,
} from "./appServerAuth";
import { AppServerEvents } from "./appServerEvents";
import { AppServerGoals } from "./appServerGoals";
import { appServerOptions, resumeOverrides } from "./appServerOptions";
import { resolveThreadId } from "./appServerResume";
import { abortError, type CodexCli } from "./cli";
import type { ThreadEvent } from "./events";
import type { TurnTools } from "./functionTools";
import type { Input } from "./thread";
import type { ThreadOptions } from "./threadOptions";
import {
  cloneTurnNotification,
  isTurnNotification,
  type ServerTurnNotification,
  type TurnOptions,
} from "./turnOptions";

type Message =
  | ServerRequest
  | ServerNotification
  | { id: string; error: { message: string } }
  | { id: string; result: unknown };

type ThreadResponse = {
  thread: { id: string };
  cwd: string;
  sandbox: SandboxPolicy;
  activePermissionProfile?: { id: string } | null;
  runtimeWorkspaceRoots?: string[];
  collaborationMode?: { mode: string } | null;
};

// Only path settings can change spelling. Compare instructions and other strings literally.
const projectPathSettings = new Set([
  "model_instructions_file",
  "experimental_compact_prompt_file",
  "js_repl_node_path",
  "js_repl_node_module_dirs",
  "log_dir",
  "sqlite_home",
  "sandbox_workspace_write.writable_roots",
  "skills.config.path",
]);

function projectLayers({ layers }: ConfigReadResponse) {
  return (layers ?? []).flatMap(({ name, config, disabledReason }) =>
    name.type === "project" && !disabledReason ? [{ folder: name.dotCodexFolder, config }] : [],
  );
}

async function sameProjectConfig(logical: ConfigReadResponse, physical: ConfigReadResponse) {
  const projects = projectLayers(logical);
  const targets = projectLayers(physical);
  if (projects.length !== targets.length) return false;
  for (const [index, { folder, config }] of projects.entries()) {
    const target = targets[index]!;
    // Project rules and hooks can differ even when the config files are empty.
    if ((await realpath(folder)) !== (await realpath(target.folder))) return false;
    if (isDeepStrictEqual(config, target.config)) continue;

    // App Server resolves paths relative to .codex, including paths outside the cwd.
    // Only substitute the verified project prefix. Its parent may differ through a link.
    const root = path.dirname(folder);
    const resolved = await realpath(root);
    const normalize = (value: unknown, field = ""): unknown => {
      if (Array.isArray(value)) return value.map((item) => normalize(item, field));
      if (value && typeof value === "object") {
        return Object.fromEntries(
          Object.entries(value).map(([key, item]) => [
            key,
            normalize(item, field ? field + "." + key : key),
          ]),
        );
      }
      if (!projectPathSettings.has(field) && !/^agents\.[^.]+\.config_file$/.test(field))
        return value;
      if (typeof value !== "string" || path.normalize(value) !== value) return value;
      if (value === root) return resolved;
      return value.startsWith(root + path.sep)
        ? path.join(resolved, value.slice(root.length))
        : value;
    };
    if (!isDeepStrictEqual(normalize(config), normalize(target.config))) return false;
  }
  return true;
}

// serde_json drops a whole line without replying on invalid Unicode or excessive nesting.
function serializeRequest(message: unknown) {
  const depths = new WeakMap<object, number>();
  const unpaired = /[\uD800-\uDFFF]/u;
  return JSON.stringify(message, function (this: object, key: string, value: unknown) {
    // JSON.stringify unboxes primitive wrappers after calling the replacer.
    if (types.isStringObject(value)) value = String(value);
    if (unpaired.test(key) || (typeof value === "string" && unpaired.test(value))) {
      throw new TypeError("Invalid Unicode in App Server request: unpaired UTF-16 surrogate");
    }
    if (value !== null && typeof value === "object") {
      if (types.isNumberObject(value) || types.isBooleanObject(value)) return value;
      // The replacer's receiver is the parent container, including the RPC envelope.
      const depth = (depths.get(this) ?? 0) + 1;
      if (depth >= 128) {
        throw new TypeError("App Server request exceeds the JSON nesting limit of 127 containers");
      }
      depths.set(value, depth);
    }
    return value;
  });
}

// Raw stderr can contain credentials and config values. Return only known diagnostics.
function startupHint(stderr: string): string | undefined {
  const field = stderr.match(
    /in `(sandbox_mode|approval_policy|model_reasoning_effort|web_search)`/,
  );
  if (field) return `Check the App Server configuration field "${field[1]}".`;
  if (stderr.includes("unknown configuration field"))
    return "Check --config for unknown field names.";
  if (stderr.includes("Invalid override")) return "Check --config overrides for key=value syntax.";
  if (/model provider .*not found/i.test(stderr)) return "Check the configured model provider.";
  if (/invalid configuration|config\.toml/i.test(stderr))
    return "Check config.toml and CLI overrides.";
  if (/unrecognized subcommand|unexpected argument/i.test(stderr)) {
    return "Check that the Codex binary supports app-server --listen stdio://.";
  }
  return undefined;
}

/** A turn owns one stdio connection. Dropping the iterator also closes the server. */
export async function* runAppServerTurn(
  cli: CodexCli,
  requestedThread: string | null,
  thread: ThreadOptions,
  input: Input,
  turn: TurnOptions,
  tools: TurnTools,
): AsyncGenerator<ThreadEvent> {
  const { signal } = turn;
  if (signal?.aborted) throw abortError(signal);
  const options = await appServerOptions(input, thread, turn, cli.options.env);
  const { cwd, config } = options;
  const launch = cli.prepareAppServer(cwd, config);
  const explicitKey = cli.options.apiKey;
  const apiKey = appServerApiKey({ apiKey: explicitKey, env: launch.env });
  if (signal?.aborted) throw abortError(signal);
  const context = { cli, requestedThread, thread, turn, tools, options };
  const initialKey = explicitKey ? apiKey : undefined;
  const restart = yield* runConnection(context, cli.startAppServer(launch, initialKey), {
    apiKey: initialKey,
    checkEnvironment: !!apiKey,
  });
  if (!restart || !apiKey) return;
  if (signal?.aborted) throw abortError(signal);
  // Only inherited keys and providers that consume CODEX_API_KEY need it
  // in the environment. Keep the thread selected before the restart.
  yield* runConnection(context, cli.startAppServer(launch, apiKey, "environment"), {
    apiKey,
    restart,
  });
}

type TurnContext = {
  cli: CodexCli;
  requestedThread: string | null;
  thread: ThreadOptions;
  turn: TurnOptions;
  tools: TurnTools;
  options: Awaited<ReturnType<typeof appServerOptions>>;
};

type Restart = { resumeId: string | null; directory: string; deferLogin: boolean };

async function* runConnection(
  { cli, requestedThread, thread, turn, tools, options }: TurnContext,
  child: ReturnType<CodexCli["startAppServer"]>,
  {
    apiKey,
    checkEnvironment,
    restart,
  }: { apiKey?: string; checkEnvironment?: boolean; restart?: Restart },
): AsyncGenerator<ThreadEvent, Restart | undefined> {
  const { signal } = turn;
  const { cwd, startParams, resumeParams, turnParams } = options;
  let retry: Restart | undefined;
  const closed = new Promise<void>((resolve) => child.once("close", () => resolve()));
  const lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
  let initialized = false;
  let started = false;
  let finished = false;
  let terminalError: Error | undefined;
  // Buffer a small tail only during startup. Drain and discard later diagnostics.
  let stderr = "";
  child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
    if (!initialized) stderr = (stderr + chunk).slice(-4096);
  });

  // Keep RPC replies independent of iteration, but pause input if the consumer falls behind.
  const events = new Readable({
    objectMode: true,
    read() {
      if (!finished) lines.resume();
    },
  });
  function enqueue(event: ThreadEvent | ServerTurnNotification) {
    if (!events.push(event) && !goals?.waiting) lines.pause();
  }
  const startupWarnings: ThreadEvent[] = [];
  const adapter = new AppServerEvents();
  const callbacks = new Map<string, AbortController>();
  type ToolCall = Extract<ServerRequest, { method: "item/tool/call" }>;
  const beforeTurnReply: (ServerNotification | ToolCall)[] = [];
  let threadId: string | null = null;
  let writableRoots: string[] | undefined;
  let turnId: string | undefined;
  let goals: AppServerGoals | undefined;
  let forceClose: NodeJS.Timeout | undefined;
  // Startup requests are sequential. The server can interleave its own requests at any time.
  let pending:
    | { id: string; resolve: (value: unknown) => void; reject: (err: Error) => void }
    | undefined;

  function encode(message: unknown) {
    try {
      return serializeRequest(message) + "\n";
    } catch (error) {
      // Keep outgoing serialization errors distinct from malformed incoming messages.
      fail(error);
    }
  }

  function send(message: unknown) {
    if (finished) return;
    const line = encode(message);
    if (line) child.stdin.write(line);
  }

  function request(id: string, params: unknown): Promise<unknown> {
    return new Promise((resolve, reject) => {
      if (finished) throw new Error("App Server closed during initialization");
      pending = { id, resolve, reject };
      send({ method: id, id, params });
    });
  }

  function cancel() {
    finish(signal?.aborted ? abortError(signal) : undefined, true);
  }

  function cancelCallbacks() {
    for (const callback of callbacks.values()) callback.abort();
    callbacks.clear();
  }

  function finish(error?: Error, interrupt = false) {
    if (finished) return;
    signal?.removeEventListener("abort", cancel);
    if (interrupt && started && !goals?.waiting && child.stdin.writable) {
      // This process owns only this turn. The ID can still be pending at cancellation.
      send({
        id: "turn/interrupt",
        method: "turn/interrupt",
        params: { threadId, turnId: turnId ?? "" },
      });
    }
    finished = true;
    cancelCallbacks();
    goals?.close();
    pending?.reject(error ?? new Error("App Server closed"));
    // Destroying a Readable drops unread items. Only the caller can discard
    // accepted events. Server errors follow the last event in the queue.
    if (interrupt && error) events.destroy(error);
    else {
      terminalError = error;
      events.push(null);
    }
    lines.close();
    child.stdin.end();
    forceClose = setTimeout(() => child.kill("SIGKILL"), 2000).unref();
  }

  function fail(error: unknown) {
    finish(error instanceof Error ? error : new Error("App Server failed"));
  }

  async function start() {
    const { codexHome } = (await request("initialize", {
      clientInfo: { name: "codex_sdk_ts", version: "0.0.0" },
      capabilities: { experimentalApi: true },
    })) as InitializeResponse;
    initialized = true;
    stderr = "";
    send({ method: "initialized" });
    const resumeId = restart
      ? restart.resumeId
      : await resolveThreadId(requestedThread, cwd, request);
    threadId = resumeId;
    // A child process starts in the physical cwd. Resolve caller-supplied roots
    // against the logical path even on the first turn through a symlink.
    const logicalCwd = resumeParams.cwd;
    const linkedDirectory = logicalCwd != null && logicalCwd !== cwd;
    const includeLayers = resumeId !== null || linkedDirectory;
    const readConfig = (directory?: string | null) =>
      request("config/read", {
        includeLayers: includeLayers || !!apiKey,
        excludeOrigins: true,
        cwd: directory,
      }) as Promise<ConfigReadResponse>;
    let overrides: typeof resumeParams = {};
    // Check the restored project's credential store before login. A second
    // resume just to discover that path would also start MCP servers twice.
    const deferredKey = restart?.deferLogin ? apiKey : undefined;
    if (
      apiKey ||
      checkEnvironment ||
      linkedDirectory ||
      (includeLayers &&
        (cli.options.config ||
          cli.options.configOverrides?.length ||
          thread.networkAccessEnabled !== undefined))
    ) {
      let directory = restart?.directory ?? resumeParams.cwd ?? cwd;
      let savedProvider: string | undefined;
      if (resumeId && !restart && (checkEnvironment || !thread.workingDirectory)) {
        const saved = (await request("thread/read", {
          threadId: resumeId,
          includeTurns: false,
        })) as ThreadReadResponse;
        savedProvider = saved.thread.modelProvider;
        if (!thread.workingDirectory) directory = saved.thread.cwd;
      }

      const settings = await readConfig(directory);
      if (!resumeId && linkedDirectory) {
        // Starting with an explicit cwd could implicitly trust a project. Refuse to
        // run under another project's policy when spawning in the physical cwd.
        const physical = await readConfig(cwd);
        if (!(await sameProjectConfig(settings, physical))) {
          throw new Error(
            "The working directory and its symlink target load different Codex project settings. Set workingDirectory to the intended project directly.",
          );
        }
      }
      if (includeLayers) {
        const resolved = resumeOverrides(settings, thread.sandboxMode);
        if (resumeId) {
          overrides = resolved.params;
          writableRoots = resolved.writableRoots;
        } else if (resolved.writableRoots) {
          // Correct a symlink-relative root before the server grants the physical sibling.
          startParams.config = { "sandbox_workspace_write.writable_roots": resolved.writableRoots };
        }
      }
      if (checkEnvironment) {
        // App Server rejects provider changes on resume. Avoid sending the key
        // to a login or launching a provider process for a rejected request.
        if (savedProvider && overrides.modelProvider && savedProvider !== overrides.modelProvider) {
          throw new Error(
            "Cannot change this thread's model provider on resume. Remove the model_provider override or start a new thread.",
          );
        }
        const provider = configuredProvider(settings, savedProvider);
        // App Server uses a provider's own bearer credentials before account
        // auth. Keep the workspace login and its policies in that case.
        const needsKey = apiKey
          ? isApiKeyVariable(provider?.env_key)
          : provider?.requires_openai_auth !== false &&
            typeof provider?.env_key !== "string" &&
            typeof provider?.experimental_bearer_token !== "string" &&
            (await needsEnvironmentLogin(request, codexHome, cwd, directory));
        if (needsKey) {
          if (apiKey) requireEphemeralStore(settings);
          // The replacement server masks the caller's store with its own
          // ephemeral flag. Decide now, using this launch's original key source.
          const deferLogin =
            !apiKey &&
            resumeId !== null &&
            !logicalCwd &&
            checkCredentialStore(settings, "sessionFlags") === undefined;
          retry = { resumeId, directory, deferLogin };
          finish();
          return;
        }
        const providers = apiKey && providerKeyConfig(settings, savedProvider, apiKey);
        if (providers) {
          const params = resumeId ? overrides : startParams;
          (params.config ??= {}).model_providers = providers;
        }
      }
      if (apiKey && !deferredKey) await authenticateAppServer(apiKey, request, settings);
    }
    if (resumeId !== null) {
      const params = { ...overrides, ...resumeParams, excludeTurns: true, threadId: resumeId };
      if (!resumeParams.cwd && (writableRoots?.length || deferredKey)) {
        // thread/read canonicalizes symlinks. Only thread/resume returns the logical cwd.
        // Let the server resolve the launch flags there before replacing saved roots.
        delete params.config?.["sandbox_workspace_write.writable_roots"];
        const result = (await request("thread/resume", params)) as ThreadResponse;
        if (!result.cwd) throw new Error("App Server did not return the saved working directory.");
        const restored = await readConfig(result.cwd);
        if (deferredKey) {
          checkCredentialStore(restored, "project");
          await authenticateAppServer(deferredKey, request, restored);
        }
        if (!result.activePermissionProfile && writableRoots?.length) {
          writableRoots = resumeOverrides(restored, thread.sandboxMode).writableRoots;
        }
        startTurn(result);
      } else {
        send({ id: "thread/resume", method: "thread/resume", params });
      }
    } else {
      send({
        id: "thread/start",
        method: "thread/start",
        params: {
          ...startParams,
          experimentalRawEvents: true,
          dynamicTools: tools.definitions.length ? tools.definitions : undefined,
        },
      });
    }
  }

  // Handle the reply synchronously. The next line in the same stdout chunk
  // can already contain a notification belonging to the new thread.
  function startTurn(result: ThreadResponse) {
    threadId = result.thread.id;
    if (!threadId) throw new Error("Missing App Server thread ID");
    // Named profiles ignore legacy writable_roots, including on a fresh resume.
    const replacementRoots =
      writableRoots && !result.activePermissionProfile ? [result.cwd, ...writableRoots] : undefined;
    // A rejected first prompt leaves no saved thread to resume on retry.
    const line = encode({
      id: "turn/start",
      method: "turn/start",
      params: {
        ...turnParams(result.runtimeWorkspaceRoots, result.sandbox, replacementRoots),
        threadId,
      },
    });
    if (!line || finished) return;
    goals = new AppServerGoals(
      (error) => {
        if (error) enqueue(adapter.warning(error.message));
        finish(error);
      },
      !turn.outputSchema && result.collaborationMode?.mode !== "plan",
      turn.onNotification ? enqueue : undefined,
    );
    started = true;
    enqueue({ type: "thread.started", thread_id: threadId });
    for (const warning of startupWarnings) enqueue(warning);
    startupWarnings.length = 0;
    child.stdin.write(line);
  }

  function dispatchTool({ id, params }: ToolCall) {
    if (!started || goals?.waiting || params.threadId !== threadId || params.turnId !== turnId) {
      send({ id, error: { code: -32602, message: "Tool request outside the active turn" } });
      return;
    }
    // Code Mode can be waiting for multiple calls. Reply to each by RPC ID,
    // even when the callbacks finish in a different order.
    if (callbacks.has(params.callId)) {
      send({ id, error: { code: -32602, message: "Duplicate tool call ID" } });
      return;
    }
    const callback = new AbortController();
    callbacks.set(params.callId, callback);
    // Finish replaying early notifications before entering host code. A later
    // notification in that same batch may already have cancelled this call.
    void Promise.resolve()
      .then(() => tools.call(params, callback.signal))
      .then((result) => {
        if (!callback.signal.aborted) send({ id, result });
      })
      .catch(fail);
  }

  function handle(message: Message) {
    if ("error" in message) throw new Error(`${message.id}: ${message.error.message}`);
    if ("result" in message) {
      if (pending && message.id === pending.id) {
        pending.resolve(message.result);
        pending = undefined;
      } else if (
        !started &&
        message.id === (threadId !== null ? "thread/resume" : "thread/start")
      ) {
        if (message.id === "thread/start") tools.registered = tools.definitions;
        startTurn(message.result as ThreadResponse);
      } else if (message.id === "turn/start" && !turnId) {
        turnId = (message.result as { turn: { id: string } }).turn.id;
        if (!turnId) throw new Error("Missing App Server turn ID");
        for (const early of beforeTurnReply) {
          if (finished) break;
          handle(early);
        }
        beforeTurnReply.length = 0;
      }
      return;
    }
    if ("id" in message) {
      if (message.method === "item/tool/call") {
        // A tool request cannot establish the identity of the current turn.
        if (started && !turnId && message.params.threadId === threadId)
          beforeTurnReply.push(message);
        else dispatchTool(message);
      } else if (message.method === "mcpServer/elicitation/request") {
        // Preserve exec's distinction between unavailable approval and a user's cancellation.
        const { mode, _meta } = message.params;
        const toolApproval =
          mode === "form" &&
          _meta !== null &&
          typeof _meta === "object" &&
          !Array.isArray(_meta) &&
          _meta.codex_approval_kind === "mcp_tool_call";
        send({
          id: message.id,
          result: {
            action: "cancel",
            content: null,
            _meta: toolApproval ? { codex_approval_cancellation_reason: "non_interactive" } : null,
          },
        });
      } else {
        // This non-interactive SDK cannot grant approvals or answer user input.
        send({ id: message.id, error: { code: -32601, message: "Unsupported request" } });
      }
      return;
    }
    const { params } = message;
    if (params && "threadId" in params && params.threadId && params.threadId !== threadId) return;
    if (!started) {
      // Match exec's refusal to run without the user's command rules. App Server
      // reports this as a startup warning and provides no structured error code.
      if (
        message.method === "configWarning" &&
        message.params.summary === "Error parsing rules; custom rules not applied."
      ) {
        throw new Error("Error loading rules. Fix the custom command rules before running a turn.");
      }
      if (
        message.method === "configWarning" ||
        message.method === "warning" ||
        message.method === "deprecationNotice"
      ) {
        startupWarnings.push(...adapter.handle(message));
      }
      return;
    }
    // A resumed thread may run a queued prompt first. Only the reply identifies
    // our turn, which can itself finish before the reply arrives.
    if (!turnId) {
      beforeTurnReply.push(message);
      return;
    }
    if (!goals?.accept(message, turnId)) return;
    if (message.method === "turn/started") turnId = message.params.turn.id;
    if (message.method === "item/completed" && message.params.item.type === "dynamicToolCall") {
      // Code Mode can terminate a single cell while other calls are still running.
      const callId = message.params.item.id;
      callbacks.get(callId)?.abort();
      callbacks.delete(callId);
    }
    if (turn.onNotification && isTurnNotification(message)) {
      const { params } = message;
      const id = "turn" in params ? params.turn.id : params.turnId;
      if (params.threadId === threadId && id === turnId) enqueue(message);
    }
    for (const event of adapter.handle(message)) {
      enqueue(event);
      // Like exec's nonzero exit, reject only after the reader receives turn.failed.
      if (event.type === "turn.failed") return finish(new Error(event.error.message));
    }
    if (message.method === "turn/completed") {
      cancelCallbacks();
      if (message.params.turn.status === "interrupted") throw new Error("Turn interrupted");
      // Keep reading the next turn ID while the goal continuation timer is running.
      if (goals?.waiting) lines.resume();
      else finish();
    }
  }

  signal?.addEventListener("abort", cancel, { once: true });
  child.once("error", fail);
  child.stdin.on("error", fail);
  lines.once("error", fail);
  lines.once("close", () => fail(new Error("App Server closed stdout before turn completion")));
  child.once("close", (code, signal) => {
    fail(new Error(`App Server exited before turn completion (${signal ?? code})`));
  });
  lines.on("line", (line) => {
    if (finished || signal?.aborted) return;
    try {
      handle(JSON.parse(line));
    } catch (error) {
      // Parser diagnostics may include private fragments of server output.
      fail(
        error instanceof SyntaxError || error instanceof TypeError
          ? new Error("Invalid App Server message")
          : error,
      );
    }
  });
  try {
    void start().catch(fail);
    for await (const event of events) {
      // Share the stream's backpressure and isolate callback mutations from SDK items.
      if ("method" in event) {
        const pending = turn.onNotification?.(cloneTurnNotification(event));
        if (pending) await waitForNotification(pending, signal);
      } else yield event;
    }
    if (terminalError) throw terminalError;
  } catch (error) {
    if (!initialized && !signal?.aborted && error instanceof Error) {
      // stderr can finish after stdout. Wait for both before classifying the failure.
      await closed;
      const hint = startupHint(stderr);
      if (hint) throw new Error(`${error.message}. ${hint}`, { cause: error });
    }
    throw error;
  } finally {
    cancel();
    await closed;
    clearTimeout(forceClose);
  }
  return retry;
}

// A handler can still be pending after the server has finished and removed its abort listener.
async function waitForNotification(handler: Promise<void>, signal?: AbortSignal) {
  if (!signal) return handler;
  let onAbort: () => void;
  const aborted = new Promise<never>((_, reject) => {
    onAbort = () => reject(abortError(signal));
    if (signal.aborted) onAbort();
    else signal.addEventListener("abort", onAbort, { once: true });
  });
  try {
    await Promise.race([handler, aborted]);
  } finally {
    signal.removeEventListener("abort", onAbort!);
  }
}
