import type { ThreadArchiveParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadArchiveParams";
import type { ThreadDeleteParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadDeleteParams";
import type { ThreadDeleteResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadDeleteResponse";
import type { ThreadUnarchiveParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadUnarchiveParams";
import type { ThreadUnarchiveResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadUnarchiveResponse";
import { appServerRequest } from "./appServer";
import { requireThreadId } from "./appServerResume";
import { CodexOptions } from "./codexOptions";
import { CodexCli } from "./cli";
import { Thread } from "./thread";
import { listThreads, readThread, listThreadTurns, renameThread } from "./threadHistory";
import type {
  ListThreadsOptions,
  ListThreadTurnsOptions,
  ThreadPage,
  ThreadSummary,
  ThreadTurnPage,
} from "./threadHistory";
import { StartThreadOptions, ThreadOptions } from "./threadOptions";
import { ThreadTags } from "./threadTags";

/**
 * Codex is the main class for interacting with the Codex agent.
 *
 * Use the `startThread()` method to start a new thread or `resumeThread()` to resume a previously started thread.
 */
export class Codex {
  private readonly cli: CodexCli;

  /** App-local tags, scoped to this client and never sent to Codex. */
  readonly threadTags = new ThreadTags();

  constructor(options: CodexOptions = {}) {
    this.cli = new CodexCli(options);
  }

  /**
   * Starts a new conversation with an agent.
   * @returns A new thread instance.
   */
  startThread(options: StartThreadOptions = {}): Thread {
    return new Thread(this.cli, options);
  }

  /**
   * Resumes a conversation with an agent based on the thread id.
   * Threads are persisted in ~/.codex/sessions.
   *
   * @param id The id of the thread to resume.
   * @returns A new thread instance.
   */
  resumeThread(id: string, options: ThreadOptions = {}): Thread {
    if ("isolatedDynamicTools" in options && options.isolatedDynamicTools !== undefined) {
      throw new Error("isolatedDynamicTools cannot be used with resumeThread()");
    }
    return new Thread(this.cli, options, id);
  }

  /** Lists a page of visible, non-archived local threads. */
  async listThreads(options: ListThreadsOptions = {}): Promise<ThreadPage> {
    return listThreads(this.cli, options);
  }

  /** Reads saved metadata without loading any turns. */
  async readThread(id: string): Promise<ThreadSummary> {
    return readThread(this.cli, id);
  }

  /** Reads a page of saved turns with user and assistant messages. */
  async listThreadTurns(id: string, options: ListThreadTurnsOptions = {}): Promise<ThreadTurnPage> {
    return listThreadTurns(this.cli, id, options);
  }

  /** Sets the title of a saved thread without resuming it. */
  async renameThread(id: string, name: string): Promise<void> {
    return renameThread(this.cli, id, name);
  }

  /** Archive a saved thread by UUID, retaining its history for later use. */
  async archiveThread(id: string): Promise<void> {
    const params: ThreadArchiveParams = { threadId: requireThreadId(id) };
    await appServerRequest(this.cli, "thread/archive", params);
  }

  /** Restore an archived thread so it can be resumed with the same UUID. */
  async unarchiveThread(id: string): Promise<void> {
    const params: ThreadUnarchiveParams = { threadId: requireThreadId(id) };
    const result = await appServerRequest<ThreadUnarchiveResponse>(
      this.cli,
      "thread/unarchive",
      params,
    );
    if (result.thread.id !== params.threadId) {
      throw new Error("App Server restored a different thread");
    }
  }

  /**
   * Permanently delete a saved thread by UUID from the shared Codex store.
   * This can also delete spawned descendants. Obtain confirmation from the
   * user first. Only this ID's tags on this client are cleared on success.
   */
  async deleteThread(id: string, options: { confirm: true }): Promise<void> {
    if (!options || !Object.hasOwn(options, "confirm") || options.confirm !== true) {
      throw new TypeError(
        "Deleting a thread requires explicit confirmation with { confirm: true }",
      );
    }
    const key = requireThreadId(id);
    if (this.cli.idleServers.has(key)) {
      throw new Error("Call close() on the last thread handle before deleting a retained session");
    }
    try {
      const params: ThreadDeleteParams = { threadId: key };
      const result = await appServerRequest<ThreadDeleteResponse>(
        this.cli,
        "thread/delete",
        params,
      );
      if (!result || typeof result !== "object" || Array.isArray(result)) {
        throw new Error("Invalid thread/delete response");
      }
    } catch (error) {
      // Neither launch errors nor server diagnostics should expose config or credentials.
      const code = (error as NodeJS.ErrnoException)?.code;
      throw new Error(`Codex delete failed${code ? ` (${code})` : ""}`);
    }
    this.cli.toolDefinitions.delete(key);
    this.threadTags.set(key, []);
  }
}
