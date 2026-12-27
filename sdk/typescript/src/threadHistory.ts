import type { InitializeResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/InitializeResponse";
import type {
  ConfigReadResponse,
  ConfigRequirementsReadResponse,
  GetAccountResponse,
  ThreadListParams,
  ThreadListResponse,
  ThreadReadParams,
  ThreadReadResponse,
  ThreadSetNameParams,
  ThreadSetNameResponse,
  ThreadTurnsListParams,
  ThreadTurnsListResponse,
} from "../../../codex-rs/app-server-protocol/schema/typescript/v2";
import { appServerClientInfo, launchError, serializeRequest } from "./appServer";
import {
  appServerApiKey,
  authenticateAppServer,
  configuredProvider,
  needsEnvironmentLogin,
  providerUsesAccountAuth,
} from "./appServerAuth";
import { AppServerConnection, type Message } from "./appServerConnection";
import type { CodexCli } from "./cli";

/** Saved thread metadata. Timestamps are Unix seconds. */
export type ThreadSummary = {
  id: string;
  name: string | null;
  preview: string;
  cwd: string;
  modelProvider: string;
  createdAt: number;
  updatedAt: number;
};

export type ListThreadTurnsOptions = {
  /** Opaque cursor from the previous page. */
  cursor?: string;
  limit?: number;
  /** Newest first by default. */
  sortDirection?: "asc" | "desc";
};

export type ListThreadsOptions = ListThreadTurnsOptions & {
  /** Match the saved working directory exactly. */
  cwd?: string;
  /** Match a substring of the saved name, title or preview. */
  searchTerm?: string;
};

export type ThreadPage = { data: ThreadSummary[]; nextCursor: string | null };

/** Text from one user or assistant message, excluding attachments. */
export type ThreadMessage = { id: string; role: "user" | "assistant"; text: string };

export type ThreadTurn = {
  id: string;
  status: "completed" | "interrupted" | "failed" | "inProgress";
  messages: ThreadMessage[];
};

export type ThreadTurnPage = { data: ThreadTurn[]; nextCursor: string | null };

type HistoryMethods = {
  "thread/list": [ThreadListParams, ThreadListResponse];
  "thread/read": [ThreadReadParams, ThreadReadResponse];
  "thread/turns/list": [ThreadTurnsListParams, ThreadTurnsListResponse];
  "thread/name/set": [ThreadSetNameParams, ThreadSetNameResponse];
};

const visibility: ThreadListParams = {
  currentAccountOnly: true,
  // App Server defaults to interactive threads from the configured provider, excluding exec.
  sourceKinds: ["exec", "cli", "vscode", "appServer"],
  modelProviders: [],
};

async function checkHistoryAccess(
  request: <T>(method: string, params?: unknown) => Promise<T>,
  settings: ConfigReadResponse,
  apiKey?: string,
) {
  const { requirements } = await request<ConfigRequirementsReadResponse>("configRequirements/read");
  // account/read does not expose the workspace ID needed to verify a forced workspace.
  const denied = "The current login or policy does not permit browsing saved threads";
  const allowed = requirements?.allowedLoginMethods;
  if (
    settings.config.forced_chatgpt_workspace_id != null ||
    requirements?.allowLocal === false ||
    (apiKey && allowed && !allowed.includes("api"))
  ) {
    throw new Error(denied);
  }
  if (apiKey) await authenticateAppServer(apiKey, request, settings);
  const { account, requiresOpenaiAuth } = await request<GetAccountResponse>("account/read", {
    refreshToken: false,
  });
  // App Server treats Bedrock and GCP as API logins. A custom provider may also
  // report no account after confirming an SDK key.
  const type = account?.type;
  const login =
    apiKey || type === "apiKey" || type === "amazonBedrock" || type === "gcp" ? "api" : type;
  // Unrelated managed policy also returns both methods, even for an unauthenticated provider.
  const restricted = allowed && (!allowed.includes("api") || !allowed.includes("chatgpt"));
  if (
    (requiresOpenaiAuth && !account) ||
    (apiKey && type === "chatgpt") ||
    (restricted && !allowed.some((method) => method === login))
  ) {
    throw new Error(denied);
  }
}

function historyConnection(child: ReturnType<CodexCli["startAppServer"]>) {
  const connection = new AppServerConnection(child, "");
  const timeout = setTimeout(() => {
    child.stdout.destroy(new Error("Saved thread request interrupted"));
  }, 30_000);
  let nextId = 0;
  function exchange(method: string, params: unknown) {
    return new Promise<Exclude<Message, { method: string }>>((resolve, reject) => {
      const id = String(++nextId);
      const fail = () => reject(new Error(`Codex App Server closed before answering ${method}`));
      if (!connection.open) return fail();
      connection.attach((message) => {
        if ("method" in message && !("id" in message)) return; // notification
        if ("method" in message || message.id !== id) {
          reject(new Error("Unexpected response from Codex App Server"));
          void connection.close();
          return;
        }
        resolve(message);
      }, fail);
      child.stdin.write(serializeRequest({ id, method, params }) + "\n");
    });
  }

  async function request<R>(method: string, params: unknown = {}): Promise<R> {
    const reply = await exchange(method, params);
    if ("error" in reply || !reply.result) {
      // Raw errors and stderr can contain credentials, configuration and conversation data.
      const code = "error" in reply ? reply.error?.code : undefined;
      throw new Error(
        `Codex App Server ${method} failed${typeof code === "number" ? ` (${code})` : ""}`,
      );
    }
    return reply.result as R;
  }

  function close() {
    clearTimeout(timeout);
    return connection.close();
  }
  return { request, exchange, close };
}

// Visibility and the requested action must use the same store and login.
// Never start, resume or subscribe to a thread.
async function historyRequest<M extends keyof HistoryMethods>(
  cli: CodexCli,
  method: M,
  params: HistoryMethods[M][0],
): Promise<HistoryMethods[M][1]> {
  const launch = { ...cli.prepareAppServer(process.cwd(), {}), strictConfig: true };
  const apiKey = appServerApiKey({ apiKey: cli.options.apiKey, env: launch.env });
  let key = cli.options.apiKey ? apiKey : undefined;
  for (;;) {
    let child: ReturnType<CodexCli["startAppServer"]>;
    try {
      child = cli.startAppServer(launch, key, "login");
    } catch (error) {
      throw launchError(error);
    }
    const { request, exchange, close } = historyConnection(child);
    try {
      const { userAgent, codexHome } = await request<InitializeResponse>("initialize", {
        clientInfo: appServerClientInfo(),
      });
      // Older servers silently ignore account and ID filters. 0.0.0 is a workspace build.
      const [, major, minor, patch] = /^\S+\/(\d+)\.(\d+)\.(\d+)\b/.exec(userAgent) ?? [];
      const development = major === "0" && minor === "0" && patch === "0";
      if (!major || (!development && major === "0" && Number(minor) < 179)) {
        throw new Error("Saved threads require Codex CLI 0.179.0 or later");
      }
      child.stdin.write('{"method":"initialized"}\n');
      const settings = await request<ConfigReadResponse>("config/read", {
        cwd: launch.cwd,
        includeLayers: false,
        excludeOrigins: true,
      });
      // Like a turn, check the saved login before an inherited key can hide it.
      const provider = configuredProvider(settings);
      if (
        apiKey &&
        !key &&
        providerUsesAccountAuth(provider) &&
        (await needsEnvironmentLogin(request, codexHome, launch.cwd))
      ) {
        key = apiKey;
        continue;
      }
      await checkHistoryAccess(request, settings, key);

      if (development) {
        // All workspace builds report 0.0.0. Probe the running server's decoder:
        // older builds silently accept unknown fields, including currentAccountOnly.
        const probe = await exchange("thread/list", {
          currentAccountOnly: null,
          includedThreadIds: [],
          modelProviders: ["__probe__"],
          limit: 1,
        });
        if (
          !("error" in probe) ||
          probe.error?.code !== -32600 ||
          !probe.error.message?.includes("expected a boolean")
        ) {
          throw new Error("Cannot verify account filtering in this Codex development build");
        }
      }

      if ("threadId" in params) {
        // Direct ID operations do not apply the account filter themselves.
        const { data } = await request<ThreadListResponse>("thread/list", {
          ...visibility,
          includedThreadIds: [params.threadId],
        });
        if (data.length !== 1 || data[0]?.id !== params.threadId) {
          throw new Error("Saved thread not found for the current account");
        }
      }
      return await request<HistoryMethods[M][1]>(method, params);
    } finally {
      await close();
    }
  }
}

function summary(thread: ThreadSummary): ThreadSummary {
  const { id, name, preview, cwd, modelProvider, createdAt, updatedAt } = thread;
  return { id, name, preview, cwd, modelProvider, createdAt, updatedAt };
}

export async function listThreads(
  cli: CodexCli,
  { cursor, limit, sortDirection, cwd, searchTerm }: ListThreadsOptions,
): Promise<ThreadPage> {
  const { data, nextCursor } = await historyRequest(cli, "thread/list", {
    ...visibility,
    cursor,
    limit,
    sortDirection,
    cwd,
    searchTerm,
  });
  return { data: data.map(summary), nextCursor };
}

export async function readThread(cli: CodexCli, threadId: string): Promise<ThreadSummary> {
  const { thread } = await historyRequest(cli, "thread/read", { threadId, includeTurns: false });
  if (thread.id !== threadId) throw new Error("Unexpected saved thread ID");
  return summary(thread);
}

export async function listThreadTurns(
  cli: CodexCli,
  threadId: string,
  { cursor, limit, sortDirection }: ListThreadTurnsOptions,
): Promise<ThreadTurnPage> {
  const { data, nextCursor } = await historyRequest(cli, "thread/turns/list", {
    threadId,
    cursor,
    limit,
    sortDirection,
    itemsView: "full",
  });
  const turns = data.map(({ id, status, items, itemsView }) => {
    if (itemsView !== "full") throw new Error("Incomplete saved turn returned by Codex");
    const messages: ThreadMessage[] = [];
    for (const item of items) {
      if (item.type === "userMessage") {
        const text = item.content
          .filter((part) => part.type === "text")
          .map((part) => part.text)
          .join("\n");
        if (text) messages.push({ id: item.id, role: "user", text });
      } else if (item.type === "agentMessage") {
        const { moderated, display } = item.moderation ?? {};
        if (moderated || (display && display.mode !== "show")) continue;
        messages.push({ id: item.id, role: "assistant", text: item.text });
      }
    }
    return { id, status, messages };
  });
  return { data: turns, nextCursor };
}

export async function renameThread(cli: CodexCli, threadId: string, name: string): Promise<void> {
  if (!name.trim()) throw new Error("Thread name must not be empty");
  await historyRequest(cli, "thread/name/set", { threadId, name });
}
