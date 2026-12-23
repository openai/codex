import { execFile, spawn } from "node:child_process";
import readline from "node:readline";
import { stripVTControlCharacters } from "node:util";

import {
  abortError,
  findCodexPath,
  INTERNAL_ORIGINATOR_ENV,
  prependPathDirs,
  serializeConfigOverrides,
  toTomlValue,
  TYPESCRIPT_SDK_ORIGINATOR,
} from "./cli";
import type { CodexConfigObject } from "./codexOptions";
import { SandboxMode, ModelReasoningEffort, ApprovalMode, WebSearchMode } from "./threadOptions";
import type { CyberAccessProgram } from "./turnOptions";

export type CodexExecArgs = {
  input: string;

  baseUrl?: string;
  apiKey?: string;
  threadId?: string | null;
  // --thread-source; only applies when creating a new thread
  threadSource?: string;
  images?: string[];
  // --model
  model?: string;
  // --sandbox
  sandboxMode?: SandboxMode;
  // --cd
  workingDirectory?: string;
  // --add-dir
  additionalDirectories?: string[];
  // --skip-git-repo-check
  skipGitRepoCheck?: boolean;
  // --output-schema
  outputSchemaFile?: string;
  // --cyber-access-program
  cyberAccessProgram?: CyberAccessProgram;
  // --effort (or --config model_reasoning_effort on older CLIs)
  modelReasoningEffort?: ModelReasoningEffort;
  // AbortSignal to cancel the execution
  signal?: AbortSignal;
  // --config sandbox_workspace_write.network_access
  networkAccessEnabled?: boolean;
  // --config web_search
  webSearchMode?: WebSearchMode;
  // legacy --config features.web_search_request
  webSearchEnabled?: boolean;
  // --config approval_policy
  approvalPolicy?: ApprovalMode;
};

export class CodexExec {
  private executablePath: string;
  private pathDirs: string[];
  private envOverride?: Record<string, string>;
  private configOverrides?: CodexConfigObject;
  private rawConfigOverrides?: string[];
  private supportsEffort?: Promise<boolean>;

  constructor(
    executablePath: string | null = null,
    env?: Record<string, string>,
    configOverrides?: CodexConfigObject,
    rawConfigOverrides?: string[],
  ) {
    if (executablePath) {
      this.executablePath = executablePath;
      this.pathDirs = [];
    } else {
      const resolved = findCodexPath();
      this.executablePath = resolved.executablePath;
      this.pathDirs = resolved.pathDirs;
    }
    this.envOverride = env;
    this.configOverrides = configOverrides;
    this.rawConfigOverrides = rawConfigOverrides;
  }

  async *run(args: CodexExecArgs): AsyncGenerator<string> {
    const commandArgs: string[] = ["exec", "--experimental-json"];

    if (this.configOverrides) {
      for (const override of serializeConfigOverrides(this.configOverrides)) {
        commandArgs.push("--config", override);
      }
    }

    if (this.rawConfigOverrides) {
      for (const override of this.rawConfigOverrides) {
        commandArgs.push("--config", override);
      }
    }

    if (args.baseUrl) {
      commandArgs.push(
        "--config",
        `openai_base_url=${toTomlValue(args.baseUrl, "openai_base_url")}`,
      );
    }

    if (args.model) {
      commandArgs.push("--model", args.model);
    }

    if (args.threadSource !== undefined && !args.threadId) {
      commandArgs.push("--thread-source", args.threadSource);
    }

    if (args.sandboxMode) {
      commandArgs.push("--sandbox", args.sandboxMode);
    }

    if (args.workingDirectory) {
      commandArgs.push("--cd", args.workingDirectory);
    }

    if (args.additionalDirectories?.length) {
      for (const dir of args.additionalDirectories) {
        commandArgs.push("--add-dir", dir);
      }
    }

    if (args.skipGitRepoCheck) {
      commandArgs.push("--skip-git-repo-check");
    }

    if (args.outputSchemaFile) {
      commandArgs.push("--output-schema", args.outputSchemaFile);
    }

    if (args.cyberAccessProgram !== undefined) {
      commandArgs.push("--cyber-access-program", args.cyberAccessProgram);
    }

    if (args.networkAccessEnabled !== undefined) {
      commandArgs.push(
        "--config",
        `sandbox_workspace_write.network_access=${args.networkAccessEnabled}`,
      );
    }

    if (args.webSearchMode) {
      commandArgs.push("--config", `web_search="${args.webSearchMode}"`);
    } else if (args.webSearchEnabled === true) {
      commandArgs.push("--config", `web_search="live"`);
    } else if (args.webSearchEnabled === false) {
      commandArgs.push("--config", `web_search="disabled"`);
    }

    if (args.approvalPolicy) {
      commandArgs.push("--config", `approval_policy="${args.approvalPolicy}"`);
    }

    const env: Record<string, string> = {};
    if (this.envOverride) {
      Object.assign(env, this.envOverride);
    } else {
      for (const [key, value] of Object.entries(process.env)) {
        if (value !== undefined) {
          env[key] = value;
        }
      }
    }
    if (!env[INTERNAL_ORIGINATOR_ENV]) {
      env[INTERNAL_ORIGINATOR_ENV] = TYPESCRIPT_SDK_ORIGINATOR;
    }
    if (args.apiKey) {
      env.CODEX_API_KEY = args.apiKey;
    }
    if (this.pathDirs.length > 0) {
      prependPathDirs(env, this.pathDirs);
    }

    if (args.modelReasoningEffort) {
      // Probe before starting a turn, so falling back never reruns the prompt.
      if (args.signal?.aborted) {
        throw abortError(args.signal);
      }
      this.supportsEffort ??= new Promise<boolean>((resolve) => {
        execFile(
          this.executablePath,
          ["exec", "--help"],
          { env, timeout: 5_000, killSignal: "SIGKILL", windowsHide: true },
          (error, stdout) =>
            resolve(!error && /^[ \t]+--effort[ \t]+</m.test(stripVTControlCharacters(stdout))),
        );
      });
      const supportsEffort = await waitForEffortProbe(this.supportsEffort, args.signal);
      if (args.signal?.aborted) {
        throw abortError(args.signal);
      }
      if (supportsEffort) {
        commandArgs.push("--effort", args.modelReasoningEffort);
      } else {
        commandArgs.push("--config", `model_reasoning_effort="${args.modelReasoningEffort}"`);
      }
    }

    if (args.threadId) {
      commandArgs.push("resume");
    }

    if (args.images?.length) {
      for (const image of args.images) {
        commandArgs.push("--image", image);
      }
    }

    if (args.threadId) {
      // End option parsing so a thread ID starting with "-" stays positional.
      commandArgs.push("--", args.threadId);
    }

    const child = spawn(this.executablePath, commandArgs, {
      env,
      signal: args.signal,
    });

    let spawnError: unknown | null = null;
    child.once("error", (err) => (spawnError = err));

    if (!child.stdin) {
      child.kill();
      throw new Error("Child process has no stdin");
    }
    child.stdin.write(args.input);
    child.stdin.end();

    if (!child.stdout) {
      child.kill();
      throw new Error("Child process has no stdout");
    }
    const stderrChunks: Buffer[] = [];

    if (child.stderr) {
      child.stderr.on("data", (data) => {
        stderrChunks.push(data);
      });
    }

    const exitPromise = new Promise<{ code: number | null; signal: NodeJS.Signals | null }>(
      (resolve) => {
        child.once("exit", (code, signal) => {
          resolve({ code, signal });
        });
      },
    );

    const rl = readline.createInterface({
      input: child.stdout,
      crlfDelay: Infinity,
    });

    try {
      for await (const line of rl) {
        // `line` is a string (Node sets default encoding to utf8 for readline)
        yield line as string;
      }

      if (spawnError) throw spawnError;
      const { code, signal } = await exitPromise;
      if (code !== 0 || signal) {
        const stderrBuffer = Buffer.concat(stderrChunks);
        const detail = signal ? `signal ${signal}` : `code ${code ?? 1}`;
        throw new Error(`Codex Exec exited with ${detail}: ${stderrBuffer.toString("utf8")}`);
      }
    } finally {
      rl.close();
      child.removeAllListeners();
      try {
        if (!child.killed) child.kill();
      } catch {
        // ignore
      }
    }
  }
}

function waitForEffortProbe(probe: Promise<boolean>, signal?: AbortSignal): Promise<boolean> {
  if (!signal) {
    return probe;
  }
  if (signal.aborted) {
    throw abortError(signal);
  }

  let removeListener: (() => void) | undefined;
  const cancelled = new Promise<never>((_, reject) => {
    const onAbort = () => reject(abortError(signal));
    signal.addEventListener("abort", onAbort, { once: true });
    removeListener = () => signal.removeEventListener("abort", onAbort);
  });

  return Promise.race([probe, cancelled]).finally(() => removeListener?.());
}
