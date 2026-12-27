import { createHash } from "node:crypto";
import { constants } from "node:fs";
import { access, readFile, realpath, stat } from "node:fs/promises";
import path from "node:path";
import { Readable } from "node:stream";
import { isDeepStrictEqual, types } from "node:util";

import type { ClientRequest } from "../../../codex-rs/app-server-protocol/schema/typescript/ClientRequest";
import type { InitializeResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/InitializeResponse";
import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";
import type { ServerRequest } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerRequest";
import type { ConfigReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigReadResponse";
import type { HooksListParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/HooksListParams";
import type { HooksListResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/HooksListResponse";
import type { ThreadReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadReadResponse";
import type { ThreadStartResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadStartResponse";
import type { TurnSteerParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/TurnSteerParams";
import type { TurnSteerResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/TurnSteerResponse";
import {
  appServerApiKey,
  authenticateAppServer,
  checkCredentialStore,
  configuredProvider,
  isObject,
  pluginCwdArgs,
  providerKeyConfig,
  providerOverrides,
  requireEphemeralStore,
  needsEnvironmentLogin,
  providerNeedsEnvironmentKey,
  providerUsesAccountAuth,
  workspaceLoginError,
} from "./appServerAuth";
import { AppServerCells } from "./appServerCells";
import {
  AppServerConnection,
  isSteerId,
  type AppServerSession,
  type Message,
  type ThreadResponse,
} from "./appServerConnection";
import { AppServerEvents } from "./appServerEvents";
import { AppServerGoals } from "./appServerGoals";
import { appServerOptions, resumeOverrides, sessionFlags } from "./appServerOptions";
import { canonicalThreadId, resolveThreadId } from "./appServerResume";
import { abortError, appServerOverrides, type CodexCli, readCliOutput } from "./cli";
import { envKey } from "./env";
import { type ThreadEvent, TurnFailedError } from "./events";
import type { TurnTools } from "./functionTools";
import { answerElicitation, cancelElicitation, parseElicitation } from "./mcpElicitation";
import { checkPreToolUseHook } from "./preToolUse";
import type { Input } from "./thread";
import type { StartThreadOptions, ThreadInstructions, ThreadOptions } from "./threadOptions";
import { ToolConfirmation } from "./toolConfirmation";
import {
  cloneTurnNotification,
  isTurnNotification,
  type ActiveTurn,
  type ServerTurnNotification,
  type TurnOptions,
} from "./turnOptions";
import { answerUserInput } from "./userInput";

// Replaced by the npm release build. Source checkouts have no published version.
declare const __CODEX_SDK_VERSION__: string;
export const appServerClientInfo = () => ({
  name: "codex_sdk_ts",
  version: typeof __CODEX_SDK_VERSION__ === "string" ? __CODEX_SDK_VERSION__ : "0.0.0",
});
const invalidConfig = "Invalid configuration. Check config.toml and CLI overrides.";

// Only path settings can change spelling. Compare instructions and other strings literally.
const projectPathSettings = new Set([
  "model_catalog_json",
  "model_instructions_file",
  "experimental_compact_prompt_file",
  "js_repl_node_path",
  "js_repl_node_module_dirs",
  "log_dir",
  "sqlite_home",
  "sandbox_workspace_write.writable_roots",
  "skills.config.path",
  "agents.*.config_file",
]);

function projectLayers({ layers }: ConfigReadResponse) {
  return (layers ?? []).flatMap(({ name, config, disabledReason }) =>
    name.type === "project" && !disabledReason ? [{ folder: name.dotCodexFolder, config }] : [],
  );
}

function defaultModeUserInput({ config }: ConfigReadResponse) {
  const { features } = config;
  if (!features || typeof features !== "object" || !("default_mode_request_user_input" in features))
    return undefined;
  const setting = features.default_mode_request_user_input;
  return (
    setting === true ||
    (!!setting && typeof setting === "object" && "enabled" in setting && setting.enabled === true)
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

    // Nested links can rename each directory separately. Match the deepest
    // verified prefix first and stop where the parents diverge.
    const prefixes = new Map<string, string>();
    let root = path.dirname(folder);
    let resolved = await realpath(root);
    while (root !== resolved) {
      prefixes.set(root, resolved);
      const parent = path.dirname(root);
      if (parent === root || (await realpath(parent)) !== path.dirname(resolved)) break;
      root = parent;
      resolved = path.dirname(resolved);
    }
    const normalize = (value: unknown, field = ""): unknown => {
      if (Array.isArray(value)) return value.map((item) => normalize(item, field));
      if (value && typeof value === "object") {
        return Object.fromEntries(
          Object.entries(value).map(([key, item]) => {
            // A role name is a single key, even when it contains dots.
            const part = field === "agents" ? "*" : key;
            return [key, normalize(item, field ? field + "." + part : part)];
          }),
        );
      }
      if (!projectPathSettings.has(field)) return value;
      if (typeof value !== "string" || path.normalize(value) !== value) return value;
      for (const [prefix, target] of prefixes) {
        if (value === prefix) return target;
        if (value.startsWith(prefix + path.sep))
          return path.join(target, value.slice(prefix.length));
      }
      return value;
    };
    if (!isDeepStrictEqual(normalize(config), normalize(target.config))) return false;
  }
  return true;
}

// serde_json drops a whole line without replying on invalid Unicode or excessive nesting.
export function serializeRequest(message: unknown) {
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

function appServerRequests(
  connection: AppServerConnection,
  finished: () => boolean,
  fail: (error: unknown) => void,
) {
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
    if (finished()) return;
    const line = encode(message);
    if (line) connection.child.stdin.write(line);
  }

  function request(id: string, params: unknown): Promise<unknown> {
    return new Promise((resolve, reject) => {
      if (finished()) throw new Error("App Server closed during initialization");
      pending = { id, resolve, reject };
      send({ method: id, id, params });
    });
  }

  function resolve(message: Extract<Message, { result: unknown }>) {
    if (!pending || message.id !== pending.id) return false;
    pending.resolve(message.result);
    pending = undefined;
    return true;
  }

  function reject(error?: Error) {
    // Use the local request ID. Server diagnostics can include sensitive config.
    pending?.reject(error ?? new Error(`App Server request failed: ${pending.id}`));
    pending = undefined;
  }

  async function initialize() {
    const result = (await request("initialize", {
      clientInfo: appServerClientInfo(),
      capabilities: { experimentalApi: true },
    })) as InitializeResponse;
    connection.stderr = "";
    send({ method: "initialized" });
    return result;
  }

  return { encode, send, request, initialize, resolve, reject };
}

function isInvalidConfigWarning(message: ServerNotification) {
  return (
    message.method === "configWarning" &&
    message.params.summary === "Invalid configuration; using defaults."
  );
}

export function launchError(error: unknown) {
  // Spawn errors can include credentials from the command line.
  const reason = (error as NodeJS.ErrnoException)?.code;
  const failure = new Error(`Failed to start App Server${reason ? ` (${reason})` : ""}`);
  return reason ? Object.assign(failure, { code: reason }) : failure;
}

/** Issue one saved-thread request without starting a turn or taking over a live writer. */
export async function appServerRequest<T>(
  cli: CodexCli,
  method: ClientRequest["method"],
  params: { threadId: string },
): Promise<T> {
  // Local storage operations need no provider login. Only an explicit key
  // should override the saved account, just as on the first launch for a turn.
  const apiKey = cli.options.apiKey ? appServerApiKey(cli.options) : undefined;
  let connection: AppServerConnection;
  try {
    const launch = cli.prepareAppServer(process.cwd(), {});
    connection = new AppServerConnection(cli.startAppServer(launch, apiKey), "");
  } catch (error) {
    throw launchError(error);
  }

  const { send, request, initialize, resolve, reject } = appServerRequests(
    connection,
    () => !connection.open,
    fail,
  );
  let initialized = false;
  function fail(error: unknown) {
    reject(initialized ? undefined : launchError(error));
    void connection.close();
  }

  try {
    let configError: Error | undefined;
    connection.attach((message) => {
      if ("error" in message) {
        reject(configError);
      } else if ("result" in message) {
        resolve(message);
      } else if ("id" in message) {
        send({ id: message.id, error: { code: -32601, message: "Unsupported request" } });
      } else if (isInvalidConfigWarning(message)) {
        configError = new Error(invalidConfig);
      }
    }, fail);
    await initialize();
    initialized = true;
    // Startup warnings follow the initialize reply. Wait for them before login
    // or changing a saved thread with fallback storage settings.
    const settings = (await request("config/read", {
      includeLayers: false,
      excludeOrigins: true,
    })) as ConfigReadResponse;
    if (configError) throw configError;
    if (apiKey) await authenticateAppServer(apiKey, request, settings);
    await cli.closingWriters.get(params.threadId);
    if (cli.idleServers.has(params.threadId)) {
      throw new Error("Call close() on the last thread handle before changing its archive state.");
    }
    return (await request(method, params)) as T;
  } finally {
    await connection.close();
  }
}

/** A command and its unread output belong to the server that started it. */
export async function* runAppServerTurn(
  cli: CodexCli,
  session: AppServerSession,
  requestedThread: string | null,
  thread: ThreadOptions,
  input: Input,
  turn: TurnOptions,
  tools: TurnTools,
  isolation?: StartThreadOptions["isolatedDynamicTools"],
  streamClosed?: AbortSignal,
  instructions?: ThreadInstructions,
): AsyncGenerator<ThreadEvent> {
  const { signal, toolConfirmation, onUserInput } = turn;
  if (signal?.aborted) throw abortError(signal);
  if (toolConfirmation !== undefined && requestedThread !== null)
    throw new Error("Tool confirmation requires a new ephemeral thread");
  if (toolConfirmation !== undefined && isolation)
    throw new Error("toolConfirmation cannot be combined with isolatedDynamicTools");
  // Hook names do not distinguish host functions from built-ins such as Bash.
  if (toolConfirmation !== undefined && tools.definitions.length)
    throw new Error("Tool confirmation cannot be combined with host functions");
  if (isolation && !tools.definitions.length) {
    throw new Error("isolatedDynamicTools requires at least one app tool");
  }
  if (onUserInput !== undefined && typeof onUserInput !== "function") {
    throw new TypeError("onUserInput must be a function");
  }
  const requiredHook = cli.options.requiredPreToolUseHook;
  if (toolConfirmation !== undefined && requiredHook) {
    throw new Error(
      "Cannot use requiredPreToolUseHook with toolConfirmation. Tool confirmation requires its own hook exclusively.",
    );
  }
  if (isolation && requiredHook) {
    throw new Error(
      "Cannot use requiredPreToolUseHook with isolatedDynamicTools. Isolated jobs only load managed hooks.",
    );
  }
  // Inspection must not look up a saved thread or claim an idle server.
  if (requiredHook && !requiredHook.pin) requestedThread = null;
  const generation = session.generation;
  const options = await appServerOptions(
    input,
    thread,
    turn,
    cli.options.env,
    isolation,
    instructions,
  );
  const launch = cli.prepareAppServer(options.cwd, options.config, options.serverCwd);
  const explicitKey = cli.options.apiKey;
  const apiKey = appServerApiKey({ apiKey: explicitKey, env: launch.env });
  if (signal?.aborted) throw abortError(signal);
  if (streamClosed?.aborted) return;
  // Compare the actual launch inputs without retaining a second copy of the credentials.
  const settings = createHash("sha256")
    .update(
      JSON.stringify([
        launch,
        [...options.launcherProjects],
        explicitKey,
        options.cwd, // threadSource is used only at creation, never on resume.
        options.resumeParams,
        [...new Set(options.directories)],
      ]),
    )
    .digest("hex");
  const context = {
    cli,
    session,
    generation,
    requestedThread,
    thread,
    turn,
    tools,
    options,
    launch,
    connect,
    requiredHook,
    streamClosed,
  };
  const idle = session.find(
    requestedThread && (canonicalThreadId(requestedThread) ?? requestedThread),
  );
  if (idle) {
    if (idle.settings === settings) {
      yield* runConnection(context, idle, {});
      return;
    }
    // A replacement server cannot resume until the old writer releases its lock.
    await idle.close();
    if (streamClosed?.aborted) return;
    if (signal?.aborted) throw abortError(signal);
  }

  // Verify each child from its first message, including lookups and login restarts.
  function connect(
    input: typeof launch,
    key?: string,
    source?: "environment",
    pluginArgs?: string[],
  ) {
    const confirmation =
      toolConfirmation === undefined
        ? undefined
        : new ToolConfirmation(toolConfirmation, options.cwd);
    const child = cli.startAppServer(
      input,
      key,
      source,
      confirmation?.checkEnvironment,
      pluginArgs,
    );
    return new AppServerConnection(child, settings, confirmation);
  }

  let restart: Restart | undefined;
  // Restore shared projects before checking the saved provider's login or pinning plugin paths.
  for (;;) {
    if (signal?.aborted) throw abortError(signal);
    const useEnvironment = restart && "deferLogin" in restart;
    const pluginArgs = restart && "pluginArgs" in restart ? restart.pluginArgs : undefined;
    const key = explicitKey || useEnvironment ? apiKey : undefined;
    const provider = restart && "checkProvider" in restart ? restart.checkProvider : undefined;
    const effectiveLaunch = {
      ...launch,
      overrides: appServerOverrides(launch.overrides, options.launcherProjects, provider),
    };
    const next: Restart | AppServerConnection | undefined = yield* runConnection(
      context,
      connect(effectiveLaunch, key, useEnvironment ? "environment" : undefined, pluginArgs),
      {
        apiKey: key,
        checkEnvironment: !useEnvironment && !pluginArgs && apiKey ? launch.env : undefined,
        restart,
      },
    );
    if (!next || streamClosed?.aborted) return;
    if (next instanceof AppServerConnection) {
      if (signal?.aborted) throw abortError(signal);
      // While the lookup server closed another handle could have taken this writer.
      if (session.find(next.thread!.thread.id) !== next)
        throw new Error("Thread is no longer idle");
      yield* runConnection(context, next, {});
      return;
    }
    if ("sharedProjects" in next) {
      for (const dir of next.sharedProjects) options.launcherProjects.delete(dir);
    }
    restart = next;
  }
}

type CatalogMode = { slug: string; tool_mode?: string };

type Catalog = {
  models: CatalogMode[];
  fetched_at?: string;
  client_version?: string;
  identity?: string;
};

function catalogModes({ models }: Catalog): CatalogMode[] {
  return models
    .map(({ slug, tool_mode }) => ({ slug, tool_mode }))
    .sort((a, b) => b.slug.length - a.slug.length);
}

function codeMode(models: CatalogMode[] | undefined, model: string) {
  // Match models-manager's longest prefix, retrying a single provider namespace.
  const match = (name?: string) => models?.find(({ slug }) => name?.startsWith(slug));
  const suffix = /^[\w-]+\/([^/]+)$/.exec(model)?.[1];
  const mode = (match(model) ?? match(suffix))?.tool_mode;
  if (mode === "direct") return false;
  if (mode === "code_mode" || mode === "code_mode_only") return true;
}

async function fileCatalog(
  file: string,
  signal?: AbortSignal,
  startedAt?: number,
  remote?: { version?: string },
) {
  try {
    if (!path.isAbsolute(file) || !(await stat(file)).isFile()) return;
    const catalog: Catalog = JSON.parse(await readFile(file, { encoding: "utf8", signal }));
    if (startedAt !== undefined) {
      const fetched = Date.parse(catalog.fetched_at ?? "");
      if (!(fetched >= startedAt - 300_000)) return;
      // The CLI can reuse a fresh, scoped cache without rewriting it. A read-only
      // file can still describe another provider after a successful refresh.
      if (remote && fetched < startedAt) {
        if (!catalog.identity || !remote.version || catalog.client_version !== remote.version)
          return;
        await access(file, constants.W_OK);
      }
    }
    return catalogModes(catalog);
  } catch {
    // App Server owns catalog errors and may already have loaded a replaced file.
  }
}

const bundled = new WeakMap<CodexCli, { settings: string; modes: CatalogMode[] }>();

// model/list omits tool_mode. Ask the same CLI for its offline catalog without
// forwarding the caller's credentials, config overrides or startup scripts.
async function bundledCatalog(
  cli: CodexCli,
  settings: string,
  { executable, env, cwd }: TurnContext["launch"],
  codexHome: string,
  signal?: AbortSignal,
) {
  const cached = bundled.get(cli);
  if (cached?.settings === settings) return cached.modes;
  try {
    const catalogEnv: Record<string, string> = { CODEX_HOME: codexHome };
    const searchPath = env[envKey(env, "PATH")];
    if (searchPath !== undefined) catalogEnv.PATH = searchPath;
    const stdout = await readCliOutput(executable, ["debug", "models", "--bundled"], {
      cwd,
      env: catalogEnv,
      signal,
      timeout: 2000,
      maxBuffer: 8 * 1024 * 1024,
    });
    const modes = catalogModes(JSON.parse(stdout));
    bundled.set(cli, { settings, modes });
    return modes;
  } catch {
    // Older launchers may not support this optional diagnostic.
  }
}

type TurnContext = {
  session: AppServerSession;
  streamClosed?: AbortSignal;
  generation: number;
  cli: CodexCli;
  launch: ReturnType<CodexCli["prepareAppServer"]>;
  connect(launch: TurnContext["launch"], key?: string, source?: "environment"): AppServerConnection;
  requestedThread: string | null;
  thread: ThreadOptions;
  turn: TurnOptions;
  tools: TurnTools;
  options: Awaited<ReturnType<typeof appServerOptions>>;
  requiredHook: CodexCli["options"]["requiredPreToolUseHook"];
};

type Restart = { resumeId: string | null; directory: string } & (
  | { sharedProjects: string[] }
  | { checkProvider: string }
  | { deferLogin: boolean; pluginArgs?: string[] }
  | { pluginArgs: string[] }
);

async function* runConnection(
  context: TurnContext,
  connection: AppServerConnection,
  {
    apiKey,
    checkEnvironment,
    restart,
    lookup,
  }: {
    apiKey?: string;
    checkEnvironment?: NodeJS.ProcessEnv;
    restart?: Restart;
    lookup?: { codexHome: string; configs: Map<string, ConfigReadResponse> };
  },
): AsyncGenerator<ThreadEvent, Restart | AppServerConnection | undefined> {
  const {
    cli,
    session,
    generation,
    requestedThread,
    thread,
    turn,
    tools,
    options,
    launch,
    requiredHook,
    streamClosed,
  } = context;
  const { signal, onTurnStarted, onUserInput, onMcpElicitation } = turn;
  // Closing the stream or losing the turn server must also stop its lookups.
  const lookupController =
    streamClosed || options.linkedCheckout ? new AbortController() : undefined;
  const lookupSignal = lookupController?.signal ?? signal;
  let lookupClosed: Promise<void> | undefined;
  const { cwd, startParams, resumeParams, turnParams, onNotification } = options;
  let retry: Restart | AppServerConnection | undefined;
  const { child, lines, closed, confirmation } = connection;
  const reusing = !!connection.thread;
  let initialized = reusing;
  let started = false;
  let finished = false;
  let terminalError: Error | undefined;
  // Keep RPC replies independent of iteration, but pause input if the consumer falls behind.
  const events = new Readable({
    objectMode: true,
    read() {
      if (!finished) lines.resume();
    },
  });
  function enqueue(event: ThreadEvent | ServerTurnNotification) {
    // A reader or notification handler may itself be awaiting a steering reply.
    if (!events.push(event) && !goals?.waiting && !pendingSteers.size) lines.pause();
  }
  const startupWarnings: ThreadEvent[] = [];
  let brokenRules: string | undefined;
  const rulesError = "Error loading rules. Fix the custom command rules before running a turn.";
  const adapter = new AppServerEvents();
  const cells = new AppServerCells(connection.cells, tools.keys());
  const callbacks = new Map<string, { turnId: string; controller: AbortController }>();
  type ToolCall = Extract<ServerRequest, { method: "item/tool/call" }>;
  const beforeWait: ToolCall[] = [];
  type Prompt = Extract<
    ServerRequest,
    { method: "item/tool/requestUserInput" | "mcpServer/elicitation/request" }
  >;
  const pendingRequests = new Map<ServerRequest["id"], AbortController>();
  const beforeTurnReply: (ServerNotification | ToolCall | Prompt)[] = [];
  let threadId: string | null = null;
  let writableRoots: string[] | undefined;
  let turnId: string | undefined;
  let turnAnnounced = false;
  let goals: AppServerGoals | undefined;
  // Keep each call until its tool result arrives, even if the process exits first.
  const commands = new Map<string, string | null>();
  let retain = reusing;
  let resumedCodeMode = false;
  let resumedTools = false;
  let catalogHome: string | undefined;
  let remoteCatalog: { version?: string } | undefined;
  let catalogFile: string | undefined;
  const startedAt = Date.now();
  // An idle writer stays with its previous handle until the new prompt passes validation.
  let released = reusing;
  let restoreIdle: (() => boolean) | undefined;
  let registrationTimeout: NodeJS.Timeout | undefined;
  let finalEvent: ThreadEvent | ServerTurnNotification | undefined;
  let interruption: Promise<void> | undefined;
  const { encode, send, request, initialize, resolve, reject } = appServerRequests(
    connection,
    () => finished,
    fail,
  );

  let activeTurn: ActiveTurn | undefined;
  const pendingSteers = new Map<
    string,
    { resolve: (value: TurnSteerResponse) => void; reject: (err: Error) => void }
  >();

  function activate(threadId: string, turnId: string) {
    if (!onTurnStarted || activeTurn) return;
    function checkActive() {
      if (activeTurn !== handle || signal?.aborted || streamClosed?.aborted)
        throw new Error("Turn is no longer active");
    }
    const handle: ActiveTurn = {
      threadId,
      turnId,
      async steer(input) {
        // Abort listeners can run before the SDK, and input accessors can cancel the turn.
        checkActive();
        const params: TurnSteerParams = {
          threadId,
          expectedTurnId: turnId,
          input: options.steerInput(input),
        };
        const id = `turn/steer/${connection.nextSteerId++}`;
        // A malformed correction must not end the turn.
        const line = serializeRequest({ method: "turn/steer", id, params }) + "\n";
        checkActive();
        const result = await new Promise<TurnSteerResponse>((resolve, reject) => {
          pendingSteers.set(id, { resolve, reject });
          child.stdin.write(line);
          lines.resume();
        });
        if (result?.turnId !== turnId) throw new Error("turn/steer returned an unexpected turn ID");
      },
    };
    activeTurn = handle;
    // Report every accepted start, even if the same batch also ends the turn.
    void Promise.resolve()
      .then(() => onTurnStarted(handle))
      .catch((error) => {
        if (activeTurn === handle)
          finish(error instanceof Error ? error : new Error("Turn start handler failed"), true);
      });
  }

  function endTurn(error?: Error) {
    activeTurn = undefined;
    for (const rpc of pendingSteers.values())
      rpc.reject(error ?? new Error("Turn is no longer active"));
    pendingSteers.clear();
  }

  function finishCancellation() {
    finish(signal?.aborted ? abortError(signal) : undefined, true);
  }

  function cancel() {
    if (!finished && restoreIdle && (signal?.aborted || streamClosed?.aborted)) {
      // A pending resume can still replace the grants. Drain its reply before
      // handing the writer back, with the same grace period as an interrupt.
      registrationTimeout ??= setTimeout(finishCancellation, 2000).unref();
      return;
    }
    finishCancellation();
  }

  function rejectTool(id: ToolCall["id"]) {
    send({ id, error: { code: -32602, message: "Tool request outside the active turn" } });
  }

  function cancelCallbacks() {
    for (const { id } of beforeWait.splice(0)) rejectTool(id);
    for (const callback of callbacks.values()) callback.controller.abort();
    callbacks.clear();
    for (const callback of pendingRequests.values()) callback.abort();
    pendingRequests.clear();
  }

  function release() {
    if (released) return true;
    if (confirmation || !retain || !connection.open) return false;
    if (
      startParams.isolatedDynamicTools ||
      generation !== session.generation ||
      session.threadId !== threadId
    ) {
      session.shutdown(connection);
      return false;
    }
    session.keep(connection);
    released = true;
    return true;
  }

  function finish(error?: Error, interrupt = false) {
    if (finished) return;
    clearTimeout(registrationTimeout);
    signal?.removeEventListener("abort", cancel);
    streamClosed?.removeEventListener("abort", cancel);
    // Revoking confirmation can synchronously invoke the caller's abort listeners.
    endTurn(error);
    confirmation?.stop();
    if (interrupt && started && !goals?.waiting && child.stdin.writable) {
      // An interrupt can be sent after this consumer has stopped reading.
      const interruptTurn = (id: string) => {
        const line = encode({
          id: "turn/interrupt",
          method: "turn/interrupt",
          params: { threadId, turnId: id },
        });
        if (line) child.stdin.write(line);
      };
      // A steer can resume a paused reader before buffered tool calls reach the handler.
      if (
        !confirmation &&
        (retain ||
          commands.size ||
          lines.isPaused() ||
          lines.readableLength > 0 ||
          beforeTurnReply.length)
      ) {
        interruption = connection
          .waitForInterrupt(
            turnId,
            turnAnnounced,
            beforeTurnReply,
            interruptTurn,
            trackTools,
            resumedTools,
          )
          .then(async (idle) => {
            // The interrupt can be acknowledged before a command reports its session ID.
            if (commands.size) retain = true;
            if (!idle || !release()) await connection.close();
          });
      } else interruptTurn(turnId ?? "");
    }
    cancelCallbacks();
    finished = true;
    lookupController?.abort();
    goals?.close();
    reject(error ?? new Error("App Server closed"));
    // Destroying a Readable drops unread items. Only the caller can discard
    // accepted events. Server errors follow the last event in the queue.
    if (interrupt && error) events.destroy(error);
    else {
      terminalError = error;
      events.push(null);
    }
    if (!interruption && (confirmation || !retain || (started && (error || interrupt))))
      session.shutdown(connection);
  }

  function fail(error: unknown) {
    if (registrationTimeout) return finishCancellation();
    // A launcher's native spawn errors can come from a different JavaScript realm.
    finish(types.isNativeError(error) ? error : new Error("App Server failed"));
  }

  async function checkHook(params: HooksListParams) {
    const result = (await request("hooks/list", params)) as HooksListResponse;
    checkPreToolUseHook(requiredHook!, result);
  }

  function rejectRegistration(error?: Error) {
    if (restoreIdle) {
      released = restoreIdle();
      retain = released;
      restoreIdle = undefined;
    }
    if (error) fail(error);
    else finishCancellation();
  }

  function readConfig(cwd: string, includeLayers = true) {
    return request("config/read", {
      cwd,
      includeLayers,
      excludeOrigins: true,
    }) as Promise<ConfigReadResponse>;
  }

  // A title or alternate UUID spelling can resolve to a known thread.
  // Check the saved definitions before claiming any tools on that thread.
  function checkResolvedTools(id: string) {
    if (!tools.registered && tools.definitions.length) {
      const known = cli.toolDefinitions.get(id);
      if (known) tools.checkDefinitions(known);
    }
  }

  function resumeThreadParams(threadId: string) {
    return {
      threadId,
      excludeTurns: true,
      // Even an empty list lets us tell whether a retained server requires later claims.
      dynamicToolRegistrations: tools.registrations,
    };
  }

  async function start() {
    const { codexHome, userAgent } = await initialize();
    initialized = true;
    if (confirmation) await confirmation.isolate(request);
    if (lookup) {
      if (!codexHome || codexHome !== lookup.codexHome) throw new Error(invalidConfig);
      for (const dir of new Set([cwd, resumeParams.cwd ?? cwd])) {
        lookup.configs.set(dir, await readConfig(dir));
      }
      // hooks/list uses this child's launch flags. The turn server can still
      // be hiding hooks shared with the main checkout until thread/start.
      if (confirmation) await confirmation.verify(request);
      finish();
      return;
    }
    const resumeId = restart
      ? restart.resumeId
      : await resolveThreadId(requestedThread, cwd, request);
    threadId = resumeId;
    if (resumeId) checkResolvedTools(resumeId);
    // The last stream can still be paused at turn.completed while its server exits.
    if (resumeId) await cli.closingWriters.get(resumeId);
    // A title must be resolved on the server before we can find its idle writer.
    const held = resumeId && resumeId !== requestedThread && session.find(resumeId);
    if (held) {
      if (held.settings === connection.settings) {
        retry = held;
        finish();
        return;
      }
      await held.close();
    }
    // The thread starts in the physical cwd. Resolve caller-supplied roots
    // against the logical path even on the first turn through a symlink.
    const logicalCwd = resumeParams.cwd;
    const linkedDirectory = logicalCwd != null && logicalCwd !== cwd;
    const checkTrust = !resumeId && !!startParams.cwd && thread.sandboxMode !== "read-only";
    const includeLayers =
      !!confirmation ||
      resumeId !== null ||
      linkedDirectory ||
      checkTrust ||
      options.launcherProjects.size > 0;
    let overrides: typeof resumeParams = {};
    const followUpModel = session.hasStarted && !options.modelReasoningEffort && resumeParams.model;
    let savedModel: string | null | undefined;
    // Check the restored project's credential store before login. A second
    // resume just to discover that path would also start MCP servers twice.
    const deferredKey =
      restart && "deferLogin" in restart && restart.deferLogin ? apiKey : undefined;
    if (apiKey || checkEnvironment || includeLayers || onUserInput) {
      let directory = restart?.directory ?? resumeParams.cwd ?? cwd;
      let savedProvider: string | undefined;
      if (resumeId) {
        const saved = (await request("thread/read", {
          threadId: resumeId,
          includeTurns: false,
        })) as ThreadReadResponse;
        savedProvider = saved.thread.modelProvider;
        savedModel = saved.thread.model;
        if (!thread.workingDirectory && !restart) directory = saved.thread.cwd;
      }

      const current = await readConfig(directory, includeLayers || !!apiKey);
      let settings = current;
      let physical = !resumeId && linkedDirectory ? await readConfig(cwd) : settings;
      // Ignoring a shared folder could disable the thread's command rules.
      const sharedProjects = options.sharedProjects(settings, physical);
      if (sharedProjects.length) {
        retry = { resumeId, directory, sharedProjects };
        finish();
        return;
      }
      const linked = options.linkedCheckout && options.launcherProjects.size > 0;
      let worktree: Map<string, ConfigReadResponse> | undefined;
      // A linked checkout can inherit trust from the folder hidden at startup.
      // Ask Rust to resolve any affected project layers without the synthetic
      // flags and check any shared hooks. Keep logins and turns in the caller.
      if (
        linked &&
        (confirmation ||
          launch.overrides.some((flag) => /^\s*projects(?:\.|\s*=)/.test(flag)) ||
          (checkTrust &&
            (thread.sandboxMode ||
              physical.config.default_permissions ||
              physical.config.sandbox_mode)) ||
          [settings, physical].some(({ layers }) =>
            layers?.some(({ name, disabledReason }) => name.type === "project" && disabledReason),
          ))
      ) {
        let flags = sessionFlags(current.layers);
        // config/read resolves CLI paths against the requested directory. SQLite
        // and its logs must stay in the original server's startup directory.
        if (flags?.sqlite_home || flags?.log_dir) {
          const startup = sessionFlags((await readConfig(launch.cwd)).layers);
          flags = { ...flags, sqlite_home: startup?.sqlite_home, log_dir: startup?.log_dir };
        }
        const lookup = await cli.worktreeLookup(launch, flags, lookupSignal);
        if (signal?.aborted) throw abortError(signal);
        if (finished || streamClosed?.aborted) return;
        worktree = new Map();
        const reader = context.connect(lookup, apiKey);
        lookupClosed = reader.closed;
        await runConnection({ ...context, streamClosed: lookupSignal }, reader, {
          lookup: { codexHome, configs: worktree },
        }).next();
        if (finished) return;
        settings = worktree.get(directory)!;
        physical = !resumeId && linkedDirectory ? worktree.get(cwd)! : settings;
      }
      if (!resumeId && linkedDirectory) {
        // Refuse to run under another project's policy when resolving a symlink.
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
          // Resumes omit raw exec calls, so the first cell can run without a notification.
          const { features, model_catalog_json: catalog } = settings.config;
          if (features && typeof features === "object" && !Array.isArray(features)) {
            resumedCodeMode = [features.code_mode, features.code_mode_only].some(
              (mode) =>
                mode === true ||
                (mode && typeof mode === "object" && "enabled" in mode && mode.enabled === true),
            );
          }
          if (typeof catalog === "string") catalogFile = catalog;
          else if (!resumedCodeMode && !tools.definitions.length) {
            catalogHome = codexHome;
            if (providerOverrides(settings.config, savedProvider)?.model_catalog_url) {
              remoteCatalog = { version: userAgent?.match(/^[^/]+\/(\d+\.\d+\.\d+)/)?.[1] };
            }
          }
          // Repeating the provider, model or effort can reset other saved settings.
          if (overrides.modelProvider === savedProvider) delete overrides.modelProvider;
          if (overrides.model === savedModel) delete overrides.model;
          if (overrides.config?.model_reasoning_effort && savedModel)
            overrides.model ??= savedModel;
          writableRoots = resolved.writableRoots;
        } else if (resolved.writableRoots) {
          // Correct a symlink-relative root before the server grants the physical sibling.
          (startParams.config ??= {})["sandbox_workspace_write.writable_roots"] =
            resolved.writableRoots;
        }
      }
      // Saving the link on turn/start would restart local stdio servers under that link.
      // Pin their default cwd to the verified checkout, keeping CLI flags and literal server names.
      const servers = physical.config.mcp_servers;
      // Confirmation stays in the physical cwd and never saves the link. Its registration
      // must not compete with a whole-table override for mcp_servers.
      if (!resumeId && linkedDirectory && !confirmation && isObject(servers)) {
        const flags = physical.layers?.find(({ name }) => name.type === "sessionFlags")?.config;
        const entries = isObject(flags) && isObject(flags.mcp_servers) ? flags.mcp_servers : {};
        const pinned = Object.entries(servers).flatMap(([name, server]) => {
          if (!isObject(server) || !server.command || server.enabled === false) return [];
          if (server.cwd != null || (server.environment_id ?? "local") !== "local") return [];
          const entry = entries[name];
          return [[name, { ...(isObject(entry) ? entry : {}), cwd }]];
        });
        if (pinned.length) {
          (startParams.config ??= {}).mcp_servers = { ...entries, ...Object.fromEntries(pinned) };
        }
      }
      if (linked) {
        // Replace only the synthetic CLI trust settings. Rust validates both
        // worktree pointers and reapplies the user's trust at start or resume.
        const params = resumeId ? overrides : startParams;
        (params.config ??= {}).projects = worktree
          ? (sessionFlags(settings.layers)?.projects ?? {})
          : {};
      }
      // Plugin servers take their launch cwd from the process, not thread/start.
      // Pin only the transport so turn/start can save the link for a fresh resume.
      const pluginArgs =
        (!restart || "sharedProjects" in restart) && !resumeId && linkedDirectory && !confirmation
          ? await pluginCwdArgs(physical.config, codexHome, cwd)
          : undefined;
      if (checkTrust) await options.preserveTrust(physical);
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
        let needsKey = false;
        if (apiKey) {
          needsKey = await providerNeedsEnvironmentKey(
            provider,
            apiKey,
            checkEnvironment,
            settings,
            options.serverCwd,
            {
              codexHome,
              read: cli.mcpServerLookup(launch, apiKey, directory, lookupSignal),
            },
          );
        } else if (providerUsesAccountAuth(provider)) {
          needsKey = await needsEnvironmentLogin(request, codexHome, cwd, directory, worktree);
          if (
            !needsKey &&
            savedProvider &&
            (savedProvider === "openai" || provider?.requires_openai_auth === true)
          ) {
            // Both account RPCs hide the saved login on a provider that needs
            // no auth. Check once with the saved provider in the original store.
            if (restart && "checkProvider" in restart) throw workspaceLoginError();
            retry = { resumeId, directory, checkProvider: savedProvider };
            finish();
            return;
          }
        }
        if (needsKey) {
          if (apiKey) {
            requireEphemeralStore(current);
            requireEphemeralStore(settings);
          }
          // The replacement server masks the caller's store with its own
          // ephemeral flag. Decide now, using this launch's original key source.
          const deferLogin =
            !apiKey &&
            resumeId !== null &&
            !logicalCwd &&
            checkCredentialStore(settings, "sessionFlags") === undefined;
          retry = { resumeId, directory, deferLogin, pluginArgs };
          finish();
          return;
        }
        const providers = apiKey && providerKeyConfig(settings, savedProvider, apiKey);
        if (providers) {
          const params = resumeId ? overrides : startParams;
          (params.config ??= {}).model_providers = providers;
        }
      }
      // Pinning a plugin alone must not expose a login key to the child.
      if (pluginArgs?.length) {
        retry = { resumeId, directory, pluginArgs };
        finish();
        return;
      }
      if (apiKey && !deferredKey) await authenticateAppServer(apiKey, request, current);
      // Default mode can only be configured at startup or on a fresh resume.
      // Keep explicit project settings and the other thread overrides intact.
      if (onUserInput && defaultModeUserInput(settings) === undefined) {
        const params = resumeId ? overrides : startParams;
        (params.config ??= {})["features.default_mode_request_user_input"] = true;
      }
      if (confirmation) {
        startParams.ephemeral = true;
        startParams.config = {
          ...startParams.config,
          ...(await confirmation.prepare(request, physical)),
        };
      }
    }
    // Inspection must never create or resume a thread, even for a trusted hook.
    if (requiredHook && !requiredHook.pin) {
      await checkHook({ cwds: [cwd] });
      return;
    }
    if (resumeId !== null) {
      connection.cells.resumedTurns = new Map();
      const params = { ...overrides, ...resumeParams, ...resumeThreadParams(resumeId) };
      // Repeating the thread's model on a follow-up resets its saved effort to the current default.
      if (followUpModel && followUpModel === savedModel && !params.config?.model_reasoning_effort)
        delete params.model;
      const enabledQuestions = params.config?.["features.default_mode_request_user_input"] === true;
      const restoreRoots = Boolean(writableRoots?.length || deferredKey);
      if (!resumeParams.cwd && (restoreRoots || enabledQuestions)) {
        // thread/read canonicalizes symlinks. Only thread/resume returns the logical cwd.
        // Let the server resolve the launch flags there before replacing saved roots.
        if (restoreRoots) delete params.config?.["sandbox_workspace_write.writable_roots"];
        const result = (await request("thread/resume", params)) as ThreadResponse;
        if (!result.cwd) throw new Error("App Server did not return the saved working directory.");
        const restored = await readConfig(result.cwd);
        if (enabledQuestions && defaultModeUserInput(restored) === false) {
          throw new Error(
            "The saved project disables questions in Default mode. Pass its path as workingDirectory to resume with its settings.",
          );
        }
        if (deferredKey) {
          checkCredentialStore(restored, "project");
          await authenticateAppServer(deferredKey, request, restored);
        }
        if (!result.activePermissionProfile && writableRoots?.length) {
          writableRoots = resumeOverrides(restored, thread.sandboxMode).writableRoots;
        }
        await startTurn(result);
      } else {
        send({ id: "thread/resume", method: "thread/resume", params });
      }
    } else {
      send({
        id: "thread/start",
        method: "thread/start",
        params: {
          ...startParams,
          disableImplicitProjectTrust: startParams.cwd ? true : undefined,
          experimentalRawEvents: true,
          dynamicTools: tools.definitions.length ? tools.definitions : undefined,
        },
      });
    }
  }

  // The launcher loads its own project first. On resume only the reply identifies
  // the saved directory, and thread/start can deduplicate a shared rule warning.
  async function checkRuleSource(folder: string, directory: string) {
    if (!directory || directory === options.serverCwd) throw new Error(rulesError);
    const caller = await readConfig(options.serverCwd);
    if (
      !caller.layers?.some(
        ({ name, disabledReason }) =>
          !disabledReason && name.type === "project" && name.dotCodexFolder === folder,
      )
    )
      throw new Error(rulesError);

    const active = await readConfig(directory);
    if (!active.layers?.length) throw new Error(rulesError);
    const origin = await realpath(folder);
    for (const { name, disabledReason } of active.layers) {
      if (disabledReason) continue;
      if (name.type === "project" || name.type === "user") {
        const root = name.type === "project" ? name.dotCodexFolder : path.dirname(name.file);
        if ((await realpath(root)) === origin) throw new Error(rulesError);
      } else if ("file" in name && path.dirname(name.file) === folder) {
        throw new Error(rulesError);
      }
    }
  }

  async function checkTurnSettings({ cwd, model }: ThreadResponse) {
    if (brokenRules) await checkRuleSource(brokenRules, cwd);
    if (!model || finished) return;
    if (catalogFile) {
      // An explicit model mode takes precedence over both feature flags.
      resumedCodeMode =
        codeMode(await fileCatalog(catalogFile, lookupSignal), model) ?? resumedCodeMode;
    } else if (catalogHome) {
      const remote = await fileCatalog(
        path.join(catalogHome, "models_cache.json"),
        lookupSignal,
        startedAt,
        remoteCatalog,
      );
      if (finished || signal?.aborted) return;
      // A resume omits raw cells. If the active catalog or the launcher's
      // bundled diagnostic is unavailable, keep the writer until close().
      const remoteMode = codeMode(remote, model);
      if (remoteMode || (remoteCatalog && remoteMode === undefined)) {
        resumedCodeMode = true;
        return;
      }
      const bundled = await bundledCatalog(
        cli,
        connection.settings,
        launch,
        catalogHome,
        lookupSignal,
      );
      resumedCodeMode = !bundled || codeMode(bundled, model) === true;
    }
  }

  function rememberThread(
    result: ThreadResponse,
    runtimeWorkspaceRoots = result.runtimeWorkspaceRoots,
  ) {
    connection.thread = {
      thread: { id: result.thread.id },
      dynamicToolRegistrations: result.dynamicToolRegistrations,
      cwd: result.cwd,
      activePermissionProfile: result.activePermissionProfile,
      sandbox: result.sandbox,
      runtimeWorkspaceRoots,
      collaborationMode: result.collaborationMode,
    };
  }

  // Keep normal startup synchronous. The next line in the same stdout chunk
  // can already contain a notification belonging to the new thread.
  async function startTurn(result: ThreadResponse) {
    // Older servers can ignore experimental fields. Never send the prompt without confirmation.
    if (
      startParams.isolatedDynamicTools &&
      (result.isolatedDynamicTools !== true ||
        result.thread.ephemeral !== true ||
        !Array.isArray(result.thread.environments) ||
        result.thread.environments.length !== 0 ||
        !Array.isArray(result.instructionSources) ||
        result.instructionSources.length !== 0)
    ) {
      throw new Error(
        "App Server did not confirm isolatedDynamicTools. Check your Codex CLI version.",
      );
    }
    threadId = result.thread.id;
    if (typeof threadId !== "string" || !threadId) throw new Error("Missing App Server thread ID");
    const checkedRules = brokenRules;
    if (brokenRules || (result.model && (catalogHome || catalogFile))) {
      await checkTurnSettings(result);
      if (finished) return;
    }
    const cached = result === connection.thread;
    if (cached) checkResolvedTools(threadId);
    // thread/start grants the initial catalog. Older servers omit grants on resume.
    const grants = result.dynamicToolRegistrations;
    const missing =
      grants &&
      tools.registrations.find(
        ({ name, namespace }) =>
          !grants.some(
            (grant) =>
              grant.name === name &&
              (grant.namespace ?? undefined) === namespace &&
              !grant.unavailableOnThread,
          ),
      );
    if (missing && !cached) {
      const label = missing.namespace ? `${missing.namespace}.${missing.name}` : missing.name;
      return rejectRegistration(
        new Error(`App Server did not grant tool "${label}" on this thread.`),
      );
    }
    // Named profiles ignore legacy writable_roots, including on a fresh resume.
    const replacementRoots =
      writableRoots && !result.activePermissionProfile ? [result.cwd, ...writableRoots] : undefined;
    const params = turnParams(result.runtimeWorkspaceRoots, result.sandbox, replacementRoots);
    const line = encode({
      id: "turn/start",
      method: "turn/start",
      params: { ...params, threadId },
    });
    if (!line || finished) return;
    if (signal?.aborted) return fail(abortError(signal));
    if (streamClosed?.aborted) return cancel();
    if (missing) {
      // Validate both requests before borrowing the writer that holds commands and cells.
      const registration = encode({
        id: "thread/resume",
        method: "thread/resume",
        params: resumeThreadParams(threadId),
      });
      if (!registration || finished) return;
      if (signal?.aborted) return fail(abortError(signal));
      if (streamClosed?.aborted) return cancel();
      restoreIdle = session.captureIdleOwner(threadId);
      attach();
      // Until the reply arrives we cannot safely reuse the previous grants.
      retain = false;
      child.stdin.write(registration);
      return;
    }
    // A registration may have refreshed both the tool grants and the loaded hooks.
    // Check the resulting thread once, before sending the prompt.
    const restoreOwner = requiredHook && cached ? session.captureIdleOwner(threadId) : restoreIdle;
    if (cached) attach();
    restoreIdle = undefined;
    if (requiredHook) {
      // Never put a writer with a pending hook reply or a rules failure back into service.
      retain = false;
      try {
        await checkHook({ threadId });
      } catch (error) {
        if (!finished && !brokenRules && restoreOwner) {
          released = restoreOwner();
          retain = released;
        }
        return fail(error);
      }
      if (finished) return;
    }
    // A rules warning may arrive while reading the model catalog or checking the hook.
    if (brokenRules && !checkedRules) {
      await checkRuleSource(brokenRules, result.cwd);
      if (finished) return;
    }
    retain = reusing;
    rememberThread(result, params.runtimeWorkspaceRoots);
    goals = new AppServerGoals(
      (error) => {
        if (error) enqueue(adapter.warning(error.message));
        finish(error);
      },
      !startParams.isolatedDynamicTools &&
        !params.outputSchema &&
        result.collaborationMode?.mode !== "plan",
      onNotification ? enqueue : undefined,
    );
    started = true;
    resumedTools = !!connection.cells.resumedTurns && tools.definitions.length > 0;
    retain ||= resumedCodeMode || resumedTools;
    enqueue({ type: "thread.started", thread_id: threadId });
    for (const warning of startupWarnings) enqueue(warning);
    startupWarnings.length = 0;
    child.stdin.write(line);
  }

  function dispatchTool(call: ToolCall) {
    const { id, params } = call;
    const allowed =
      started &&
      !goals?.waiting &&
      params.threadId === threadId &&
      (params.turnId === turnId || cells.accept(params));
    if (allowed === "pending") {
      beforeWait.push(call);
      return;
    }
    if (!allowed) return rejectTool(id);
    // Code Mode can be waiting for multiple calls. Reply to each by RPC ID,
    // even when the callbacks finish in a different order.
    if (callbacks.has(params.callId)) {
      send({ id, error: { code: -32602, message: "Duplicate tool call ID" } });
      return;
    }
    const callback = new AbortController();
    callbacks.set(params.callId, { turnId: params.turnId, controller: callback });
    // Finish replaying early notifications before entering host code. A later
    // notification in that same batch may already have cancelled this call.
    void Promise.resolve()
      .then(() => tools.call(params, callback.signal))
      .then((result) => {
        if (!callback.signal.aborted) send({ id, result });
      })
      .catch(fail);
  }

  function unsupportedRequest(id: ServerRequest["id"]) {
    send({ id, error: { code: -32601, message: "Unsupported request" } });
  }

  function dispatchPrompt(message: Prompt) {
    const { id, params } = message;
    if ((typeof id !== "string" && !Number.isSafeInteger(id)) || pendingRequests.has(id)) return;
    // Both methods share request IDs. Replay even unhandled prompts in order
    // so a default reply cannot answer another prompt that is still pending.
    if (started && !turnId && (onUserInput || onMcpElicitation)) {
      beforeTurnReply.push(message);
      return;
    }

    const active =
      started &&
      turnId &&
      !goals?.waiting &&
      params?.threadId === threadId &&
      params.turnId === turnId;
    let answer: (signal: AbortSignal) => Promise<unknown>;
    if (message.method === "mcpServer/elicitation/request") {
      const request = active && onMcpElicitation && parseElicitation(message.params);
      if (!request || !onMcpElicitation) {
        send({ id, result: cancelElicitation(message.params) });
        return;
      }
      answer = (signal) => answerElicitation(request, onMcpElicitation, signal);
    } else {
      if (!onUserInput) return unsupportedRequest(id);
      if (!active) {
        send({ id, result: { answers: {} } });
        return;
      }
      answer = (signal) => answerUserInput(message.params, onUserInput, signal);
    }

    const callback = new AbortController();
    pendingRequests.set(id, callback);
    // A resolution notification can follow the request in the same batch.
    void Promise.resolve()
      .then(() => answer(callback.signal))
      .then((result) => {
        if (pendingRequests.get(id) !== callback) return;
        pendingRequests.delete(id);
        send({ id, result });
      })
      .catch(fail);
  }

  function handle(message: Message) {
    if (("result" in message || "error" in message) && isSteerId(message.id)) {
      const rpc = pendingSteers.get(message.id);
      // Ignore late replies before inspecting their payloads.
      if (!rpc) return;
      if ("error" in message) rpc.reject(new Error(`${message.id}: ${message.error.message}`));
      else rpc.resolve(message.result as TurnSteerResponse);
      pendingSteers.delete(message.id);
      if (
        !pendingSteers.size &&
        !goals?.waiting &&
        events.readableLength >= events.readableHighWaterMark
      )
        lines.pause();
      return;
    }
    if ("error" in message) {
      const error =
        (message.id === "config/read" ||
          message.id === "thread/start" ||
          message.id === "thread/resume") &&
        /Error parsing project (?:hooks )?config file/.test(message.error.message)
          ? new Error(invalidConfig)
          : new Error(`${message.id}: ${message.error.message}`);
      if (message.id === "thread/resume" && restoreIdle) return rejectRegistration(error);
      if (message.id === "turn/start" && !turnId) {
        // A new thread needs its writer for a retry. An isolated job cannot retry.
        if (requestedThread === null && !startParams.isolatedDynamicTools) retain = true;
        started = false;
        return finish(error);
      }
      throw error;
    }
    if ("result" in message) {
      if (resolve(message)) return;
      if (
        !lookup &&
        !started &&
        message.id === (threadId !== null ? "thread/resume" : "thread/start")
      ) {
        if (message.id === "thread/start") tools.registered = tools.definitions;
        if (confirmation) {
          const result = message.result as ThreadStartResponse;
          if (!result.thread.id) throw new Error("Missing App Server thread ID");
          if (result.thread.ephemeral !== true)
            throw new Error("Tool confirmation requires an ephemeral thread");
          // Automatic review could approve escalation without asking this client.
          if (
            result.sandbox.type !== "readOnly" ||
            result.sandbox.networkAccess !== false ||
            result.approvalsReviewer !== "user"
          )
            throw new Error(
              "Tool confirmation requires a read-only sandbox and user review with sandbox network access disabled",
            );
          void confirmation
            .verify(request, result.thread.id)
            .then(() => startTurn(result))
            .catch(fail);
          return;
        }
        const result = message.result as ThreadResponse;
        if (restoreIdle) {
          // This server already reported grants. A refresh must identify the same
          // thread and replace its settings even if this prompt will not run.
          if (result.thread.id !== threadId || !Array.isArray(result.dynamicToolRegistrations))
            throw new Error("Invalid App Server tool registration reply");
          rememberThread(result);
          if (signal?.aborted || streamClosed?.aborted) return rejectRegistration();
        }
        void startTurn(result).catch(fail);
      } else if (message.id === "turn/start" && !turnId) {
        turnId = (message.result as { turn: { id: string } }).turn.id;
        if (typeof turnId !== "string" || !turnId) throw new Error("Missing App Server turn ID");
        for (const early of beforeTurnReply) {
          if (!finished) handle(early);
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
      } else if (
        message.method === "item/tool/requestUserInput" ||
        message.method === "mcpServer/elicitation/request"
      ) {
        dispatchPrompt(message);
      } else {
        unsupportedRequest(message.id);
      }
      return;
    }
    if (message.method === "remoteControl/status/changed")
      confirmation?.checkRemote(message.params);
    const { params } = message;
    if (params && "threadId" in params && params.threadId && params.threadId !== threadId) return;
    if (!started) {
      // Only drop startup warnings about the caller's own project. A shared
      // parent can also supply the thread's rules, so keep its warning.
      if (
        startParams.cwd &&
        message.method === "configWarning" &&
        message.params.summary.startsWith(
          "Project-local config, hooks, and exec policies are disabled",
        )
      ) {
        const folders = [...message.params.summary.matchAll(/^ +\d+\. (.+[\\/])\.codex\r?$/gm)];
        if (
          folders.length &&
          folders.every(
            ([, root]) =>
              options.launcherProjects.has(path.dirname(root! + ".codex")) ||
              ((options.serverCwd + path.sep).startsWith(root!) &&
                !(cwd + path.sep).startsWith(root!)),
          )
        )
          return;
      }
      // Don't run with fallback policies or expose TOML lines in diagnostics.
      if (isInvalidConfigWarning(message)) throw new Error(invalidConfig);
      // Match exec's refusal to run without the user's command rules. App Server
      // reports this as a startup warning and provides no structured error code.
      if (
        message.method === "configWarning" &&
        message.params.summary === "Error parsing rules; custom rules not applied."
      ) {
        const file = message.params.path;
        if (brokenRules || !(startParams.cwd || requestedThread) || !file || !path.isAbsolute(file))
          throw new Error(rulesError);
        const rules = path.dirname(file);
        const folder = path.dirname(rules);
        if (path.basename(rules) !== "rules" || path.basename(folder) !== ".codex")
          throw new Error(rulesError);
        brokenRules = folder;
        return;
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
    if (
      (message.method === "item/started" || message.method === "item/completed") &&
      message.params.turnId !== turnId &&
      message.params.threadId === threadId
    ) {
      cells.track(message.params.item, message.params.turnId, message.method === "item/started");
    }
    if (message.method === "item/completed" && message.params.item.type === "dynamicToolCall") {
      // Code Mode can terminate a single cell while other calls are still running.
      const callId = message.params.item.id;
      const callback = callbacks.get(callId);
      if (callback?.turnId === message.params.turnId) {
        callback.controller.abort();
        callbacks.delete(callId);
      }
    }
    if (
      (message.method === "turn/started" || message.method === "turn/completed") &&
      (message.params.threadId !== threadId ||
        typeof message.params.turn.id !== "string" ||
        !message.params.turn.id)
    )
      return;
    if (!goals?.accept(message, turnId)) return;
    if (message.method === "serverRequest/resolved" && message.params.threadId === threadId) {
      const { requestId } = message.params;
      pendingRequests.get(requestId)?.abort();
      pendingRequests.delete(requestId);
    }
    if (message.method === "hook/started") confirmation?.started(message.params);
    if (message.method === "hook/completed") confirmation?.completed(message.params.run.id);
    if (message.method === "turn/started") {
      turnId = message.params.turn.id;
      turnAnnounced = true;
      if (message.params.turn.status === "inProgress") activate(message.params.threadId, turnId);
    }
    if (message.method === "turn/completed") endTurn();
    if (trackTools(message, turnId)) {
      for (const call of beforeWait.splice(0)) dispatchTool(call);
    }
    if (
      message.method === "turn/completed" &&
      message.params.turn.status === "completed" &&
      !goals.waiting &&
      onNotification
    ) {
      finalEvent = message;
    }
    if (onNotification && isTurnNotification(message)) {
      const { params } = message;
      const id = "turn" in params ? params.turn.id : params.turnId;
      if (params.threadId === threadId && id === turnId) enqueue(message);
    }
    for (const event of adapter.handle(message)) {
      if (event.type === "turn.completed" && !goals.waiting && !finalEvent) finalEvent = event;
      enqueue(event);
      // Like exec's nonzero exit, reject only after the reader receives turn.failed.
      if (event.type === "turn.failed") {
        // A completion handler can retry before the stream yields turn.failed.
        if (retain) {
          started = false;
          finalEvent = onNotification && message.method === "turn/completed" ? message : event;
        }
        return finish(new TurnFailedError(event.error));
      }
    }
    if (message.method === "turn/completed") {
      cancelCallbacks();
      if (message.params.turn.status === "interrupted") throw new Error("Turn interrupted");
      // Keep reading the next turn ID while the goal continuation timer is running.
      if (goals?.waiting) lines.resume();
      else {
        finish();
        // Hand off the writer even if the reader paused before the last event.
        // Goal chains can have earlier completions still buffered for the caller.
        const { id, rootTurnId } = message.params.turn;
        if (!rootTurnId || rootTurnId === id) release();
      }
    }
  }

  // Draining an interrupt must update tool state without dispatching callbacks.
  // Only the active reader uses the return value to unblock calls pending a wait.
  function trackTools(message: ServerNotification, activeTurn: string) {
    if (
      message.method === "item/started" &&
      message.params.item.type === "commandExecution" &&
      message.params.item.processId != null
    ) {
      commands.set(message.params.item.id, null);
    } else if (
      message.method === "item/completed" &&
      message.params.item.type === "commandExecution" &&
      commands.has(message.params.item.id)
    ) {
      // Resume omits raw results. A command that finished before the CLI's
      // unified_exec::MIN_YIELD_TIME_MS cannot have yielded a session.
      const { id, processId, durationMs } = message.params.item;
      if (requestedThread && durationMs != null && durationMs < 250) {
        commands.delete(id);
      } else {
        commands.set(id, processId);
      }
    } else if (message.method === "rawResponseItem/completed") {
      // Code Mode keeps cell IDs and stored values in the server, even without a shell command.
      confirmation?.recordCommand(message.params);
      const item = message.params.item;
      const waiting = cells.observe(item, activeTurn);
      if (item.type === "custom_tool_call" && item.name === "exec") retain = true;
      if (item.type === "custom_tool_call_output" && commands.size) {
        retain = true;
      } else if (
        item.type === "function_call_output" &&
        item.call_id !== undefined &&
        commands.has(item.call_id)
      ) {
        // A delayed batch can report a session after its command has exited.
        // Match only the tool header, never text printed by the command.
        const { call_id, output } = item;
        const processId = commands.get(call_id);
        const header = typeof output === "string" ? output.split("\nOutput:", 1)[0] : undefined;
        if (
          processId === null ||
          header?.split("\n").includes(`Process running with session ID ${processId}`)
        ) {
          retain = true;
        }
        commands.delete(call_id);
      }
      return waiting;
    } else if (
      (message.method === "item/started" || message.method === "item/completed") &&
      (message.params.item.type === "mcpToolCall" ||
        (message.params.item.type === "subAgentActivity" &&
          message.params.item.kind === "started") ||
        (message.params.item.type === "collabAgentToolCall" &&
          message.params.item.tool === "spawnAgent" &&
          message.params.item.status === "completed"))
    ) {
      // Subagents and MCP state live in this process. A failed or interrupted
      // call may already have changed the state needed by a retry.
      retain = true;
    }
    if (message.method === "turn/completed") {
      confirmation?.endTurn();
      if (commands.size) retain = true;
      if (message.params.turn.status === "completed") cells.complete(activeTurn);
    }
  }

  function attach() {
    released = false;
    signal?.addEventListener("abort", cancel, { once: true });
    streamClosed?.addEventListener("abort", cancel, { once: true });
    connection.attach((message) => {
      if (!finished && (!signal?.aborted || restoreIdle)) handle(message);
    }, fail);
  }

  try {
    if (connection.thread) void startTurn(connection.thread).catch(fail);
    else {
      attach();
      // A launcher can abort synchronously before we attach the listener.
      if (signal?.aborted || streamClosed?.aborted) cancel();
      else void start().catch(fail);
    }
    for await (const event of events) {
      if (streamClosed?.aborted) return;
      // Release before exposing the final completion. A reader may stop here or
      // immediately run the next prompt without advancing this iterator again.
      if (event === finalEvent) release();
      // Share the stream's backpressure and isolate callback mutations from SDK items.
      if ("method" in event) {
        const pending = onNotification?.call(turn, cloneTurnNotification(event));
        if (pending) await waitForNotification(pending, signal, streamClosed);
        if (streamClosed?.aborted) break;
      } else yield event;
    }
    if (terminalError) throw terminalError;
    // Closing a pending read ends the stream before the server confirms the interrupt.
    if (!released && !interruption) release();
  } catch (error) {
    if (!initialized && !signal?.aborted && types.isNativeError(error)) {
      // stderr can finish after stdout. Wait for both before classifying the failure.
      await closed;
      const hint = startupHint(connection.stderr);
      if (hint) throw new Error(`${error.message}. ${hint}`, { cause: error });
    }
    throw error;
  } finally {
    cancel();
    if (interruption) await interruption;
    // The server may have finished while the reader was still on turn.started.
    if (!released && (!started || finalEvent)) release();
    if (!released) await connection.close();
    if (lookupClosed) await lookupClosed;
  }
  return retry;
}

// A handler can still be pending after the server has finished and removed its abort listener.
async function waitForNotification(
  handler: Promise<void>,
  signal?: AbortSignal,
  streamClosed?: AbortSignal,
) {
  if (!signal && !streamClosed) return handler;
  let onAbort: () => void;
  const aborted = new Promise<void>((resolve, reject) => {
    // Returning the stream ends a pending read normally. A caller abort rejects it.
    onAbort = () => (signal?.aborted ? reject(abortError(signal)) : resolve());
    if (signal?.aborted || streamClosed?.aborted) onAbort();
    else {
      signal?.addEventListener("abort", onAbort, { once: true });
      streamClosed?.addEventListener("abort", onAbort, { once: true });
    }
  });
  try {
    await Promise.race([handler, aborted]);
  } finally {
    signal?.removeEventListener("abort", onAbort!);
    streamClosed?.removeEventListener("abort", onAbort!);
  }
}
