import { createInterface } from "node:readline";
import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";
import type { ServerRequest } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerRequest";
import type { SandboxPolicy } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/SandboxPolicy";
import type { CodexCli } from "./cli";

export type Message =
  | ServerRequest
  | ServerNotification
  | { id: string; error: { message: string } }
  | { id: string; result: unknown };

export type ThreadResponse = {
  thread: { id: string };
  cwd: string;
  activePermissionProfile?: { id: string } | null;
  sandbox: SandboxPolicy;
  runtimeWorkspaceRoots?: string[];
  collaborationMode?: { mode: string } | null;
};

type Child = ReturnType<CodexCli["startAppServer"]>;

export type IdleServers = Map<
  string,
  { owner: WeakRef<AppServerSession>; connection: AppServerConnection }
>;

// The client can resume a command even after the original Thread has been collected.
const abandoned = new FinalizationRegistry<AppServerConnection>((connection) => {
  void connection.close();
});

/** Keep the stdio reader alive independently of any one turn's callbacks. */
export class AppServerConnection {
  readonly lines;
  readonly closed: Promise<void>;
  thread?: ThreadResponse;
  stderr = "";
  private closing = false;
  private clearIdle?: () => void;
  private receiver?: { handle: (message: Message) => void; fail: (error: unknown) => void };

  constructor(
    readonly child: Child,
    readonly settings: string,
  ) {
    this.closed = new Promise<void>((resolve) => child.once("close", () => resolve()));
    this.lines = createInterface({ input: child.stdout, crlfDelay: Infinity });
    child.stderr.setEncoding("utf8").on("data", (chunk: string) => {
      if (!this.thread) this.stderr = (this.stderr + chunk).slice(-4096);
    });
    const fail = (error: unknown) => {
      this.receiver?.fail(error);
      void this.close();
    };
    child.once("error", fail);
    child.stdin.on("error", fail);
    this.lines.once("error", fail);
    this.lines.once("close", () =>
      fail(new Error("App Server closed stdout before turn completion")),
    );
    child.once("close", (code, signal) => {
      fail(new Error(`App Server exited before turn completion (${signal ?? code})`));
    });
    this.lines.on("line", (line) => {
      if (this.closing) return;
      try {
        const message: Message = JSON.parse(line);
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
  ): Promise<boolean> {
    return new Promise((resolve) => {
      const timer = setTimeout(() => done(false), 2000).unref();
      const done = (ok: boolean) => {
        clearTimeout(timer);
        this.receiver = undefined;
        resolve(ok);
      };
      // The reply identifies our turn, but it can precede or follow activation.
      const turns = new Map<string, "turn/started" | "turn/completed">();
      const observe = (message: Message) => {
        if (
          "method" in message &&
          (message.method === "turn/started" || message.method === "turn/completed") &&
          message.params.threadId === this.thread?.thread.id
        ) {
          turns.set(message.params.turn.id, message.method);
        }
      };
      for (const message of beforeReply) observe(message);
      let sent = false;
      const check = () => {
        if (!turnId || sent) return;
        if (turns.get(turnId) === "turn/completed") return done(true);
        if (announced || turns.get(turnId) === "turn/started") {
          sent = true;
          interrupt(turnId);
        }
      };
      this.attach(
        (message) => {
          if (!("id" in message)) observe(message);
          else if (!turnId && message.id === "turn/start") {
            if ("error" in message) return done(true);
            if (!("result" in message)) return done(false);
            const { turn } = message.result as { turn: { id: string; status: string } };
            if (typeof turn.id !== "string" || !turn.id) return done(false);
            if (["completed", "failed", "interrupted"].includes(turn.status)) return done(true);
            turnId = turn.id;
          } else {
            // Drain the targeted reply even if the turn finished just before the interrupt.
            if (!sent || !turnId || message.id !== "turn/interrupt") return done(false);
            return done(
              "result" in message || ("error" in message && turns.get(turnId) === "turn/completed"),
            );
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
      this.lines.close();
      this.child.stdin.end();
      const timer = setTimeout(() => this.child.kill("SIGKILL"), 2000).unref();
      void this.closed.then(() => clearTimeout(timer));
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

  keep(connection: AppServerConnection) {
    const idle = this.cli.idleServers;
    const { threadId } = this;
    if (!threadId) return;
    void idle.get(threadId)?.connection.close();
    idle.set(threadId, { owner: new WeakRef(this), connection });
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
