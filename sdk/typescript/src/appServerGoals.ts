import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";

/** Follow automatic goal turns rooted in this prompt, as in exec/src/lib.rs. */
export class AppServerGoals {
  private root?: string;
  private completed?: string;
  private active = false;
  private failed = false;
  private pending = new Map<string, boolean>();
  private timer?: NodeJS.Timeout;

  constructor(
    private readonly finish: (error?: Error) => void,
    private readonly followContinuations = true,
  ) {}

  get waiting() {
    return this.timer !== undefined;
  }

  close() {
    clearTimeout(this.timer);
    this.timer = undefined;
  }

  /** The caller filters by thread first. Goal updates can precede their turn's start. */
  accept({ method, params }: ServerNotification, turnId: string | undefined): boolean {
    if (method === "thread/goal/updated") {
      const active = params.goal.status === "active";
      if (params.turnId === null) {
        this.pending.clear();
        this.active = active;
      } else if (params.turnId === this.completed) {
        this.active = active;
      } else {
        this.pending.set(params.turnId, active);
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
