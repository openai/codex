import { fork } from "node:child_process";
import { once } from "node:events";
import { addAbortSignal } from "node:stream";
import { text } from "node:stream/consumers";
import type { JsonValue } from "../../../codex-rs/app-server-protocol/schema/typescript/serde_json/JsonValue";
import type { HooksListResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/HooksListResponse";
import type { CodexOptions } from "./codexOptions";

/** Review the declaration and its dependencies before supplying a pin. */
export class PreToolUseHookReviewError extends Error {
  readonly key: string;
  readonly hash: string;

  constructor(key: string, hash: string) {
    super("Review and pin the required PreToolUse hook before running a turn.");
    this.name = "PreToolUseHookReviewError";
    this.key = key;
    this.hash = hash;
  }
}

export function checkPreToolUseHook(
  required: NonNullable<CodexOptions["requiredPreToolUseHook"]>,
  { data }: HooksListResponse,
) {
  const entry = data[0];
  const matches = entry?.hooks.filter(
    (hook) =>
      hook.source === "sessionFlags" &&
      hook.eventName === "preToolUse" &&
      hook.handlerType === "command" &&
      hook.command === required.command &&
      hook.matcher === required.matcher &&
      hook.async === false &&
      hook.enabled === true,
  );
  const hook = matches?.[0];
  if (
    data.length !== 1 ||
    !entry ||
    entry.errors.length ||
    matches?.length !== 1 ||
    !hook ||
    typeof hook.key !== "string" ||
    !hook.key ||
    !/^sha256:[0-9a-f]{64}$/.test(hook.currentHash)
  ) {
    throw new Error("Expected one enabled synchronous PreToolUse command. Check hook policy.");
  }
  if (!required.pin) throw new PreToolUseHookReviewError(hook.key, hook.currentHash);
  if (
    hook.trustStatus !== "trusted" ||
    hook.key !== required.pin.key ||
    hook.currentHash !== required.pin.hash
  ) {
    throw new Error("Required PreToolUse hook changed or is not trusted.");
  }
}

/** A proposed tool call, in the CLI's hook representation. */
export type PreToolUseEvent = {
  sessionId: string;
  turnId: string;
  agentId?: string;
  agentType?: string;
  model?: string;
  permissionMode?: string;
  transcriptPath?: string | null;
  cwd: string;
  /** Only present when the CLI supports and honors includeWorkspaceRoots. */
  workspaceRoots?: string[];
  /** Workspace before the shell changed directories for an intercepted patch. */
  workspaceCwd?: string;
  toolName: string;
  toolUseId: string;
  /** ID of the shell call that invoked an intercepted patch. */
  parentToolUseId?: string;
  /** True for a recorded review without execution. */
  reviewOnly?: boolean;
  /** Only false confirms that the target shares the hook's filesystem. */
  toolTargetIsRemote?: boolean;
  /** Function and MCP tools can supply any JSON value or malformed arguments as text. */
  toolInput: JsonValue;
};

export type PreToolUseDecision =
  | { decision: "continue" }
  | { decision: "deny"; reason: string }
  | { decision: "rewrite"; updatedInput: Record<string, unknown> };

export type PreToolUseHook = (
  event: PreToolUseEvent,
) => PreToolUseDecision | Promise<PreToolUseDecision>;

export type PreToolUseHookOptions = {
  /** Callback process deadline in milliseconds. Defaults to 10 seconds. */
  timeoutMs?: number;
  signal?: AbortSignal;
};

/**
 * Handle one synchronous PreToolUse command in a dedicated Node process.
 * Cancellation signals this process group if the command is its POSIX leader.
 * Never run this command in a pipeline or a shared application process.
 * Supply an absolute file URL for a trusted module with a default PreToolUseHook export.
 * Reserve stdin, stdout, stderr and the exit status for the CLI hook protocol.
 * Configure onFailure = "block" so the CLI also blocks command startup failures.
 */
export async function runPreToolUseHook(
  policy: URL,
  { timeoutMs = 10_000, signal }: PreToolUseHookOptions = {},
): Promise<void> {
  try {
    signal?.throwIfAborted();
    const input = signal ? addAbortSignal(signal, process.stdin) : process.stdin;
    const event = parseEvent(JSON.parse(await text(input), checkNumber));
    const result = await decide(policy, event, timeoutMs, signal);
    if (result.decision === "deny") {
      // Rust trims U+0085 too. A blank stderr turns a veto into a hook failure.
      if (typeof result.reason !== "string" || !/[^\s\u0085]/u.test(result.reason)) {
        throw new Error("Missing denial reason");
      }
      deny(result.reason);
    } else if (result.decision === "continue") {
      process.stdout.write("{}\n");
    } else if (result.decision === "rewrite" && isObject(result.updatedInput)) {
      process.stdout.write(
        JSON.stringify({
          hookSpecificOutput: {
            hookEventName: "PreToolUse",
            permissionDecision: "allow",
            updatedInput: result.updatedInput,
          },
        }) + "\n",
      );
    } else {
      throw new Error("Invalid decision");
    }
  } catch {
    // Exceptions can contain secrets. Only explicit denial reasons go to the model.
    deny("PreToolUse callback failed or was cancelled.");
  }
}

function deny(reason: string): void {
  // Exit code 2 with a nonempty reason on stderr vetoes the call.
  process.exitCode = 2;
  process.stderr.write(reason + "\n");
}

async function decide(
  policy: URL,
  event: PreToolUseEvent,
  timeoutMs: number,
  signal?: AbortSignal,
): Promise<PreToolUseDecision> {
  if (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 2_147_483_647) {
    throw new Error("Invalid hook timeout");
  }
  if (policy.protocol !== "file:") throw new Error("Expected a local hook module");
  signal?.throwIfAborted();
  // Only this parent owns the CLI protocol. Even inherited file descriptor
  // writes from a policy subprocess cannot become a tool rewrite.
  const extension = import.meta.url.endsWith(".ts") ? "ts" : "js";
  const runner = new URL(`./preToolUseRunner.${extension}`, import.meta.url);
  const deadline = performance.now() + timeoutMs;
  // Stay in the CLI's hook group so its timeout can stop even a busy policy.
  const child = fork(runner, [policy.href], {
    execArgv: [],
    stdio: ["ignore", "pipe", "ignore", "ipc"],
  });
  let response: unknown;
  let invalid = false;
  function cancel() {
    if (invalid) return;
    invalid = true;
    // An inherited pipe may outlive the runner. Bound the wait for close too.
    child.stdout!.destroy();
    child.kill("SIGKILL");
    if (process.platform !== "win32" && process.pid > 1) {
      // POSIX "exec node ..." makes this dedicated command the hook group
      // leader. Never target a group belonging to a caller or parent shell.
      const ignore = () => {};
      process.once("SIGTERM", ignore);
      try {
        process.kill(-process.pid, "SIGTERM");
      } catch {
        // No such group when the launcher is not the leader.
        process.off("SIGTERM", ignore);
      }
    }
  }
  const timer = setTimeout(cancel, timeoutMs);
  signal?.addEventListener("abort", cancel, { once: true });
  child.stdout!.once("data", cancel);
  child.on("message", (message) => {
    if (response !== undefined) cancel();
    response = message;
  });
  try {
    const closed = once(child, "close");
    child.send(event);
    const [code] = await closed;
    if (code !== 0 || invalid || typeof response !== "string" || performance.now() >= deadline) {
      throw new Error("Invalid policy response");
    }
    return JSON.parse(response, checkNumber);
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener("abort", cancel);
  }
}

// Reject rounded IDs and negative zero before IPC can change the policy input.
// JSON.parse visits nested values too, including objects inside arrays.
function checkNumber(_key: string, value: unknown): unknown {
  if (
    typeof value === "number" &&
    (!Number.isFinite(value) ||
      Object.is(value, -0) ||
      (Number.isInteger(value) && !Number.isSafeInteger(value)))
  ) {
    throw new Error("Unsafe hook number");
  }
  return value;
}

function isObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function parseEvent(value: JsonValue): PreToolUseEvent {
  if (
    !isObject(value) ||
    value.hook_event_name !== "PreToolUse" ||
    typeof value.session_id !== "string" ||
    typeof value.turn_id !== "string" ||
    (value.agent_id !== undefined && typeof value.agent_id !== "string") ||
    (value.agent_type !== undefined && typeof value.agent_type !== "string") ||
    (value.model !== undefined && typeof value.model !== "string") ||
    (value.permission_mode !== undefined && typeof value.permission_mode !== "string") ||
    (value.transcript_path != null && typeof value.transcript_path !== "string") ||
    typeof value.cwd !== "string" ||
    (value.workspace_roots !== undefined &&
      (!Array.isArray(value.workspace_roots) ||
        !value.workspace_roots.every((root) => typeof root === "string"))) ||
    (value.workspace_cwd !== undefined && typeof value.workspace_cwd !== "string") ||
    typeof value.tool_name !== "string" ||
    typeof value.tool_use_id !== "string" ||
    (value.parent_tool_use_id !== undefined && typeof value.parent_tool_use_id !== "string") ||
    (value.review_only !== undefined && typeof value.review_only !== "boolean") ||
    (value.tool_target_is_remote !== undefined &&
      typeof value.tool_target_is_remote !== "boolean") ||
    value.tool_input === undefined
  ) {
    throw new Error("Invalid PreToolUse event");
  }
  return {
    sessionId: value.session_id,
    turnId: value.turn_id,
    agentId: value.agent_id,
    agentType: value.agent_type,
    model: value.model,
    permissionMode: value.permission_mode,
    transcriptPath: value.transcript_path,
    cwd: value.cwd,
    workspaceRoots: value.workspace_roots,
    workspaceCwd: value.workspace_cwd,
    toolName: value.tool_name,
    toolUseId: value.tool_use_id,
    parentToolUseId: value.parent_tool_use_id,
    toolInput: value.tool_input,
    reviewOnly: value.review_only,
    toolTargetIsRemote: value.tool_target_is_remote,
  };
}
