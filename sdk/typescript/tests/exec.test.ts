import * as child_process from "node:child_process";
import { EventEmitter, getEventListeners } from "node:events";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { PassThrough } from "node:stream";

import { describe, expect, it } from "@jest/globals";

import type { CodexConfigObject } from "../src/codexOptions";

jest.mock("node:child_process", () => {
  const actual = jest.requireActual<typeof import("node:child_process")>("node:child_process");
  return { ...actual, execFile: jest.fn(), spawn: jest.fn() };
});

const _actualChildProcess =
  jest.requireActual<typeof import("node:child_process")>("node:child_process");
const spawnMock = child_process.spawn as jest.MockedFunction<typeof _actualChildProcess.spawn>;
const execFileMock = jest.mocked(child_process.execFile);

class FakeChildProcess extends EventEmitter {
  stdin = new PassThrough();
  stdout = new PassThrough();
  stderr = new PassThrough();
  killed = false;

  kill(): boolean {
    this.killed = true;
    return true;
  }
}

function createEarlyExitChild(exitCode = 2): FakeChildProcess {
  const child = new FakeChildProcess();
  setImmediate(() => {
    child.stderr.write("boom");
    child.emit("exit", exitCode, null);
    setImmediate(() => {
      child.stdout.end();
      child.stderr.end();
    });
  });
  return child;
}

const delay = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

describe("CodexExec", () => {
  it("rejects when exit happens before stdout closes", async () => {
    const { CodexExec } = await import("../src/exec");
    const child = createEarlyExitChild();
    spawnMock.mockReturnValue(child as unknown as child_process.ChildProcess);

    const exec = new CodexExec("codex");
    const runPromise = (async () => {
      for await (const _ of exec.run({ input: "hi" })) {
        // no-op
      }
    })().then(
      () => ({ status: "resolved" as const }),
      (error) => ({ status: "rejected" as const, error }),
    );

    const result = await Promise.race([
      runPromise,
      delay(500).then(() => ({ status: "timeout" as const })),
    ]);

    expect(result.status).toBe("rejected");
    if (result.status === "rejected") {
      expect(result.error).toBeInstanceOf(Error);
      expect(result.error.message).toMatch(/Codex Exec exited/);
    }
  });

  it("keeps a flag-like thread ID positional after resume image options", async () => {
    const { CodexExec } = await import("../src/exec");
    spawnMock.mockClear();
    const child = new FakeChildProcess();
    spawnMock.mockReturnValue(child as unknown as child_process.ChildProcess);

    setImmediate(() => {
      child.stdout.end();
      child.stderr.end();
      child.emit("exit", 0, null);
    });

    const exec = new CodexExec("codex");
    for await (const _ of exec.run({ input: "hi", images: ["img.png"], threadId: "--last" })) {
      // no-op
    }

    expect(spawnMock.mock.calls[0]?.[1]).toEqual([
      "exec",
      "--experimental-json",
      "resume",
      "--image",
      "img.png",
      "--",
      "--last",
    ]);
  });

  const configOverrideCases: {
    name: string;
    config?: CodexConfigObject;
    configOverrides?: string[];
    expectedOverrides: string[];
  }[] = [
    {
      name: "ordinary and dotted structured keys without changing their meaning",
      config: {
        model_providers: { "mock.name": "Mock provider" },
        "features.shell_snapshot": false,
        features: { plugins: false },
        sandbox_workspace_write: { network_access: true },
      },
      expectedOverrides: [
        'model_providers.mock.name="Mock provider"',
        "features.shell_snapshot=false",
        "features.plugins=false",
        "sandbox_workspace_write.network_access=true",
      ],
    },
    {
      name: "raw inline filesystem permissions without altering literal map keys",
      configOverrides: [
        'permissions.worker.filesystem={glob_scan_max_depth=4,":root"="read",":workspace_roots"="read","/repo/.env"="deny","/repo/**/*.pem"="deny","/repo/with spaces/.env"="deny","C:\\\\repo\\\\secret.env"="deny"}',
      ],
      expectedOverrides: [
        'permissions.worker.filesystem={glob_scan_max_depth=4,":root"="read",":workspace_roots"="read","/repo/.env"="deny","/repo/**/*.pem"="deny","/repo/with spaces/.env"="deny","C:\\\\repo\\\\secret.env"="deny"}',
      ],
    },
    {
      name: "raw profile names containing periods and spaces",
      configOverrides: [
        'permissions={"scan.profile with spaces"={filesystem={":root"="read","/repo/.env"="deny"}}}',
      ],
      expectedOverrides: [
        'permissions={"scan.profile with spaces"={filesystem={":root"="read","/repo/.env"="deny"}}}',
      ],
    },
    {
      name: "structured overrides before ordered raw overrides and duplicates",
      config: { approval_policy: "never", features: { plugins: false } },
      configOverrides: ['approval_policy="on-failure"', 'approval_policy="on-request"'],
      expectedOverrides: [
        'approval_policy="never"',
        "features.plugins=false",
        'approval_policy="on-failure"',
        'approval_policy="on-request"',
      ],
    },
    {
      name: "an empty raw override list without changing structured configuration",
      config: { retry_budget: 3 },
      configOverrides: [],
      expectedOverrides: ["retry_budget=3"],
    },
  ];

  it.each(configOverrideCases)(
    "passes $name to the Codex CLI",
    async ({ config, configOverrides, expectedOverrides }) => {
      const { CodexExec } = await import("../src/exec");
      spawnMock.mockClear();
      const child = new FakeChildProcess();
      spawnMock.mockReturnValue(child as unknown as child_process.ChildProcess);

      setImmediate(() => {
        child.stdout.end();
        child.stderr.end();
        child.emit("exit", 0, null);
      });

      const exec = new CodexExec("codex", undefined, config, configOverrides);
      for await (const _ of exec.run({ input: "hi" })) {
        // no-op
      }

      const commandArgs = spawnMock.mock.calls[0]?.[1] as string[] | undefined;
      expect(commandArgs).toEqual([
        "exec",
        "--experimental-json",
        ...expectedOverrides.flatMap((override) => ["--config", override]),
      ]);
    },
  );

  it("passes the thread source when starting a new thread", async () => {
    const { CodexExec } = await import("../src/exec");
    spawnMock.mockClear();
    execFileMock.mockClear();
    const child = new FakeChildProcess();
    spawnMock.mockReturnValue(child as unknown as child_process.ChildProcess);

    setImmediate(() => {
      child.stdout.end();
      child.stderr.end();
      child.emit("exit", 0, null);
    });

    const exec = new CodexExec("codex");
    for await (const _ of exec.run({ input: "hi", threadSource: "automated_review" })) {
      // no-op
    }

    expect(spawnMock.mock.calls[0]?.[1]).toEqual([
      "exec",
      "--experimental-json",
      "--thread-source",
      "automated_review",
    ]);
    expect(execFileMock).not.toHaveBeenCalled();
  });

  it.each([
    {
      name: "an advertised effort flag",
      help: "Options:\n      --effort <EFFORT>\n          Set reasoning effort",
      expected: ["--effort", "persistent"],
    },
    {
      name: "an effort flag in colored help",
      help: "Options:\n      \x1b[1m--effort\x1b[0m \x1b[4m<EFFORT>\x1b[0m",
      expected: ["--effort", "persistent"],
    },
    {
      name: "a legacy config override",
      help: "Options:\n      --model <MODEL>\n          Select a model",
      expected: ["--config", 'model_reasoning_effort="persistent"'],
    },
  ])("uses $name for new and resumed turns", async ({ help, expected }) => {
    const { CodexExec } = await import("../src/exec");
    spawnMock.mockClear();
    execFileMock.mockClear();
    execFileMock.mockImplementation((_file, _args, _options, callback) => {
      const child = new FakeChildProcess();
      setImmediate(() => callback?.(null, help, ""));
      return child as unknown as child_process.ChildProcess;
    });
    spawnMock.mockImplementation(
      () => createEarlyExitChild(0) as unknown as child_process.ChildProcess,
    );

    const exec = new CodexExec("codex", undefined, { model_reasoning_effort: "low" }, [
      'model_reasoning_effort="medium"',
    ]);
    for (const threadId of [undefined, "thread-id"]) {
      for await (const _ of exec.run({
        input: "hi",
        modelReasoningEffort: "persistent",
        threadId,
      })) {
        // no-op
      }
    }

    expect(execFileMock).toHaveBeenCalledTimes(1);
    expect(execFileMock.mock.calls[0]?.[1]).toEqual(["exec", "--help"]);
    const common = [
      "exec",
      "--experimental-json",
      "--config",
      'model_reasoning_effort="low"',
      "--config",
      'model_reasoning_effort="medium"',
      ...expected,
    ];
    expect(spawnMock.mock.calls.map((call) => call[1])).toEqual([
      common,
      [...common, "resume", "--", "thread-id"],
    ]);
  });

  it("reports an already cancelled turn without starting the effort probe", async () => {
    const { CodexExec } = await import("../src/exec");
    spawnMock.mockClear();
    execFileMock.mockClear();
    const signal = AbortSignal.abort("stop");
    const exec = new CodexExec("codex");

    await expect(
      exec.run({ input: "hi", modelReasoningEffort: "high", signal }).next(),
    ).rejects.toMatchObject({ name: "AbortError", code: "ABORT_ERR", cause: "stop" });
    expect(execFileMock).not.toHaveBeenCalled();
    expect(spawnMock).not.toHaveBeenCalled();
  });

  it("cancels one turn's effort probe wait while another turn continues", async () => {
    const { CodexExec } = await import("../src/exec");
    const cancelled = new AbortController();
    const continuing = new AbortController();
    spawnMock.mockClear();
    execFileMock.mockClear();
    execFileMock.mockReturnValue(new FakeChildProcess() as unknown as child_process.ChildProcess);
    spawnMock.mockImplementation(
      () => createEarlyExitChild(0) as unknown as child_process.ChildProcess,
    );

    const exec = new CodexExec("codex");
    const args = { input: "hi", modelReasoningEffort: "high" } as const;
    const cancelledTurn = exec.run({ ...args, signal: cancelled.signal }).next();
    const continuingTurn = exec.run({ ...args, signal: continuing.signal }).next();
    const rejection = expect(cancelledTurn).rejects.toMatchObject({
      name: "AbortError",
      code: "ABORT_ERR",
      cause: "stop",
    });
    cancelled.abort("stop");

    await rejection;
    expect(spawnMock).not.toHaveBeenCalled();
    expect(getEventListeners(cancelled.signal, "abort")).toEqual([]);
    expect(execFileMock).toHaveBeenCalledTimes(1);

    const completeProbe = execFileMock.mock.calls[0]?.[3];
    completeProbe?.(null, "Options:\n      --effort <EFFORT>", "");
    await expect(continuingTurn).resolves.toEqual({ done: true, value: undefined });
    expect(spawnMock.mock.calls.map((call) => call[1])).toEqual([
      ["exec", "--experimental-json", "--effort", "high"],
    ]);
    expect(getEventListeners(continuing.signal, "abort")).toEqual([]);
  });

  it("lets SDK-managed and thread settings override raw configuration when resuming", async () => {
    const { CodexExec } = await import("../src/exec");
    spawnMock.mockClear();
    const child = new FakeChildProcess();
    spawnMock.mockReturnValue(child as unknown as child_process.ChildProcess);

    setImmediate(() => {
      child.stdout.end();
      child.stderr.end();
      child.emit("exit", 0, null);
    });

    const exec = new CodexExec("codex", undefined, { approval_policy: "never" }, [
      'approval_policy="on-failure"',
      'openai_base_url="https://raw.example.test"',
      "sandbox_workspace_write={network_access=true}",
    ]);
    for await (const _ of exec.run({
      input: "resume with overrides",
      threadId: "thread-id",
      threadSource: "should_not_override",
      baseUrl: "https://managed.example.test",
      approvalPolicy: "on-request",
      networkAccessEnabled: false,
    })) {
      // no-op
    }

    const commandArgs = spawnMock.mock.calls[0]?.[1] as string[] | undefined;
    expect(commandArgs).toEqual([
      "exec",
      "--experimental-json",
      "--config",
      'approval_policy="never"',
      "--config",
      'approval_policy="on-failure"',
      "--config",
      'openai_base_url="https://raw.example.test"',
      "--config",
      "sandbox_workspace_write={network_access=true}",
      "--config",
      'openai_base_url="https://managed.example.test"',
      "--config",
      "sandbox_workspace_write.network_access=false",
      "--config",
      'approval_policy="on-request"',
      "resume",
      "--",
      "thread-id",
    ]);
  });

  it("allows overriding the env passed to the Codex CLI", async () => {
    const { CodexExec } = await import("../src/exec");
    spawnMock.mockClear();
    const child = new FakeChildProcess();
    spawnMock.mockReturnValue(child as unknown as child_process.ChildProcess);

    setImmediate(() => {
      child.stdout.end();
      child.stderr.end();
      child.emit("exit", 0, null);
    });

    process.env.CODEX_ENV_SHOULD_NOT_LEAK = "leak";

    try {
      const exec = new CodexExec("codex", {
        CODEX_HOME: "/tmp/codex-home",
        CUSTOM_ENV: "custom",
      });

      for await (const _ of exec.run({
        input: "custom env",
        apiKey: "test",
        baseUrl: "https://example.test",
      })) {
        // no-op
      }

      const commandArgs = spawnMock.mock.calls[0]?.[1] as string[] | undefined;
      expect(commandArgs).toBeDefined();
      const spawnOptions = spawnMock.mock.calls[0]?.[2] as child_process.SpawnOptions | undefined;
      const spawnEnv = spawnOptions?.env as Record<string, string> | undefined;
      expect(spawnEnv).toBeDefined();
      if (!spawnEnv || !commandArgs) {
        throw new Error("Spawn args missing");
      }

      expect(spawnEnv.CODEX_HOME).toBe("/tmp/codex-home");
      expect(spawnEnv.CUSTOM_ENV).toBe("custom");
      expect(spawnEnv.CODEX_ENV_SHOULD_NOT_LEAK).toBeUndefined();
      expect(spawnEnv.CODEX_API_KEY).toBe("test");
      expect(spawnEnv.CODEX_INTERNAL_ORIGINATOR_OVERRIDE).toBeDefined();
      expect(commandArgs).toContain("--config");
      expect(commandArgs).toContain(`openai_base_url=${JSON.stringify("https://example.test")}`);
    } finally {
      delete process.env.CODEX_ENV_SHOULD_NOT_LEAK;
    }
  });

  it("resolves the package-layout binary and PATH directory", async () => {
    const { resolveNativePackage } = await import("../src/exec");
    const vendorRoot = mkdtempSync(path.join(tmpdir(), "codex-sdk-vendor-"));
    const packageRoot = path.join(vendorRoot, "x86_64-unknown-linux-musl");
    const binDir = path.join(packageRoot, "bin");
    const pathDir = path.join(packageRoot, "codex-path");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(pathDir, { recursive: true });
    writeFileSync(path.join(packageRoot, "codex-package.json"), "{}");
    writeFileSync(path.join(binDir, "codex"), "");

    expect(resolveNativePackage(vendorRoot, "x86_64-unknown-linux-musl", "codex")).toEqual({
      executablePath: path.join(binDir, "codex"),
      pathDirs: [pathDir],
    });
  });

  it("falls back to the legacy binary layout", async () => {
    const { resolveNativePackage } = await import("../src/exec");
    const vendorRoot = mkdtempSync(path.join(tmpdir(), "codex-sdk-vendor-"));
    const packageRoot = path.join(vendorRoot, "x86_64-unknown-linux-musl");
    const binDir = path.join(packageRoot, "codex");
    const pathDir = path.join(packageRoot, "path");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(pathDir, { recursive: true });
    writeFileSync(path.join(binDir, "codex"), "");

    expect(resolveNativePackage(vendorRoot, "x86_64-unknown-linux-musl", "codex")).toEqual({
      executablePath: path.join(binDir, "codex"),
      pathDirs: [pathDir],
    });
  });

  it("prepends package PATH entries without duplicating them", async () => {
    const { prependPathDirs } = await import("../src/exec");
    const pathDir = path.join(tmpdir(), "codex-path");
    const env = { PATH: `/usr/bin${path.delimiter}${pathDir}` };

    prependPathDirs(env, [pathDir]);

    expect(env).toEqual({ PATH: `${pathDir}${path.delimiter}/usr/bin` });
  });

  it("preserves the Windows Path key when prepending package PATH entries", async () => {
    const { prependPathDirs } = await import("../src/exec");
    const pathDir = path.join(tmpdir(), "codex-path");
    const env = { PATH: "/usr/bin", Path: `C\\Windows${path.delimiter}${pathDir}` };

    prependPathDirs(env, [pathDir], "win32");

    expect(env).toEqual({ Path: `${pathDir}${path.delimiter}C\\Windows` });
  });
});
