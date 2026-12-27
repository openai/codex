import type { ThreadArchiveParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadArchiveParams";
import type { ThreadUnarchiveParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadUnarchiveParams";
import type { ThreadUnarchiveResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadUnarchiveResponse";
import { appServerRequest } from "./appServer";
import { savedThreadId } from "./appServerResume";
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

/**
 * Codex is the main class for interacting with the Codex agent.
 *
 * Use the `startThread()` method to start a new thread or `resumeThread()` to resume a previously started thread.
 */
export class Codex {
  private readonly cli: CodexCli;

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
}

function requireThreadId(id: string): string {
  if (typeof id !== "string" || !savedThreadId.test(id)) {
    throw new TypeError("Expected a saved thread UUID");
  }
  return id.toLowerCase();
}
