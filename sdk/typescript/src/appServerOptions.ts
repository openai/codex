import { realpath, stat } from "node:fs/promises";
import path from "node:path";

import type { ConfigReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigReadResponse";
import type { ThreadResumeParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadResumeParams";
import type { ThreadStartParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadStartParams";
import type { TurnStartParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/TurnStartParams";
import type { CodexConfigObject } from "./codexOptions";
import type { Input } from "./thread";
import type { ThreadOptions } from "./threadOptions";
import type { TurnOptions } from "./turnOptions";

const cyberPrograms = {
  standard: "standard",
  daybreak_blue: "daybreakBlue",
  daybreak_red: "daybreakRed",
} as const;

// Experimental fields are omitted from the generated stable protocol types.
type TurnParams = Omit<TurnStartParams, "threadId"> & {
  cyberAccessProgram?: (typeof cyberPrograms)[keyof typeof cyberPrograms];
  runtimeWorkspaceRoots?: string[];
};

export async function appServerOptions(
  input: Input,
  thread: ThreadOptions,
  turn: TurnOptions,
  resume: boolean,
) {
  const { outputSchema, cyberAccessProgram } = turn;
  if (
    outputSchema !== undefined &&
    (typeof outputSchema !== "object" || outputSchema === null || Array.isArray(outputSchema))
  ) {
    throw new Error("outputSchema must be a plain JSON object");
  }

  const cwd = thread.workingDirectory ? await realpath(thread.workingDirectory) : process.cwd();
  if (!thread.skipGitRepoCheck) await checkGitRepo(cwd);

  const config: CodexConfigObject = {};
  if (thread.networkAccessEnabled !== undefined) {
    config.sandbox_workspace_write = { network_access: thread.networkAccessEnabled };
  }
  if (thread.webSearchMode) {
    config.web_search = thread.webSearchMode;
  } else if (thread.webSearchEnabled !== undefined) {
    config.web_search = thread.webSearchEnabled ? "live" : "disabled";
  }
  if (thread.approvalPolicy) config.approval_policy = thread.approvalPolicy;

  // Pass cwd to spawn. Setting thread/start.cwd can grant implicit trust to the project.
  const threadParams: ThreadStartParams & Omit<ThreadResumeParams, "threadId"> = {};
  if (thread.model) threadParams.model = thread.model;
  if (thread.sandboxMode) threadParams.sandbox = thread.sandboxMode;
  if (resume) {
    if (thread.workingDirectory) threadParams.cwd = cwd;
    if (thread.approvalPolicy) {
      threadParams.approvalPolicy =
        thread.approvalPolicy === "on-failure" ? "on-request" : thread.approvalPolicy;
    }
  } else {
    threadParams.threadSource = thread.threadSource ?? "user";
  }

  // As in exec, images precede one message containing all text segments.
  const items: TurnStartParams["input"] = [];
  const parts: string[] = [];
  if (typeof input === "string") {
    parts.push(input);
  } else {
    for (const item of input) {
      if (item.type === "text") parts.push(item.text);
      else items.push({ type: "localImage", path: path.resolve(item.path) });
    }
  }
  const text = parts.join("\n\n");
  if (!text.trim()) throw new Error("No prompt provided via stdin.");
  items.push({ type: "text", text, text_elements: [] });

  const directories = thread.additionalDirectories?.map((dir) => path.resolve(cwd, dir));
  // turn/start replaces the saved roots. Build its parameters only after start or resume
  // has reported which roots to preserve.
  function turnParams(roots: string[] = [cwd]): TurnParams {
    return {
      input: items,
      effort: thread.modelReasoningEffort,
      outputSchema: outputSchema as TurnStartParams["outputSchema"],
      cyberAccessProgram: cyberAccessProgram && cyberPrograms[cyberAccessProgram],
      runtimeWorkspaceRoots: directories?.length
        ? [...new Set([...roots, ...directories])]
        : undefined,
    };
  }
  return { cwd, config, threadParams, turnParams };
}

// Mirror codex_git_utils::get_git_repo_root, including worktrees with a .git file.
async function checkGitRepo(cwd: string) {
  let dir = cwd;
  while (true) {
    const git = path.join(dir, ".git");
    const entry = await stat(git).catch(() => undefined);
    if (
      entry &&
      (!entry.isDirectory() || (await stat(path.join(git, "HEAD")).catch(() => undefined)))
    ) {
      return;
    }
    const parent = path.dirname(dir);
    if (parent === dir) {
      throw new Error(
        "Not inside a trusted directory and --skip-git-repo-check was not specified.",
      );
    }
    dir = parent;
  }
}

// thread/resume restores saved settings ahead of CLI config. Promote only explicit launch
// overrides, using the server's TOML parsing and precedence for raw and structured values.
export function resumeOverrides(
  { config, layers }: ConfigReadResponse,
  cwd: string,
  sandboxMode?: ThreadOptions["sandboxMode"],
) {
  const params: Omit<ThreadResumeParams, "threadId"> & { runtimeWorkspaceRoots?: string[] } = {};
  const flags = layers?.find(({ name }) => name.type === "sessionFlags")?.config;
  if (!flags || typeof flags !== "object" || Array.isArray(flags)) return params;

  if ("model" in flags) params.model = config.model;
  if ("model_provider" in flags) params.modelProvider = config.model_provider;
  if ("approval_policy" in flags) params.approvalPolicy = config.approval_policy;
  if ("approvals_reviewer" in flags) params.approvalsReviewer = config.approvals_reviewer;
  if ("sandbox_mode" in flags) params.sandbox = config.sandbox_mode;

  for (const key of [
    "model_reasoning_effort",
    "model_reasoning_summary",
    "default_permissions",
  ] as const) {
    if (key in flags) (params.config ??= {})[key] = config[key];
  }
  // Supplying workspace settings to thread/resume selects a new permission profile.
  // Only do this for an explicit mode. The user's default can allow writes
  // even when the saved thread is read-only.
  const workspace = flags.sandbox_workspace_write;
  if (
    (sandboxMode ?? params.sandbox) === "workspace-write" &&
    workspace &&
    typeof workspace === "object" &&
    !Array.isArray(workspace) &&
    config.sandbox_workspace_write
  ) {
    for (const [key, value] of Object.entries(config.sandbox_workspace_write)) {
      if (key in workspace) (params.config ??= {})[`sandbox_workspace_write.${key}`] = value;
    }
    // An explicit list, including [], replaces previously writable roots.
    if ("writable_roots" in workspace) {
      params.cwd = cwd;
      params.runtimeWorkspaceRoots = [cwd, ...config.sandbox_workspace_write.writable_roots];
    }
  }
  return params;
}
