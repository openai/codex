import { lstat, readFile, realpath, stat } from "node:fs/promises";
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
import type { StartThreadOptions, ThreadInstructions, ThreadOptions } from "./threadOptions";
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

function checkOutputSchema(value: unknown) {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new Error("outputSchema must be a plain JSON object");
  }
}

export async function appServerOptions(
  input: Input,
  thread: ThreadOptions,
  turn: TurnOptions,
  env?: NodeJS.ProcessEnv,
  isolation?: StartThreadOptions["isolatedDynamicTools"],
  instructions?: ThreadInstructions,
) {
  const { outputSchema, cyberAccessProgram, onNotification } = turn;
  let schema: TurnStartParams["outputSchema"];
  if (outputSchema !== undefined) {
    checkOutputSchema(outputSchema);
    // Like exec, serialize the schema at the JSON root before the first await.
    // A custom toJSON must not silently remove the response constraint.
    const json = JSON.stringify(outputSchema);
    schema = json === undefined ? undefined : JSON.parse(json);
    checkOutputSchema(schema);
  }

  // Capture the caller and prompt before filesystem checks yield to other runs.
  const serverCwd = process.cwd();
  const items = appServerInput(input, turn.preserveInputOrder, isolation);

  // exec validates the supplied path, then resolves ".." before following symlinks.
  // Keep the logical directory for relative --add-dir paths even when cwd is a link.
  const { workingDirectory } = thread;
  const logicalCwd = path.resolve(serverCwd, workingDirectory ?? ".");
  if (workingDirectory && workingDirectory !== logicalCwd) {
    const supplied = path.isAbsolute(workingDirectory)
      ? workingDirectory
      : `${serverCwd}/${workingDirectory}`;
    await stat(process.platform === "win32" ? logicalCwd : supplied);
  }
  const cwd = workingDirectory ? await realpath(logicalCwd) : logicalCwd;

  const gitRoot = thread.skipGitRepoCheck && serverCwd === cwd ? undefined : await findGitRoot(cwd);
  if (!thread.skipGitRepoCheck && gitRoot === undefined) {
    throw new Error("Not inside a trusted directory and --skip-git-repo-check was not specified.");
  }

  // App Server loads its launch project before thread/start. Keep helpers relative
  // to the caller, but disable config layers that only belong to the caller.
  const launcherProjects = new Set<string>();
  if (serverCwd !== cwd) {
    // Custom project markers can extend discovery above the nearest Git root.
    // Only App Server knows which layers also belong to the thread.
    const source = env ?? process.env;
    const userHome = source[envKey(source, process.platform === "win32" ? "USERPROFILE" : "HOME")];
    const codexHome = path.resolve(
      serverCwd,
      source[envKey(source, "CODEX_HOME")] || path.join(userHome || homedir(), ".codex"),
    );
    for (let dir = serverCwd; ; dir = path.dirname(dir)) {
      const folder = path.join(dir, ".codex");
      if (
        folder !== codexHome &&
        (await stat(path.join(folder, "config.toml")).catch(() => undefined))
      ) {
        // The CLI looks up project trust using ASCII lowercase on Windows.
        launcherProjects.add(trustKey(dir));
      }
      if (dir === path.dirname(dir)) break;
    }
  }

  function sharedProjects(logical: ConfigReadResponse, physical: ConfigReadResponse) {
    if (!launcherProjects.size) return [];
    const layers = [...new Set([logical, physical])].flatMap(({ layers }) => layers ?? []);
    // Inherited trust doesn't make the main checkout's settings a shared layer.
    return [...launcherProjects].filter((dir) =>
      layers.some(
        ({ name }) =>
          name.type === "project" && path.relative(dir, path.dirname(name.dotCodexFolder)) === "",
      ),
    );
  }

  const config: CodexConfigObject = {};
  const {
    networkAccessEnabled,
    modelReasoningEffort,
    webSearchMode,
    webSearchEnabled,
    additionalDirectories,
    sandboxMode,
  } = thread;
  if (networkAccessEnabled !== undefined) {
    config.sandbox_workspace_write = { network_access: networkAccessEnabled };
  }
  if (webSearchMode) {
    config.web_search = webSearchMode;
  } else if (webSearchEnabled !== undefined) {
    config.web_search = webSearchEnabled ? "live" : "disabled";
  }
  if (thread.approvalPolicy) config.approval_policy = thread.approvalPolicy;

  // When a later turn needs a fresh server, reapply this handle's startup instructions
  // on thread/resume so client configuration cannot override them.
  const common: Pick<ThreadStartParams, "model" | "sandbox" | keyof ThreadInstructions> = {
    ...instructions,
  };
  if (thread.model) common.model = thread.model;
  if (sandboxMode) common.sandbox = sandboxMode;
  const startParams: ThreadStartParams & { isolatedDynamicTools?: true; environments?: [] } = {
    ...common,
    threadSource: thread.threadSource ?? "user",
  };
  if (isolation) {
    if (
      additionalDirectories?.length ||
      networkAccessEnabled ||
      (webSearchMode && webSearchMode !== "disabled") ||
      webSearchEnabled ||
      sandboxMode === "danger-full-access"
    ) {
      throw new Error(
        "isolatedDynamicTools cannot enable extra directories, network access, web search or full access",
      );
    }
    startParams.isolatedDynamicTools = true;
    startParams.ephemeral = true;
    startParams.environments = [];
    startParams.baseInstructions = isolation.baseInstructions;
    startParams.developerInstructions = isolation.developerInstructions;
  }
  if (serverCwd !== cwd) startParams.cwd = cwd;
  const resumeParams: Omit<ThreadResumeParams, "threadId"> = { ...common };
  if (workingDirectory) resumeParams.cwd = logicalCwd;
  if (thread.approvalPolicy) {
    resumeParams.approvalPolicy =
      thread.approvalPolicy === "on-failure" ? "on-request" : thread.approvalPolicy;
  }

  // Older servers can persist trust for a writable thread with an explicit cwd.
  // A thread-local decision prevents this, but setting one on an unconfigured
  // project would turn its default read-only sandbox into workspace-write.
  async function preserveTrust({ config, layers }: ConfigReadResponse) {
    const mode = sandboxMode ?? config.default_permissions ?? config.sandbox_mode;
    if (!mode || mode === "read-only" || mode === ":read-only") return;
    if (layers?.some(({ name, disabledReason }) => name.type === "project" && !disabledReason))
      return;
    if (hasSavedTrust(config, cwd) || (gitRoot?.root && hasSavedTrust(config, gitRoot.root)))
      return;
    // A local guard must not discard explicit revocations on parent folders.
    const flags = (startParams.config ??= {});
    const projects = flags.projects ?? sessionFlags(layers)?.projects;
    flags.projects = {
      ...(projects && typeof projects === "object" && !Array.isArray(projects) && projects),
      [cwd]: { trust_level: "untrusted" },
    };
    if (!config.approval_policy) {
      // Keep the stricter policy when the project was explicitly revoked.
      if (gitRoot?.link && (await revokedWorktree({ config, layers }, gitRoot.link))) return;
      startParams.approvalPolicy = "on-request";
    }
  }

  if (!items.length) throw new Error("No prompt provided via stdin.");

  const directories = additionalDirectories?.map((dir) => {
    if (dir !== "~" && !dir.startsWith("~/") && !dir.startsWith(`~${path.sep}`)) {
      return path.resolve(logicalCwd, dir);
    }
    // Like the CLI launcher, resolve a relative home against the caller's directory.
    const key = process.platform === "win32" ? "USERPROFILE" : "HOME";
    const home = env ? env[envKey(env, key)] : homedir();
    if (!home) throw new Error(`Set ${key} to use ~ in additionalDirectories.`);
    return path.resolve(serverCwd, path.join(home, dir.slice(1)));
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
    // Ephemeral confirmation turns stay in the physical directory whose hooks we verified.
    const saveLink = logicalCwd !== cwd && turn.toolConfirmation === undefined;
    if (saveLink && roots[0] === cwd) roots = [logicalCwd, ...roots.slice(1)];
    return {
      input: items,
      // Save the logical cwd for future resumes.
      cwd: saveLink ? logicalCwd : undefined,
      effort: modelReasoningEffort,
      outputSchema: schema,
      cyberAccessProgram: cyberAccessProgram && cyberPrograms[cyberAccessProgram],
      runtimeWorkspaceRoots:
        replacementRoots || directories?.length
          ? [...new Set([...(replacementRoots ?? roots), ...(directories ?? [])])]
          : undefined,
    };
  }
  return {
    cwd,
    serverCwd,
    launcherProjects,
    sharedProjects,
    linkedCheckout: !!gitRoot?.link,
    config,
    startParams,
    resumeParams,
    modelReasoningEffort,
    onNotification,
    turnParams,
    steerInput(input: Input) {
      const items = appServerInput(input, turn.preserveInputOrder, isolation);
      if (!items.length) throw new Error("No prompt provided via stdin.");
      return items;
    },
    preserveTrust,
    directories,
  };
}

function appServerInput(
  input: Input,
  preserveInputOrder = false,
  isolation?: StartThreadOptions["isolatedDynamicTools"],
): TurnStartParams["input"] {
  const items: TurnStartParams["input"] = [];
  const parts: string[] = [];
  function addText(value: string) {
    // Like exec's stdin decoder, strip one BOM at the start of the whole prompt.
    let text = toUSVString(value);
    if (!parts.length) text = text.replace(/^\uFEFF/, "");
    parts.push(text);
    if (preserveInputOrder) items.push({ type: "text", text, text_elements: [] });
  }

  if (typeof input === "string") {
    addText(input);
  } else {
    for (const item of input) {
      if (item.type === "text") addText(item.text);
      else if (isolation) throw new Error("isolatedDynamicTools requires text input");
      else if (item.type === "local_image") items.push({ type: "localImage", path: item.path });
      else throw new Error("Unsupported input type");
    }
  }

  // Match Rust's str::trim. NEXT LINE is whitespace and a second BOM is content.
  const hasText = parts.some((text) => /\P{White_Space}/u.test(text));
  if (!hasText && !items.some((item) => item.type === "localImage")) return [];
  if (!preserveInputOrder && hasText) {
    items.push({ type: "text", text: parts.join("\n\n"), text_elements: [] });
  }
  return items;
}

function trustKey(dir: string) {
  return process.platform === "win32" ? dir.replace(/[A-Z]/g, (c) => c.toLowerCase()) : dir;
}

function hasSavedTrust({ projects }: ConfigReadResponse["config"], dir: string) {
  if (!projects || typeof projects !== "object" || Array.isArray(projects)) return false;
  const saved = projects[dir] ?? projects[trustKey(dir)];
  return saved && typeof saved === "object" && "trust_level" in saved && saved.trust_level;
}

// A checkout with no .codex layer has no disabled reason. A pointer can only
// tighten the approval policy. Never use it to grant trust or load a project.
async function revokedWorktree(
  { config, layers }: Pick<ConfigReadResponse, "config" | "layers">,
  link: string,
) {
  if (
    layers?.some(
      ({ name, disabledReason }) =>
        name.type === "project" &&
        disabledReason?.includes(" is marked as untrusted in the effective configuration."),
    )
  )
    return true;
  if (!Object.keys(config.projects ?? {}).some((key) => hasSavedTrust(config, key) === "untrusted"))
    return false;
  const file = await lstat(link).catch(() => undefined);
  if (!file?.isFile() || file.size > 64 * 1024) return false;
  const pointer = (await readFile(link, "utf8").catch(() => "")).trim();
  const target = pointer.match(/^gitdir:\s*(.+)$/)?.[1];
  if (!target) return false;
  const root = path.resolve(path.dirname(link), target, "../../..");
  if (hasSavedTrust(config, root) === "untrusted") return true;
  // Do not initiate a network lookup for a checkout-supplied UNC path.
  if (process.platform === "win32" && root.startsWith("\\\\")) return true;
  const canonical = await realpath(root).catch(() => undefined);
  return canonical && hasSavedTrust(config, canonical) === "untrusted";
}

// Mirror codex_git_utils::get_git_repo_root, including worktrees with a .git file.
async function findGitRoot(cwd: string) {
  let dir = cwd;
  while (true) {
    const git = path.join(dir, ".git");
    const entry = await stat(git).catch(() => undefined);
    if (
      entry &&
      (!entry.isDirectory() || (await stat(path.join(git, "HEAD")).catch(() => undefined)))
    ) {
      // A linked checkout uses the main repository's trust root.
      return entry.isDirectory() ? { root: dir } : { link: git };
    }
    const parent = path.dirname(dir);
    if (parent === dir) return undefined;
    dir = parent;
  }
}

export function sessionFlags(layers: ConfigReadResponse["layers"]) {
  const flags = layers?.find(({ name }) => name.type === "sessionFlags")?.config;
  if (flags && typeof flags === "object" && !Array.isArray(flags)) return flags;
}

// thread/resume restores saved settings ahead of CLI config. Promote only explicit launch
// overrides, using the server's TOML parsing and precedence for raw and structured values.
export function resumeOverrides(
  { config, layers }: ConfigReadResponse,
  sandboxMode?: ThreadOptions["sandboxMode"],
) {
  const params: Omit<ThreadResumeParams, "threadId"> = {};
  let writableRoots: string[] | undefined;
  const flags = sessionFlags(layers);
  if (!flags) return { params, writableRoots };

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
