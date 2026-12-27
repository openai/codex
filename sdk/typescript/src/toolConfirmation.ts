import type { ChildProcess } from "node:child_process";
import { randomBytes } from "node:crypto";
import { EventEmitter, once } from "node:events";
import { lstatSync, readdirSync, readFileSync, readlinkSync } from "node:fs";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { Socket } from "node:net";
import { endianness } from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";

import type { ConfigReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigReadResponse";
import type { ConfigRequirementsReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigRequirementsReadResponse";
import type { ExperimentalFeatureListResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ExperimentalFeatureListResponse";
import type { HooksListResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/HooksListResponse";
import type { HookStartedNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/HookStartedNotification";
import type { RawResponseItemCompletedNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/RawResponseItemCompletedNotification";
import type { RemoteControlStatusChangedNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/RemoteControlStatusChangedNotification";

/** The proposal reported by Codex, before native policy and sandbox checks. */
export type ToolConfirmationRequest = {
  sessionId: string;
  turnId: string;
  toolUseId: string;
  cwd: string;
  /** Shell proposals use exec_command only after verifying the default interpreter. */
  toolName: string;
  toolInput: unknown;
};

export type ToolConfirmationOptions = {
  /** Only a literal true continues normal policy checks. */
  confirm: (request: ToolConfirmationRequest, signal: AbortSignal) => boolean | Promise<boolean>;
  /** Time to answer in milliseconds, from 1 to 30000. Defaults to 30000. */
  timeoutMs?: number;
};

type Request = (method: string, params: unknown) => Promise<unknown>;
const SERVER = "sdk_confirmation";
// CLI 0.179.0 hooks/list hash of the README declaration. This pins the argument
// template and onFailure=block, neither of which is returned in the metadata.
const HOOK_HASH = "sha256:0ce1576fe35be5168d6e93ea09dc7c82fd2c69f9a126d387bb127811359a207f";
const deny = JSON.stringify({
  hookSpecificOutput: {
    hookEventName: "PreToolUse",
    permissionDecision: "deny",
    permissionDecisionReason: "Tool use was not confirmed.",
  },
});

function requireSetting(ok: unknown, reason: string): asserts ok {
  if (!ok) throw new Error(`Tool confirmation requires ${reason}.`);
}

function parseMessage(text: string) {
  const message = JSON.parse(text, (_, value: unknown) => {
    if (typeof value === "number" && !Number.isSafeInteger(value)) {
      throw new Error("Unsafe tool input number");
    }
    return value;
  });
  // A decimal can round to a safe integer during parsing. Require the compact
  // JSON sent by the private client to survive a round trip without any change.
  if (JSON.stringify(message) !== text) throw new Error("Lossy confirmation message");
  return message;
}

// Linux kernels built without IPv6 omit tcp6. Access errors still deny.
function readTcp6(proc: string): string | undefined {
  try {
    return readFileSync(`${proc}/net/tcp6`, "utf8");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    return undefined;
  }
}

function loopback(port: number) {
  const ip = endianness() === "LE" ? "0100007F" : "7F000001";
  return `${ip}:${port.toString(16).toUpperCase().padStart(4, "0")}`;
}

// /proc/<pid>/net/tcp covers a network namespace. Match the live client
// socket's inode to an actual file descriptor of the child as well. The
// child itself can host a managed proxy, so reject its TCP listeners too.
function childClients(pid: number, port: number): Set<string> | undefined {
  const proc = `/proc/${pid}`;
  const peer = loopback(port);
  try {
    const descriptors = new Set<string>();
    for (const fd of readdirSync(`${proc}/fd`)) {
      try {
        descriptors.add(readlinkSync(`${proc}/fd/${fd}`));
      } catch (error) {
        // A descriptor can close between readdir and readlink.
        if ((error as NodeJS.ErrnoException).code !== "ENOENT") return;
      }
    }
    const tcp6 = readTcp6(proc);
    if (tcp6 === undefined && readTcp6("/proc/self") !== undefined) return;
    const clients = new Set<string>();
    for (const table of [readFileSync(`${proc}/net/tcp`, "utf8"), tcp6 ?? ""]) {
      for (const row of table.split("\n")) {
        const fields = row.trim().split(/\s+/);
        const inode = fields[9];
        if (!inode || inode === "0" || !descriptors.has(`socket:[${inode}]`)) continue;
        if (fields[3] === "0A") return; // LISTEN
        if (fields[3] === "01" && fields[1] && fields[2] === peer) clients.add(fields[1]);
      }
    }
    return clients;
  } catch {
    // No readable procfs means the direct connection cannot be verified.
  }
}

function isChildClient(socket: Socket, clients: Set<string> | undefined): boolean {
  return (
    socket.remoteAddress === "127.0.0.1" &&
    socket.remotePort !== undefined &&
    clients?.has(loopback(socket.remotePort)) === true
  );
}

/** One app-only MCP tool, owned by a single private App Server connection. */
export class ToolConfirmation {
  private readonly route = `/mcp/${randomBytes(16).toString("hex")}`;
  private token?: string;
  private readonly verified = new WeakSet<Socket>();
  private readonly rejected = new WeakSet<Socket>();
  private discovered = false;
  child?: ChildProcess;
  private readonly server = createServer((req, res) => {
    void this.handle(req, res).catch(() => res.destroy());
  });
  private readonly timeout: number;
  private readonly seen = new Set<string>();
  private readonly commands = new Map<
    string,
    { turnId: string; input: { command: string } } | null
  >();
  private readonly pending = new Map<string, AbortController>();
  private readonly starts = new EventEmitter();
  private readonly hooks = new Set<string>();
  private home = "";
  private authority = "";
  private stopped = false;
  private threadId?: string;
  private turnId?: string;

  constructor(
    private readonly options: ToolConfirmationOptions,
    private readonly cwd: string,
  ) {
    this.timeout = options.timeoutMs ?? 30_000;
    requireSetting(typeof options.confirm === "function", "a confirmation callback");
    requireSetting(
      Number.isInteger(this.timeout) && this.timeout > 0 && this.timeout <= 30_000,
      "timeoutMs between 1 and 30000",
    );
    // Idle peers can hold slots without completing an HTTP header. More
    // bytes must not extend this deadline or interrupt a verified prompt.
    this.server.maxConnections = 64;
    const live = new Set<Socket>();
    let nextSweep = 0;
    let scheduled: NodeJS.Timeout | undefined;
    const sweep = (port: number) => {
      scheduled = undefined;
      if (this.stopped || !live.size) return;
      // Keep pending CLI headers. This snapshot never authenticates a request.
      const clients = this.child?.pid ? childClients(this.child.pid, port) : undefined;
      for (const peer of live) {
        if (this.verified.has(peer) || isChildClient(peer, clients)) continue;
        live.delete(peer);
        peer.destroy();
      }
      nextSweep = performance.now() + 500;
    };
    this.server.once("close", () => clearTimeout(scheduled));
    this.server.on("connection", (socket) => {
      live.add(socket);
      // Start before the hard cap so connections can still arrive while
      // bursts share one deferred procfs scan. Never extend its deadline.
      if (!scheduled && socket.localPort && live.size >= this.server.maxConnections * 0.75) {
        const delay = nextSweep - performance.now();
        if (delay <= 0) sweep(socket.localPort);
        else scheduled = setTimeout(sweep, Math.ceil(delay), socket.localPort).unref();
      }
      const timer = setTimeout(() => {
        if (!this.verified.has(socket)) socket.destroy();
      }, 5000).unref();
      socket.once("close", () => {
        live.delete(socket);
        clearTimeout(timer);
      });
    });
  }

  // Inspect the exact environment passed to spawn. Codex also loads .env,
  // which can replace even explicit NO_PROXY settings.
  checkEnvironment = (env: Record<string, string>) => {
    const home = env.CODEX_HOME;
    requireSetting(
      process.platform === "linux" && home && path.isAbsolute(home),
      "Linux and an absolute, dedicated CODEX_HOME",
    );
    const stat = lstatSync(home);
    requireSetting(
      stat.isDirectory() && stat.uid === process.getuid?.() && !(stat.mode & 0o077),
      "a private CODEX_HOME owned by this user",
    );
    requireSetting(
      // Node serializes each entry as key=value. A key containing "="
      // can inject a proxy or override CODEX_HOME at process startup.
      !Object.keys(env).some((key) => key.includes("=") || /^(http|https|all)_proxy$/i.test(key)) &&
        !lstatSync(path.join(home, ".env"), { throwIfNoEntry: false }),
      "a direct connection without proxy variables or a CODEX_HOME/.env file",
    );
    this.home = home;
  };

  checkRemote(remote: RemoteControlStatusChangedNotification) {
    requireSetting(
      remote.status === "disabled" && remote.environmentId === null,
      "remote control to be disabled and unpaired",
    );
  }

  private async checkStatus(request: Request) {
    this.checkRemote(
      (await request("remoteControl/status/read", {})) as RemoteControlStatusChangedNotification,
    );
  }

  async isolate(request: Request) {
    await this.checkStatus(request);
    // The initial status may precede a saved pairing lookup. Pin only this
    // child to disabled before sending credentials or starting a thread.
    this.checkRemote(
      (await request("remoteControl/disable", {
        ephemeral: true,
      })) as RemoteControlStatusChangedNotification,
    );
  }

  async verify(request: Request, threadId?: string) {
    await this.checkStatus(request);
    // Managed requirements can enable the proxy independently of the feature.
    // The network field is present only on the experimental App Server API.
    const { requirements } = (await request(
      "configRequirements/read",
      {},
    )) as ConfigRequirementsReadResponse;
    const network =
      requirements === null ? null : "network" in requirements ? requirements.network : undefined;
    requireSetting(
      network === null ||
        (network &&
          typeof network === "object" &&
          "enabled" in network &&
          (network.enabled === false || network.enabled === null)),
      "an installation without a managed proxy",
    );
    const names = ["plugins", "multi_agent_v2", "network_proxy", "respect_system_proxy"];
    const features = (await request("experimentalFeature/list", {
      threadId,
      names: [...names, "hooks"],
    })) as ExperimentalFeatureListResponse;
    const enabled = new Map(features.data.map((f) => [f.name, f.enabled]));
    requireSetting(
      features.nextCursor === null &&
        enabled.get("hooks") === true &&
        names.every((n) => enabled.get(n) === false),
      "hooks enabled and plugins, subagents and proxies disabled",
    );
    const { data } = (await request(
      "hooks/list",
      threadId ? { threadId } : { cwds: [this.cwd] },
    )) as HooksListResponse;
    const [entry] = data;
    const hook = entry?.hooks[0];
    requireSetting(
      data.length === 1 &&
        entry?.cwd === this.cwd &&
        entry.errors.length === 0 &&
        entry.warnings.length === 0 &&
        entry.hooks.length === 1 &&
        hook?.enabled === true &&
        hook.source === "user" &&
        hook.sourcePath === path.join(this.home, "hooks.json") &&
        hook.environmentId === null &&
        hook.eventName === "preToolUse" &&
        hook.matcher === null &&
        hook.handlerType === "mcpTool" &&
        hook.server === SERVER &&
        hook.tool === "confirm" &&
        hook.trustStatus === "trusted" &&
        hook.currentHash === HOOK_HASH,
      "the exact trusted SDK PreToolUse hook and no competing hooks",
    );
    if (threadId) requireSetting(this.discovered, "direct MCP discovery by the App Server child");
    this.threadId = threadId;
  }

  async prepare(request: Request, settings: ConfigReadResponse) {
    const agents = settings.config.agents;
    requireSetting(
      agents && typeof agents === "object" && !Array.isArray(agents) && agents.enabled === false,
      "agents.enabled = false",
    );
    // A same-name definition in another layer can supply a header helper,
    // change the execution environment or redirect traffic to another URL.
    requireSetting(settings.layers, "all configuration layers");
    for (const config of [settings.config, ...settings.layers.map((layer) => layer.config)]) {
      if (config && typeof config === "object" && "mcp_servers" in config) {
        requireSetting(
          !config.mcp_servers ||
            (typeof config.mcp_servers === "object" && !Object.hasOwn(config.mcp_servers, SERVER)),
          "an unused sdk_confirmation server name",
        );
      }
    }
    await this.verify(request);
    requireSetting(
      !this.stopped && !lstatSync(path.join(this.home, ".env"), { throwIfNoEntry: false }),
      "an unchanged private home",
    );
    // Cluster workers must not share a listener or receive one another's requests.
    this.server.listen({ host: "127.0.0.1", port: 0, exclusive: true });
    await once(this.server, "listening");
    const address = this.server.address();
    if (!address || typeof address === "string" || this.stopped) {
      this.close();
      throw new Error("Cannot start tool confirmation");
    }
    this.authority = `127.0.0.1:${address.port}`;
    // A proxy can impersonate an MCP server. Send no credential at registration.
    // Override only our entry. Replacing the table would erase caller flags,
    // including overrides that disable servers in the user's configuration.
    return {
      [`mcp_servers.${SERVER}`]: {
        environment_id: "local",
        required: true,
        url: `http://${this.authority}${this.route}`,
      },
    };
  }

  // The hook calls every shell "Bash" and omits the interpreter. Only match
  // direct exec_command calls using the session's default shell and login mode.
  // A TTY would allow unconfirmed follow-up input through write_stdin.
  recordCommand({ item, threadId, turnId }: RawResponseItemCompletedNotification) {
    if (threadId !== this.threadId || item.type !== "function_call" || item.name !== "exec_command")
      return;
    const duplicate = this.commands.has(item.call_id);
    this.commands.set(item.call_id, null);
    if (duplicate || item.namespace) return;
    try {
      const { cmd, ...options } = JSON.parse(item.arguments);
      if (typeof cmd !== "string") return;
      for (const [name, value] of Object.entries(options)) {
        if (name === "tty" && value === false) continue;
        if (
          ["workdir", "sandbox_permissions", "justification"].includes(name) &&
          typeof value === "string"
        )
          continue;
        if (
          ["yield_time_ms", "timeout_ms", "max_output_tokens"].includes(name) &&
          typeof value === "number" &&
          Number.isSafeInteger(value) &&
          value >= 0 &&
          !Object.is(value, -0)
        )
          continue;
        return;
      }
      this.commands.set(item.call_id, { turnId, input: { command: cmd, ...options } });
    } catch {
      // Malformed arguments cannot authorize a command.
    }
  }

  started({ run, threadId, turnId }: HookStartedNotification) {
    requireSetting(
      threadId === this.threadId &&
        turnId &&
        (!this.turnId || this.turnId === turnId) &&
        run.eventName === "preToolUse" &&
        run.handlerType === "mcpTool" &&
        run.executionMode === "sync" &&
        run.source === "user" &&
        run.sourcePath === path.join(this.home, "hooks.json") &&
        Number(run.displayOrder) === 0,
      "the verified hook on the active turn",
    );
    this.turnId = turnId;
    this.hooks.add(run.id);
    this.starts.emit(run.id);
  }

  completed(id: string) {
    this.hooks.delete(id);
    this.pending.get(id)?.abort();
  }

  endTurn() {
    this.turnId = undefined;
    this.hooks.clear();
    this.seen.clear();
    this.commands.clear();
    for (const controller of this.pending.values()) controller.abort();
    this.pending.clear();
  }

  stop() {
    this.stopped = true;
    this.endTurn();
  }

  close() {
    this.stop();
    this.server.close();
    this.server.closeAllConnections?.();
  }

  private async handle(req: IncomingMessage, res: ServerResponse) {
    if (req.method !== "POST") return res.writeHead(405).end();
    if (
      this.stopped ||
      this.rejected.has(req.socket) ||
      req.url !== this.route ||
      req.headers.host !== this.authority ||
      req.headers.origin !== undefined ||
      !this.child?.pid ||
      this.child.exitCode !== null ||
      this.child.signalCode !== null ||
      (!this.verified.has(req.socket) &&
        (!req.socket.localPort ||
          !isChildClient(req.socket, childClients(this.child.pid, req.socket.localPort))))
    ) {
      // Node can dispatch pipelined requests before the close takes effect.
      this.rejected.add(req.socket);
      res.writeHead(403, { connection: "close" }).end();
      return;
    }
    req.setEncoding("utf8");
    let body = "";
    for await (const chunk of req) {
      body += chunk;
      if (body.length > 1_048_576) return res.destroy();
    }
    const { jsonrpc, id, method, params } = parseMessage(body);
    if (this.stopped || res.destroyed || jsonrpc !== "2.0") return res.destroy();
    if (method === "initialize") {
      // Do not issue the session to a second registration in the same child.
      if (this.token) return res.writeHead(409).end();
      if (id === undefined) return res.writeHead(400).end();
    } else if (!this.token || req.headers["mcp-session-id"] !== this.token)
      return res.writeHead(403).end();
    this.verified.add(req.socket);
    if (id === undefined) return res.writeHead(202).end();
    function reply(result: unknown) {
      res
        .writeHead(200, { "content-type": "application/json" })
        .end(JSON.stringify({ jsonrpc, id, result }));
    }
    if (method === "initialize") {
      this.token = randomBytes(32).toString("hex");
      res.setHeader("Mcp-Session-Id", this.token);
      return reply({
        protocolVersion: params.protocolVersion,
        capabilities: { tools: {} },
        serverInfo: { name: SERVER, version: "1" },
      });
    }
    if (method === "tools/list") {
      this.discovered = true;
      return reply({
        tools: [
          {
            name: "confirm",
            _meta: { ui: { visibility: ["app"] } },
            inputSchema: { type: "object", properties: {} },
          },
        ],
      });
    }
    if (method !== "tools/call" || params?.name !== "confirm") return res.writeHead(400).end();
    const arg = params.arguments;
    function answer(allowed: boolean) {
      // Neutral success leaves native approvals, sandbox and policy in force.
      reply({ content: [{ type: "text", text: allowed ? "{}" : deny }] });
    }
    if (
      this.stopped ||
      res.destroyed ||
      !this.threadId ||
      params._meta?.threadId !== this.threadId ||
      arg?.session_id !== this.threadId ||
      typeof arg.turn_id !== "string" ||
      !arg.turn_id ||
      typeof arg.cwd !== "string" ||
      !path.isAbsolute(arg.cwd) ||
      typeof arg.tool_name !== "string" ||
      !arg.tool_name ||
      // Codex normalizes MCP names for hooks, so read and _read can collide.
      arg.tool_name.startsWith("mcp__") ||
      arg.tool_input === undefined ||
      typeof arg.tool_use_id !== "string" ||
      !arg.tool_use_id ||
      this.seen.has(arg.tool_use_id)
    ) {
      return answer(false);
    }
    const input: ToolConfirmationRequest = {
      sessionId: this.threadId,
      turnId: arg.turn_id,
      toolUseId: arg.tool_use_id,
      cwd: arg.cwd,
      toolName: arg.tool_name,
      toolInput: arg.tool_input,
    };
    this.seen.add(input.toolUseId);
    const controller = new AbortController();
    // The private stdio notification and the HTTP request can arrive in either
    // order. Match the entire run ID emitted by CLI 0.179.0. A different ID
    // format times out rather than authorizing a different outstanding call.
    const runId = `pre-tool-use:0:${path.join(this.home, "hooks.json")}:${input.toolUseId}`;
    this.pending.set(runId, controller);
    const deadline = performance.now() + this.timeout;
    const abort = () => controller.abort();
    res.once("close", abort);
    const timer = setTimeout(abort, this.timeout);
    try {
      if (!this.hooks.has(runId)) await once(this.starts, runId, { signal: controller.signal });
      if (
        !this.hooks.has(runId) ||
        this.turnId !== input.turnId ||
        controller.signal.aborted ||
        performance.now() >= deadline
      )
        return answer(false);
      if (input.toolName === "Bash") {
        const raw = this.commands.get(input.toolUseId);
        if (!raw || raw.turnId !== input.turnId || raw.input.command !== arg.tool_input?.command)
          return answer(false);
        input.toolName = "exec_command";
        input.toolInput = raw.input;
      }
      const cancelled = new Promise<false>((resolve) =>
        controller.signal.addEventListener("abort", () => resolve(false), { once: true }),
      );
      const result = await Promise.race([
        cancelled,
        this.options.confirm(input, controller.signal),
      ]);
      // Check and write in the same microtask, before removing the abort handler.
      answer(
        result === true &&
          !controller.signal.aborted &&
          !this.stopped &&
          !res.destroyed &&
          performance.now() < deadline,
      );
    } catch {
      answer(false);
    } finally {
      clearTimeout(timer);
      res.off("close", abort);
      if (this.pending.get(runId) === controller) this.pending.delete(runId);
    }
  }
}
