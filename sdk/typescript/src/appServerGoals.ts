import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";

type GoalUpdate = Extract<ServerNotification, { method: "thread/goal/updated" }>;

/** Follow automatic goal turns rooted in this prompt, as in exec/src/lib.rs. */
export class AppServerGoals {
  private root?: string;
  private completed?: string;
  private active = false;
  private failed = false;
  private pending = new Map<string, boolean>();
  private earlyUpdates = new Map<string, GoalUpdate[]>();
  private timer?: NodeJS.Timeout;

  constructor(
    private readonly finish: (error?: Error) => void,
    private readonly followContinuations = true,
    private readonly notify?: (update: GoalUpdate) => void,
  ) {}

  get waiting() {
    return this.timer !== undefined;
  }

  close() {
    clearTimeout(this.timer);
    this.timer = undefined;
  }

  /** The caller filters by thread first. Goal updates can precede their turn's start. */
  accept(message: ServerNotification, turnId: string | undefined): boolean {
    const { method, params } = message;
    if (method === "thread/goal/updated") {
      if (!params.threadId) return false;
      const active = params.goal.status === "active";
      if (params.turnId === null) {
        this.pending.clear();
        this.active = active;
      } else if (params.turnId === this.completed) {
        // A final update can close the stream below, before the caller can enqueue it.
        if (this.waiting && params.turnId === turnId) this.notify?.(message);
        this.active = active;
      } else {
        this.pending.set(params.turnId, active);
        if (this.notify && this.followContinuations && params.turnId !== turnId) {
          const updates = this.earlyUpdates.get(params.turnId) ?? [];
          updates.push(message);
          this.earlyUpdates.set(params.turnId, updates);
        }
      }
    } else if (method === "thread/goal/cleared") {
      this.pending.clear();
      this.active = false;
    }

    if (this.waiting) {
      if (!this.active) {
        this.close();
        this.finish();
        return false;
      }
      if (method !== "turn/started" || params.turn.id === turnId) return false;
      this.close();
      if (params.turn.rootTurnId !== this.root) {
        // A queued prompt can take the next slot instead of the continuation.
        this.finish();
        return false;
      }
      // Only the matching root confirms that these updates belong to this run.
      for (const update of this.earlyUpdates.get(params.turn.id) ?? []) this.notify?.(update);
      this.earlyUpdates.delete(params.turn.id);
      return true;
    }

    // Record early goal updates above, but never forward another turn's events.
    if (turnId && params && "turnId" in params && params.turnId && params.turnId !== turnId) {
      return false;
    }
    if (method === "error" && params.turnId === turnId && !params.willRetry) this.failed = true;
    if (method !== "turn/started" && method !== "turn/completed") return true;
    const { id, status } = params.turn;
    if (turnId && id !== turnId) return false;
    if (method === "turn/completed") {
      this.root ??= id;
      this.completed = id;
      this.active = this.pending.get(id) ?? this.active;
      this.pending.delete(id);
      if (this.followContinuations && this.active && status === "completed" && !this.failed) {
        this.timer = setTimeout(() => {
          this.timer = undefined;
          this.finish(new Error("Timed out waiting for the next goal turn to start."));
        }, 30_000).unref();
      }
    }
    return true;
  }
}
