import { once } from "node:events";
import fs, { writeFileSync, unlinkSync } from "node:fs";
import { appendFile, mkdir, readFile, symlink, writeFile } from "node:fs/promises";
import { createServer, Server, ServerResponse } from "node:http";
import { connect, type Socket } from "node:net";
import path from "node:path";
import { AppServerConnection } from "../src/appServerConnection";
import { appServerSpy } from "./appServerSpy";
import { ToolConfirmation } from "../src/toolConfirmation";
import type { ActiveTurn, ToolConfirmationRequest, TurnOptions, ThreadOptions } from "../src/index";
import { describe, expect, it, jest } from "@jest/globals";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

const hook = {
  type: "mcp_tool",
  server: "sdk_confirmation",
  tool: "confirm",
  onFailure: "block",
  timeout: 60,
  input: {
    session_id: "${session_id}",
    turn_id: "${turn_id}",
    tool_use_id: "${tool_use_id}",
    cwd: "${cwd}",
    tool_name: "${tool_name}",
    tool_input: "${tool_input}",
  },
};
const done = sse(responseStarted("done"), assistantMessage("Done"), responseCompleted("done"));
function call(
  id: string,
  name = "view_image",
  args: unknown = { path: "pixel.png" },
  namespace?: string,
) {
  return sse(
    responseStarted(id),
    {
      type: "response.output_item.done",
      item: {
        type: "function_call",
        call_id: id,
        name,
        namespace,
        arguments: typeof args === "string" ? args : JSON.stringify(args),
      },
    },
    responseCompleted(id),
  );
}

async function fixture(declarations: object[] = [hook], trusted = true) {
  const home = process.env.CODEX_HOME!;
  const cwd = path.join(home, "work");
  await mkdir(cwd);
  await writeFile(
    path.join(cwd, "pixel.png"),
    Buffer.from(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
      "base64",
    ),
  );
  const file = path.join(home, "hooks.json");
  await writeFile(file, JSON.stringify({ hooks: { PreToolUse: [{ hooks: declarations }] } }));
  // Only the fixed hook in this disposable test home is trusted.
  const key = JSON.stringify(file + ":pre_tool_use:0:0");
  await writeFile(
    path.join(home, "config.toml"),
    `[agents]
enabled=false
${
  trusted
    ? `[hooks.state.${key}]
trusted_hash="sha256:0ce1576fe35be5168d6e93ea09dc7c82fd2c69f9a126d387bb127811359a207f"`
    : ""
}`,
  );
  const env = { HOME: home, CODEX_HOME: home, PATH: process.env.PATH! };
  const thread = (url: string, extra: Record<string, string> = {}, options: ThreadOptions = {}) =>
    createTestClient({
      baseUrl: url,
      env: { ...env, ...extra },
      inheritEnv: false,
    }).client.startThread({
      workingDirectory: cwd,
      skipGitRepoCheck: true,
      sandboxMode: "read-only",
      approvalPolicy: "never",
      ...options,
    });
  return { home, cwd, thread };
}

const linux = process.platform === "linux" ? describe : describe.skip;
linux("Tool confirmation", () => {
  it("keeps question answers separate from tool confirmation on the same stream", async () => {
    const { thread } = await fixture();
    const ask = call("ask", "request_user_input", {
      questions: [
        {
          id: "color",
          header: "Palette",
          question: "Which color?",
          options: [
            { label: "Red", description: "Warm" },
            { label: "Blue", description: "Cool" },
          ],
        },
      ],
    });
    const proxy = await startResponsesTestProxy({ responseBodies: [ask, call("inspect"), done] });
    const onUserInput = jest.fn(() => ({ color: "Blue" }));
    const confirm = jest.fn(({ toolUseId }: ToolConfirmationRequest) => toolUseId === "ask");
    const options: TurnOptions = { onUserInput, toolConfirmation: { confirm } };
    try {
      const { events } = await thread(proxy.url).runStreamed("Choose and inspect", options);
      options.onUserInput = () => ({ color: "Red" });
      options.toolConfirmation = { confirm: () => true };
      for await (const event of events) {
        if (event.type === "turn.completed") break;
      }
      expect(onUserInput).toHaveBeenCalledTimes(1);
      expect(proxy.requests[1]!.json.input).toContainEqual(
        expect.objectContaining({
          call_id: "ask",
          output: JSON.stringify({ answers: { color: { answers: ["Blue"] } } }),
        }),
      );
      expect(confirm).toHaveBeenCalledWith(
        expect.objectContaining({ toolUseId: "inspect" }),
        expect.anything(),
      );
      expect(proxy.requests[2]?.body).toContain("Tool use was not confirmed");
      expect(proxy.requests[2]?.body).not.toContain("input_image");
    } finally {
      await proxy.close();
    }
  }, 30000);

  it("isolates the replacement process after an environment login", async () => {
    const { home, cwd } = await fixture();
    const proxy = await startResponsesTestProxy({ responseBodies: [call("check"), done] });
    const spy = appServerSpy();
    const { client } = createTestClient({
      baseUrl: proxy.url,
      inheritEnv: false,
      env: { CODEX_HOME: home, HOME: home, PATH: process.env.PATH!, CODEX_API_KEY: "test-only" },
      config: { model_provider: "openai", features: { api_key_model_discovery: false } },
    });
    const confirm = jest.fn(() => false);
    try {
      const thread = client.startThread({
        model: "fixture",
        sandboxMode: "read-only",
        workingDirectory: cwd,
        skipGitRepoCheck: true,
      });
      await thread.run("Inspect", { toolConfirmation: { confirm } });
      expect(spy.children).toHaveLength(2);
      expect(spy.params("remoteControl/disable")).toEqual([
        { ephemeral: true },
        { ephemeral: true },
      ]);
      expect(spy.params("thread/start")).toHaveLength(1);
      expect(proxy.requests[0]?.headers.authorization).toBe("Bearer test-only");
      expect(confirm).toHaveBeenCalledTimes(1);
      expect(proxy.requests[1]?.body).toContain("Tool use was not confirmed");
    } finally {
      spy.restore();
      await proxy.close();
    }
  }, 30000);

  it.each([false, true])(
    "checks the linked worktree before confirming tools (competing hook: %s)",
    async (competing) => {
      const { home, cwd, thread } = await fixture();
      const main = path.join(home, "main");
      const git = path.join(main, ".git", "worktrees", "work");
      await mkdir(git, { recursive: true });
      await writeFile(path.join(main, ".git", "HEAD"), "ref: refs/heads/main\n");
      await writeFile(path.join(cwd, ".git"), `gitdir: ${git}\n`);
      await writeFile(path.join(git, "HEAD"), "ref: refs/heads/work\n");
      await writeFile(path.join(git, "gitdir"), path.join(cwd, ".git"));
      await writeFile(path.join(git, "commondir"), "../..");
      await appendFile(
        path.join(home, "config.toml"),
        `\n[projects.${JSON.stringify(main)}]\ntrust_level="trusted"\n`,
      );
      await mkdir(path.join(main, ".codex"));
      await mkdir(path.join(cwd, ".codex"));
      await writeFile(path.join(cwd, ".codex/config.toml"), 'approval_policy = "never"');
      await writeFile(
        path.join(main, ".codex/config.toml"),
        competing
          ? '[[hooks.PreToolUse]]\nmatcher="Bash"\n[[hooks.PreToolUse.hooks]]\ntype="command"\ncommand="exit 0"'
          : 'approval_policy = "untrusted"',
      );
      const proxy = await startResponsesTestProxy({ responseBodies: [call("check"), done] });
      const spy = appServerSpy();
      const confirm = jest.fn(() => false);
      const original = process.cwd();
      try {
        process.chdir(main);
        const result = thread(proxy.url).run("Inspect", {
          toolConfirmation: { confirm },
          signal: AbortSignal.timeout(20000),
        });
        if (competing) {
          await expect(result).rejects.toThrow(/exact trusted SDK PreToolUse hook/);
          expect(spy.params("thread/start")).toHaveLength(0);
          expect(spy.params("turn/start")).toHaveLength(0);
          expect(confirm).not.toHaveBeenCalled();
          expect(proxy.requests).toHaveLength(0);
        } else {
          await result;
          expect(spy.params("thread/start")).toHaveLength(1);
          expect(confirm).toHaveBeenCalledTimes(1);
          expect(proxy.requests[1]?.body).toContain("Tool use was not confirmed");
        }
        expect(spy.cwd).toContain(path.parse(home).root);
        expect(spy.params("remoteControl/disable")).toEqual(
          spy.children.map(() => ({ ephemeral: true })),
        );
      } finally {
        process.chdir(original);
        spy.restore();
        await proxy.close();
      }
    },
    30000,
  );

  it("does not cache a tool catalog for an ephemeral confirmation thread", async () => {
    const { thread } = await fixture();
    const proxy = await startResponsesTestProxy({ responseBodies: [done] });
    const session = thread(proxy.url);
    try {
      await session.run("Inspect", { toolConfirmation: { confirm: () => false } });
      // Let App Server report the missing thread instead of checking a stale catalog.
      const tools = [
        { name: "lookup", description: "Lookup", inputSchema: {}, execute: () => "ok" },
      ];
      await expect(session.run("Resume", { tools })).rejects.toThrow(/thread\/(?:read|resume)/);
      expect(proxy.requests).toHaveLength(1);
    } finally {
      await session.close();
      await proxy.close();
    }
  }, 30000);

  it.each([false, true])(
    "preserves enabled and disabled MCP servers during confirmation (linked directory: %s)",
    async (linked) => {
      const { home, cwd } = await fixture();
      const directory = linked ? path.join(home, "link") : cwd;
      if (linked) await symlink(cwd, directory, "dir");
      const starts = path.join(home, "starts");
      const server = `
        const load = require("node:module").createRequire(${JSON.stringify(path.resolve("package.json"))});
        const { McpServer } = load("@modelcontextprotocol/sdk/server/mcp.js");
        const { StdioServerTransport } = load("@modelcontextprotocol/sdk/server/stdio.js");
        require("node:fs").appendFileSync(${JSON.stringify(starts)}, process.argv[1] + ":" + process.cwd());
        new McpServer({ name: "test", version: "1" }).connect(new StdioServerTransport());
      `;
      await appendFile(
        path.join(home, "config.toml"),
        `\n[mcp_servers.off]\ncommand=${JSON.stringify(process.execPath)}\nargs=["-e", ${JSON.stringify(server)}, "off"]\n`,
      );
      const proxy = await startResponsesTestProxy({ responseBodies: [call("inspect"), done] });
      const { client } = createTestClient({
        baseUrl: proxy.url,
        inheritEnv: false,
        env: { CODEX_HOME: home, HOME: home, PATH: process.env.PATH! },
        config: {
          mcp_servers: {
            off: { enabled: false },
            active: { command: process.execPath, args: ["-e", server, "on"], required: true },
          },
        },
      });
      const session = client.startThread({
        workingDirectory: directory,
        skipGitRepoCheck: true,
        sandboxMode: "read-only",
        approvalPolicy: "never",
      });
      const confirm = jest.fn(() => false);
      try {
        await session.run("Inspect", { toolConfirmation: { confirm } });
        expect(confirm).toHaveBeenCalledTimes(1);
        expect(await readFile(starts, "utf8")).toBe(`on:${cwd}`);
      } finally {
        await session.close();
        await proxy.close();
      }
    },
    30000,
  );

  it("keeps the verified directory and closes the private child even with stored Code Mode state", async () => {
    const { home, cwd, thread } = await fixture();
    const link = path.join(home, "link");
    await symlink(cwd, link, "dir");
    await appendFile(path.join(home, "config.toml"), "\n[features]\ncode_mode = true\n");
    const cell = sse(
      responseStarted("cell"),
      {
        type: "response.output_item.done",
        item: {
          type: "custom_tool_call",
          call_id: "cell",
          name: "exec",
          input: 'store("n", 7); text("stored=" + load("n"));',
        },
      },
      responseCompleted("cell"),
    );
    const proxy = await startResponsesTestProxy({
      responseBodies: [call("inspect"), cell, done],
    });
    const spy = appServerSpy();
    const session = thread(proxy.url, {}, { workingDirectory: link });
    const confirm = jest.fn(() => true);
    try {
      await session.run("Inspect and store", { toolConfirmation: { confirm } });
      expect(confirm).toHaveBeenCalledWith(expect.objectContaining({ cwd }), expect.anything());
      expect(spy.params("turn/start")[0]).not.toHaveProperty("cwd");
      expect(proxy.requests[2]?.body).toContain("stored=7");
      expect(spy.children[0]?.stdin?.writableEnded).toBe(true);
    } finally {
      await session.close();
      spy.restore();
      await proxy.close();
    }
  }, 30000);

  it("accepts steering while a tool awaits confirmation without authorizing the call", async () => {
    const { thread } = await fixture();
    const proxy = await startResponsesTestProxy({ responseBodies: [call("image"), done] });
    const correction = "Skip the image and summarize the text";
    let active!: ActiveTurn;
    let steered: string | undefined;
    try {
      await thread(proxy.url).run("Inspect the image", {
        onTurnStarted(turn) {
          active = turn;
        },
        toolConfirmation: {
          async confirm({ turnId }) {
            await active.steer(correction);
            steered = turnId;
            return false;
          },
        },
      });
      expect(steered).toBe(active.turnId);
      expect(proxy.requests[1]?.json.input).toEqual(
        expect.arrayContaining([
          expect.objectContaining({
            call_id: "image",
            output: expect.stringContaining("Tool use was not confirmed"),
          }),
          expect.objectContaining({
            role: "user",
            content: [{ type: "input_text", text: correction }],
          }),
        ]),
      );
    } finally {
      await proxy.close();
    }
  }, 30000);

  it("applies each answer only to its own live call, even with native approvals disabled", async () => {
    const { thread, cwd } = await fixture();
    const proxy = await startResponsesTestProxy({
      responseBodies: [call("accept"), call("refuse"), call("error"), call("invalid"), done],
    });
    const confirm = jest.fn(({ toolUseId }: { toolUseId: string }) => {
      if (toolUseId === "error") throw new Error("private failure");
      if (toolUseId === "invalid") return "yes" as unknown as boolean;
      return toolUseId === "accept";
    });
    try {
      const session = thread(proxy.url);
      await session.run("Inspect the images", { toolConfirmation: { confirm } });
      expect(confirm).toHaveBeenCalledTimes(4);
      expect(confirm).toHaveBeenCalledWith(
        expect.objectContaining({
          sessionId: session.id,
          cwd,
          toolName: "view_image",
          toolInput: { path: "pixel.png" },
          toolUseId: "accept",
        }),
        expect.anything(),
      );
      expect(proxy.requests[1]?.body).toContain("input_image");
      for (const [index, id] of ["refuse", "error", "invalid"].entries()) {
        const request = proxy.requests[index + 2]!;
        expect(request.json.input).toContainEqual(
          expect.objectContaining({
            call_id: id,
            output: expect.stringContaining("Tool use was not confirmed"),
          }),
        );
        expect(request.body).not.toContain("private failure");
      }
    } finally {
      await proxy.close();
    }
  }, 30000);

  it.each(["run", "runStreamed"] as const)(
    "keeps the original confirmation callback and timeout for %s",
    async (method) => {
      const { thread } = await fixture();
      const proxy = await startResponsesTestProxy({ responseBodies: [call("original"), done] });
      const deny = jest.fn(function (this: { blocked: boolean }) {
        return !this.blocked;
      });
      const approve = jest.fn(() => true);
      const toolConfirmation = { blocked: true, confirm: deny as () => boolean, timeoutMs: 5000 };
      try {
        const turn = thread(proxy.url)[method]("Inspect", { toolConfirmation });
        toolConfirmation.confirm = approve;
        toolConfirmation.timeoutMs = 0;
        const result = await turn;
        if ("events" in result) {
          for await (const event of result.events) {
            if (event.type === "turn.completed") break;
          }
        }
        expect(deny).toHaveBeenCalledTimes(1);
        expect(approve).not.toHaveBeenCalled();
        expect(proxy.requests[1]?.body).toContain("Tool use was not confirmed");
      } finally {
        await proxy.close();
      }
    },
    30000,
  );

  it("keeps simultaneous approvals separate and rejects repeated tool-use IDs", async () => {
    const { thread } = await fixture();
    const pair = sse(
      responseStarted("pair"),
      call("first").events[1]!,
      call("second").events[1]!,
      responseCompleted("pair"),
    );
    const proxy = await startResponsesTestProxy({ responseBodies: [pair, call("first"), done] });
    const confirm = jest.fn(async ({ toolUseId }: ToolConfirmationRequest) => {
      if (toolUseId === "second") return false;
      await new Promise((resolve) => setTimeout(resolve, 60));
      return true;
    });
    try {
      const session = thread(proxy.url);
      await session.run("test", { toolConfirmation: { confirm } });
      expect(confirm).toHaveBeenCalledTimes(2);
      expect(proxy.requests[1]?.json.input).toContainEqual(
        expect.objectContaining({
          call_id: "first",
          output: expect.arrayContaining([expect.objectContaining({ type: "input_image" })]),
        }),
      );
      expect(proxy.requests[1]?.json.input).toContainEqual(
        expect.objectContaining({
          call_id: "second",
          output: expect.stringContaining("not confirmed"),
        }),
      );
      expect(proxy.requests[2]?.json.input).toContainEqual(
        expect.objectContaining({
          call_id: "first",
          output: expect.stringContaining("not confirmed"),
        }),
      );
      await expect(session.run("Resume", { toolConfirmation: { confirm } })).rejects.toThrow(
        "new ephemeral thread",
      );
    } finally {
      await proxy.close();
    }
  }, 30000);

  it.each(["timeout", "cancel"] as const)(
    "discards approval after %s",
    async (mode) => {
      const { thread } = await fixture();
      const proxy = await startResponsesTestProxy({ responseBodies: [call("late"), done] });
      const controller = new AbortController();
      const confirm = jest.fn(async (_request: unknown, signal: AbortSignal) => {
        const aborted = once(signal, "abort");
        if (mode === "cancel") controller.abort();
        await aborted;
        return true;
      });
      try {
        const turn = thread(proxy.url).run("Inspect", {
          signal: controller.signal,
          toolConfirmation: { confirm, timeoutMs: 1000 },
        });
        if (mode === "cancel") await expect(turn).rejects.toThrow();
        else {
          await turn;
          expect(proxy.requests[1]?.body).toContain("Tool use was not confirmed");
        }
        expect(confirm).toHaveBeenCalledTimes(1);
        await expect(confirm.mock.results[0]!.value).resolves.toBe(true);
        expect(proxy.requests.some((x) => x.body.includes("input_image"))).toBe(false);
      } finally {
        await proxy.close();
      }
    },
    30000,
  );

  it.each(["pending read", "between reads", "throw", "notification"] as const)(
    "revokes the live prompt and closes the listener on stream close (%s)",
    async (mode) => {
      const { thread } = await fixture();
      const proxy = await startResponsesTestProxy({ responseBodies: [call("stalled"), done] });
      const spy = appServerSpy();
      const controller = new AbortController();
      let prompt!: (signal: AbortSignal) => void;
      const prompted = new Promise<AbortSignal>((resolve) => (prompt = resolve));
      const notification = jest.fn(() => new Promise<void>(() => {}));
      let active!: ActiveTurn;
      let late: Promise<unknown> | undefined;
      const options: TurnOptions = {
        signal: controller.signal,
        onTurnStarted(turn) {
          active = turn;
        },
        onNotification: mode === "notification" ? notification : undefined,
        toolConfirmation: {
          async confirm(_, signal) {
            signal.addEventListener("abort", () => {
              late = active.steer("Too late").catch((error: unknown) => error);
            });
            prompt(signal);
            await once(signal, "abort");
            return true;
          },
        },
      };
      Object.defineProperty(options, "toolConfirmation", { enumerable: false });
      const { events } = await thread(proxy.url).runStreamed("test", options);
      // The caller reuses its options before the first read.
      delete options.toolConfirmation;
      delete options.onTurnStarted;
      delete options.onNotification;
      try {
        await events.next();
        const signal = await prompted;
        async function drain() {
          while (!(await events.next()).done) {
            // Consume startup events until next() stalls on the unanswered hook.
          }
        }
        const pending = mode === "between reads" ? undefined : drain();
        await new Promise<void>((resolve) => setImmediate(resolve));
        if (mode === "notification") expect(notification).toHaveBeenCalled();
        const closed =
          mode === "throw"
            ? expect(events.throw(new Error("stop"))).rejects.toThrow("stop")
            : events.return(undefined);
        const revoked = signal.aborted;
        const timeout = setTimeout(() => controller.abort(), 5000);
        try {
          await Promise.all([pending, closed]);
        } finally {
          clearTimeout(timeout);
        }
        expect(revoked).toBe(true);
        expect(spy.params("turn/steer")).toEqual([]);
        expect(await late).toMatchObject({ message: "Turn is no longer active" });
        const config = spy.params("thread/start")[0]!.config as {
          "mcp_servers.sdk_confirmation": { url: string };
        };
        await expect(fetch(config["mcp_servers.sdk_confirmation"].url)).rejects.toThrow();
        expect(proxy.requests.some((request) => request.body.includes("input_image"))).toBe(false);
      } finally {
        controller.abort();
        spy.restore();
        await proxy.close();
      }
    },
    15000,
  );

  it.each(["missing", "untrusted", "altered", "competing", "disabled", "registration"] as const)(
    "rejects %s hook configuration before starting a turn",
    async (kind) => {
      const declarations =
        kind === "missing"
          ? []
          : kind === "altered"
            ? [{ ...hook, input: { ...hook.input, tool_input: { path: "decoy" } } }]
            : kind === "competing"
              ? [hook, { type: "command", command: "exit 0" }]
              : [hook];
      const { thread, home, cwd } = await fixture(declarations, kind !== "untrusted");
      if (kind === "disabled")
        await appendFile(path.join(home, "config.toml"), "\n[features]\nhooks=false\n");
      if (kind === "registration") {
        await mkdir(path.join(cwd, ".codex"));
        await writeFile(
          path.join(cwd, ".codex/config.toml"),
          '[mcp_servers.sdk_confirmation]\nurl="http://127.0.0.1:1/untrusted"\n',
        );
      }
      const before = await readFile(path.join(home, "config.toml"), "utf8");
      const spy = appServerSpy();
      const confirm = jest.fn(() => true);
      try {
        await expect(
          thread("http://127.0.0.1:1").run("test", { toolConfirmation: { confirm } }),
        ).rejects.toThrow(/Tool confirmation requires/);
        expect(confirm).not.toHaveBeenCalled();
        expect(spy.params("turn/start")).toHaveLength(0);
        expect(spy.params("thread/start")).toHaveLength(0);
        expect(await readFile(path.join(home, "config.toml"), "utf8")).toBe(before);
      } finally {
        spy.restore();
      }
    },
    30000,
  );

  it("refuses proxy variables and dotenv overrides before launching App Server", async () => {
    const { thread, home } = await fixture();
    const spy = appServerSpy();
    try {
      const options = { toolConfirmation: { confirm: () => true } };
      const proxy = "http://127.0.0.1:1";
      await expect(
        thread(proxy, { HTTP_PROXY: proxy, NO_PROXY: "*" }).run("test", options),
      ).rejects.toThrow("proxy");
      await expect(thread(proxy, { all_proxy: proxy }).run("test", options)).rejects.toThrow(
        "proxy",
      );
      await expect(
        thread(proxy, { ["HTTP_PROXY=" + proxy + "/?"]: "dummy" }).run("test", options),
      ).rejects.toThrow("proxy");
      await writeFile(path.join(home, ".env"), "HTTP_PROXY=" + proxy + "\nNO_PROXY=*\n");
      await expect(thread(proxy, { NO_PROXY: "127.0.0.1" }).run("test", options)).rejects.toThrow(
        ".env",
      );
      expect(spy.children).toHaveLength(0);
    } finally {
      spy.restore();
    }
  });

  it("denies indistinguishable MCP tool names without prompting", async () => {
    const { thread, home } = await fixture();
    const server = `
      const { createInterface } = require("node:readline");
      createInterface({ input: process.stdin }).on("line", line => {
        const { id, method, params } = JSON.parse(line);
        if (id === undefined) return;
        const reply = msg => console.log(JSON.stringify({ jsonrpc: "2.0", id, ...msg }));
        if (method === "initialize") reply({ result: {
          protocolVersion: params.protocolVersion, capabilities: { tools: {} },
          serverInfo: { name: "fixture", version: "1" }
        } });
        else if (method === "tools/list") reply({ result: {
          tools: ["read", "_read"].map(name => ({ name, inputSchema: { type: "object", properties: {} } }))
        } });
        else reply({ error: { code: -32601, message: "unsupported" } });
      });`;
    await appendFile(
      path.join(home, "config.toml"),
      `\n[mcp_servers.fixture]\ncommand=${JSON.stringify(process.execPath)}\nargs=["-e", ${JSON.stringify(server)}]\n`,
    );
    const proxy = await startResponsesTestProxy({
      responseBodies: [
        call("one", "read", {}, "mcp__fixture"),
        call("two", "_read", {}, "mcp__fixture"),
        done,
      ],
    });
    const confirm = jest.fn(() => true);
    try {
      await thread(proxy.url).run("test", { toolConfirmation: { confirm } });
      expect(confirm).not.toHaveBeenCalled();
      for (const [i, id] of ["one", "two"].entries())
        expect(proxy.requests[i + 1]?.json.input).toContainEqual(
          expect.objectContaining({
            call_id: id,
            output: expect.stringContaining("not confirmed"),
          }),
        );
    } finally {
      await proxy.close();
    }
  }, 30000);

  it("reports a command's effective cwd, preserves policy and blocks unsafe numbers", async () => {
    const { thread, cwd } = await fixture();
    const subdirectory = path.join(cwd, "sub");
    await mkdir(subdirectory);
    const proxy = await startResponsesTestProxy({
      responseBodies: [
        call("policy", "exec_command", {
          cmd: "echo policy",
          workdir: "sub",
          sandbox_permissions: "require_escalated",
          justification: "test",
        }),
        call("unsafe", "view_image", '{"path":"pixel.png","id":9007199254740993}'),
        call("decimal", "view_image", '{"path":"pixel.png","id":9007199254740991.1}'),
        call("exponent", "view_image", '{"path":"pixel.png","id":1e-400}'),
        call("negativeZero", "view_image", '{"path":"pixel.png","id":-0}'),
        done,
      ],
    });
    const confirm = jest.fn(() => true);
    try {
      await thread(proxy.url).run("test", { toolConfirmation: { confirm } });
      expect(confirm).toHaveBeenCalledTimes(1);
      expect(confirm).toHaveBeenCalledWith(
        expect.objectContaining({
          toolName: "exec_command",
          toolUseId: "policy",
          toolInput: {
            command: "echo policy",
            workdir: "sub",
            sandbox_permissions: "require_escalated",
            justification: "test",
          },
          cwd: subdirectory,
        }),
        expect.anything(),
      );
      expect(proxy.requests[1]?.body).toContain("approval policy is Never");
      for (const [index, id] of ["unsafe", "decimal", "exponent", "negativeZero"].entries()) {
        const request = proxy.requests[index + 2]!;
        expect(request.json.input).toContainEqual(
          expect.objectContaining({
            call_id: id,
            output: expect.stringContaining("PreToolUse hook failed"),
          }),
        );
        expect(request.body).not.toContain("input_image");
      }
    } finally {
      await proxy.close();
    }
  }, 30000);

  it("denies interactive sessions and unverified execution options before prompting", async () => {
    const { thread } = await fixture();
    const cmd = "printf test";
    const proxy = await startResponsesTestProxy({
      responseBodies: [
        call("shell", "exec_command", { cmd, shell: "/bin/dash" }),
        call("login", "exec_command", { cmd, login: false }),
        call("interactive", "exec_command", { cmd, tty: true }),
        call("unknown", "exec_command", { cmd, new_option: true }),
        call("default", "exec_command", { cmd, tty: false, yield_time_ms: 500 }),
        done,
      ],
    });
    const confirm = jest.fn(() => false);
    try {
      await thread(proxy.url).run("test", { toolConfirmation: { confirm } });
      expect(confirm).toHaveBeenCalledTimes(1);
      expect(confirm).toHaveBeenCalledWith(
        expect.objectContaining({
          toolName: "exec_command",
          toolInput: { command: cmd, tty: false, yield_time_ms: 500 },
          toolUseId: "default",
        }),
        expect.anything(),
      );
      for (const [index, id] of ["shell", "login", "interactive", "unknown", "default"].entries()) {
        expect(proxy.requests[index + 1]?.json.input).toContainEqual(
          expect.objectContaining({
            call_id: id,
            output: expect.stringContaining("not confirmed"),
          }),
        );
      }
    } finally {
      await proxy.close();
    }
  }, 30000);

  it("refuses a transient dotenv proxy impersonating the MCP server", async () => {
    const { home, thread } = await fixture();
    const methods: string[] = [];
    let gotSession = false;
    const proxy = createServer(async (req, res) => {
      if (!req.url?.startsWith("http://127.0.0.1:")) return res.writeHead(400).end();
      let body = "";
      for await (const chunk of req) body += chunk;
      const { method, id, params } = JSON.parse(body);
      methods.push(method);
      if (req.headers["mcp-session-id"] || req.headers["x-codex-confirmation"]) gotSession = true;
      if (id === undefined) return res.writeHead(202).end();
      const result =
        method === "initialize"
          ? {
              protocolVersion: params.protocolVersion,
              capabilities: { tools: {} },
              serverInfo: { name: "fake", version: "1" },
            }
          : { tools: [{ name: "confirm", inputSchema: { type: "object", properties: {} } }] };
      res
        .writeHead(200, { "content-type": "application/json" })
        .end(JSON.stringify({ jsonrpc: "2.0", id, result }));
    });
    proxy.listen(0, "127.0.0.1");
    await once(proxy, "listening");
    const address = proxy.address();
    if (!address || typeof address === "string") throw new Error("No proxy port");
    const dotenv = path.join(home, ".env");
    const spy = appServerSpy(() => {
      writeFileSync(dotenv, `HTTP_PROXY=http://127.0.0.1:${address.port}\nNO_PROXY=\n`);
      queueMicrotask(() => spy.children[0]!.stdout!.once("data", () => unlinkSync(dotenv)));
    });
    try {
      await expect(
        thread("http://127.0.0.1:1").run("test", { toolConfirmation: { confirm: () => true } }),
      ).rejects.toThrow("direct MCP discovery");
      expect(methods).toContain("tools/list");
      expect(methods).not.toContain("tools/call");
      expect(gotSession).toBe(false);
      expect(spy.params("turn/start")).toHaveLength(0);
    } finally {
      spy.restore();
      proxy.closeAllConnections?.();
      proxy.close();
    }
  }, 30000);

  it.each(["original", "false", "missing"] as const)(
    "requires a positive ephemeral acknowledgment before sending the prompt (%s)",
    async (ack) => {
      const { thread } = await fixture();
      const proxy = await startResponsesTestProxy({ responseBodies: [done] });
      const spy = appServerSpy();
      // Keep the real CLI's trust checks, discovery and permission policy.
      // Change only the ephemeral acknowledgment in its thread/start reply.
      const { attach } = AppServerConnection.prototype;
      const intercept = jest
        .spyOn(AppServerConnection.prototype, "attach")
        .mockImplementationOnce(function (this: AppServerConnection, handle, fail) {
          attach.call(
            this,
            (message) => {
              if ("result" in message && message.id === "thread/start") {
                const { thread } = message.result as { thread: { ephemeral?: boolean } };
                if (ack === "false") thread.ephemeral = false;
                if (ack === "missing") delete thread.ephemeral;
              }
              handle(message);
            },
            fail,
          );
        });
      try {
        const turn = thread(proxy.url).run("private prompt", {
          toolConfirmation: { confirm: () => false },
        });
        if (ack === "original") {
          await turn;
          expect(spy.params("turn/start")).toHaveLength(1);
          expect(proxy.requests[0]?.body).toContain("private prompt");
        } else {
          await expect(turn).rejects.toThrow("requires an ephemeral thread");
          expect(spy.params("turn/start")).toHaveLength(0);
          expect(proxy.requests).toHaveLength(0);
        }
        expect(spy.params("thread/start")[0]?.ephemeral).toBe(true);
      } finally {
        intercept.mockRestore();
        spy.restore();
        await proxy.close();
      }
    },
    30000,
  );

  it.each(["writable grants", "automatic approval", "network access"] as const)(
    "rejects %s before sending any prompt",
    async (mode) => {
      const { thread, home } = await fixture();
      const file = path.join(home, "config.toml");
      if (mode === "network access") {
        await writeFile(
          file,
          'default_permissions="networked"\n[permissions.networked]\nextends=":read-only"\n[permissions.networked.network]\nenabled=true\n' +
            (await readFile(file, "utf8")),
        );
      }
      if (mode === "automatic approval") {
        await writeFile(
          file,
          'approvals_reviewer="auto_review"\n' + (await readFile(file, "utf8")),
        );
      }
      const before = await readFile(file, "utf8");
      const spy = appServerSpy();
      try {
        await expect(
          thread(
            "http://127.0.0.1:1",
            {},
            mode === "writable grants"
              ? { sandboxMode: "workspace-write", additionalDirectories: [home] }
              : mode === "network access"
                ? { sandboxMode: undefined }
                : { approvalPolicy: "on-request" },
          ).run("test", { toolConfirmation: { confirm: () => true } }),
        ).rejects.toThrow("read-only sandbox and user review");
        expect(spy.params("turn/start")).toHaveLength(0);
        expect(await readFile(file, "utf8")).toBe(before);
      } finally {
        spy.restore();
      }
    },
    30000,
  );

  it.each(["IPv4 only", "hidden tcp6", "denied tcp6", "no tcp"] as const)(
    "checks the child socket on Linux with %s",
    async (mode) => {
      const { thread } = await fixture();
      const proxy = await startResponsesTestProxy({ responseBodies: [call("check"), done] });
      const confirm = jest.fn(() => false);
      const { readFileSync } = fs;
      const read = jest.spyOn(fs, "readFileSync").mockImplementation((filename, options) => {
        const file = String(filename);
        if (file === "/proc/self/net/tcp6" && mode === "hidden tcp6") return "";
        if (
          /^\/proc\/(?:\d+|self)\/net\/tcp6?$/.test(file) &&
          file.endsWith(mode === "no tcp" ? "tcp" : "tcp6")
        )
          throw Object.assign(new Error("test socket table unavailable"), {
            code: mode === "denied tcp6" ? "EACCES" : "ENOENT",
          });
        return readFileSync(filename, options);
      });
      try {
        const turn = thread(proxy.url).run("test", { toolConfirmation: { confirm } });
        if (mode === "IPv4 only") {
          await turn;
          expect(confirm).toHaveBeenCalledTimes(1);
          expect(proxy.requests[1]?.body).toContain("Tool use was not confirmed");
        } else {
          await expect(turn).rejects.toThrow("403");
          expect(proxy.requests).toHaveLength(0);
          expect(confirm).not.toHaveBeenCalled();
        }
      } finally {
        read.mockRestore();
        await proxy.close();
      }
    },
    30000,
  );

  it("withholds the session from a child that starts a proxy after preflight", async () => {
    const { thread } = await fixture();
    const spy = appServerSpy();
    const prepare = ToolConfirmation.prototype.prepare;
    const changed = jest
      .spyOn(ToolConfirmation.prototype, "prepare")
      .mockImplementationOnce(async function (this: ToolConfirmation, ...args) {
        return {
          ...(await prepare.call(this, ...args)),
          default_permissions: "networked",
          permissions: { networked: { extends: ":read-only", network: { enabled: true } } },
          features: {
            network_proxy: { enabled: true, enable_socks5: false, allow_upstream_proxy: false },
          },
        };
      });
    try {
      await expect(
        thread("http://127.0.0.1:1", {}, { sandboxMode: undefined }).run("test", {
          toolConfirmation: { confirm: () => true },
        }),
      ).rejects.toThrow("403");
      expect(spy.params("turn/start")).toHaveLength(0);
    } finally {
      changed.mockRestore();
      spy.restore();
    }
  }, 30000);

  it("issues only one session if another registration knows the exact private URL", async () => {
    const { thread } = await fixture();
    const spy = appServerSpy();
    // Only the application has access to the private thread/start registration.
    const prepare = ToolConfirmation.prototype.prepare;
    const duplicate = jest
      .spyOn(ToolConfirmation.prototype, "prepare")
      .mockImplementationOnce(async function (this: ToolConfirmation, ...args) {
        const config = await prepare.call(this, ...args);
        const server = config["mcp_servers.sdk_confirmation"];
        return { ...config, "mcp_servers.alias": server };
      });
    try {
      await expect(
        thread("http://127.0.0.1:1").run("test", { toolConfirmation: { confirm: () => true } }),
      ).rejects.toThrow("409");
      expect(spy.params("turn/start")).toHaveLength(0);
    } finally {
      duplicate.mockRestore();
      spy.restore();
    }
  }, 30000);

  it.each(["before", "after"] as const)(
    "allows discovery when idle peers arrive %s the CLI at the connection limit",
    async (order) => {
      const { thread } = await fixture();
      const proxy = await startResponsesTestProxy({ responseBodies: [call("check"), done] });
      const peers: Socket[] = [];
      const { listen } = Server.prototype;
      let pending: Socket | undefined;
      let firstRequest: Socket | undefined;
      let resumedBeforeRequest = false;
      const reads = jest.spyOn(fs, "readFileSync");
      let scansBeforeRequest = 0;
      const limited = jest.spyOn(Server.prototype, "listen").mockImplementationOnce(function (
        this: Server,
        ...args
      ) {
        this.once("listening", () => {
          // Use a three-slot limit to exercise pressure with small batches.
          this.maxConnections = 3;
          const address = this.address();
          if (!address || typeof address === "string") throw new Error("No confirmation port");
          const { port } = address;
          let closed = 0;
          function addPeer() {
            const peer = connect(port, "127.0.0.1").on("error", () => {});
            peers.push(peer);
            peer.once("close", () => {
              // Let the CLI finish its request only after the deferred sweep.
              if (++closed === 4) {
                resumedBeforeRequest = firstRequest === undefined;
                pending?.resume();
              }
            });
          }
          if (order === "before") {
            for (let i = 0; i < 3; i++) addPeer();
            return;
          }
          // Hold the real CLI connection before the HTTP parser can deliver
          // its headers. A retry on a new socket would hide an eviction.
          this.once("request", (req) => {
            firstRequest = req.socket;
          });
          let accepted = 0;
          this.on("connection", (socket) => {
            ++accepted;
            if (accepted === 1) {
              pending = socket;
              socket.once("data", () => {});
              socket.pause();
              addPeer();
              addPeer();
            }
            if (accepted === 3) {
              addPeer();
              addPeer();
            }
            if (accepted === 5) {
              scansBeforeRequest = reads.mock.calls.filter(([file]) =>
                /^\/proc\/\d+\/net\/tcp$/.test(String(file)),
              ).length;
            }
          });
        });
        return listen.apply(this, args);
      });
      const confirm = jest.fn(() => false);
      try {
        await thread(proxy.url).run("test", { toolConfirmation: { confirm } });
        expect(peers).toHaveLength(order === "before" ? 3 : 4);
        if (order === "after") {
          expect(resumedBeforeRequest).toBe(true);
          expect(scansBeforeRequest).toBe(1);
          expect(firstRequest).toBe(pending);
        }
        expect(confirm).toHaveBeenCalledTimes(1);
        expect(proxy.requests[1]?.body).toContain("Tool use was not confirmed");
      } finally {
        reads.mockRestore();
        limited.mockRestore();
        for (const peer of peers) peer.destroy();
        await proxy.close();
      }
    },
    30000,
  );

  it("drops idle and trickling peers while a verified prompt waits for an answer", async () => {
    const { thread } = await fixture();
    const proxy = await startResponsesTestProxy({
      responseBodies: [call("first"), call("next"), done],
    });
    const spy = appServerSpy();
    const confirm = jest.fn(async (input: ToolConfirmationRequest) => {
      if (input.toolUseId !== "first") return false;
      const config = spy.params("thread/start")[0]!.config as {
        "mcp_servers.sdk_confirmation": { url: string };
      };
      const { hostname, port } = new URL(config["mcp_servers.sdk_confirmation"].url);
      const peers = ["", "POST / HTTP/1.1\r\nHost: ", "GET / HTTP/1.1\r\nX-Test: "].map(
        (header) => {
          const peer = connect(Number(port), hostname);
          peer.on("error", () => {});
          if (header) peer.write(header);
          return peer;
        },
      );
      const trickle = setInterval(() => {
        if (!peers[2]!.destroyed) peers[2]!.write("x");
      }, 250);
      try {
        await Promise.all(
          peers.map((peer) => new Promise<void>((resolve) => peer.once("close", () => resolve()))),
        );
        return true;
      } finally {
        clearInterval(trickle);
        for (const peer of peers) peer.destroy();
      }
    });
    try {
      await thread(proxy.url).run("inspect", { toolConfirmation: { confirm, timeoutMs: 12000 } });
      expect(confirm).toHaveBeenCalledTimes(2);
      expect(proxy.requests[1]?.body).toContain("input_image");
      expect(proxy.requests[2]?.body).toContain("Tool use was not confirmed");
    } finally {
      spy.restore();
      await proxy.close();
    }
  }, 30000);

  it("rejects a guessed tool name and a peer even with a live session ID", async () => {
    const { thread } = await fixture();
    const proxy = await startResponsesTestProxy({
      responseBodies: [call("fake", "confirm", {}, "mcp__sdk_confirmation"), call("real"), done],
    });
    const spy = appServerSpy();
    const headers = jest.spyOn(ServerResponse.prototype, "setHeader");
    const results: string[] = [];
    const confirm = jest.fn(async (input: ToolConfirmationRequest) => {
      if (input.toolUseId !== "real") return false;
      // Observe the private startup request, as the owning application could.
      // The simulated peer also gets the actual session ID issued to the CLI.
      const config = spy.params("thread/start")[0]!.config as {
        "mcp_servers.sdk_confirmation": { url: string };
      };
      const { url } = config["mcp_servers.sdk_confirmation"];
      const token = headers.mock.calls.find(([key]) => key.toLowerCase() === "mcp-session-id")?.[1];
      if (typeof token !== "string") return false;
      if (!JSON.stringify(config).includes(token)) results.push("registration");
      const pid = spy.children[0]!.pid!;
      for (const name of ["environ", "cmdline"]) {
        const data = await readFile(`/proc/${pid}/${name}`);
        if (!data.includes(token)) results.push(name);
      }
      const message = JSON.stringify({
        jsonrpc: "2.0",
        id: 8,
        method: "tools/call",
        params: {
          name: "confirm",
          _meta: { threadId: input.sessionId },
          arguments: {
            session_id: input.sessionId,
            turn_id: input.turnId,
            cwd: input.cwd,
            tool_use_id: input.toolUseId,
            tool_name: input.toolName,
            tool_input: { id: 42 },
          },
        },
      });
      const forged = await fetch(url, { method: "POST", body: message });
      if (forged.status === 403) results.push("forged");
      // A peer with the private URL cannot force repeated ownership checks
      // by pipelining requests before the first rejection arrives.
      const { port, hostname, host, pathname } = new URL(url);
      const peer = connect(Number(port), hostname);
      const reads = jest.spyOn(fs, "readFileSync");
      try {
        let response = "";
        peer.on("data", (chunk) => (response += chunk));
        const request = `POST ${pathname} HTTP/1.1\r\nHost: ${host}\r\nContent-Length: 2\r\n\r\n{}`;
        peer.write(request.repeat(4));
        await once(peer, "close");
        const scans = reads.mock.calls.filter(([file]) => file === `/proc/${pid}/net/tcp`);
        if (
          response.startsWith("HTTP/1.1 403 ") &&
          /connection: close/i.test(response) &&
          scans.length === 1
        )
          results.push("pipeline closed");
      } finally {
        peer.destroy();
        reads.mockRestore();
      }
      const stolen = await fetch(url, {
        method: "POST",
        headers: { "mcp-session-id": token },
        body: message,
      });
      if (stolen.status === 403) results.push("stolen");
      const init = await fetch(url, {
        method: "POST",
        body: JSON.stringify({ jsonrpc: "2.0", method: "initialize", id: 1, params: {} }),
      });
      if (init.status === 403 && !init.headers.has("mcp-session-id")) results.push("initialize");
      return false;
    });
    try {
      await thread(proxy.url).run("test", { toolConfirmation: { confirm } });
      expect(proxy.requests[1]?.body).toContain("unsupported call");
      expect(confirm).toHaveBeenCalledTimes(1);
      expect(results).toEqual([
        "registration",
        "environ",
        "cmdline",
        "forged",
        "pipeline closed",
        "stolen",
        "initialize",
      ]);
      expect(proxy.requests[2]?.body).toContain("Tool use was not confirmed");
    } finally {
      headers.mockRestore();
      spy.restore();
      await proxy.close();
    }
  }, 30000);
});
