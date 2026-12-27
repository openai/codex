import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";
import type { ServerRequest } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerRequest";
import type { SandboxPolicy } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/SandboxPolicy";
import type { CellHistory } from "./appServerCells";
import type { CodexCli } from "./cli";
import type { ToolConfirmation } from "./toolConfirmation";

export type Message =
  | ServerRequest
  | ServerNotification
  | { id: string; error: { code?: number; message: string } }
  | { id: string; result: unknown };

export type ThreadResponse = {
  thread: { id: string; ephemeral?: boolean; environments?: unknown[] | null };
  isolatedDynamicTools?: boolean;
  instructionSources?: string[];
  model?: string;
  dynamicToolRegistrations?: {
    name: string;
    namespace?: string | null;
    unavailableOnThread?: boolean;
  }[];
  cwd: string;
  activePermissionProfile?: { id: string } | null;
  sandbox: SandboxPolicy;
  runtimeWorkspaceRoots?: string[];
  collaborationMode?: { mode: string } | null;
};

type Child = ReturnType<CodexCli["startAppServer"]>;

export function isSteerId(id: string) {
  return typeof id === "string" && id.startsWith("turn/steer/");
}

export type IdleServers = Map<
  string,
  { owner: WeakRef<AppServerSession>; connection: AppServerConnection }
>;

// The client can resume a command even after the original Thread has been collected.
const abandoned = new FinalizationRegistry<AppServerConnection>((connection) => {
  void connection.close();
});

function parseMessage(line: string): Message {
  const message: Message = JSON.parse(line);
  if (!("method" in message) || !/\d{16}/.test(line)) return message;
  const { method, params } = message;
  if (
    method !== "item/tool/call" &&
    method !== "item/started" &&
    method !== "item/completed" &&
    method !== "turn/started" &&
    method !== "turn/completed"
  )
    return message;

  // Node 18's JSON.parse cannot expose the original digits. Skip quoted JSON strings
  // and preserve only integers that would lose precision or change digits on output.
  let quoted = false;
  const exact = line.replace(/\\.|"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g, (token) => {
    if (token === '"') quoted = !quoted;
    if (!quoted && /^-?\d{16,}$/.test(token)) {
      // String prints the shortest decimal, while BigInt exposes the stored integer.
      const value = Number(token);
      if (String(value) !== token || BigInt(value).toString() !== token)
        return JSON.stringify(token);
    }
    return token;
  });
  if (exact === line) return message;
  const data = JSON.parse(exact).params;
  if (method === "item/tool/call") params.arguments = data.arguments;
  else {
    const items = "item" in params ? [params.item] : params.turn.items;
    items?.forEach((item, index) => {
      if (item.type !== "mcpToolCall" && item.type !== "dynamicToolCall") return;
      const original = "item" in params ? data.item : data.turn.items[index];
      item.arguments = original.arguments;
      if (item.type === "mcpToolCall") item.result = original.result;
    });
  }
  return message;
}

/** Keep the stdio reader alive independently of any one turn's callbacks. */
export class AppServerConnection {
  readonly lines;
  readonly closed: Promise<void>;
  thread?: ThreadResponse;
  readonly cells: CellHistory = { yielded: new Map() };
  // A reply from a cancelled turn can arrive after this connection is reused.
  nextSteerId = 0;
  stderr = "";
  private closing = false;
  private readonly scheduleShutdown: () => void;
  private clearIdle?: () => void;
  private receiver?: { handle: (message: Message) => void; fail: (error: unknown) => void };

  constructor(
    readonly child: Child,
    readonly settings: string,
    readonly confirmation?: ToolConfirmation,
  ) {
    let endWait!: () => void;
    this.closed = new Promise<void>((resolve) => {
      endWait = resolve;
    });
    if (confirmation) {
      confirmation.child = child;
      // The bounded wait can end before the child exits, and inherited pipes can delay close.
      // Reserve the private port until the actual exit.
      child.once("exit", () => confirmation.close());
    }
    this.lines = child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
      if (!this.thread) this.stderr = (this.stderr + chunk).slice(-4096);
    });
    // Drain pending startup diagnostics, but don't wait for helpers that inherited stderr.
    child.once("exit", () => {
      this.scheduleShutdown();
      if (this.thread) return child.stderr.destroy();
      const timer = setTimeout(() => child.stderr.destroy(), 100).unref();
      void this.closed.then(() => clearTimeout(timer));
    });
    const fail = (error: unknown) => {
      this.receiver?.fail(error);
      void this.close();
    };
    // A wrapper can exit while descendants still hold the pipes. Give buffered replies
    // time to drain, then close our ends without signaling the launcher's process group.
    let timer: NodeJS.Timeout | undefined;
    this.scheduleShutdown = () => {
      timer ??= setTimeout(() => {
        fail(new Error("App Server exited before turn completion"));
        child.stdin.destroy();
        child.stdout.destroy();
        child.stderr.destroy();
        if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
        // Extra descriptors can delay close even after the child has exited.
        timer = setTimeout(endWait, 1000).unref();
      }, 2000).unref();
    };
    child.on("error", fail);
    child.stdin.on("error", fail);
    this.lines.on("error", fail);
    child.stderr.on("error", fail);
    child.once("close", (code, signal) => {
      fail(new Error(`App Server exited before turn completion (${signal ?? code})`));
      clearTimeout(timer);
      endWait();
    });
    const receive = (line: string) => {
      if (this.closing) return;
      try {
        const message = parseMessage(line);
        if (this.receiver) this.receiver.handle(message);
        else if ("method" in message && "id" in message) {
          // No turn owns an idle request. Never invoke a previous host callback.
          void this.close();
        }
      } catch (error) {
        // Parser diagnostics may include private fragments of server output.
        fail(
          error instanceof SyntaxError || error instanceof TypeError
            ? new Error("Invalid App Server message")
            : error,
        );
      }
    };
    // Only LF ends a JSON frame. Node's readline also splits U+2028 and U+2029 inside strings.
    let partial = "";
    this.lines.on("data", (chunk: string) => {
      const lines = chunk.split("\n");
      lines[0] = partial + lines[0];
      partial = lines.pop()!;
      for (const line of lines) receive(line);
    });
    this.lines.once("end", () => {
      if (partial) receive(partial);
      fail(new Error("App Server closed stdout before turn completion"));
    });
  }

  attach(handle: (message: Message) => void, fail: (error: unknown) => void) {
    this.clearIdle?.();
    this.clearIdle = undefined;
    this.receiver = { handle, fail };
    this.setReferenced(true);
  }

  get open() {
    return !this.closing;
  }

  detach(clearIdle: () => void) {
    this.receiver = undefined;
    this.clearIdle = clearIdle;
    this.setReferenced(false);
    this.lines.resume();
  }

  // An empty-ID interrupt is acknowledged on submission. Only a targeted
  // interrupt or a matching terminal message confirms the turn has ended.
  waitForInterrupt(
    turnId: string | undefined,
    announced: boolean,
    beforeReply: readonly Message[],
    interrupt: (id: string) => void,
    trackTools: (message: ServerNotification, turnId: string) => void,
    needsTurnStatus: boolean,
  ): Promise<boolean> {
    return new Promise((resolve) => {
      let state: "unsent" | "pending" | "accepted" | "rejected" = "unsent";
      const timer = setTimeout(() => done(state === "accepted"), 2000).unref();
      const done = (ok: boolean) => {
        clearTimeout(timer);
        this.receiver = undefined;
        resolve(ok);
      };
      // The reply identifies our turn, but it can precede or follow activation.
      const early: ServerNotification[] = [];
      let completed = false;
      const observe = (message: Message) => {
        if (completed || "id" in message) return;
        const { params } = message;
        if (!params || !("threadId" in params) || params.threadId !== this.thread?.thread.id)
          return;
        if (!turnId) {
          early.push(message);
          return;
        }
        if (message.method === "turn/started" || message.method === "turn/completed") {
          if (message.params.turn.id !== turnId) return;
          if (message.method === "turn/started") announced = true;
          else completed = true;
        } else if (!("turnId" in params) || params.turnId !== turnId) return;
        trackTools(message, turnId);
      };
      for (const message of beforeReply) observe(message);
      const check = () => {
        if (!turnId || state === "pending") return;
        if (completed) return done(true);
        if (announced && state === "unsent") {
          state = "pending";
          interrupt(turnId);
        }
      };
      this.attach(
        (message) => {
          // Parallel tool requests can still arrive while the interrupt is in flight.
          // Only replies can acknowledge it. Never dispatch more calls during cancellation.
          if ("method" in message) observe(message);
          else if (isSteerId(message.id)) return;
          else if (!turnId && message.id === "turn/start") {
            if ("error" in message) return done(true);
            if (!("result" in message)) return done(false);
            const { turn } = message.result as { turn: { id: string; status: string } };
            if (typeof turn.id !== "string" || !turn.id) return done(false);
            turnId = turn.id;
            for (const item of early) observe(item);
            if (["completed", "failed", "interrupted"].includes(turn.status)) return done(true);
          } else {
            // Drain the targeted reply even if the turn finished just before the interrupt.
            if (state !== "pending" || !turnId || message.id !== "turn/interrupt")
              return done(false);
            if ("result" in message) state = "accepted";
            else if ("error" in message) state = "rejected";
            else return done(false);
            // The reply can precede turn/completed. Only its terminal status authorizes
            // resumed callbacks. A successful reply alone still confirms idle at timeout.
            if (!needsTurnStatus) return done(state === "accepted" || completed);
          }
          check();
        },
        () => done(false),
      );
      check();
      this.lines.resume();
    });
  }

  // An idle command must not keep the caller's Node process alive.
  private setReferenced(active: boolean) {
    const method = active ? "ref" : "unref";
    for (const handle of [this.child, this.child.stdin, this.child.stdout, this.child.stderr]) {
      if (handle && method in handle) (handle as { ref(): void; unref(): void })[method]();
    }
  }

  close() {
    if (!this.closing) {
      this.closing = true;
      this.clearIdle?.();
      this.clearIdle = undefined;
      this.receiver = undefined;
      this.setReferenced(true);
      this.lines.resume();
      this.scheduleShutdown();
      this.child.stdin.end();
    }
    return this.closed;
  }
}

/** Only idle servers are shared by handles for the same thread on one Codex client. */
export class AppServerSession {
  generation = 0;
  hasStarted = false;
  private readonly closing = new Set<Promise<void>>();

  constructor(
    public threadId: string | null,
    private readonly cli: CodexCli,
  ) {}

  select(threadId: string) {
    this.hasStarted = true;
    if (threadId !== this.threadId) {
      this.closeOwned();
      this.threadId = threadId;
    }
  }

  find(threadId: string | null) {
    return threadId === null ? undefined : this.cli.idleServers.get(threadId)?.connection;
  }

  // A tool registration temporarily borrows the writer. On refusal, restore the
  // original handle only if it hasn't closed or moved on while awaiting the reply.
  captureIdleOwner(threadId: string) {
    const { owner, connection } = this.cli.idleServers.get(threadId)!;
    const handle = owner.deref();
    const generation = handle?.generation;
    return () => {
      if (!connection.open || this.find(threadId)) return false;
      if (handle && (handle.generation !== generation || handle.threadId !== threadId))
        return false;
      this.keep(connection, owner);
      return true;
    };
  }

  keep(connection: AppServerConnection, owner: WeakRef<AppServerSession> = new WeakRef(this)) {
    const idle = this.cli.idleServers;
    const threadId = connection.thread?.thread.id;
    if (!threadId) return;
    void idle.get(threadId)?.connection.close();
    idle.set(threadId, { owner, connection });
    abandoned.register(this.cli, connection, connection);
    connection.detach(() => {
      abandoned.unregister(connection);
      idle.delete(threadId);
    });
  }

  // A completed turn can still hold the writer lock until its server exits.
  shutdown(connection: AppServerConnection) {
    const closed = connection.close();
    this.closing.add(closed);
    const id = connection.thread?.thread.id;
    const writers = this.cli.closingWriters;
    if (id) writers.set(id, closed);
    void closed.then(() => {
      this.closing.delete(closed);
      if (id && writers.get(id) === closed) writers.delete(id);
    });
  }

  private closeOwned() {
    const entry = this.threadId && this.cli.idleServers.get(this.threadId);
    if (!entry) return;
    // A stale handle cannot close a writer taken over by a different live handle.
    const owner = entry.owner.deref();
    if (!owner || owner === this) this.shutdown(entry.connection);
  }

  async close() {
    // A stream can still be draining when a caller closes it on turn.completed.
    this.generation++;
    this.closeOwned();
    await Promise.all(this.closing);
  }
}
