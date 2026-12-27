import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { once } from "node:events";
import { realpathSync } from "node:fs";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { expect, it, jest } from "@jest/globals";

import { appServerApiKey } from "../src/appServerAuth";
import { CodexCli, readCliOutput } from "../src/cli";
import { Codex, type CodexLauncher, type CodexProcess } from "../src/index";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { codexExecPath } from "./testCodex";

it("rejects ambiguous executable selection", () => {
  const launcher = jest.fn<CodexLauncher>();
  expect(() => new Codex({ launcher, codexPathOverride: "codex" })).toThrow("codexPathOverride");
  expect(launcher).not.toHaveBeenCalled();
});

it("passes the prepared arguments, working directory and environment to the launcher", async () => {
  const error = new Error("launch denied");
  const launcher = jest.fn<CodexLauncher>(() => {
    throw error;
  });
  const env = { CODEX_HOME: "./home", PATH: "./bin", CODEX_API_KEY: "old-key" };
  const client = new Codex({
    launcher,
    env,
    apiKey: "test-key",
    config: { features: { plugins: false } },
  });
  const caller = realpathSync(process.env.CODEX_HOME!);
  const cwd = path.join(caller, "project");
  await mkdir(cwd);
  const thread = client.startThread({
    workingDirectory: cwd,
    skipGitRepoCheck: true,
    approvalPolicy: "never",
  });
  const previous = process.cwd();
  try {
    process.chdir(caller);
    const { events } = await thread.runStreamed("private prompt");
    expect(launcher).not.toHaveBeenCalled();
    await expect(events.next()).rejects.toBe(error);
  } finally {
    process.chdir(previous);
  }
  expect(launcher).toHaveBeenCalledWith({
    args: [
      "app-server",
      "--listen",
      "stdio://",
      "--config",
      "features.plugins=false",
      "--config",
      'approval_policy="never"',
      "--config",
      'cli_auth_credentials_store="ephemeral"',
    ],
    cwd: caller,
    env: {
      CODEX_HOME: path.join(caller, "home"),
      PATH: "./bin",
      CODEX_INTERNAL_ORIGINATOR_OVERRIDE: "codex_sdk_ts",
    },
  });
  expect(env.CODEX_API_KEY).toBe("old-key");
});

it("isolates worktree lookups from the checkout and the caller's key", async () => {
  const caller = realpathSync(process.env.CODEX_HOME!);
  const launcher = jest.fn<CodexLauncher>(() => {
    throw new Error("stop before launch");
  });
  const cli = new CodexCli({
    launcher,
    env: { CODEX_API_KEY: "private", PATH: "./bin", CODEX_SQLITE_HOME: "state" },
  });
  const launch = cli.prepareAppServer(path.join(caller, "project"), {}, caller);
  const lookup = await cli.worktreeLookup(launch, undefined);
  expect(() => cli.startAppServer(lookup)).toThrow("stop before launch");
  const [{ cwd, env }] = launcher.mock.calls[0]!;
  expect(cwd).toBe(path.parse(caller).root);
  expect(env.CODEX_API_KEY).toBeUndefined();
  expect(env.PATH).toBe(path.join(caller, "bin"));
  expect(env.CODEX_SQLITE_HOME).toBe(path.join(caller, "state"));
  expect(launch.env.CODEX_API_KEY).toBe("private");
});

it("closes the child before rejecting an abort from inside the launcher", async () => {
  const controller = new AbortController();
  let closed = false;
  const client = new Codex({
    launcher({ cwd, env }) {
      const child = spawn(process.execPath, ["-e", "process.stdin.resume()"], { cwd, env });
      child.once("close", () => (closed = true));
      controller.abort("stop");
      return child;
    },
  });
  await expect(
    client.startThread().run("Hello", { signal: controller.signal }),
  ).rejects.toMatchObject({
    name: "AbortError",
    cause: "stop",
  });
  expect(closed).toBe(true);
});

const linux = process.platform === "linux" ? it : it.skip;

linux("checks the confirmation environment before invoking the launcher", async () => {
  const launcher = jest.fn<CodexLauncher>();
  const client = new Codex({
    launcher,
    env: { CODEX_HOME: process.env.CODEX_HOME!, HTTP_PROXY: "http://127.0.0.1:1" },
  });
  await expect(
    client.startThread().run("Hello", { toolConfirmation: { confirm: () => false } }),
  ).rejects.toThrow("proxy");
  expect(launcher).not.toHaveBeenCalled();
});

linux("honors a confirmation stream closed by the launcher before initialization", async () => {
  let child!: ChildProcessWithoutNullStreams;
  const client = new Codex({
    env: { CODEX_HOME: process.env.CODEX_HOME! },
    launcher({ cwd, env }) {
      // Fail if the SDK writes even the initialize request after the stream closes.
      child = spawn(process.execPath, ["-e", 'process.stdin.on("data", () => process.exit(1))'], {
        cwd,
        env,
      });
      void events.return(undefined);
      return child;
    },
  });
  const { events } = await client.startThread().runStreamed("Hello", {
    toolConfirmation: { confirm: () => false },
  });
  await expect(events.next()).resolves.toMatchObject({ done: true });
  expect(child.exitCode).toBe(0);
});

it("keeps each client's credentials together across Windows launches and MCP lookups", async () => {
  const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
  const launcher = jest.fn<CodexLauncher>(({ args, cwd, env }) => {
    if (args[0] === "app-server") throw new Error("stop before launch");
    return spawn(process.execPath, ["-e", 'console.log(JSON.stringify({name: "demo"}))'], {
      cwd,
      env,
    });
  });
  const options = {
    launcher,
    apiKey: "explicit",
    env: { codex_api_key: "shadowed", CODEX_API_KEY: "original", CODEX_HOME: "first" },
  };
  const cli = new CodexCli(options);
  options.apiKey = "changed";
  options.env.CODEX_API_KEY = "changed";
  options.env.CODEX_HOME = "second";
  try {
    Object.defineProperty(process, "platform", { value: "win32" });
    const launch = cli.prepareAppServer(process.cwd(), {});
    const key = appServerApiKey(cli.options)!;
    expect(appServerApiKey({ env: launch.env })).toBe("original");
    const pluginArgs = ["--plugin-mcp-launch-cwd", "demo@local", "test", launch.cwd];
    expect(() => cli.startAppServer(launch, key, undefined, undefined, pluginArgs)).toThrow(
      "stop before launch",
    );
    expect(launcher.mock.calls[0]![0].args.slice(-4)).toEqual(pluginArgs);
    const read = cli.mcpServerLookup(launch, key, launch.cwd);
    await expect(read("demo", {}, false)).resolves.toEqual({ name: "demo" });
    expect(() => cli.startAppServer(launch, key, "environment")).toThrow("stop before launch");
    const clean = { CODEX_HOME: "first", CODEX_INTERNAL_ORIGINATOR_OVERRIDE: "codex_sdk_ts" };
    expect(launcher.mock.calls.map(([{ env }]) => env)).toEqual([
      clean,
      clean,
      { ...clean, CODEX_API_KEY: "explicit" },
    ]);
    expect(launcher.mock.calls[1]![0].args.slice(-5)).toEqual([
      "mcp",
      "get",
      "--json",
      "--",
      "demo",
    ]);
  } finally {
    Object.defineProperty(process, "platform", platform);
  }
});

it.each(["timeout", "abort", "overflow"])("stops a launcher lookup on %s", async (reason) => {
  const controller = new AbortController();
  let child!: ChildProcessWithoutNullStreams;
  const launcher: CodexLauncher = ({ cwd, env }) => {
    const output = reason === "overflow" ? 'console.log("large");' : "";
    child = spawn(process.execPath, ["-e", output + "setTimeout(() => {}, 10000)"], { cwd, env });
    if (reason === "abort") controller.abort();
    return child;
  };
  await expect(
    readCliOutput(launcher, ["debug", "models", "--bundled"], {
      cwd: process.cwd(),
      env: {},
      timeout: reason === "timeout" ? 50 : 5000,
      maxBuffer: 2,
      signal: controller.signal,
    }),
  ).rejects.toMatchObject({ name: "AbortError" });
  expect(child.killed).toBe(true);
  expect(child.stdout.destroyed).toBe(true);
  expect(child.stderr.destroyed).toBe(true);
});

it("reports a spawn failure through the turn", async () => {
  const client = new Codex({
    launcher: ({ args, cwd, env }) =>
      spawn(path.join(process.env.CODEX_HOME!, "missing"), args, { cwd, env }),
  });
  await expect(client.startThread().run("Hello")).rejects.toMatchObject({ code: "ENOENT" });
});

it("rejects a child that has already closed", async () => {
  const child = spawn(process.execPath, ["-e", ""]);
  await once(child, "close");
  const client = new Codex({ launcher: () => child });
  await expect(client.startThread().run("Hello")).rejects.toThrow("fresh child process");
});

it("handles pipe errors while preserving the launcher's listeners", async () => {
  const error = new Error("stderr pipe failed");
  const onError = jest.fn();
  const client = new Codex({
    launcher({ cwd, env }) {
      const child = spawn(process.execPath, ["-e", "process.stdin.resume()"], { cwd, env });
      child.stderr.on("error", onError);
      child.stderr.destroy(error);
      return child;
    },
  });
  await expect(client.startThread().run("Hello")).rejects.toBe(error);
  expect(onError).toHaveBeenCalledWith(error);
});

it("stops a child returned without piped stdio by a JavaScript launcher", async () => {
  const child = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
  const closed = once(child, "close");
  try {
    const client = new Codex({ launcher: () => child as unknown as CodexProcess });
    await expect(client.startThread().run("Hello")).rejects.toThrow(
      "pipe stdin, stdout and stderr",
    );
    expect(child.killed).toBe(true);
  } finally {
    if (!child.killed) child.kill();
    await closed;
  }
});

it.each(["exit", "abort"])(
  "bounds shutdown when a wrapper leaves inherited pipes open on %s",
  async (mode) => {
    // Keep the pipes open even if the wrapper exits. Stop on pipe closure, with a safety deadline.
    const descendant = `
    process.stdout.on("error", () => process.exit());
    setInterval(() => process.stdout.write(" "), 25);
    setTimeout(() => process.exit(), 10000);
  `;
    const wrapper = `
    require("node:child_process")
      .spawn(process.execPath, ["-e", ${JSON.stringify(descendant)}], { stdio: "inherit" }).unref();
    ${mode === "exit" ? "process.exit(0)" : "setTimeout(() => process.exit(), 10000)"};
  `;
    const controller = new AbortController();
    let child!: ChildProcessWithoutNullStreams;
    const client = new Codex({
      launcher({ cwd, env }) {
        child = spawn(process.execPath, ["-e", wrapper], { cwd, env });
        if (mode === "abort") child.stdout.once("data", () => controller.abort());
        return child;
      },
    });
    const result = client.startThread().run("Hello", { signal: controller.signal });
    if (mode === "abort") {
      await expect(result).rejects.toMatchObject({ name: "AbortError" });
      expect(child.killed).toBe(true);
    } else {
      await expect(result).rejects.toThrow("App Server exited before turn completion");
      expect(child.killed).toBe(false);
    }
    expect(child.stdout.destroyed).toBe(true);
    expect(child.stderr.destroyed).toBe(true);
  },
  7000,
);

it.each(["openai", "custom"])(
  "forwards credentials for %s on streamed and resumed turns",
  async (provider) => {
    const home = realpathSync(process.env.CODEX_HOME!);
    const authPath = path.join(home, "auth.json");
    const saved = JSON.stringify({ OPENAI_API_KEY: "saved-key" });
    await writeFile(authPath, saved);
    const proxy = await startResponsesTestProxy({
      responseBodies: [
        sse(responseStarted("r1"), assistantMessage("First", "m1"), responseCompleted("r1")),
        sse(responseStarted("r2"), assistantMessage("Second", "m2"), responseCompleted("r2")),
      ],
    });
    const closed = jest.fn();
    const launcher = jest.fn<CodexLauncher>(({ args, cwd, env }) => {
      const child = spawn(codexExecPath, args, { cwd, env, windowsHide: true });
      child.once("close", closed);
      return child;
    });
    const options = {
      launcher,
      env: { CODEX_HOME: home, HOME: home, PATH: process.env.PATH ?? "", CODEX_API_KEY: "env-key" },
      baseUrl: proxy.url,
      config: {
        model_provider: provider,
        model_providers: {
          custom: {
            name: "Custom provider",
            base_url: proxy.url,
            wire_api: "responses",
            env_key: "CODEX_API_KEY",
          },
        },
        features: { plugins: false, api_key_model_discovery: false },
      },
    };
    try {
      const client = new Codex({ ...options, apiKey: "fixture-key" });
      const signal = AbortSignal.timeout(15000);
      const thread = client.startThread({ model: "fixture" });
      const { events } = await thread.runStreamed("first input", { signal });
      const messages = [];
      for await (const event of events) {
        if (event.type === "item.completed" && event.item.type === "agent_message") {
          messages.push(event.item.text);
        }
      }
      expect(messages).toEqual(["First"]);
      expect(closed).toHaveBeenCalledTimes(provider === "openai" ? 1 : 2);
      const resumed = new Codex(options).resumeThread(thread.id!);
      expect((await resumed.run("second input", { signal })).finalResponse).toBe("Second");
      expect(resumed.id).toBe(thread.id);
      // The fourth process checks the bundled catalog on resume, without the client's keys.
      expect(closed).toHaveBeenCalledTimes(4);
      expect(launcher.mock.calls[3]![0].args).toEqual(["debug", "models", "--bundled"]);
      expect(launcher.mock.calls[3]![0].env).toEqual({ CODEX_HOME: home, PATH: options.env.PATH });
      // An OpenAI login uses stdin. A custom env_key requires a second launch with
      // the explicit key. Only OpenAI needs an account check for the inherited key.
      const servers = launcher.mock.calls.filter(([{ args }]) => args[0] === "app-server");
      expect(servers.map(([{ env }]) => env.CODEX_API_KEY)).toEqual(
        provider === "openai"
          ? [undefined, "env-key", "env-key"]
          : [undefined, "fixture-key", "env-key"],
      );
      for (const [{ args }] of launcher.mock.calls) {
        expect(args.join(" ")).not.toMatch(/fixture-key|env-key|saved-key/);
      }
      expect(proxy.requests.map((request) => request.headers.authorization)).toEqual([
        "Bearer fixture-key",
        "Bearer env-key",
      ]);
      expect(await readFile(authPath, "utf8")).toBe(saved);
    } finally {
      await proxy.close();
    }
  },
  20000,
);
