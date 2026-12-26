import { realpath, stat } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import { toUSVString } from "node:util";

import type { ConfigReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigReadResponse";
import type { SandboxPolicy } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/SandboxPolicy";
import type { ThreadResumeParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadResumeParams";
import type { ThreadStartParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadStartParams";
import type { TurnStartParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/TurnStartParams";
import type { CodexConfigObject } from "./codexOptions";
import { envKey } from "./env";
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
  env?: NodeJS.ProcessEnv,
) {
  const { outputSchema, cyberAccessProgram } = turn;
  if (
    outputSchema !== undefined &&
    (typeof outputSchema !== "object" || outputSchema === null || Array.isArray(outputSchema))
  ) {
    throw new Error("outputSchema must be a plain JSON object");
  }

  // exec validates the supplied path, then resolves ".." before following symlinks.
  // Keep the logical directory for relative --add-dir paths even when cwd is a link.
  const logicalCwd = path.resolve(thread.workingDirectory ?? ".");
  if (thread.workingDirectory && thread.workingDirectory !== logicalCwd) {
    await stat(thread.workingDirectory);
  }
  const cwd = thread.workingDirectory ? await realpath(logicalCwd) : logicalCwd;
  if (!thread.skipGitRepoCheck) await checkGitRepo(cwd);

  const config: CodexConfigObject = {};
  const { networkAccessEnabled } = thread;
  if (networkAccessEnabled !== undefined) {
    config.sandbox_workspace_write = { network_access: networkAccessEnabled };
  }
  if (thread.webSearchMode) {
    config.web_search = thread.webSearchMode;
  } else if (thread.webSearchEnabled !== undefined) {
    config.web_search = thread.webSearchEnabled ? "live" : "disabled";
  }
  if (thread.approvalPolicy) config.approval_policy = thread.approvalPolicy;

  // Pass cwd to spawn. Setting thread/start.cwd can grant implicit trust to the project.
  const common: Pick<ThreadStartParams, "model" | "sandbox"> = {};
  if (thread.model) common.model = thread.model;
  if (thread.sandboxMode) common.sandbox = thread.sandboxMode;
  const startParams: ThreadStartParams = { ...common, threadSource: thread.threadSource ?? "user" };
  const resumeParams: Omit<ThreadResumeParams, "threadId"> = { ...common };
  if (thread.workingDirectory) resumeParams.cwd = logicalCwd;
  if (thread.approvalPolicy) {
    resumeParams.approvalPolicy =
      thread.approvalPolicy === "on-failure" ? "on-request" : thread.approvalPolicy;
  }

  // As in exec, images precede one message containing all text segments.
  const items: TurnStartParams["input"] = [];
  const parts: string[] = [];
  if (typeof input === "string") {
    parts.push(input);
  } else {
    for (const item of input) {
      if (item.type === "text") parts.push(item.text);
      else items.push({ type: "localImage", path: localImagePath(item.path, cwd) });
    }
  }
  // exec decodes the complete stdin prompt and strips one leading UTF-8 BOM.
  const text = toUSVString(parts.join("\n\n")).replace(/^\uFEFF/, "");
  // A second BOM is prompt content even though JavaScript's trim would remove it.
  if (!/[\S\uFEFF]/u.test(text)) throw new Error("No prompt provided via stdin.");
  items.push({ type: "text", text, text_elements: [] });

  const directories = thread.additionalDirectories?.map((dir) => {
    if (dir !== "~" && !dir.startsWith("~/") && !dir.startsWith(`~${path.sep}`)) {
      return path.resolve(logicalCwd, dir);
    }
    // Like the CLI launcher, resolve a relative home against the caller's directory.
    const key = process.platform === "win32" ? "USERPROFILE" : "HOME";
    const home = env ? env[envKey(env, key)] : homedir();
    if (!home) throw new Error(`Set ${key} to use ~ in additionalDirectories.`);
    return path.resolve(path.join(home, dir.slice(1)));
  });
  // turn/start replaces the saved roots. Build its parameters only after start or resume
  // has reported which roots to preserve.
  function turnParams(
    roots: string[] = [cwd],
    sandbox?: SandboxPolicy,
    replacementRoots?: string[],
  ): TurnParams {
    // A saved full-access policy can override the workspace network setting.
    // Check the effective policy before sending the prompt or running tools.
    if (networkAccessEnabled === false) {
      const restricted =
        sandbox?.type === "externalSandbox"
          ? sandbox.networkAccess === "restricted"
          : (sandbox?.type === "readOnly" || sandbox?.type === "workspaceWrite") &&
            sandbox.networkAccess === false;
      if (!restricted) {
        throw new Error(
          'Cannot disable network access in the selected sandbox. Set sandboxMode to "read-only" or "workspace-write".',
        );
      }
    }
    // Resume retargets only the root that matches the saved cwd. Keep the link
    // in both fields so adding a directory cannot pin the original checkout.
    if (logicalCwd !== cwd && roots[0] === cwd) roots = [logicalCwd, ...roots.slice(1)];
    return {
      input: items,
      // Save the logical cwd for future resumes without granting trust on thread/start.
      cwd: logicalCwd !== cwd ? logicalCwd : undefined,
      effort: thread.modelReasoningEffort,
      outputSchema: outputSchema as TurnStartParams["outputSchema"],
      cyberAccessProgram: cyberAccessProgram && cyberPrograms[cyberAccessProgram],
      runtimeWorkspaceRoots:
        replacementRoots || directories?.length
          ? [...new Set([...(replacementRoots ?? roots), ...(directories ?? [])])]
          : undefined,
    };
  }
  return { cwd, config, startParams, resumeParams, turnParams, directories };
}

function localImagePath(file: string, cwd: string): string {
  // App Server includes the path in model input. Keep relative paths relative.
  if (cwd === process.cwd()) return file;
  if (process.platform === "win32") {
    return path.parse(file).root ? path.resolve(file) : path.relative(cwd, path.resolve(file));
  }
  if (path.isAbsolute(file)) return file;
  // Resolve only leading dots. After a symlink, .. must be evaluated by the OS.
  const prefix = file.match(/^(?:\.{1,2}\/+)+/)?.[0] ?? "";
  const dir = path.relative(cwd, path.resolve(prefix));
  return (dir ? dir + "/" : "") + file.slice(prefix.length);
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
  sandboxMode?: ThreadOptions["sandboxMode"],
) {
  const params: Omit<ThreadResumeParams, "threadId"> = {};
  let writableRoots: string[] | undefined;
  const flags = layers?.find(({ name }) => name.type === "sessionFlags")?.config;
  if (!flags || typeof flags !== "object" || Array.isArray(flags)) return { params, writableRoots };

  if ("model" in flags) params.model = config.model;
  if ("model_provider" in flags) params.modelProvider = config.model_provider;
  if ("approval_policy" in flags) params.approvalPolicy = config.approval_policy;
  if ("approvals_reviewer" in flags) params.approvalsReviewer = config.approvals_reviewer;
  // A typed sandbox overrides a named profile. Only promote the legacy mode
  // when neither the thread nor the session flags select a higher priority policy.
  if (!sandboxMode) {
    if ("default_permissions" in flags) {
      params.config = { default_permissions: config.default_permissions };
    } else if ("sandbox_mode" in flags) {
      params.sandbox = config.sandbox_mode;
    }
  }

  for (const key of ["model_reasoning_effort", "model_reasoning_summary"] as const) {
    if (key in flags) (params.config ??= {})[key] = config[key];
  }
  const workspace = flags.sandbox_workspace_write;
  if (
    workspace &&
    typeof workspace === "object" &&
    !Array.isArray(workspace) &&
    config.sandbox_workspace_write
  ) {
    // Only the resume reply tells us whether a saved named profile owns the roots.
    if ("writable_roots" in workspace) {
      writableRoots = config.sandbox_workspace_write.writable_roots;
    }
    // Passing workspace settings in resume.config can replace a saved read-only
    // policy with the user's writable default. Require an explicit mode for that.
    if ((sandboxMode ?? params.sandbox) === "workspace-write") {
      for (const [key, value] of Object.entries(config.sandbox_workspace_write)) {
        if (key in workspace) (params.config ??= {})[`sandbox_workspace_write.${key}`] = value;
      }
    }
  }
  return { params, writableRoots };
}
