import { EventEmitter, once } from "node:events";
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { PassThrough } from "node:stream";
import { expect, it, jest } from "@jest/globals";

import { appServerRequest } from "../src/appServer";
import { CodexCli } from "../src/cli";
import { Codex } from "../src/codex";
import type { CodexOptions } from "../src/codexOptions";
import type { FunctionTool } from "../src/functionTools";
import { type ActiveTurn, type StructuredRunOptions, TurnFailedError } from "../src/index";
import { Thread } from "../src/thread";
import type { TurnOptions } from "../src/turnOptions";
import type { UserInputHandler, UserInputRequest } from "../src/userInput";
import { codexExecPath } from "./testCodex";

function fakeServer(
  resumeId: string | null = null,
  startup?: object,
  newId = "thread",
  startResult?: object,
  options: CodexOptions = {},
) {
  let deferTurnReply = false;
  const child = Object.assign(new EventEmitter(), {
    stdin: new PassThrough(),
    stdout: new PassThrough(),
    stderr: new PassThrough(),
    kill: jest.fn(),
  });
  const cli = new CodexCli({ codexPathOverride: codexExecPath, env: {}, ...options });
  const start = jest
    .spyOn(cli, "startAppServer")
    .mockReturnValue(child as unknown as ReturnType<CodexCli["startAppServer"]>);
  const thread = new Thread(cli, { skipGitRepoCheck: true }, resumeId);
  const receive = (message: unknown) => child.stdout.write(JSON.stringify(message) + "\n");
  const config: Record<string, unknown> = { cli_auth_credentials_store: "ephemeral" };
  const resume: Record<string, unknown> = {};
  const requests: Array<{ id: string; method?: string; params?: unknown }> = [];
  const history: {
    id: string;
    name: string | null;
    firstMessage: string;
    historyMode?: "legacy" | "paginated";
    preview?: string;
  }[] = [];
  child.stdin.on("data", (data: Buffer) => {
    const request = JSON.parse(data.toString());
    requests.push(request);
    const { id } = request;
    if (id === "thread/read")
      receive({ id, result: { thread: { modelProvider: "openai", cwd: "/" } } });
    if (id === "config/read") receive({ id, result: { config, layers: [] } });
    if (id === "thread/list" && history.length) {
      const index = Number(request.params.cursor ?? 0);
      const {
        id: threadId,
        name,
        firstMessage,
        historyMode = "paginated",
        preview = firstMessage,
      } = history[index]!;
      receive({
        id,
        result: {
          data: [{ id: threadId, name, historyMode, preview }],
          nextCursor: index + 1 < history.length ? String(index + 1) : null,
        },
      });
    } else if (id === "thread/list") {
      const { searchTerm, cursor } = request.params;
      const result = cursor
        ? { data: [{ name: searchTerm, id: "thread", historyMode: "legacy" }], nextCursor: null }
        : {
            data: [
              { name: null, preview: searchTerm + " extra", id: "other", historyMode: "legacy" },
              { name: null, preview: searchTerm, id: "goal-only", historyMode: "paginated" },
            ],
            nextCursor: "next",
          };
      receive({ id, result });
    }
    if (id === "thread/turns/list") {
      const text = history.find((t) => t.id === request.params.threadId)?.firstMessage;
      const items = [{ type: "userMessage", content: [{ type: "text", text }] }];
      receive({ id, result: { data: text ? [{ items }] : [], nextCursor: null } });
    }
    if (id === "turn/start" && !deferTurnReply) receive({ id, result: { turn } });
    if (id === "initialize") {
      receive({ id, result: { codexHome: cli.options.env?.CODEX_HOME ?? process.env.CODEX_HOME } });
      if (startup) receive(startup);
    }
    if (id === "thread/start" || id === "thread/resume") {
      if (id === "thread/resume" && resume.deferred) return;
      const thread = { id: request.params.threadId ?? newId };
      const result = id === "thread/resume" ? { thread, ...resume } : (startResult ?? { thread });
      receive({ id, result: { cwd: "/", ...result } });
    }
  });
  child.stdin.on("finish", () => setImmediate(() => child.emit("close", 0)));
  function delayTurnReply() {
    deferTurnReply = true;
  }
  return { child, thread, requests, receive, start, delayTurnReply, history, cli, config, resume };
}

const turn = { id: "t1", status: "completed", items: [] };
const completed = { method: "turn/completed", params: { threadId: "thread", turn } };
const started = {
  method: "turn/started",
  params: { threadId: "thread", turn: { ...turn, status: "inProgress" } },
};
const commandResult = {
  method: "rawResponseItem/completed",
  params: {
    threadId: "thread",
    turnId: turn.id,
    item: { type: "function_call_output", call_id: "cmd", output: "tool output" },
  },
};

function command(method: "item/started" | "item/completed", threadId = "thread", id = "cmd") {
  const item = {
    type: "commandExecution",
    id,
    processId: "123",
    command: "read",
    status: method === "item/started" ? "inProgress" : "completed",
  };
  return { method, params: { threadId, turnId: turn.id, item } };
}

it.each(["openai", "other"])(
  "applies a catalog override only to its provider when resuming OpenAI (%s)",
  async (provider) => {
    const { child, config, receive, resume, thread } = fakeServer("thread");
    config.model_providers = { [provider]: { model_catalog_url: "https://chatgpt.com/models" } };
    resume.model = "remote-only-model";
    try {
      const { events } = await thread.runStreamed("Continue");
      for await (const event of events) {
        if (event.type === "thread.started") receive(completed);
      }
      expect(child.stdin.writableEnded).toBe(provider !== "openai");
    } finally {
      await thread.close();
    }
  },
);

async function leaveCommandRunning(server: ReturnType<typeof fakeServer>, signal?: AbortSignal) {
  const run = server.thread.run("Start", { signal });
  await new Promise(setImmediate);
  server.receive(command("item/started"));
  server.receive(completed);
  await run;
  expect(server.child.stdin.writableEnded).toBe(false);
}

it("keeps the command if serializing a follow-up aborts the signal", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const controller = new AbortController();
  const outputSchema = {
    toJSON() {
      controller.abort();
      return { type: "object" };
    },
  };
  const rejected = server.thread.run("Cancelled", { signal: controller.signal, outputSchema });
  await expect(rejected).rejects.toMatchObject({ name: "AbortError" });
  expect(server.requests.filter((r) => r.method === "turn/start")).toHaveLength(1);
  const poll = server.thread.run("Read the output");
  await new Promise(setImmediate);
  server.receive(completed);
  await poll;
  expect(server.start).toHaveBeenCalledTimes(1);
  await server.thread.close();
});

it("keeps earlier commands when a parallel tool request arrives during an interrupt", async () => {
  const server = fakeServer();
  const first = new AbortController();
  const next = new AbortController();
  await leaveCommandRunning(server, first.signal);
  const run = server.thread.run("Continue", { signal: next.signal });
  await new Promise(setImmediate);
  server.receive(started);
  first.abort();
  expect(server.child.stdin.writableEnded).toBe(false);
  next.abort();
  // Code Mode can already have another call in flight when the caller cancels.
  server.receive({
    method: "item/tool/call",
    id: 3,
    params: { threadId: "thread", turnId: turn.id, tool: "lookup", callId: "late", arguments: {} },
  });
  server.receive({ id: "turn/interrupt", result: {} });
  await expect(run).rejects.toMatchObject({ name: "AbortError" });
  expect(server.requests.map((r) => r.method)).toEqual([
    "initialize",
    "initialized",
    "thread/start",
    "turn/start",
    "turn/start",
    "turn/interrupt",
  ]);
  expect(server.child.stdin.writableEnded).toBe(false);
  const followUp = server.thread.run("Poll the first command");
  await new Promise(setImmediate);
  server.receive(completed);
  await followUp;
  expect(server.start).toHaveBeenCalledTimes(1);
  await server.thread.close();
});

function pauseStream(receive: (message: unknown) => void) {
  for (let i = 0; i < 35; i++) receive({ method: "warning", params: { message: String(i) } });
}

it.each([
  "Code Mode",
  "Code Mode after steering",
  "command",
  "short command",
  "MCP",
  "spawn",
  "V2 spawn",
  "other turn",
  "other thread",
])("keeps buffered tool state only for the interrupted turn (%s)", async (source) => {
  const { thread, child, receive, start } = fakeServer();
  const controller = new AbortController();
  let active!: ActiveTurn;
  const { events } = await thread.runStreamed("Store a value", {
    signal: controller.signal,
    onTurnStarted(handle) {
      active = handle;
    },
  });
  await events.next();
  receive(started);
  await Promise.resolve();
  pauseStream(receive);
  expect(child.stdout.isPaused()).toBe(true);
  const params = {
    threadId: source === "other thread" ? "other" : "thread",
    turnId: source === "other turn" ? "other" : turn.id,
  };
  if (source === "command" || source === "short command") {
    receive(command("item/started"));
    if (source === "short command") receive(command("item/completed"));
    receive(commandResult);
  } else if (source === "MCP") {
    const item = { type: "mcpToolCall", id: "page", status: "completed" };
    receive({ method: "item/completed", params: { ...params, item } });
  } else if (source === "spawn") {
    const item = { type: "collabAgentToolCall", tool: "spawnAgent", status: "completed" };
    receive({ method: "item/completed", params: { ...params, item } });
  } else if (source === "V2 spawn") {
    const item = { type: "subAgentActivity", kind: "started", agentThreadId: "child" };
    receive({ method: "item/started", params: { ...params, item } });
  } else {
    const item = { type: "custom_tool_call", name: "exec", call_id: "cell" };
    receive({ method: "rawResponseItem/completed", params: { ...params, item } });
  }
  const pending = source === "Code Mode after steering" && active.steer("Check the value");
  controller.abort();
  receive({ id: "turn/interrupt", result: {} });
  if (pending) await expect(pending).rejects.toMatchObject({ name: "AbortError" });
  await expect(events.next()).rejects.toMatchObject({ name: "AbortError" });
  const closed = source.startsWith("other") || source === "short command";
  expect(child.stdin.writableEnded).toBe(closed);
  if (!closed) {
    const next = thread.run("Read the stored value");
    await new Promise(setImmediate);
    expect(start).toHaveBeenCalledTimes(1);
    receive(completed);
    await next;
    await thread.close();
  }
});

it.each([turn.id, "other"])(
  "checks buffered commands against a late start reply (%s)",
  async (id) => {
    const { thread, child, receive, delayTurnReply } = fakeServer();
    delayTurnReply();
    const controller = new AbortController();
    const { events } = await thread.runStreamed("Start", { signal: controller.signal });
    await events.next();
    receive(command("item/started"));
    controller.abort();
    receive(completed);
    receive({ id: "turn/start", result: { turn: { ...turn, id } } });
    await expect(events.next()).rejects.toMatchObject({ name: "AbortError" });
    expect(child.stdin.writableEnded).toBe(id !== turn.id);
    await thread.close();
  },
);

it("interrupts only the active turn when its start handler rejects", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const run = server.thread.run("Continue", {
    async onTurnStarted() {
      throw new Error("Consumer failed");
    },
  });
  const rejected = expect(run).rejects.toThrow("Consumer failed");
  await new Promise(setImmediate);
  server.receive(started);
  await new Promise(setImmediate);
  server.receive({ id: "turn/interrupt", result: {} });
  await rejected;
  expect(server.requests.at(-1)).toMatchObject({
    method: "turn/interrupt",
    params: { threadId: "thread", turnId: turn.id },
  });
  expect(server.child.stdin.writableEnded).toBe(false);
  await server.thread.close();
});

it("discards an interrupted connection when the server refuses the interrupt", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const controller = new AbortController();
  const run = server.thread.run("Continue", { signal: controller.signal });
  await new Promise(setImmediate);
  server.receive(started);
  controller.abort();
  server.receive({ method: "turn/completed", params: { threadId: "other", turn } });
  server.receive({ id: "turn/interrupt", error: { message: "not active" } });
  await expect(run).rejects.toMatchObject({ name: "AbortError" });
  expect(server.child.stdin.writableEnded).toBe(true);
});

it("keeps a command when the turn finishes just ahead of the interrupt", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const controller = new AbortController();
  const run = server.thread.run("Continue", { signal: controller.signal });
  await new Promise(setImmediate);
  server.receive(started);
  controller.abort();
  server.receive(completed);
  server.receive({ id: "turn/interrupt", error: { message: "not active" } });
  await expect(run).rejects.toMatchObject({ name: "AbortError" });
  expect(server.child.stdin.writableEnded).toBe(false);
  await server.thread.close();
});

it.each([
  { reply: "success", status: "completed" },
  { reply: "success", status: "interrupted" },
  { reply: "success", status: "failed" },
  { reply: "success", status: null },
  { reply: "error", status: "completed" },
  { reply: "error", status: null },
])(
  "checks resumed callbacks when interrupt $reply precedes turn status $status",
  async ({ reply, status }) => {
    const { thread, child, receive, delayTurnReply } = fakeServer("thread");
    const execute = jest.fn(() => "found");
    const tools = [
      { name: "lookup", description: "Lookup", inputSchema: { type: "object" }, execute },
    ];
    const controller = new AbortController();
    const { events } = await thread.runStreamed("Yield a cell", {
      tools,
      signal: controller.signal,
    });
    await events.next();
    receive(started);
    jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate"] });
    try {
      controller.abort();
      // App Server replies to pending interrupts before announcing the turn's outcome.
      if (reply === "success") receive({ id: "turn/interrupt", result: {} });
      else receive({ id: "turn/interrupt", error: { message: "no active turn" } });
      await new Promise(setImmediate);
      receive({ method: "turn/completed", params: { threadId: "other", turn } });
      if (status)
        receive({
          method: "turn/completed",
          params: { threadId: "thread", turn: { ...turn, status } },
        });
      else jest.advanceTimersByTime(2000);
      await expect(events.next()).rejects.toMatchObject({ name: "AbortError" });
    } finally {
      jest.useRealTimers();
    }

    const closed = reply === "error" && !status;
    expect(child.stdin.writableEnded).toBe(closed);
    if (closed) return;

    delayTurnReply();
    const next = thread.run("Wait", { tools });
    await new Promise(setImmediate);
    const nextTurn = { ...turn, id: "next" };
    receive({ id: "turn/start", result: { turn: nextTurn } });
    // Resumed cells identify the original turn on both the start and the request.
    const callId = "exec-00000000-0000-4000-8000-000000000001";
    const params = { threadId: "thread", turnId: turn.id };
    const fields = { tool: "lookup", arguments: {}, namespace: null };
    const item = { type: "dynamicToolCall", id: callId, status: "inProgress", ...fields };
    receive({ method: "item/started", params: { ...params, item } });
    receive({ id: 1, method: "item/tool/call", params: { ...params, ...fields, callId } });
    await new Promise(setImmediate);
    receive({ method: "turn/completed", params: { threadId: "thread", turn: nextTurn } });
    await next;
    await thread.close();
    expect(execute).toHaveBeenCalledTimes(status === "completed" ? 1 : 0);
  },
);

it.each(["abort", "break"])(
  "keeps prior commands on %s before the turn/start reply",
  async (mode) => {
    const server = fakeServer();
    await leaveCommandRunning(server);
    server.delayTurnReply();
    const controller = new AbortController();
    const { events } = await server.thread.runStreamed("Continue", { signal: controller.signal });
    expect((await events.next()).value).toMatchObject({ type: "thread.started" });
    // An unrelated turn can run before the requested one. Neither ID is authoritative yet.
    server.receive(completed);
    const active = { ...started.params.turn, id: "current" };
    const announcement = { method: "turn/started", params: { threadId: "thread", turn: active } };
    if (mode === "abort") {
      server.receive(announcement);
      controller.abort();
    }
    const stopped =
      mode === "abort"
        ? expect(events.next()).rejects.toMatchObject({ name: "AbortError" })
        : events.return(undefined);
    await new Promise(setImmediate);
    expect(server.requests.at(-1)?.method).toBe("turn/start");
    server.receive({ id: "turn/start", result: { turn: active } });
    if (mode === "break") {
      expect(server.requests.at(-1)?.method).toBe("turn/start");
      server.receive(announcement);
    }
    expect(server.requests.at(-1)).toMatchObject({
      method: "turn/interrupt",
      params: { threadId: "thread", turnId: "current" },
    });
    server.receive({ id: "turn/interrupt", result: {} });
    await stopped;
    expect(server.child.stdin.writableEnded).toBe(false);
    await server.thread.close();
  },
);

it.each(["rejected", "already complete", "completed before reply"])(
  "keeps the earlier command when a cancelled turn was %s",
  async (status) => {
    const server = fakeServer();
    await leaveCommandRunning(server);
    server.delayTurnReply();
    const { events } = await server.thread.runStreamed("Continue");
    await events.next();
    const stopped = events.return(undefined);
    await new Promise(setImmediate);
    if (status === "rejected") {
      server.receive({ id: "turn/start", error: { message: "invalid request" } });
    } else {
      if (status === "completed before reply") server.receive(completed);
      const result = status === "already complete" ? turn : started.params.turn;
      server.receive({ id: "turn/start", result: { turn: result } });
    }
    await stopped;
    expect(server.requests.at(-1)?.method).toBe("turn/start");
    expect(server.child.stdin.writableEnded).toBe(false);
    await server.thread.close();
  },
);

it("discards an unconfirmed cancellation if the start reply never comes", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  server.delayTurnReply();
  const controller = new AbortController();
  const { events } = await server.thread.runStreamed("Continue", { signal: controller.signal });
  await events.next();
  jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate"] });
  try {
    controller.abort();
    jest.advanceTimersByTime(2000);
    await expect(events.next()).rejects.toMatchObject({ name: "AbortError" });
    expect(server.child.stdin.writableEnded).toBe(true);
  } finally {
    jest.useRealTimers();
  }
});

it.each(["earlier", "current"])(
  "keeps the %s turn's command when a reader stops before a queued completion",
  async (source) => {
    const server = fakeServer();
    if (source === "earlier") await leaveCommandRunning(server);
    const { events } = await server.thread.runStreamed("Continue");
    await events.next();
    server.receive(started);
    expect((await events.next()).value).toMatchObject({ type: "turn.started" });
    if (source === "current") server.receive(command("item/started"));
    server.receive(completed);
    await events.return(undefined);
    expect(server.requests.at(-1)?.method).toBe("turn/start");
    expect(server.child.stdin.writableEnded).toBe(false);
    await server.thread.close();
  },
);

it.each(["early abort", "abort", "failure"])("keeps a command on first-turn %s", async (reason) => {
  const server = fakeServer();
  const controller = new AbortController();
  const run = server.thread.run("Start", { signal: controller.signal });
  await new Promise(setImmediate);
  server.receive(started);
  server.receive(command("item/started"));
  if (reason !== "early abort") server.receive(commandResult);
  if (reason !== "failure") {
    controller.abort();
    server.receive({ id: "turn/interrupt", result: {} });
    await expect(run).rejects.toMatchObject({ name: "AbortError" });
  } else {
    const error = { message: "Provider rejected request" };
    server.receive({
      method: "turn/completed",
      params: { threadId: "thread", turn: { ...turn, status: "failed", error } },
    });
    await expect(run).rejects.toThrow(error.message);
  }
  expect(server.child.stdin.writableEnded).toBe(false);
  const poll = server.thread.run("Read the output");
  await new Promise(setImmediate);
  server.receive(completed);
  await poll;
  expect(server.start).toHaveBeenCalledTimes(1);
  await server.thread.close();
});

const isolatedThread = { id: "thread", ephemeral: true, environments: [] };
const confirmation = { thread: isolatedThread, isolatedDynamicTools: true, instructionSources: [] };

function isolatedServer(result: object) {
  const server = fakeServer(null, undefined, "thread", result);
  const thread = new Thread(server.cli, {
    skipGitRepoCheck: true,
    isolatedDynamicTools: { baseInstructions: "Read.", developerInstructions: "Be brief." },
  });
  return { ...server, thread };
}

it.each([
  { ...confirmation, isolatedDynamicTools: undefined },
  { ...confirmation, isolatedDynamicTools: false },
  { ...confirmation, isolatedDynamicTools: "true" },
  { ...confirmation, thread: { ...isolatedThread, ephemeral: false } },
  { ...confirmation, thread: { ...isolatedThread, environments: null } },
  { ...confirmation, thread: { ...isolatedThread, environments: [{ id: "local" }] } },
  { ...confirmation, instructionSources: undefined },
  { ...confirmation, instructionSources: ["AGENTS.md"] },
])("withholds the isolated prompt on an unconfirmed start (%j)", async (result) => {
  const { thread, requests } = isolatedServer(result);
  const tools = [new Lookup("read")];
  const { events } = await thread.runStreamed("Private prompt", { tools });
  await expect(events.next()).rejects.toThrow("did not confirm isolatedDynamicTools");
  expect(thread.id).toBeNull();
  await expect(thread.run("Retry", { tools })).rejects.toThrow("Start a new thread");
  expect(requests.map(({ method }) => method)).toEqual([
    "initialize",
    "initialized",
    "thread/start",
  ]);
});

it("withholds queued text and the isolated prompt when the server denies a tool", async () => {
  const { thread, requests } = isolatedServer({ ...confirmation, dynamicToolRegistrations: [] });
  thread.queueContext("Private context");
  await expect(thread.run("Lookup", { tools: [new Lookup("read")] })).rejects.toThrow(
    'App Server did not grant tool "lookup"',
  );
  expect(requests.map((r) => r.method)).not.toContain("turn/start");
  expect(JSON.stringify(requests)).not.toContain("Private context");
});

it("claims an isolated job before checking the signal for queued text", async () => {
  const { thread, requests } = isolatedServer(confirmation);
  thread.queueContext("Private context");
  const tools = [new Lookup("read")];
  await expect(
    thread.run("Lookup", {
      tools,
      get signal(): AbortSignal {
        throw new Error("Signal unavailable");
      },
    }),
  ).rejects.toThrow("Signal unavailable");
  await expect(thread.run("Retry", { tools })).rejects.toThrow("Start a new thread");
  expect(requests).toHaveLength(0);
});

it("claims an isolated job before reading structured output callbacks", async () => {
  const { thread, requests } = isolatedServer(confirmation);
  thread.queueContext("Private context");
  await expect(
    thread.run("Lookup", {
      tools: [new Lookup("read")],
      outputSchema: { type: "object" },
      parseOutput: (value) => value,
      get repairOutput(): never {
        throw new Error("Repair unavailable");
      },
    }),
  ).rejects.toThrow("Repair unavailable");
  await expect(thread.run("Retry")).rejects.toThrow("Start a new thread");
  expect(requests).toHaveLength(0);
});

it("does not keep the server or tools after a rejected isolated prompt", async () => {
  const { thread, cli, child, delayTurnReply, receive, start } = isolatedServer(confirmation);
  delayTurnReply();
  const { events } = await thread.runStreamed("Too long", { tools: [new Lookup("original")] });
  expect((await events.next()).value).toMatchObject({ type: "thread.started" });
  receive({ id: "turn/start", error: { message: "too long" } });
  // The server must close even while the reader is paused on thread.started.
  expect(child.stdin.writableEnded).toBe(true);
  await expect(events.next()).rejects.toThrow("too long");

  // Another handle must ask a new server to resume, even on the same client.
  const fresh = fakeServer();
  start.mockImplementationOnce(fresh.start.getMockImplementation()!);
  const resumed = new Thread(cli, { skipGitRepoCheck: true }, thread.id);
  const next = await resumed.runStreamed("Resume", { tools: [new Lookup("different")] });
  await next.events.next();
  expect(fresh.requests.map((r) => r.method)).toContain("thread/resume");
  fresh.receive(completed);
  await next.events.return(undefined);
});

it("retries a rejected first prompt before the thread has a saved rollout", async () => {
  const { thread, delayTurnReply, receive, start } = fakeServer();
  delayTurnReply();
  const run = thread.run("Too long");
  await new Promise(setImmediate);
  receive({ id: "turn/start", error: { message: "too long" } });
  await expect(run).rejects.toThrow("too long");
  const retry = thread.run("Short");
  await new Promise(setImmediate);
  expect(start).toHaveBeenCalledTimes(1);
  receive({ id: "turn/start", result: { turn } });
  receive(completed);
  await retry;
  await thread.close();
});

it("preserves earlier commands when a follow-up cannot start", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  await expect(
    server.thread.run("Invalid", { outputSchema: { description: "\uD800" } }),
  ).rejects.toThrow("Invalid Unicode");
  server.delayTurnReply();
  const rejected = server.thread.run("Rejected");
  await new Promise(setImmediate);
  server.receive({ id: "turn/start", error: { message: "invalid request" } });
  await expect(rejected).rejects.toThrow("invalid request");
  const retry = server.thread.run("Retry");
  await new Promise(setImmediate);
  server.receive({ id: "turn/start", result: { turn } });
  server.receive(completed);
  await retry;
  expect(server.start).toHaveBeenCalledTimes(1);
  await server.thread.close();
});

it.each(["earlier", "running", "exited"])("keeps %s commands on provider error", async (state) => {
  const server = fakeServer(state === "earlier" ? null : "thread");
  if (state === "earlier") await leaveCommandRunning(server);
  const rejected = server.thread.run("Run a command");
  await new Promise(setImmediate);
  // Resume omits raw tool results. Even an exited command can have unread output.
  if (state !== "earlier") server.receive(command("item/started"));
  if (state === "exited") server.receive(command("item/completed"));
  const error = { message: "Provider rejected request" };
  server.receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { ...turn, status: "failed", error } },
  });
  await expect(rejected).rejects.toThrow(error.message);
  expect(server.child.stdin.writableEnded).toBe(false);
  const retry = server.thread.run("Poll the original command");
  await new Promise(setImmediate);
  server.receive(completed);
  await retry;
  expect(server.start).toHaveBeenCalledTimes(1);
  await server.thread.close();
});

it("releases idle commands on close without affecting another thread", async () => {
  const first = fakeServer();
  const second = fakeServer();
  await Promise.all([leaveCommandRunning(first), leaveCommandRunning(second)]);
  await first.thread.close();
  await first.thread.close();
  expect(first.child.stdin.writableEnded).toBe(true);
  expect(second.child.stdin.writableEnded).toBe(false);
  second.receive(command("item/completed", "other"));
  expect(second.child.stdin.writableEnded).toBe(false);
  second.receive(command("item/completed"));
  expect(second.child.stdin.writableEnded).toBe(false);
  await second.thread.close();
  expect(second.child.stdin.writableEnded).toBe(true);
});

it("closes an idle server instead of invoking an old tool callback", async () => {
  const { thread, child, receive } = fakeServer();
  const execute = jest.fn(() => "late");
  const run = thread.run("Start", {
    tools: [{ name: "lookup", description: "lookup", inputSchema: { type: "object" }, execute }],
  });
  await new Promise(setImmediate);
  receive(command("item/started"));
  receive(completed);
  await run;
  receive({
    id: 1,
    method: "item/tool/call",
    params: { threadId: "thread", turnId: turn.id, callId: "late", tool: "lookup", arguments: {} },
  });
  await new Promise(setImmediate);
  expect(execute).not.toHaveBeenCalled();
  expect(child.stdin.writableEnded).toBe(true);
});

it("keeps the running command when only the order of environment entries changes", async () => {
  const server = fakeServer();
  server.cli.options.env = { A: "1", B: "2" };
  await leaveCommandRunning(server);
  server.cli.options.env = { B: "2", A: "1" };
  const poll = server.thread.run("Read the output");
  await new Promise(setImmediate);
  expect(server.child.stdin.writableEnded).toBe(false);
  server.receive(completed);
  await poll;
  expect(server.start).toHaveBeenCalledTimes(1);
  await server.thread.close();
});

it.each(["apiKey", "environment"])("starts a fresh server when the %s changes", async (setting) => {
  const server = fakeServer();
  let key: string | undefined;
  Object.defineProperty(server.cli.options, "apiKey", { get: () => key });
  // Extra caller metadata does not form part of the launch settings.
  Object.assign(server.cli.options, { metadata: server.cli.options });
  await leaveCommandRunning(server);
  if (setting === "apiKey") key = "rotated";
  else server.cli.options.env!.CODEX_HOME = "/different";
  const fresh = fakeServer();
  server.start.mockImplementationOnce(fresh.start.getMockImplementation()!);
  const closed = once(server.child, "close");
  const next = server.thread.run("Next");
  await closed;
  await new Promise(setImmediate);
  expect(server.child.stdin.writableEnded).toBe(true);
  if (key) {
    expect(fresh.requests.at(-1)).toMatchObject({
      method: "account/login/start",
      params: { apiKey: key },
    });
    fresh.receive({ id: "account/login/start", result: { type: "apiKey" } });
    await new Promise(setImmediate);
  }
  fresh.receive(completed);
  await next;
  expect(fresh.requests.at(-1)?.method).toBe("turn/start");
});

it.each(["before the tool returns", "after the tool returns", "after the turn ends"])(
  "tracks unread output when the command exits %s",
  async (order) => {
    const { thread, child, receive, delayTurnReply } = fakeServer();
    delayTurnReply();
    const run = thread.run("Start");
    await new Promise(setImmediate);
    receive(command("item/started"));
    if (order === "before the tool returns") receive(command("item/completed"));
    if (order !== "after the turn ends") receive(commandResult);
    if (order === "after the tool returns") receive(command("item/completed"));
    receive(completed);
    if (order === "after the turn ends") receive(command("item/completed"));
    receive({ id: "turn/start", result: { turn } });
    await run;
    expect(child.stdin.writableEnded).toBe(order === "before the tool returns");
    await thread.close();
  },
);

it.each([
  {
    durationMs: 800,
    output: "Wall time: 0.2500 seconds\nProcess running with session ID 123\nOutput:\nearly",
    release: false,
  },
  {
    durationMs: 800,
    output: "Process exited with code 0\nOutput:\nProcess running with session ID 123\n",
    release: true,
  },
  { durationMs: 250, output: undefined, release: false },
  { durationMs: 249, output: undefined, release: true },
  { durationMs: 249, output: undefined, release: true, status: "failed" },
])(
  "tracks output after a command exits before the batch finishes %# ($durationMs ms, release=$release)",
  async ({ durationMs, output, release, status = "completed" }) => {
    const { thread, receive, child } = fakeServer(output ? null : "thread");
    const run = thread.run("Start");
    await new Promise(setImmediate);
    receive(command("item/started"));
    const end = command("item/completed");
    receive({
      ...end,
      params: { ...end.params, item: { ...end.params.item, durationMs, status } },
    });
    if (output) {
      const item = { ...commandResult.params.item, output };
      receive({ ...commandResult, params: { ...commandResult.params, item } });
    }
    receive({
      method: "thread/tokenUsage/updated",
      params: { threadId: "thread", turnId: turn.id, tokenUsage: { total: { inputTokens: 1 } } },
    });
    receive(completed);
    await run;
    expect(child.stdin.writableEnded).toBe(release);
    await thread.close();
  },
);

it("keeps the MCP process when an interrupted call may have changed its state", async () => {
  const { thread, receive, start } = fakeServer();
  const controller = new AbortController();
  const run = thread.run("Start", { signal: controller.signal });
  await new Promise(setImmediate);
  receive(started);
  const item = {
    type: "mcpToolCall",
    id: "order",
    server: "orders",
    tool: "create",
    status: "inProgress",
  };
  receive({ method: "item/started", params: { threadId: "thread", turnId: turn.id, item } });
  controller.abort();
  receive({ id: "turn/interrupt", result: {} });
  await expect(run).rejects.toMatchObject({ name: "AbortError" });
  const retry = thread.run("Retry");
  await new Promise(setImmediate);
  expect(start).toHaveBeenCalledTimes(1);
  receive(completed);
  await retry;
  await thread.close();
});

const toolStates = [
  "resume",
  "resume without usage",
  "resume with batched commands",
  "resume in Code Mode",
  "resume in Code Mode with table settings",
  "subagent spawn",
  "V2 subagent spawn",
  "Code Mode",
  "MCP",
  "MCP error",
  "MCP transport error",
];
it.each(toolStates)("keeps tool state across turns after %s", async (mode) => {
  const { thread, receive, start, config } = fakeServer(
    mode.startsWith("resume") ? "thread" : null,
  );
  if (mode.startsWith("resume in Code Mode")) {
    config.features = { code_mode: mode.endsWith("table settings") ? { enabled: true } : true };
  }
  const first = thread.run("Start");
  await new Promise(setImmediate);
  const params = { threadId: "thread", turnId: turn.id };
  if (mode.startsWith("MCP")) {
    const item = {
      type: "mcpToolCall",
      id: "list",
      server: "orders",
      tool: "list",
      status: mode === "MCP" ? "completed" : "failed",
      result: mode === "MCP error" ? { content: [{ type: "text", text: "Retry" }] } : null,
      error: mode === "MCP transport error" ? { message: "Retry" } : null,
    };
    receive({ method: "item/completed", params: { ...params, item } });
  } else if (mode === "V2 subagent spawn") {
    const item = { type: "subAgentActivity", id: "spawn", kind: "started", agentThreadId: "child" };
    receive({ method: "item/started", params: { ...params, item } });
  } else if (mode === "subagent spawn") {
    const item = {
      type: "collabAgentToolCall",
      id: "spawn",
      tool: "spawnAgent",
      status: "completed",
      receiverThreadIds: ["child"],
      agentsStates: { child: { status: "pendingInit" } },
    };
    receive({ method: "item/completed", params: { ...params, item } });
  } else if (!mode.startsWith("resume in Code Mode")) {
    receive(command("item/started"));
    const batch = mode === "resume with batched commands";
    if (batch) {
      receive(command("item/started", "thread", "other"));
      receive(command("item/completed"));
      receive(command("item/completed", "thread", "other"));
    }
    if (mode === "resume" || batch) {
      receive({
        method: "thread/tokenUsage/updated",
        params: { ...params, tokenUsage: { total: { inputTokens: 1 } } },
      });
    } else if (mode === "Code Mode") {
      const item = { type: "custom_tool_call_output", call_id: "outer", output: "session" };
      receive({
        method: "rawResponseItem/completed",
        params: { ...params, item },
      });
    }
    if (!batch) receive(command("item/completed"));
  }
  receive(completed);
  await first;
  const next = thread.run("Read the next result");
  await new Promise(setImmediate);
  expect(start).toHaveBeenCalledTimes(1);
  receive(completed);
  await next;
  await thread.close();
});

it("allows another handle to resume a completed turn before its stream drains", async () => {
  const { thread, cli, receive, start, child } = fakeServer();
  const { events } = await thread.runStreamed("Start");
  await events.next();
  receive(started);
  await events.next();
  receive(command("item/started"));
  receive({ ...completed, params: { threadId: "thread", turn: { ...turn, rootTurnId: turn.id } } });
  const resumed = new Thread(cli, { skipGitRepoCheck: true }, thread.id);
  const next = resumed.run("Read the output");
  await new Promise(setImmediate);
  expect(start).toHaveBeenCalledTimes(1);
  await events.return(undefined);
  await thread.close();
  expect(child.stdin.writableEnded).toBe(false);
  receive({ ...completed, params: { threadId: "thread", turn: { ...turn, rootTurnId: turn.id } } });
  await next;
  await resumed.close();
});

it.each([true, false])("waits for exit at turn.completed (retained=%s)", async (retained) => {
  const { thread, child, receive } = fakeServer();
  const closed = jest.fn();
  child.once("close", closed);
  const { events } = await thread.runStreamed("Start");
  await events.next();
  if (retained) receive(command("item/started"));
  receive(completed);
  if (retained) expect((await events.next()).value).toMatchObject({ type: "item.started" });
  expect((await events.next()).value).toMatchObject({ type: "turn.completed" });
  await thread.close();
  expect(closed).toHaveBeenCalled();
  await events.return(undefined);
});

it("releases the writer at turn.completed after close during a command", async () => {
  const { thread, child, receive } = fakeServer();
  const { events } = await thread.runStreamed("Start");
  await events.next();
  receive(command("item/started"));
  expect((await events.next()).value).toMatchObject({ type: "item.started" });
  await thread.close();

  const closed = once(child, "close");
  receive(completed);
  expect((await events.next()).value).toMatchObject({ type: "turn.completed" });
  expect(child.stdin.writableEnded).toBe(true);
  await closed;
});

it.each(["same handle", "new handle"])(
  "waits for the previous writer on immediate follow-up with the %s",
  async (handle) => {
    const { thread, cli, child, receive, start } = fakeServer();
    // A SessionEnd hook can keep the writer alive after stdin closes.
    child.stdin.removeAllListeners("finish");
    const { events } = await thread.runStreamed("Start");
    await events.next();
    receive(completed);
    expect((await events.next()).value).toMatchObject({ type: "turn.completed" });

    const fresh = fakeServer();
    start.mockImplementationOnce(fresh.start.getMockImplementation()!);
    const next =
      handle === "same handle" ? thread : new Thread(cli, { skipGitRepoCheck: true }, thread.id);
    const run = next.run("Continue");
    await new Promise(setImmediate);
    expect(fresh.requests.some((r) => r.method === "thread/resume")).toBe(false);
    child.emit("close", 0);
    await new Promise(setImmediate);
    expect(fresh.requests.some((r) => r.method === "thread/resume")).toBe(true);
    fresh.receive(completed);
    await run;
    await events.return(undefined);
  },
);

it("hands off the server once, even if the previous iterator returns during the next turn", async () => {
  const { thread, start, child, receive } = fakeServer();
  const { events } = await thread.runStreamed("Start");
  await events.next();
  receive(command("item/started"));
  receive(completed);
  await events.next();
  expect((await events.next()).value).toMatchObject({ type: "turn.completed" });
  const followUp = thread.run("Continue");
  await new Promise(setImmediate);
  await events.return(undefined);
  expect(child.stdin.writableEnded).toBe(false);
  receive(completed);
  await followUp;
  expect(start).toHaveBeenCalledTimes(1);
  await thread.close();
});

it("does not hand off the server at an earlier buffered goal completion", async () => {
  const { thread, child, receive } = fakeServer();
  const { events } = await thread.runStreamed("Start");
  await events.next();
  receive(command("item/started"));
  receive({
    method: "thread/goal/updated",
    params: { threadId: "thread", turnId: turn.id, goal: { status: "active" } },
  });
  receive(completed);
  const next = { ...turn, id: "t2", rootTurnId: turn.id };
  receive({ method: "turn/started", params: { threadId: "thread", turn: next } });
  receive({ method: "thread/goal/cleared", params: { threadId: "thread" } });
  receive({ method: "turn/completed", params: { threadId: "thread", turn: next } });
  for await (const event of events) {
    if (event.type === "turn.completed") {
      await thread.close();
      expect(child.stdin.writableEnded).toBe(false);
      break;
    }
  }
  expect(child.stdin.writableEnded).toBe(true);
});

it("lets a fresh handle close an idle server once its previous owner is gone", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const resumed = new Thread(server.cli, { skipGitRepoCheck: true }, server.thread.id);
  await resumed.close();
  expect(server.child.stdin.writableEnded).toBe(false);

  // Simulate collection without making the test depend on the GC schedule.
  const entry = server.cli.idleServers.get(server.thread.id!)!;
  jest.spyOn(entry.owner, "deref").mockReturnValue(undefined);
  await resumed.close();
  expect(server.child.stdin.writableEnded).toBe(true);
});

it("resumes a command on the same client and transfers cleanup to the new handle", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  server.receive(command("item/completed"));
  const resumed = new Thread(server.cli, { skipGitRepoCheck: true }, server.thread.id);
  const poll = resumed.run("Read the final output");
  await new Promise(setImmediate);
  server.receive(completed);
  await poll;
  expect(server.start).toHaveBeenCalledTimes(1);
  await server.thread.close();
  expect(server.child.stdin.writableEnded).toBe(false);
  await resumed.close();
  expect(server.child.stdin.writableEnded).toBe(true);
});

const uuid = "01a2a519-260e-79d2-83ff-41ac976431b0";
it.each([uuid.toUpperCase(), uuid.replaceAll("-", ""), `{${uuid}}`, `urn:uuid:${uuid}`])(
  "reuses the same writer when the thread ID is spelled %s",
  async (alias) => {
    const { thread, cli, start, receive } = fakeServer(null, undefined, uuid);
    const first = thread.run("Start");
    await new Promise(setImmediate);
    receive(command("item/started", uuid));
    receive({ method: "turn/completed", params: { threadId: uuid, turn } });
    await first;
    const resumed = new Thread(cli, { skipGitRepoCheck: true }, alias);
    await expect(resumed.run("bad", { outputSchema: { value: "\ud800" } })).rejects.toThrow(
      /surrogate/i,
    );
    await resumed.close();
    const original = thread.run("Poll after invalid input");
    await new Promise(setImmediate);
    receive({ method: "turn/completed", params: { threadId: uuid, turn } });
    await original;
    const next = resumed.run("Continue");
    await new Promise(setImmediate);
    receive({ method: "turn/completed", params: { threadId: uuid, turn } });
    await next;
    expect(start).toHaveBeenCalledTimes(1);
    expect(resumed.id).toBe(uuid);
    await resumed.close();
  },
);

it("keeps commands for equivalent additional directories in the same order", async () => {
  const server = fakeServer();
  const open = (additionalDirectories: string[]) =>
    new Thread(server.cli, { skipGitRepoCheck: true, additionalDirectories }, server.thread.id);
  server.thread = open(["../shared", "other", "../shared"]);
  await leaveCommandRunning(server);
  server.start.mockImplementation(() => {
    throw new Error("new server");
  });
  server.thread = open([path.resolve("../shared"), "./other"]);
  await leaveCommandRunning(server);
  await expect(open(["other", "../shared"]).run("Reorder the roots")).rejects.toThrow("new server");
  expect(server.child.stdin.writableEnded).toBe(true);
});

it("releases the previous writer before applying a new sandbox on resume", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const fresh = fakeServer();
  server.start.mockImplementationOnce(fresh.start.getMockImplementation()!);
  const resumed = new Thread(
    server.cli,
    { skipGitRepoCheck: true, sandboxMode: "read-only" },
    server.thread.id,
  );
  const closed = once(server.child, "close");
  const run = resumed.run("Use the new sandbox");
  await closed;
  await new Promise(setImmediate);
  expect(fresh.requests).toContainEqual(
    expect.objectContaining({
      method: "thread/resume",
      params: expect.objectContaining({ sandbox: "read-only" }),
    }),
  );
  fresh.receive(completed);
  await run;
});

it("keeps the selected thread's command if an earlier run finishes last", async () => {
  const { thread, start } = fakeServer();
  const earlier = fakeServer(null, undefined, "earlier");
  const selected = fakeServer();
  start
    .mockImplementationOnce(earlier.start.getMockImplementation()!)
    .mockImplementationOnce(selected.start.getMockImplementation()!);
  const first = thread.run("First");
  await new Promise(setImmediate);
  earlier.receive(command("item/started", "earlier"));
  expect(thread.id).toBe("earlier");
  const second = thread.run("Second");
  await new Promise(setImmediate);
  selected.receive(command("item/started"));
  selected.receive(completed);
  await second;
  earlier.receive({ method: "turn/completed", params: { threadId: "earlier", turn } });
  await first;
  expect(thread.id).toBe("thread");
  expect(earlier.child.stdin.writableEnded).toBe(true);
  expect(selected.child.stdin.writableEnded).toBe(false);
  await thread.close();
});

it.each([undefined, "1.2.3-alpha.4"])("initializes with SDK build version %s", async (version) => {
  const { thread, requests } = fakeServer();
  const key = "__CODEX_SDK_VERSION__";
  const previous = Object.getOwnPropertyDescriptor(globalThis, key);
  try {
    if (version === undefined) Reflect.deleteProperty(globalThis, key);
    else Object.defineProperty(globalThis, key, { value: version, configurable: true });
    const { events } = await thread.runStreamed("Hello");
    await events.next();
    await events.return(undefined);
    expect(requests[0]).toMatchObject({
      method: "initialize",
      params: { clientInfo: { name: "codex_sdk_ts", version: version ?? "0.0.0" } },
    });
  } finally {
    if (previous) Object.defineProperty(globalThis, key, previous);
    else Reflect.deleteProperty(globalThis, key);
  }
});

it("redacts a project error even when the pending reply also has a result", async () => {
  const { thread, child, receive, requests } = fakeServer("thread");
  child.stdin.prependListener("data", (line: Buffer) => {
    const { id } = JSON.parse(line.toString());
    if (id === "config/read") {
      const error = { message: "Error parsing project config file: private setting" };
      receive({ id, error, result: null });
    }
  });
  await expect(thread.run("Continue")).rejects.toThrow(
    new Error("Invalid configuration. Check config.toml and CLI overrides."),
  );
  expect(requests.some(({ method }) => method === "turn/start")).toBe(false);
});

it("steers only the admitted turn and matches concurrent replies by request and turn ID", async () => {
  const { thread, requests, receive, delayTurnReply } = fakeServer("thread");
  delayTurnReply();
  const handles: ActiveTurn[] = [];
  const { events } = await thread.runStreamed("Hello", {
    onTurnStarted: (handle) => handles.push(handle),
  });
  await events.next();
  for (const threadId of ["other", ""])
    receive({ ...started, params: { ...started.params, threadId } });
  receive({
    ...started,
    params: { threadId: "thread", turn: { ...started.params.turn, id: "queued" } },
  });
  receive(started);
  await Promise.resolve();
  expect(handles).toHaveLength(0);
  receive({ id: "turn/start", result: { turn: started.params.turn } });
  expect((await events.next()).value).toEqual({ type: "turn.started" });
  expect(handles).toHaveLength(1);
  const { steer } = handles[0]!;
  await expect(steer(" ")).rejects.toThrow("No prompt");
  await expect(steer("\u0085")).rejects.toThrow("No prompt");
  const first = steer([
    { type: "text", text: "\uFEFFCheck" },
    { type: "local_image", path: "img.png" },
    { type: "text", text: "this" },
  ]);
  const second = steer("Also check the logs");
  const [a, b] = requests.filter((request) => request.method === "turn/steer");
  expect(a!.params).toEqual({
    threadId: "thread",
    expectedTurnId: turn.id,
    input: [
      { type: "localImage", path: "img.png" },
      { type: "text", text: "Check\n\nthis", text_elements: [] },
    ],
  });
  receive({ id: b!.id, error: { code: -32601, message: "Steering unavailable" } });
  receive({ id: a!.id, result: { turnId: "other" } });
  await expect(second).rejects.toThrow("Steering unavailable");
  await expect(first).rejects.toThrow("unexpected turn ID");
  receive(completed);
  expect((await events.next()).value.type).toBe("turn.completed");
  expect((await events.next()).done).toBe(true);
  await expect(steer("Too late")).rejects.toThrow("no longer active");
});

it("keeps the turn's input order for corrections even if the caller changes the options", async () => {
  const { thread, requests, receive } = fakeServer();
  let active!: ActiveTurn;
  const options = {
    preserveInputOrder: true,
    onTurnStarted(handle: ActiveTurn) {
      active = handle;
    },
  };
  const run = thread.run("Inspect the chart", options);
  await new Promise(setImmediate);
  options.preserveInputOrder = false;
  receive(started);
  await Promise.resolve();
  await expect(active.steer([{ type: "text", text: "\uFEFF \u0085" }])).rejects.toThrow(
    "No prompt",
  );
  await expect(active.steer([{ type: "local_image", path: "\ud800" }])).rejects.toThrow(
    "Invalid Unicode",
  );
  const correction = active.steer([
    { type: "text", text: "\uFEFFCompare" },
    { type: "local_image", path: "chart.png" },
    { type: "text", text: "with the previous chart" },
  ]);
  const sent = requests.filter((request) => request.method === "turn/steer");
  expect(sent).toHaveLength(1);
  receive({ id: sent[0]!.id, result: { turnId: turn.id } });
  await correction;
  receive(completed);
  await run;
  expect(sent[0]!.params).toEqual({
    threadId: "thread",
    expectedTurnId: turn.id,
    input: [
      { type: "text", text: "Compare", text_elements: [] },
      { type: "localImage", path: "chart.png" },
      { type: "text", text: "with the previous chart", text_elements: [] },
    ],
  });
});

it("ignores late steering replies during an interrupt and on the next prompt", async () => {
  const { thread, start, requests, receive, delayTurnReply } = fakeServer();
  const controller = new AbortController();
  const handles: ActiveTurn[] = [];
  let late: Promise<unknown> | undefined;
  controller.signal.addEventListener("abort", () => {
    late = handles[0]!.steer("Too late").catch((error: unknown) => error);
  });
  const onTurnStarted = (handle: ActiveTurn) => handles.push(handle);
  const run = thread.run("Start", { onTurnStarted, signal: controller.signal });
  await new Promise(setImmediate);
  receive(started);
  receive(command("item/started"));
  await Promise.resolve();
  const first = handles[0]!.steer("Use the earlier result");
  const second = handles[0]!.steer("Check the command");
  const [a, b] = requests.filter((request) => request.method === "turn/steer");
  const cancelled = handles[0]!.steer([
    {
      type: "text",
      get text() {
        controller.abort();
        return "Cancelled while reading the correction";
      },
    },
  ]);
  receive({ id: b!.id, result: { turnId: turn.id } });
  receive({ id: "turn/interrupt", result: {} });
  await expect(cancelled).rejects.toThrow("no longer active");
  await expect(first).rejects.toMatchObject({ name: "AbortError" });
  await expect(second).rejects.toMatchObject({ name: "AbortError" });
  await expect(run).rejects.toMatchObject({ name: "AbortError" });
  expect(requests.filter((request) => request.method === "turn/steer")).toHaveLength(2);
  expect(await late).toMatchObject({ message: "Turn is no longer active" });

  delayTurnReply();
  const next = { ...started.params.turn, id: "t2" };
  const followUp = thread.run("Read the command output", {
    onTurnStarted,
    async onNotification({ method }) {
      if (method === "turn/started")
        await handles[1]!.steer([{ type: "local_image", path: "chart.png" }]);
    },
  });
  await new Promise(setImmediate);
  expect(start).toHaveBeenCalledTimes(1);
  receive({ id: "turn/start", result: { turn: next } });
  receive({ method: "turn/started", params: { threadId: "thread", turn: next } });
  await new Promise(setImmediate);
  const current = requests.at(-1)!;
  expect(current.params).toEqual({
    threadId: "thread",
    expectedTurnId: next.id,
    input: [{ type: "localImage", path: "chart.png" }],
  });
  receive({ id: a!.id, error: { message: "Old turn ended" } });
  receive({ id: b!.id, error: null });
  receive({ id: current.id, result: { turnId: next.id } });
  receive({ ...completed, params: { threadId: "thread", turn: { ...turn, id: next.id } } });
  await followUp;
  await thread.close();
});

it("rejects a pending steer and the stream on a malformed RPC error", async () => {
  const { thread, requests, receive } = fakeServer();
  let active!: ActiveTurn;
  const { events } = await thread.runStreamed("Hello", {
    onTurnStarted(turn) {
      active = turn;
    },
  });
  await events.next();
  receive(started);
  await events.next();
  const pending = active.steer("Check again");
  receive({ id: requests.at(-1)!.id, error: null });
  await expect(pending).rejects.toThrow("Invalid App Server message");
  await expect(events.next()).rejects.toThrow("Invalid App Server message");
});

it("expires handles and pending replies between goal turns", async () => {
  const { thread, requests, receive } = fakeServer();
  const handles: ActiveTurn[] = [];
  const { events } = await thread.runStreamed("Hello", {
    onTurnStarted: (handle) => handles.push(handle),
  });
  await events.next();
  receive(started);
  await events.next();
  receive({
    method: "thread/goal/updated",
    params: { threadId: "thread", turnId: turn.id, goal: { status: "active" } },
  });
  const old = handles[0]!;
  const pending = old.steer("Only for turn one");
  const late = requests.at(-1)!.id;
  receive(completed);
  await expect(pending).rejects.toThrow("no longer active");
  await expect(old.steer("Between turns")).rejects.toThrow("no longer active");
  const next = { ...started.params.turn, id: "t2", rootTurnId: turn.id };
  receive({ method: "turn/started", params: { threadId: "thread", turn: next } });
  await Promise.resolve();
  await expect(old.steer("Wrong turn")).rejects.toThrow("no longer active");
  const current = handles[1]!.steer("Only for turn two");
  const request = requests.at(-1)!;
  expect(request.params).toMatchObject({ expectedTurnId: next.id });
  receive({ id: late, error: { message: "Late rejection" } });
  receive({ id: late, result: { turnId: turn.id } });
  receive({ id: request.id, result: { turnId: next.id } });
  await current;
  receive({ method: "thread/goal/cleared", params: { threadId: "thread" } });
  receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { ...next, status: "completed" } },
  });
  const types = [];
  for await (const event of events) types.push(event.type);
  expect(types).toEqual(["turn.completed", "turn.started", "turn.completed"]);
});

const requiredCommand = { command: "check", matcher: "^Bash$" };
const pinnedHook = {
  ...requiredCommand,
  pin: { key: "key", hash: "sha256:" + "a".repeat(64) },
};

it.each([requiredCommand, pinnedHook])(
  "rejects a required session hook before launching an isolated job (%j)",
  async (hook) => {
    const { cli, thread, start } = isolatedServer(confirmation);
    cli.options.requiredPreToolUseHook = hook;
    const tools = [new Lookup("read")];
    await expect(thread.run("Private prompt", { tools })).rejects.toThrow(
      "Cannot use requiredPreToolUseHook with isolatedDynamicTools",
    );
    await expect(thread.run("Retry", { tools })).rejects.toThrow("Start a new thread");
    expect(start).not.toHaveBeenCalled();
  },
);

it.each([requiredCommand, pinnedHook])(
  "rejects a required session hook with tool confirmation before launch (%j)",
  async (hook) => {
    const { thread, start } = fakeServer(null, undefined, "thread", undefined, {
      requiredPreToolUseHook: hook,
    });
    const confirm = jest.fn(() => true);
    const { events } = await thread.runStreamed("Private prompt", {
      toolConfirmation: { confirm },
    });
    await expect(events.next()).rejects.toThrow(
      "Cannot use requiredPreToolUseHook with toolConfirmation",
    );
    expect(start).not.toHaveBeenCalled();
    expect(confirm).not.toHaveBeenCalled();
  },
);

function hookList(trustStatus = "trusted") {
  const hook = {
    ...requiredCommand,
    key: pinnedHook.pin.key,
    currentHash: pinnedHook.pin.hash,
    source: "sessionFlags",
    eventName: "preToolUse",
    handlerType: "command",
    async: false,
    enabled: true,
    trustStatus,
  };
  return { id: "hooks/list", result: { data: [{ hooks: [hook], errors: [] }] } };
}

it("keeps the required command and nested pin with the client that received them", () => {
  const requiredPreToolUseHook = structuredClone(pinnedHook);
  const cli = new CodexCli({ codexPathOverride: "unused", requiredPreToolUseHook });
  requiredPreToolUseHook.command = "other";
  requiredPreToolUseHook.pin.hash = "sha256:" + "b".repeat(64);
  expect(cli.options.requiredPreToolUseHook).toEqual(pinnedHook);
});

it.each([true, false])(
  "checks the hook on a Code Mode resume with a rules warning during catalog lookup (%s)",
  async (warn) => {
    const { thread, cli, child, config, resume, receive, requests } = fakeServer("thread");
    cli.options.requiredPreToolUseHook = pinnedHook;
    const catalog = path.join(process.env.CODEX_HOME!, "catalog.json");
    await writeFile(
      catalog,
      JSON.stringify({ models: [{ slug: "sample", tool_mode: "code_mode" }] }),
    );
    config.model_catalog_json = catalog;
    resume.deferred = true;
    const { events } = await thread.runStreamed("Resume");
    const first = events.next();
    await new Promise(setImmediate);
    expect(requests.at(-1)?.method).toBe("thread/resume");
    const nextRequest = once(child.stdin, "data");
    receive({
      id: "thread/resume",
      result: { thread: { id: "thread" }, model: "sample", cwd: process.cwd() },
    });
    if (warn) {
      receive({
        method: "configWarning",
        params: {
          summary: "Error parsing rules; custom rules not applied.",
          path: path.resolve(".codex/rules/default.rules"),
        },
      });
    }
    await nextRequest;
    expect(requests.at(-1)).toMatchObject({ method: "hooks/list", params: { threadId: "thread" } });
    receive(hookList());
    if (warn) {
      await expect(first).rejects.toThrow("Error loading rules");
      expect(requests.map((r) => r.method)).not.toContain("turn/start");
    } else {
      expect((await first).value).toMatchObject({ type: "thread.started" });
      receive(completed);
      expect((await events.next()).value).toMatchObject({ type: "turn.completed" });
      expect(child.stdin.writableEnded).toBe(false);
      await thread.close();
      await events.return(undefined);
    }
    expect(child.stdin.writableEnded).toBe(true);
  },
);

it("keeps warnings for the new thread while checking the required hook", async () => {
  const { cli, thread, requests, receive } = fakeServer();
  cli.options.requiredPreToolUseHook = pinnedHook;
  const { events } = await thread.runStreamed("Hello");
  const first = events.next();
  await new Promise(setImmediate);
  expect(requests.at(-1)).toMatchObject({ id: "hooks/list", params: { threadId: "thread" } });
  expect(thread.id).toBeNull();
  receive({ method: "warning", params: { threadId: "other", message: "unrelated" } });
  receive({ method: "warning", params: { threadId: "thread", message: "check settings" } });
  receive(hookList());
  expect((await first).value).toMatchObject({ type: "thread.started" });
  receive(completed);
  expect((await events.next()).value).toMatchObject({
    type: "item.completed",
    item: { severity: "warning", message: "check settings" },
  });
  expect((await events.next()).value).toMatchObject({ type: "turn.completed" });
  expect((await events.next()).done).toBe(true);
});

it("checks the loaded hook again before sending a prompt to a retained server", async () => {
  const server = fakeServer();
  const { cli, thread, requests, receive, start } = server;
  cli.options.requiredPreToolUseHook = pinnedHook;
  const first = thread.run("Start");
  await new Promise(setImmediate);
  receive(hookList());
  await new Promise(setImmediate);
  receive(command("item/started"));
  receive(completed);
  await first;

  const resumed = new Thread(cli, { skipGitRepoCheck: true }, thread.id);
  const blocked = resumed.run("Do not send");
  await new Promise(setImmediate);
  expect(requests.at(-1)).toMatchObject({ method: "hooks/list", params: { threadId: "thread" } });
  receive(hookList("untrusted"));
  await expect(blocked).rejects.toThrow("not trusted");
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(1);

  await resumed.close();
  expect(server.child.stdin.writableEnded).toBe(false);
  const retry = thread.run("Read the output");
  await new Promise(setImmediate);
  receive(hookList());
  await new Promise(setImmediate);
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(2);
  receive(completed);
  await retry;
  expect(start).toHaveBeenCalledTimes(1);
  await thread.close();
});

it("discards a retained server if rules fail during the hook check", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  server.cli.options.requiredPreToolUseHook = pinnedHook;
  const run = server.thread.run("Do not send");
  await new Promise(setImmediate);
  server.receive({
    method: "configWarning",
    params: {
      summary: "Error parsing rules; custom rules not applied.",
      path: path.resolve(".codex/rules/default.rules"),
    },
  });
  server.receive(hookList());
  await expect(run).rejects.toThrow("Error loading rules");
  expect(server.child.stdin.writableEnded).toBe(true);
  expect(server.requests.filter((r) => r.method === "turn/start")).toHaveLength(1);
});

it("does not reuse a server with an outstanding hook check after abort", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  server.cli.options.requiredPreToolUseHook = pinnedHook;
  const controller = new AbortController();
  const run = server.thread.run("Cancel", { signal: controller.signal });
  await new Promise(setImmediate);
  expect(server.requests.at(-1)?.method).toBe("hooks/list");
  controller.abort();
  await expect(run).rejects.toMatchObject({ name: "AbortError" });
  expect(server.child.stdin.writableEnded).toBe(true);
  expect(server.requests.filter((r) => r.method === "turn/start")).toHaveLength(1);
});

it("inspects without claiming a retained server or resuming its thread", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const inspection = fakeServer();
  server.start.mockImplementationOnce(inspection.start.getMockImplementation()!);
  server.cli.options.requiredPreToolUseHook = requiredCommand;
  const review = server.thread.run("Do not send");
  await new Promise(setImmediate);
  expect(inspection.requests.at(-1)).toMatchObject({
    method: "hooks/list",
    params: { cwds: [process.cwd()] },
  });
  inspection.receive(hookList());
  await expect(review).rejects.toMatchObject({ name: "PreToolUseHookReviewError" });
  expect(inspection.requests.some((r) => r.method?.startsWith("thread/"))).toBe(false);
  expect(server.child.stdin.writableEnded).toBe(false);
  await server.thread.close();
});

it("rejects confirmation on an isolated job before launch and consumes its one attempt", async () => {
  const { thread, start } = isolatedServer(confirmation);
  const tools = [new Lookup("read")];
  const confirm = jest.fn(() => true);
  thread.queueContext("Private context");
  const { events } = await thread.runStreamed("Lookup", { tools, toolConfirmation: { confirm } });
  await expect(events.next()).rejects.toThrow("isolatedDynamicTools");
  await expect(thread.run("Retry", { tools })).rejects.toThrow("Start a new thread");
  expect(start).not.toHaveBeenCalled();
  expect(confirm).not.toHaveBeenCalled();
});

it("consumes the isolated attempt when reading confirmation options fails", async () => {
  const { thread, start } = isolatedServer(confirmation);
  const { events } = await thread.runStreamed("Lookup", {
    get toolConfirmation(): never {
      throw new Error("Confirmation unavailable");
    },
  });
  await expect(events.next()).rejects.toThrow("Confirmation unavailable");
  await expect(thread.run("Retry", { tools: [new Lookup("read")] })).rejects.toThrow(
    "Start a new thread",
  );
  expect(start).not.toHaveBeenCalled();
});

it("rejects host functions that could look like built-ins in a confirmation prompt", async () => {
  const { thread, start } = fakeServer();
  await expect(
    thread.run("test", {
      tools: [
        {
          name: "Bash",
          description: "Host action",
          inputSchema: { type: "object", properties: { command: { type: "string" } } },
          execute: () => "done",
        },
      ],
      toolConfirmation: { confirm: () => true },
    }),
  ).rejects.toThrow("host functions");
  expect(start).not.toHaveBeenCalled();
});

it("keeps tool confirmation enabled when a structured output getter changes the options", async () => {
  const { thread, start } = fakeServer();
  const parse = jest.fn((value: unknown) => value);
  const repair = jest.fn(() => "{}");
  const options: StructuredRunOptions<unknown> = {
    tools: [new Lookup("read")],
    toolConfirmation: { confirm: () => true },
    outputSchema: { type: "object" },
    get parseOutput() {
      this.toolConfirmation = undefined;
      return parse;
    },
    repairOutput: repair,
  };
  await expect(thread.run("Lookup", options)).rejects.toThrow("host functions");
  expect(start).not.toHaveBeenCalled();
  expect(parse).not.toHaveBeenCalled();
  expect(repair).not.toHaveBeenCalled();
});

it.each(["paired", "unsupported", "delayed", "changed"] as const)(
  "withholds confirmation access when remote control is %s",
  async (mode) => {
    const { child, thread, requests, receive } = fakeServer();
    const disabled = { status: "disabled", environmentId: null };
    const paired = { ...disabled, environmentId: "remote" };
    child.stdin.on("data", (data: Buffer) => {
      const { id } = JSON.parse(data.toString());
      if (id === "remoteControl/status/read")
        receive({ id, result: mode === "paired" ? paired : disabled });
      if (id === "remoteControl/disable") {
        if (mode === "unsupported") receive({ id, error: { message: "unsupported" } });
        else if (mode === "delayed") receive({ id, result: paired });
        else {
          receive({ id, result: disabled });
          receive({ method: "remoteControl/status/changed", params: paired });
        }
      }
    });
    await expect(thread.run("test", { toolConfirmation: { confirm: () => true } })).rejects.toThrow(
      /remote control|unsupported/,
    );
    const disable = requests.filter((r) => r.method === "remoteControl/disable");
    expect(disable.map((r) => r.params)).toEqual(mode === "paired" ? [] : [{ ephemeral: true }]);
    expect(requests.some((r) => r.method === "thread/start")).toBe(false);
  },
);

it.each([{ network: { enabled: true } }, {}])(
  "withholds registration if managed proxy policy is enabled or unknown (%j)",
  async (requirements) => {
    const { child, thread, requests, receive, config } = fakeServer();
    config.agents = { enabled: false };
    child.stdin.on("data", (data: Buffer) => {
      const { id } = JSON.parse(data.toString());
      if (id === "remoteControl/status/read" || id === "remoteControl/disable")
        receive({ id, result: { status: "disabled", environmentId: null } });
      if (id === "configRequirements/read") receive({ id, result: { requirements } });
      if (id === "experimentalFeature/list")
        receive({ id, error: { message: "unexpected feature query" } });
    });
    await expect(thread.run("test", { toolConfirmation: { confirm: () => true } })).rejects.toThrow(
      "without a managed proxy",
    );
    expect(requests.some((r) => r.method === "thread/start")).toBe(false);
  },
);

it("refuses remote control even before the initialize response", async () => {
  const { thread, requests, receive, child } = fakeServer();
  child.stdin.prependOnceListener("data", () => {
    receive({
      method: "remoteControl/status/changed",
      params: { status: "connecting", environmentId: null },
    });
  });
  await expect(thread.run("test", { toolConfirmation: { confirm: () => true } })).rejects.toThrow(
    "remote control",
  );
  expect(requests.map((request) => request.method)).toEqual(["initialize"]);
});

it("delivers startup warnings after thread.started and before the first turn", async () => {
  const { thread, receive } = fakeServer(null, {
    method: "configWarning",
    params: { summary: "Ignored setting", details: "No access" },
  });
  const { events } = await thread.runStreamed("Hello");
  expect((await events.next()).value).toMatchObject({ type: "thread.started" });
  receive(completed);
  expect((await events.next()).value).toMatchObject({
    type: "item.completed",
    item: { type: "error", severity: "warning", message: "Ignored setting (No access)" },
  });
  expect((await events.next()).value).toMatchObject({ type: "turn.completed" });
  expect((await events.next()).done).toBe(true);
});

it("exposes the page URL and results on streamed web searches", async () => {
  const { thread, receive } = fakeServer();
  const { events } = await thread.runStreamed("Open the page");
  await events.next();
  const url = "https://example.com/docs";
  const results = [{ title: "Docs" }];
  const action = { type: "openPage", url };
  const item = { type: "webSearch", id: "search", query: url, action, results };
  receive({ method: "item/completed", params: { threadId: "thread", turnId: turn.id, item } });
  receive(completed);

  const pages = [];
  for await (const event of events) {
    if (event.type !== "item.completed" || event.item.type !== "web_search") continue;
    if (event.item.action?.type === "open_page") {
      pages.push({ url: event.item.action.url, results: event.item.results });
    }
  }
  expect(pages).toEqual([{ url, results }]);
});

it("reads steering replies for a paused reader and drains every item in order", async () => {
  const { thread, child, receive, requests } = fakeServer();
  let active!: ActiveTurn;
  const { events } = await thread.runStreamed("Hello", {
    onTurnStarted: (handle) => {
      active = handle;
    },
  });
  await events.next();
  receive(started);
  await events.next();
  for (let i = 0; i < 100; i++) {
    receive({
      method: "item/completed",
      params: {
        threadId: "thread",
        turnId: turn.id,
        item: { type: "agentMessage", id: String(i), text: String(i) },
      },
    });
  }
  expect(child.stdout.isPaused()).toBe(true);
  const reply = active.steer("Check the rest");
  receive({ id: requests.at(-1)!.id, result: { turnId: turn.id } });
  await reply;
  expect(child.stdout.isPaused()).toBe(true);
  receive(completed);
  for (let i = 0; i < 100; i++) {
    expect((await events.next()).value).toMatchObject({ item: { text: String(i) } });
  }
  expect((await events.next()).value).toMatchObject({ type: "turn.completed" });
  expect((await events.next()).done).toBe(true);
});

it("drains completed commands and the final plan before a server interruption", async () => {
  const { thread, receive } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  const params = { threadId: "thread", turnId: turn.id };
  receive({
    method: "turn/plan/updated",
    params: { ...params, plan: [{ step: "List files", status: "inProgress" }] },
  });
  receive({
    method: "item/completed",
    params: {
      ...params,
      item: { type: "commandExecution", id: "cmd", command: "ls", status: "completed" },
    },
  });
  receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { ...turn, status: "interrupted" } },
  });
  expect((await events.next()).value).toMatchObject({ type: "item.started" });
  expect((await events.next()).value).toMatchObject({
    type: "item.completed",
    item: { type: "command_execution", command: "ls", status: "completed" },
  });
  expect((await events.next()).value).toMatchObject({
    type: "item.completed",
    item: { type: "todo_list" },
  });
  await expect(events.next()).rejects.toThrow("Turn interrupted");
});

it("reads a queued goal continuation even when late notifications fill the buffer", async () => {
  const { child, thread, receive } = fakeServer();
  const seen: string[] = [];
  const { events } = await thread.runStreamed("Hello", {
    onNotification({ method }) {
      seen.push(method);
    },
  });
  await events.next();
  receive({ method: "turn/started", params: { threadId: "thread", turn } });
  const active = {
    method: "thread/goal/updated",
    params: { threadId: "thread", turnId: turn.id, goal: { status: "active" } },
  };
  receive(active);
  // Leave room for the completion notification and SDK event.
  for (let i = 0; i < 11; i++) {
    receive({ method: "warning", params: { message: String(i) } });
  }
  const next = { ...turn, id: "t2", rootTurnId: turn.id };
  jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate"] });
  try {
    receive(completed);
    expect(child.stdout.isPaused()).toBe(false);
    receive(active);
    receive({ method: "turn/started", params: { threadId: "thread", turn: next } });
    // The reader may pause longer than the deadline for observing the next turn.
    jest.advanceTimersByTime(30_000);
  } finally {
    jest.useRealTimers();
  }
  expect(child.stdout.isPaused()).toBe(true);
  receive({ method: "thread/goal/cleared", params: { threadId: "thread" } });
  receive({ method: "turn/completed", params: { threadId: "thread", turn: next } });
  const turns = [];
  for await (const event of events) if (event.type === "turn.completed") turns.push(event);
  expect(turns).toHaveLength(2);
  expect(seen).toEqual([
    "turn/started",
    "thread/goal/updated",
    "turn/completed",
    "thread/goal/updated",
    "turn/started",
    "turn/completed",
  ]);
});

it("delivers the goal timeout warning before rejecting the next read", async () => {
  const { thread, receive } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  receive({ method: "warning", params: { message: "Earlier warning" } });
  receive({
    method: "thread/goal/updated",
    params: { threadId: "thread", turnId: turn.id, goal: { status: "active" } },
  });
  jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate"] });
  try {
    receive(completed);
    jest.advanceTimersByTime(30_000);
  } finally {
    jest.useRealTimers();
  }
  expect((await events.next()).value).toMatchObject({ item: { id: "item_0" } });
  expect((await events.next()).value).toMatchObject({ type: "turn.completed" });
  const message = "Timed out waiting for the next goal turn to start.";
  expect((await events.next()).value).toEqual({
    type: "item.completed",
    item: { id: "item_1", type: "error", severity: "warning", message },
  });
  await expect(events.next()).rejects.toThrow(message);
});

it("finishes after the server exits while a helper still holds stderr", async () => {
  const { child, thread, receive } = fakeServer();
  child.stdin.removeAllListeners("finish");
  child.stdin.once("finish", () => child.emit("exit", 0));
  child.stderr.once("close", () => child.emit("close", 0));
  const result = thread.run("Hello");
  await new Promise(setImmediate);
  receive(completed);
  await result;
  await thread.close();
});

it("reads Unicode separators in JSON strings across UTF-8 chunks", async () => {
  const { child, thread } = fakeServer();
  const text = "a\u2028b\u2029c";
  const result = thread.run(text);
  await new Promise(setImmediate);
  const item = { type: "agentMessage", id: "a", text };
  const params = { threadId: "thread", turnId: turn.id, item };
  const frame = JSON.stringify({ method: "item/completed", params });
  const data = Buffer.from(frame + "\r\n" + JSON.stringify(completed) + "\n");
  const split = data.indexOf("\u2028") + 1;
  child.stdout.write(data.subarray(0, split));
  child.stdout.write(data.subarray(split));
  await expect(result).resolves.toMatchObject({ finalResponse: text });
});

it("keeps useful startup errors without echoing secrets from stderr", async () => {
  const { child, thread } = fakeServer();
  const result = thread.run("Hello");
  child.stdin.removeAllListeners("data");
  await new Promise(setImmediate);
  child.stderr.write(
    "x".repeat(8192) + "\nError: unknown variant `secret-value`\nin `sandbox_mode`\n",
  );
  child.stdout.end();
  child.stderr.end("Authorization: Bearer private-token\n");
  const error = await result.catch((err: Error) => err.message);
  expect(error).toContain("sandbox_mode");
  expect(error).not.toMatch(/private-token|secret-value|xxxx/);
});

it("reports late startup diagnostics while a helper still holds stderr", async () => {
  const { child, thread } = fakeServer();
  child.stdin.removeAllListeners("data");
  child.stdin.removeAllListeners("finish");
  child.stderr.once("close", () => child.emit("close", 1));
  const result = thread.run("Hello");
  await new Promise(setImmediate);
  child.stdout.end();
  child.emit("exit", 1);
  setImmediate(() => child.stderr.write("Invalid override: badformat\n"));
  await expect(result).rejects.toThrow("Check --config overrides for key=value syntax.");
});

it("keeps events before the turn/start reply and waits for shutdown", async () => {
  const { child, thread, receive, delayTurnReply } = fakeServer();
  delayTurnReply();
  let closed = false;
  child.on("close", () => {
    closed = true;
  });
  const handles: ActiveTurn[] = [];
  const result = thread.run("Hello", { onTurnStarted: (handle) => handles.push(handle) });
  await new Promise(setImmediate);
  receive({ method: "turn/completed", params: { threadId: "other", turn } });
  receive({
    method: "turn/started",
    params: { threadId: "thread", turn: { ...turn, status: "inProgress" } },
  });
  receive({
    method: "item/completed",
    params: {
      threadId: "thread",
      turnId: "t1",
      item: { type: "agentMessage", id: "a", text: "Hi" },
    },
  });
  receive(completed);
  receive({ id: "turn/start", result: { turn } });
  await expect(result).resolves.toMatchObject({ finalResponse: "Hi" });
  expect(handles).toHaveLength(1);
  await expect(handles[0]!.steer("Missed it")).rejects.toThrow("no longer active");
  expect(closed).toBe(true);
});

it("ignores a queued prompt that completes before resume admits our turn", async () => {
  const { thread, receive, delayTurnReply } = fakeServer("thread");
  delayTurnReply();
  const result = thread.run("Our prompt");
  await new Promise(setImmediate);

  function sendTurn(id: string, text: string) {
    const params = { threadId: "thread", turn: { ...turn, id } };
    receive({ method: "turn/started", params });
    receive({
      method: "item/completed",
      params: { threadId: "thread", turnId: id, item: { type: "agentMessage", id, text } },
    });
    receive({ method: "turn/completed", params });
  }

  sendTurn("queued", "Someone else's answer");
  receive({ id: "turn/start", result: { turn } });
  sendTurn(turn.id, "Our answer");
  await expect(result).resolves.toMatchObject({
    finalResponse: "Our answer",
    items: [{ type: "agent_message", text: "Our answer" }],
  });
});

it("looks up a flag-like title across pages and sends images on turn/start", async () => {
  const { requests, thread, receive } = fakeServer("--last");
  const result = thread.run([
    { type: "text", text: "Hello" },
    { type: "local_image", path: "img.png" },
  ]);
  await new Promise(setImmediate);
  receive(completed);
  await result;
  expect(requests.filter((r) => r.method === "thread/list").map((r) => r.params)).toMatchObject([
    { searchTerm: "--last" },
    { searchTerm: "--last", cursor: "next" },
  ]);
  expect(requests.find((r) => r.method === "thread/resume")?.params).toMatchObject({
    threadId: "thread",
  });
  expect(requests.find((r) => r.method === "turn/start")?.params).toMatchObject({
    input: [
      { type: "localImage", path: "img.png" },
      { type: "text", text: "Hello" },
    ],
  });
});

it.each([
  { firstMessage: "A", name: null, olderMessage: "AA" },
  { firstMessage: "A", name: "A", olderMessage: "AA" },
  { firstMessage: "B", name: "A", olderMessage: "AA" },
])(
  "resumes a unique title or display name ($firstMessage, $name, $olderMessage)",
  async ({ firstMessage, name, olderMessage }) => {
    const { history, requests, thread } = fakeServer("A");
    history.push(
      { id: "newer", name, firstMessage },
      { id: "older", name: null, firstMessage: olderMessage },
    );
    const { events } = await thread.runStreamed("Follow up");
    await events.next();
    await events.return(undefined);
    expect(requests.find((r) => r.method === "turn/start")?.params).toMatchObject({
      threadId: "newer",
    });
  },
);

it.each([
  { firstMessage: "\uFEFFdiagnose", title: "diagnose", expected: "thread" },
  { firstMessage: "\uFEFFdiagnose", title: "\uFEFFdiagnose", expected: "saved" },
  { firstMessage: "\u0085diagnose\u0085", title: "diagnose", expected: "saved" },
])(
  "matches saved title whitespace like the CLI ($firstMessage, $title)",
  async ({ firstMessage, title, expected }) => {
    const { history, requests, thread } = fakeServer(title);
    history.push({ id: "saved", name: null, firstMessage, historyMode: "legacy" });
    const { events } = await thread.runStreamed("Follow up");
    await events.next();
    await events.return(undefined);
    expect(requests.find((r) => r.method === "turn/start")?.params).toMatchObject({
      threadId: expected,
    });
  },
);

it.each([
  // A matching opening message on the first page does not rule out a second match.
  { value: "A", name: null, preview: "A", historyMode: "paginated" },
  { value: "A", name: null, preview: "A", historyMode: "legacy" },
  // A rename before migration changes the stored title. A later one changes only the name.
  { value: "A", name: "B", preview: "A", historyMode: "paginated" },
  { value: "B", name: "B", preview: "A", historyMode: "paginated" },
  // A second rename can hide title B, even when the name matches the opening message.
  { value: "B", name: "C", preview: "A", historyMode: "paginated" },
  { value: "B", name: "B revised", preview: "A", historyMode: "paginated" },
  { value: "A", name: "A", preview: "A", historyMode: "paginated" },
  // A legacy rename to the goal preview suppresses the name in thread/list.
  { value: "B", name: null, preview: "B", historyMode: "legacy" },
  { value: "A", name: null, preview: "A plan", historyMode: "legacy" },
  // A legacy index can supply a name without changing the stored title.
  { value: "A", name: "C", preview: "B", historyMode: "legacy" },
  { value: "B", name: "B", preview: "B plan", historyMode: "legacy" },
] as const)(
  "requires an ID for ambiguous $historyMode lookup $value with preview $preview and name $name",
  async ({ value, preview, name, historyMode }) => {
    const { history, requests, thread } = fakeServer(value);
    history.push(
      { id: "newer", name, firstMessage: "A", historyMode, preview },
      { id: "older", name: null, firstMessage: value },
    );
    const { events } = await thread.runStreamed("Follow up");
    await expect(events.next()).rejects.toThrow(/ambiguous.*thread ID/i);
    expect(requests.map((r) => r.method)).not.toContain("thread/resume");
    expect(requests.map((r) => r.method)).not.toContain("turn/start");
  },
);

it("does not resume a renamed thread on the strength of its opening message alone", async () => {
  const { history, thread } = fakeServer("A");
  history.push({ id: "renamed", name: "B", firstMessage: "A" });
  const { events } = await thread.runStreamed("Follow up");
  await expect(events.next()).rejects.toThrow(/ambiguous.*thread ID/i);
});

it("rejects unpaired surrogates in an output schema before sending the prompt", async () => {
  const { thread, requests, receive } = fakeServer();
  const result = thread.run("Hello", { outputSchema: { description: "😀".slice(0, 1) } });
  setImmediate(() => receive(completed));
  await expect(result).rejects.toThrow("Invalid Unicode");
  expect(thread.id).toBeNull();
  expect(requests.some((request) => request.method === "turn/start")).toBe(false);
});

it("leaves a retained command and its tags alone until the caller closes the handle", async () => {
  const id = "123e4567-e89b-12d3-a456-426614174000";
  const server = fakeServer(null, undefined, id);
  const start = jest
    .spyOn(CodexCli.prototype, "startAppServer")
    .mockReturnValue(server.child as unknown as ReturnType<CodexCli["startAppServer"]>);
  const client = new Codex({ codexPathOverride: "unused", env: {} });
  const thread = client.startThread({ skipGitRepoCheck: true });
  try {
    const run = thread.run("Start");
    await new Promise(setImmediate);
    server.receive(command("item/started", id));
    server.receive({ method: "turn/completed", params: { threadId: id, turn } });
    await run;
    client.threadTags.set(id, ["keep"]);
    await expect(client.deleteThread(id, { confirm: true })).rejects.toThrow("close()");
    expect(client.threadTags.get(id)).toEqual(["keep"]);
    expect(start).toHaveBeenCalledTimes(1);
    expect(server.child.stdin.writableEnded).toBe(false);
  } finally {
    start.mockRestore();
    await thread.close();
  }
});

it("does not replace the saved login with an inherited key to delete a thread", async () => {
  const { cli, child, receive, requests } = fakeServer();
  cli.options.env = { CODEX_API_KEY: "inherited" };
  const deletion = appServerRequest(cli, "thread/delete", { threadId: "thread" });
  await new Promise(setImmediate);
  expect(requests.map(({ method }) => method)).toEqual([
    "initialize",
    "initialized",
    "config/read",
    "thread/delete",
  ]);
  receive({ id: "thread/delete", result: {} });
  await deletion;
  expect(child.stdin.writableEnded).toBe(true);
});

it("refuses deletion before sending an explicit API key to a persistent store", async () => {
  const { cli, config, requests } = fakeServer();
  cli.options.apiKey = "explicit";
  config.cli_auth_credentials_store = "file";
  await expect(appServerRequest(cli, "thread/delete", { threadId: "thread" })).rejects.toThrow(
    "in-memory",
  );
  expect(requests.map(({ method }) => method)).toEqual([
    "initialize",
    "initialized",
    "config/read",
  ]);
});

it("honors cancellation while reading the client options before launch", async () => {
  const { cli, thread, start } = fakeServer();
  const controller = new AbortController();
  Object.defineProperty(cli.options, "apiKey", {
    get() {
      controller.abort();
      return undefined;
    },
  });
  await expect(thread.run("Hello", { signal: controller.signal })).rejects.toMatchObject({
    name: "AbortError",
  });
  expect(start).not.toHaveBeenCalled();
});

it("cancels during preparation without launching a child", async () => {
  const { thread, start } = fakeServer();
  const controller = new AbortController();
  const result = thread.run("Hello", { signal: controller.signal });
  controller.abort("stop");
  await expect(result).rejects.toMatchObject({
    name: "AbortError",
    code: "ABORT_ERR",
    cause: "stop",
  });
  expect(start).not.toHaveBeenCalled();
});

it("interrupts the running turn and closes stdin on abort", async () => {
  const { thread, child, requests, receive } = fakeServer();
  const controller = new AbortController();
  let active!: ActiveTurn;
  const { events } = await thread.runStreamed("Hello", {
    signal: controller.signal,
    onTurnStarted: (handle) => {
      active = handle;
    },
  });
  await events.next();
  receive(started);
  await events.next();
  // This command returned without yielding a session.
  receive(command("item/started"));
  receive(command("item/completed"));
  receive(commandResult);
  receive({ method: "warning", params: { message: "buffered" } });
  const pending = active.steer("In flight");
  controller.abort();
  await expect(pending).rejects.toMatchObject({ name: "AbortError" });
  await expect(active.steer("Too late")).rejects.toThrow("no longer active");
  await expect(events.next()).rejects.toMatchObject({ name: "AbortError" });
  expect(requests.at(-1)).toMatchObject({ method: "turn/interrupt" });
  expect(child.stdin.writableEnded).toBe(true);
});

it("streams lazily and closes the connection if the reader stops early", async () => {
  const { child, thread, start, requests } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  expect(start).not.toHaveBeenCalled();
  expect((await events.next()).value).toEqual({ type: "thread.started", thread_id: "thread" });
  await events.return(undefined);
  expect(child.stdin.writableEnded).toBe(true);
  expect(requests.at(-1)).toMatchObject({
    method: "turn/interrupt",
    params: { threadId: "thread" },
  });
});

it.each(["server event", "notification handler"])(
  "closes an ordinary stream while the next read waits for a %s",
  async (waitingFor) => {
    const { thread, child, receive, requests } = fakeServer();
    const onNotification = jest.fn(() => new Promise<void>(() => {}));
    const notify = waitingFor === "notification handler";
    const { events } = await thread.runStreamed("Hello", notify ? { onNotification } : {});
    await events.next();
    const reading = events.next();
    if (notify) receive(started);
    await new Promise(setImmediate);
    expect(onNotification).toHaveBeenCalledTimes(notify ? 1 : 0);

    const closing = events.return(undefined);
    expect(requests.at(-1)?.method).toBe("turn/interrupt");
    await closing;
    expect((await reading).done).toBe(true);
    expect(child.stdin.writableEnded).toBe(true);
  },
);

it("reuses the writer for a retry inside a failed turn's completion notification", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const { thread, receive, start, requests } = server;
  const { events } = await thread.runStreamed("Continue", {
    async onNotification({ method }) {
      if (method === "turn/completed") await thread.run("Read the output");
    },
  });
  await events.next();
  const error = { message: "Provider rejected request" };
  receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { ...turn, status: "failed", error } },
  });
  const failed = events.next();
  await new Promise(setImmediate);
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(3);
  expect(start).toHaveBeenCalledTimes(1);
  receive(completed);
  expect((await failed).value).toEqual({ type: "turn.failed", error });
  await expect(events.next()).rejects.toThrow(error.message);
  await thread.close();
});

it("finishes early iterator cleanup even if an extra descriptor prevents close", async () => {
  const { child, thread } = fakeServer();
  child.stdin.removeAllListeners("finish");
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate"] });
  try {
    const stopping = events.return(undefined);
    child.emit("exit", 0);
    await jest.advanceTimersByTimeAsync(3000);
    await expect(stopping).resolves.toMatchObject({ done: true });
    expect(child.kill).not.toHaveBeenCalled();
    expect(child.stdout.destroyed).toBe(true);
    expect(child.stderr.destroyed).toBe(true);
  } finally {
    jest.useRealTimers();
  }
});

it("delivers turn.failed before rejecting the next read even if the server exits cleanly", async () => {
  const { thread, receive } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  const error = { message: "Turn failed" };
  receive({ method: "error", params: { threadId: "thread", turnId: "t1", error } });
  receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { id: "t1", status: "failed", error } },
  });
  expect((await events.next()).value).toEqual({ type: "error", message: "Turn failed" });
  expect((await events.next()).value).toEqual({ type: "turn.failed", error });
  await expect(events.next()).rejects.toThrow(error.message);
  expect((await events.next()).done).toBe(true);
});

it("preserves the receiver of a notification method", async () => {
  const { thread, receive } = fakeServer();
  const options = {
    count: 0,
    onNotification() {
      this.count++;
    },
  };
  const run = thread.run("Hello", options);
  await new Promise(setImmediate);
  receive(completed);
  await run;
  expect(options.count).toBe(1);
});

it.each(["unauthorized", "usageLimitExceeded", { httpConnectionFailed: { httpStatusCode: 401 } }])(
  "preserves the provider error in run() and the turn notification (%j)",
  async (codexErrorInfo) => {
    const { thread, receive } = fakeServer();
    const error = { message: "Provider failed", codexErrorInfo };
    const seen: unknown[] = [];
    const result = thread.run("Hello", {
      onNotification(event) {
        if (event.method === "turn/completed") seen.push(event.params.turn.error);
      },
    });
    await new Promise(setImmediate);
    receive({
      method: "turn/completed",
      params: { threadId: "thread", turn: { id: "t1", status: "failed", error } },
    });
    await expect(result).rejects.toMatchObject(error);
    await expect(result).rejects.toBeInstanceOf(TurnFailedError);
    expect(seen).toEqual([error]);
  },
);

it("keeps the last error private when a failed turn omits its error", async () => {
  const { thread, receive } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  const error = {
    message: "Unavailable",
    codexErrorInfo: { httpConnectionFailed: { httpStatusCode: 503 } },
  };
  receive({ method: "error", params: { threadId: "thread", turnId: "t1", error } });
  const first = (await events.next()).value;
  expect(first).toEqual({ type: "error", ...error });
  first.codexErrorInfo.httpConnectionFailed.httpStatusCode = 400;
  receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { id: "t1", status: "failed", error: null } },
  });
  const failed = (await events.next()).value;
  expect(failed).toEqual({ type: "turn.failed", error });
  failed.error.codexErrorInfo.httpConnectionFailed.httpStatusCode = 400;
  await expect(events.next()).rejects.toMatchObject(error);
});

it("delivers only this turn's typed notifications in order without changing SDK events", async () => {
  const { thread, receive, delayTurnReply } = fakeServer();
  delayTurnReply();
  const seen: string[] = [];
  const { events } = await thread.runStreamed("Hello", {
    async onNotification(event) {
      await Promise.resolve();
      seen.push(event.method);
      if (event.method === "item/commandExecution/outputDelta")
        expect(event.params.delta).toBe("ok");
      if (event.method === "error") expect(event.params.willRetry).toBe(true);
      if (event.method === "item/completed" && event.params.item.type === "dynamicToolCall") {
        expect(event.params.item.arguments).toEqual({ value: "private" });
        event.params.item.tool = "mutated";
      }
    },
  });
  expect((await events.next()).value.type).toBe("thread.started");
  const params = { threadId: "thread", turnId: turn.id };
  const method = "item/commandExecution/outputDelta";
  receive({ method, params: { ...params, threadId: "other" } });
  receive({ method, params: { ...params, turnId: "other" } });
  receive({ method: "account/updated", params: {} });
  receive({ method, params: { ...params, itemId: "cmd", delta: "ok" } });
  receive({ id: "turn/start", result: { turn } });
  receive({ method: "item/commandExecution/terminalInteraction", params });
  receive({
    method: "rawResponseItem/completed",
    params: { ...params, item: { type: "message" } },
  });
  receive({
    method: "item/completed",
    params: {
      ...params,
      item: { type: "dynamicToolCall", id: "a", tool: "lookup", arguments: { value: "private" } },
    },
  });
  receive({ method: "error", params: { ...params, error: { message: "Retry" }, willRetry: true } });
  receive(completed);
  const sdk = [];
  for await (const event of events) sdk.push(event);
  expect(seen).toEqual([
    method,
    "item/commandExecution/terminalInteraction",
    "item/completed",
    "error",
    "turn/completed",
  ]);
  expect(sdk).toEqual([
    { type: "item.completed", item: { type: "tool_call", tool: "lookup", id: "item_0" } },
    { type: "error", message: "Retry" },
    expect.objectContaining({ type: "turn.completed" }),
  ]);
});

it.each(["complete", "paused"])(
  "reports a late %s goal update before ending the run",
  async (status) => {
    const { thread, receive } = fakeServer();
    const seen: string[] = [];
    const result = thread.run("Hello", {
      onNotification({ method, params }) {
        seen.push(method === "thread/goal/updated" ? params.goal.status : method);
      },
    });
    await new Promise(setImmediate);
    const update = (turnId: string, status: string, threadId = "thread") =>
      receive({ method: "thread/goal/updated", params: { threadId, turnId, goal: { status } } });
    update(turn.id, "active");
    receive(completed);
    update("unconfirmed", "complete");
    update(turn.id, "paused", "other");
    update(turn.id, "paused", "");
    update(turn.id, "active");
    update(turn.id, status);
    await result;
    expect(seen).toEqual(["active", "turn/completed", "active", status]);
  },
);

it("reports hooks and goal progress only for turns in the requested goal chain", async () => {
  const { thread, receive, delayTurnReply } = fakeServer();
  delayTurnReply();
  const seen: string[] = [];
  const { events } = await thread.runStreamed("Hello", {
    async onNotification({ method, params }) {
      await Promise.resolve();
      if (method === "thread/goal/updated") {
        seen.push(`${params.turnId} goal ${params.goal.status}`);
        params.goal.status = "paused";
      } else if (method === "hook/started" || method === "hook/completed") {
        const elapsed: number | null = params.run.durationMs;
        seen.push(`${params.turnId} ${method} ${params.run.id} ${elapsed}`);
      } else {
        seen.push(method);
      }
    },
  });
  await events.next();
  const params = { threadId: "thread", turnId: turn.id };
  const run = { id: "pre", durationMs: null };
  receive({ method: "hook/started", params: { ...params, turnId: null, run } });
  receive({ method: "hook/started", params: { ...params, threadId: "other", run } });
  receive({ method: "hook/started", params: { ...params, turnId: "other", run } });
  receive({ method: "hook/started", params: { ...params, run } });
  receive({ id: "turn/start", result: { turn } });
  receive({ method: "hook/completed", params: { ...params, run: { ...run, durationMs: 12 } } });
  receive({ method: "thread/goal/updated", params: { ...params, goal: { status: "active" } } });
  receive(completed);
  const next = { ...turn, id: "t2", rootTurnId: turn.id };
  for (const turnId of ["other", next.id]) {
    for (const status of ["active", "paused"]) {
      receive({ method: "thread/goal/updated", params: { ...params, turnId, goal: { status } } });
    }
  }
  // A thread-wide snapshot changes the current status and preserves earlier callbacks.
  receive({
    method: "thread/goal/updated",
    params: { ...params, turnId: null, goal: { status: "active" } },
  });
  receive({ method: "turn/started", params: { threadId: "thread", turn: next } });
  receive({ method: "hook/completed", params: { ...params, run } });
  receive({ method: "turn/completed", params: { threadId: "thread", turn: next } });
  receive({
    method: "thread/goal/updated",
    params: { ...params, turnId: next.id, goal: { status: "complete" } },
  });
  const sdk = [];
  for await (const event of events) sdk.push(event.type);
  expect(sdk).toEqual(["turn.completed", "turn.started", "turn.completed"]);
  expect(seen).toEqual([
    "t1 hook/started pre null",
    "t1 hook/completed pre 12",
    "t1 goal active",
    "turn/completed",
    "t2 goal active",
    "t2 goal paused",
    "turn/started",
    "turn/completed",
    "t2 goal complete",
  ]);
});

it("reports turn progress without exposing raw reasoning or moderation payloads", async () => {
  const { thread, receive } = fakeServer();
  const seen: string[] = [];
  const { events } = await thread.runStreamed("Hello", {
    onNotification({ method }) {
      seen.push(method);
    },
  });
  await events.next();
  const params = { threadId: "thread", turnId: turn.id };
  receive({ method: "thread/compacted", params });
  receive({ method: "modelProvider/authRecoveryStarted", params: { ...params, message: "Start" } });
  receive({ method: "item/reasoning/textDelta", params: { ...params, delta: "private" } });
  receive({ method: "turn/moderationMetadata", params: { ...params, metadata: {} } });
  receive({
    method: "modelProvider/authRecoveryCompleted",
    params: { ...params, message: "Done" },
  });
  receive({
    method: "autoApprovalReview/strictReviewRequired",
    params: { ...params, startedAtMs: 1 },
  });
  receive(completed);
  expect((await events.next()).value.type).toBe("turn.completed");
  expect((await events.next()).done).toBe(true);
  expect(seen).toEqual([
    "thread/compacted",
    "modelProvider/authRecoveryStarted",
    "modelProvider/authRecoveryCompleted",
    "autoApprovalReview/strictReviewRequired",
    "turn/completed",
  ]);
});

it("keeps private fields out of item notifications and turn snapshots", async () => {
  const { thread, receive } = fakeServer();
  const reasoning = { type: "reasoning", id: "r", summary: ["Summary"], content: ["test marker"] };
  const answer = {
    type: "agentMessage",
    id: "a",
    text: "Answer",
    moderation: { moderated: true, promptWellbeingResults: null, display: null },
  };
  const user = { type: "userMessage", id: "u", content: [{ type: "text", text: "Hello" }] };
  const items = [user, reasoning, answer];
  const seen: unknown[] = [];
  const result = thread.run("Hello", {
    onNotification({ params }) {
      if ("turn" in params) seen.push(params.turn.items);
      if ("item" in params) seen.push(params.item);
    },
  });
  await new Promise(setImmediate);
  const threadId = "thread";
  receive({
    method: "turn/started",
    params: { threadId, turn: { ...turn, status: "inProgress", items } },
  });
  for (const item of items) {
    const params = { threadId, turnId: turn.id, item };
    receive({ method: "item/started", params });
    receive({ method: "item/completed", params });
  }
  receive({ method: "turn/completed", params: { threadId, turn: { ...turn, items } } });
  await expect(result).resolves.toMatchObject({
    items: [
      { type: "reasoning", text: "Summary" },
      { type: "agent_message", text: "Answer" },
    ],
  });
  const visible = [user, { ...reasoning, content: [] }, { ...answer, moderation: null }];
  expect(seen).toEqual([visible, ...visible.flatMap((item) => [item, item]), visible]);
});

it("stops waiting for a notification handler when the caller aborts", async () => {
  const { thread, receive } = fakeServer();
  const controller = new AbortController();
  let entered!: () => void;
  const handling = new Promise<void>((resolve) => {
    entered = resolve;
  });
  const result = thread.run("Hello", {
    signal: controller.signal,
    onNotification() {
      entered();
      return new Promise<void>(() => {});
    },
  });
  await new Promise(setImmediate);
  receive({
    method: "item/agentMessage/delta",
    params: { threadId: "thread", turnId: turn.id, delta: "hi" },
  });
  await handling;
  controller.abort();
  await expect(result).rejects.toMatchObject({ name: "AbortError" });
});

it("interrupts the turn if a notification handler rejects", async () => {
  const { thread, receive, requests } = fakeServer();
  const result = thread.run("Hello", {
    async onNotification() {
      throw new Error("Consumer failed");
    },
  });
  await new Promise(setImmediate);
  receive({
    method: "item/agentMessage/delta",
    params: { threadId: "thread", turnId: turn.id, delta: "hello" },
  });
  await expect(result).rejects.toThrow("Consumer failed");
  expect(requests.some(({ method }) => method === "turn/interrupt")).toBe(true);
});

it.each(["completed", "failed"])("keeps streaming after a retryable error (%s)", async (status) => {
  const { thread, receive } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  const error = { message: "Retrying", codexErrorInfo: "serverOverloaded" };
  receive({
    method: "error",
    params: { threadId: "thread", turnId: "t1", error, willRetry: true },
  });
  receive({ method: "turn/completed", params: { threadId: "thread", turn: { ...turn, status } } });
  expect((await events.next()).value).toEqual({ type: "error", ...error });
  if (status === "failed") {
    expect((await events.next()).value).toEqual({
      type: "turn.failed",
      error: { message: "turn failed" },
    });
    await expect(events.next()).rejects.toThrow("turn failed");
  } else {
    expect((await events.next()).value.type).toBe("turn.completed");
  }
  expect((await events.next()).done).toBe(true);
});

it("cancels elicitation and never grants approvals while streaming", async () => {
  const { thread, receive, requests } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  const method = "mcpServer/elicitation/request";
  const _meta = { codex_approval_kind: "mcp_tool_call" };
  receive({ id: 1, method, params: { mode: "form", _meta: null } });
  receive({ id: 2, method, params: { mode: "form", _meta } });
  receive({ id: 3, method, params: { mode: "url", _meta } });
  receive({ id: 4, method: "item/commandExecution/requestApproval", params: {} });
  expect(requests.slice(-4)).toEqual([
    { id: 1, result: { action: "cancel", content: null, _meta: null } },
    {
      id: 2,
      result: {
        action: "cancel",
        content: null,
        _meta: { codex_approval_cancellation_reason: "non_interactive" },
      },
    },
    { id: 3, result: { action: "cancel", content: null, _meta: null } },
    { id: 4, error: expect.any(Object) },
  ]);
  await events.return(undefined);
});

const question = {
  id: "color",
  header: "Palette",
  question: "Which color?",
  isOther: false,
  isSecret: false,
  options: [{ label: "Blue", description: "Ocean blue" }],
};
const ask = {
  id: 0,
  method: "item/tool/requestUserInput",
  params: {
    threadId: "thread",
    turnId: turn.id,
    itemId: "palette",
    isBlocking: true,
    autoResolutionMs: null,
    questions: [question],
  } satisfies UserInputRequest,
};

it("leaves questions unsupported unless this run opted in", async () => {
  const { thread, requests, receive } = fakeServer();
  const options: { onUserInput?: UserInputHandler } = {};
  const { events } = await thread.runStreamed("Hello", options);
  options.onUserInput = jest.fn(() => ({ color: "Blue" }));
  await events.next();
  receive(ask);
  expect(requests.at(-1)).toMatchObject({ id: 0, error: { code: -32601 } });
  await events.return(undefined);
  expect(options.onUserInput).not.toHaveBeenCalled();
});

it.each(["run", "runStreamed"])(
  "does not replay queued text after a failed question getter in %s",
  async (method) => {
    const { thread, requests, receive } = fakeServer();
    thread.queueContext("Private context");
    let reads = 0;
    const options = {
      get onUserInput(): never {
        reads++;
        throw new Error("Questions unavailable");
      },
    };
    if (method === "run") {
      await expect(thread.run("Ask", options)).rejects.toThrow("Questions unavailable");
    } else {
      const { events } = await thread.runStreamed("Ask", options);
      await expect(events.next()).rejects.toThrow("Questions unavailable");
    }
    expect(reads).toBe(1);
    const { events } = await thread.runStreamed("Continue");
    await events.next();
    receive(completed);
    await events.return(undefined);
    expect(JSON.stringify(requests)).not.toContain("Private context");
  },
);

it.each(["run", "runStreamed"])(
  "keeps questions disabled for isolated jobs with %s",
  async (mode) => {
    const { thread, requests, receive, child } = isolatedServer(confirmation);
    const options = {
      tools: [new Lookup("read")],
      get onUserInput(): UserInputHandler {
        throw new Error("No question handler available");
      },
    };
    const events =
      mode === "runStreamed" ? (await thread.runStreamed("Lookup", options)).events : undefined;
    const run = events ? events.next() : thread.run("Lookup", options);
    await new Promise(setImmediate);
    receive(ask);
    receive(completed);
    await run;
    await events?.return(undefined);
    expect(requests.find((r) => r.method === "thread/start")?.params).not.toMatchObject({
      config: { "features.default_mode_request_user_input": true },
    });
    expect(requests.at(-1)).toMatchObject({ id: 0, error: { code: -32601 } });
    expect(child.stdin.writableEnded).toBe(true);
  },
);

it("uses only the current run's handler while keeping a command alive", async () => {
  const { thread, start, requests, receive } = fakeServer();
  const first = jest.fn(() => ({ color: "Blue" }));
  const second = jest.fn(() => null);
  try {
    for (const onUserInput of [first, second, undefined]) {
      const { events } = await thread.runStreamed("Continue", { onUserInput });
      await events.next();
      if (onUserInput === first) receive(command("item/started"));
      receive(ask);
      await new Promise(setImmediate);
      receive(completed);
      for await (const event of events) {
        if (event.type === "turn.completed") break;
      }
    }
    expect(start).toHaveBeenCalledTimes(1);
    expect(first).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledTimes(1);
    expect(requests.filter((r) => !r.method)).toEqual([
      { id: 0, result: { answers: { color: { answers: ["Blue"] } } } },
      { id: 0, result: { answers: {} } },
      { id: 0, error: { code: -32601, message: "Unsupported request" } },
    ]);
  } finally {
    await thread.close();
  }
});

it("closes a pending prompt even when a notification handler is still running", async () => {
  const { thread, receive, requests } = fakeServer();
  const onNotification = jest.fn(() => new Promise<void>(() => {}));
  const onUserInput = jest.fn<UserInputHandler>(() => new Promise(() => {}));
  let active!: ActiveTurn;
  const { events } = await thread.runStreamed("Hello", {
    onUserInput,
    onNotification,
    onTurnStarted(turn) {
      active = turn;
    },
  });
  await events.next();
  const pending = events.next();
  receive(started);
  receive(ask);
  await new Promise(setImmediate);
  expect(onNotification).toHaveBeenCalledTimes(1);
  const signal = onUserInput.mock.calls[0]![1];
  expect(signal.aborted).toBe(false);
  const correction = expect(active.steer("Use a light background")).rejects.toThrow(
    "Turn is no longer active",
  );
  expect(requests.at(-1)?.method).toBe("turn/steer");
  await events.return(undefined);
  await correction;
  expect((await pending).done).toBe(true);
  expect(signal.aborted).toBe(true);
  expect(requests.filter((r) => !r.method)).toEqual([]);
});

it("only shows unresolved questions for the turn admitted on resume", async () => {
  const { thread, requests, receive, delayTurnReply } = fakeServer("thread");
  delayTurnReply();
  const onUserInput = jest.fn(() => ({ color: "Blue" }));
  const options = { onUserInput };
  const { events } = await thread.runStreamed("Hello", options);
  // Another run may reuse the options before the first read starts this turn.
  options.onUserInput = jest.fn(() => ({ color: "Other" }));
  await events.next();
  receive({ ...ask, id: "foreign", params: { ...ask.params, threadId: "other" } });
  receive({ ...ask, id: "queued", params: { ...ask.params, turnId: "earlier" } });
  receive({ ...ask, id: "resolved" });
  receive({
    method: "serverRequest/resolved",
    params: { threadId: "thread", requestId: "resolved" },
  });
  receive(ask);
  await new Promise(setImmediate);
  expect(onUserInput).not.toHaveBeenCalled();
  receive({ id: "turn/start", result: { turn } });
  await new Promise(setImmediate);
  expect(onUserInput).toHaveBeenCalledTimes(1);
  expect(options.onUserInput).not.toHaveBeenCalled();
  expect(requests.filter((r) => !r.method)).toEqual([
    { id: "foreign", result: { answers: {} } },
    { id: "queued", result: { answers: {} } },
    { id: 0, result: { answers: { color: { answers: ["Blue"] } } } },
  ]);
  await events.return(undefined);
});

it("suppresses late answers after resolution or stream close, even when an ID is reused", async () => {
  const server = fakeServer();
  await leaveCommandRunning(server);
  const { thread, requests, receive } = server;
  const signals: AbortSignal[] = [];
  const onUserInput: UserInputHandler = (_, signal) => {
    signals.push(signal);
    return new Promise((resolve) => {
      signal.addEventListener("abort", () => resolve({ color: "Blue" }), { once: true });
    });
  };
  const { events } = await thread.runStreamed("Hello", { onUserInput });
  await events.next();
  receive(started);
  await events.next();
  receive(ask);
  receive(ask);
  await new Promise(setImmediate);
  const resolve = (threadId: string) =>
    receive({ method: "serverRequest/resolved", params: { threadId, requestId: 0 } });
  resolve("other");
  expect(signals.map((s) => s.aborted)).toEqual([false]);
  resolve("thread");
  receive(ask);
  await new Promise(setImmediate);
  expect(signals.map((s) => s.aborted)).toEqual([true, false]);
  // The question can be the only thing blocking a reader's next event.
  const next = events.next();
  const closing = events.return(undefined);
  // The connection still belongs to this turn until the interrupt is acknowledged.
  await new Promise(setImmediate);
  expect(requests.at(-1)?.method).toBe("turn/interrupt");
  receive({ id: "turn/interrupt", result: {} });
  await closing;
  expect((await next).done).toBe(true);
  expect(signals[1]!.aborted).toBe(true);
  expect(requests.filter((r) => !r.method)).toEqual([]);
  expect(server.child.stdin.writableEnded).toBe(false);
  const followUp = thread.run("Poll the command");
  await new Promise(setImmediate);
  receive(completed);
  await followUp;
  expect(server.start).toHaveBeenCalledTimes(1);
  await thread.close();
});

it("validates the original choices and accepts open text keyed by arbitrary question IDs", async () => {
  const { thread, requests, receive } = fakeServer();
  const onUserInput = jest
    .fn<UserInputHandler>()
    .mockImplementationOnce(({ questions }) => {
      questions[0]!.isOther = true;
      return { color: "Other" };
    })
    .mockReturnValueOnce({ color: "Blue", ["__proto__"]: "  my note  " })
    .mockReturnValueOnce({ color: "Blue", ["__proto__"]: " \u0085\n" });
  const { events } = await thread.runStreamed("Hello", { onUserInput });
  await events.next();
  receive(ask);
  const open = { ...question, id: "__proto__", options: null };
  const params = { ...ask.params, questions: [question, open] };
  receive({ ...ask, id: 1, params });
  receive({ ...ask, id: 2, params });
  await new Promise(setImmediate);
  expect(requests.filter((r) => !r.method)).toEqual([
    { id: 0, result: { answers: {} } },
    {
      id: 1,
      result: {
        answers: { color: { answers: ["Blue"] }, ["__proto__"]: { answers: ["  my note  "] } },
      },
    },
    { id: 2, result: { answers: {} } },
  ]);
  await events.return(undefined);
});

it("skips malformed questions and invalid replies without sending partial answers", async () => {
  const { thread, requests, receive } = fakeServer();
  const onUserInput = jest
    .fn<UserInputHandler>()
    .mockReturnValueOnce(null)
    .mockReturnValueOnce({})
    .mockReturnValueOnce({ color: "Blue", extra: "private" })
    .mockReturnValueOnce({ color: "  " })
    .mockReturnValueOnce({ color: "\ud800" })
    .mockReturnValueOnce({ color: "blue" })
    .mockImplementationOnce(async () => {
      throw new Error("private");
    });
  const { events } = await thread.runStreamed("Hello", { onUserInput });
  await events.next();
  receive({ ...ask, id: false });
  receive({ ...ask, id: "duplicate", params: { ...ask.params, questions: [question, question] } });
  receive({
    ...ask,
    id: "malformed",
    params: { ...ask.params, questions: [{ ...question, isSecret: null }] },
  });
  for (let id = 0; id < 7; id++) receive({ ...ask, id });
  await new Promise(setImmediate);
  expect(onUserInput).toHaveBeenCalledTimes(7);
  const replies = requests.filter((r) => !r.method);
  expect(replies).toHaveLength(9);
  for (const { id } of replies) expect(replies).toContainEqual({ id, result: { answers: {} } });
  await events.return(undefined);
});

it.each(["exit", "eof", "malformed"])("rejects %s before completion", async (reason) => {
  const { child, thread } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  if (reason === "exit") child.emit("close", 1);
  else if (reason === "eof") child.stdout.end();
  else child.stdout.write("private host output\n");
  await expect(events.next()).rejects.toThrow(
    reason === "malformed" ? /^Invalid App Server message$/ : /before turn completion/,
  );
});

it.each([
  { phases: ["final_answer", null], expected: "message 0" },
  { phases: ["final_answer", null], itemsView: "full", expected: "message 0" },
  // App Server can retry a dropped WebSocket silently and select the second message.
  { phases: ["final_answer", null], itemsView: "summary", expected: "message 1" },
  { phases: ["final_answer", "final_answer"], expected: "message 1" },
  { phases: [null, null, "commentary"], expected: "message 1" },
  { phases: ["commentary", "partial_answer"], expected: "" },
  { phases: [null], texts: [" "], expected: " " },
  { phases: ["final_answer"], texts: [" "], expected: " " },
  { phases: [null, null], texts: ["\n", " "], expected: " " },
  { phases: [null, "final_answer"], texts: ["\t", " "], expected: " " },
  { phases: ["final_answer", "final_answer"], texts: ["\n", " "], expected: " " },
  { phases: ["final_answer", null], texts: [" ", "\t"], expected: " " },
  { phases: ["final_answer", null], texts: [" ", "answer"], expected: "answer" },
  { phases: [null, "final_answer"], texts: ["answer", " "], expected: "answer" },
])("selects the final response for %j", async ({ phases, texts, itemsView, expected }) => {
  const { thread, receive } = fakeServer();
  const result = thread.run("Hello");
  await new Promise(setImmediate);
  const items = phases.map((phase, i) => ({
    type: "agentMessage",
    id: String(i),
    text: texts?.[i] ?? `message ${i}`,
    phase,
  }));
  for (const item of items) {
    receive({ method: "item/completed", params: { threadId: "thread", turnId: turn.id, item } });
  }
  const snapshot = itemsView === "summary" ? items.slice(-1) : itemsView === "full" ? items : [];
  receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { ...turn, itemsView, items: snapshot } },
  });
  await expect(result).resolves.toMatchObject({
    finalResponse: expected,
    items: items.map(({ text }) => ({ type: "agent_message", text })),
  });
});

it.each([
  { delivery: "live", text: '{"answer":2}' },
  { delivery: "summary", text: '{"answer":2}' },
  { delivery: "live", text: " " },
  // Post-turn compaction can retry without replacing the answer.
  { delivery: "none", text: undefined },
])("selects the answer after a retry (%j)", async ({ delivery, text }) => {
  const { thread, receive } = fakeServer();
  const result = thread.run("Hello");
  await new Promise(setImmediate);
  const params = { threadId: "thread", turnId: turn.id };
  const first = { type: "agentMessage", id: "a", phase: "final_answer", text: '{"answer":1}' };
  const next = { type: "agentMessage", id: "b", phase: null, text };
  receive({ method: "item/completed", params: { ...params, item: first } });
  receive({ method: "error", params: { ...params, error: { message: "Retry" }, willRetry: true } });
  if (delivery === "live") receive({ method: "item/completed", params: { ...params, item: next } });
  receive({
    method: "turn/completed",
    params: {
      threadId: "thread",
      turn: delivery === "summary" ? { ...turn, itemsView: "summary", items: [next] } : turn,
    },
  });
  await expect(result).resolves.toMatchObject({
    finalResponse: text ?? first.text,
    items: text === undefined ? [{ text: first.text }] : [{ text: first.text }, { text }],
  });
});

it.each([
  { answerPhase: "final_answer", phase: "commentary" },
  { answerPhase: null, phase: "partial_answer" },
])("keeps the selected answer when a retry only sends $phase", async ({ answerPhase, phase }) => {
  const { thread, receive } = fakeServer();
  const result = thread.run("Hello");
  await new Promise(setImmediate);
  const params = { threadId: "thread", turnId: turn.id };
  const answer = { type: "agentMessage", id: "a", phase: answerPhase, text: "Answer" };
  const progress = { type: "agentMessage", id: "b", phase, text: "Progress" };
  receive({ method: "item/completed", params: { ...params, item: answer } });
  receive({ method: "error", params: { ...params, error: { message: "Retry" }, willRetry: true } });
  receive({ method: "item/completed", params: { ...params, item: progress } });
  receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { ...turn, itemsView: "summary", items: [answer] } },
  });
  await expect(result).resolves.toMatchObject({
    finalResponse: answer.text,
    items: [{ text: answer.text }, { text: progress.text }],
  });
});

it.each([
  { phase: null, blank: "" },
  { phase: null, blank: " \t\n" },
  { phase: "final_answer", blank: "" },
  { phase: "final_answer", blank: " \t\n" },
  { phase: null, blank: " \t\n", text: "\uFEFF" },
  { phase: "final_answer", blank: " \t\n", text: "\uFEFF" },
])("keeps the answer before a blank message %j", async ({ phase, blank, text = "  Answer\n" }) => {
  const { thread, receive } = fakeServer();
  const result = thread.run("Hello");
  await new Promise(setImmediate);
  const answer = { type: "agentMessage", id: "a", text, phase };
  for (const item of [answer, { ...answer, id: "b", text: blank }]) {
    receive({ method: "item/completed", params: { threadId: "thread", turnId: turn.id, item } });
  }
  receive({
    method: "turn/completed",
    params: { threadId: "thread", turn: { ...turn, items: [answer] } },
  });
  await expect(result).resolves.toMatchObject({
    finalResponse: answer.text,
    items: [{ text: answer.text }, { text: blank }],
  });
});

it("collects automatic goal continuations under the original prompt", async () => {
  const { thread, receive } = fakeServer();
  const result = thread.run("Hello");
  await new Promise(setImmediate);
  for (const [id, status] of [
    ["t1", "active"],
    ["t2", "complete"],
  ]) {
    const phase = id === "t1" ? "final_answer" : null;
    const item = { id: "answer", type: "agentMessage", text: id, phase };
    const turn = { id, rootTurnId: "t1", items: [item] };
    receive({
      method: "turn/started",
      params: { threadId: "thread", turn: { ...turn, status: "inProgress" } },
    });
    receive({
      method: "thread/goal/updated",
      params: { threadId: "thread", turnId: id, goal: { status } },
    });
    receive({
      method: "turn/completed",
      params: { threadId: "thread", turn: { ...turn, status: "completed" } },
    });
  }
  await expect(result).resolves.toMatchObject({
    finalResponse: "t2",
    items: [{ text: "t1" }, { text: "t2" }],
  });
});

it("supports undefined checks on command and MCP items without changing raw notifications", async () => {
  const { thread, receive } = fakeServer();
  const notifications: unknown[] = [];
  const run = thread.run("Check the order", {
    onNotification({ method, params }) {
      if (method === "item/completed") notifications.push(params.item);
    },
  });
  await new Promise(setImmediate);
  const call = { type: "mcpToolCall", server: "orders", tool: "list", arguments: {} };
  const items = [
    { type: "commandExecution", id: "a", command: "ls", status: "failed", exitCode: null },
    { type: "commandExecution", id: "b", command: "ls", status: "completed", exitCode: 0 },
    {
      ...call,
      id: "c",
      status: "failed",
      result: { content: [{ type: "text", text: "No access" }], structuredContent: null },
      error: null,
    },
    { ...call, id: "d", status: "failed", result: null, error: { message: "Retry" } },
  ];
  for (const item of items) {
    receive({ method: "item/completed", params: { threadId: "thread", turnId: turn.id, item } });
  }
  receive(completed);
  const result = await run;
  await thread.close();
  expect(notifications).toEqual(items);

  // Existing strict TypeScript consumers narrow the optional fields with !== undefined.
  const values = [];
  for (const item of result.items) {
    if (item.type === "command_execution" && item.exit_code !== undefined) {
      values.push(item.exit_code.toFixed(0));
    } else if (item.type === "mcp_tool_call") {
      if (item.result !== undefined) values.push(item.result.content.length);
      if (item.error !== undefined) values.push(item.error.message);
    }
  }
  expect(values).toEqual(["0", 1, "Retry"]);
  expect(result.items[0]).not.toHaveProperty("exit_code");
  expect(result.items[2]).not.toHaveProperty("error");
  expect(result.items[3]).not.toHaveProperty("result");
});

it("keeps exact numeric IDs distinct from strings in host arguments and MCP results", async () => {
  const { child, thread, receive } = fakeServer();
  const execute = jest.fn(() => "ok");
  const result = thread.run("Lookup", {
    tools: [{ name: "lookup", description: "", inputSchema: { type: "object" }, execute }],
  });
  await new Promise(setImmediate);
  const params = { threadId: "thread", turnId: turn.id };
  const args = {
    ids: [2 ** 53, "9007199254740992", Number.MAX_SAFE_INTEGER],
    large: ["9007199254740993", "1000000000000000100", "1000000000000000128"],
    label: 'key: "9007199254740993"',
  };
  const tool = { tool: "lookup", arguments: args };
  const call = { method: "item/tool/call", id: 1, params: { ...params, ...tool, callId: "call" } };
  const item = {
    ...tool,
    type: "mcpToolCall",
    id: "mcp",
    status: "completed",
    result: { content: [], structuredContent: args, _meta: args },
  };
  for (const message of [call, { method: "item/completed", params: { ...params, item } }]) {
    // Send actual JSON integers without first rounding them in the fixture.
    const text = JSON.stringify(message).replaceAll(
      JSON.stringify(args.large),
      `[${args.large.join(",")}]`,
    );
    child.stdout.write(text + "\n");
  }
  await new Promise(setImmediate);
  receive(completed);
  expect(execute).toHaveBeenCalledWith(args, expect.anything());
  await expect(result).resolves.toMatchObject({
    items: [{ arguments: args, result: { structured_content: args, _meta: args } }],
  });
});

const waitCases = [
  "wait",
  "buffered",
  "omitted",
  "ambiguous",
  "terminated",
  "functions.exec",
  "functions.wait",
  "early",
  "early parallel",
  "early parallel cancelled",
  "early terminated",
  "early cancelled",
  "early failure",
  "no wait",
  "resumed",
  "resumed buffered",
  "resumed interrupted",
  "resumed omitted",
  "resumed disabled at origin",
  "namespaced",
  "resumed namespaced",
  "resumed namespaced buffered",
  "resumed namespace collision",
  "namespace mismatch",
] as const;
it.each(waitCases)(
  "routes a yielded cell's host call to the current handler (%s)",
  async (mode) => {
    const resumed = mode.startsWith("resumed");
    const threadId = resumed ? "01000000-0000-7000-8000-000000000001" : "thread";
    const { thread, receive, requests, delayTurnReply, config } = fakeServer(
      resumed ? threadId : null,
    );
    if (mode === "resumed disabled at origin") config.features = { code_mode: true };
    const original = jest.fn(() => "old");
    const current = jest.fn(() => "new");
    const tool = { name: "lookup", description: "Lookup", inputSchema: { type: "object" } };
    const scoped = { ...tool, namespace: { name: "lookup", description: "Lookups" } };
    const namespaced = mode.includes("namespaced") || mode === "namespace mismatch";
    const tools = namespaced ? [tool, scoped] : [tool];
    delayTurnReply();
    function raw(turnId: string, item: object) {
      if (resumed) return; // thread/resume omits raw calls and outputs.
      receive({
        method: "rawResponseItem/completed",
        params: { threadId, turnId, item },
      });
    }
    function complete(id: string) {
      receive({ method: "turn/completed", params: { threadId, turn: { ...turn, id } } });
    }
    for (const cell of ["1", "2"]) {
      const id = "turn-" + cell;
      let enabled = tools;
      if (cell === "1" && mode === "resumed disabled at origin") enabled = [];
      if (cell === "1" && mode === "resumed namespace collision") enabled = [scoped];
      const options = {
        tools: enabled.map((t) => ({ ...t, execute: original })),
      };
      const buffered =
        cell === "1" && (mode.endsWith("buffered") || mode === "resumed interrupted");
      const events = buffered ? (await thread.runStreamed("Start", options)).events : undefined;
      const run = events ? events.next() : thread.run("Start", options);
      await new Promise(setImmediate);
      receive({ id: "turn/start", result: { turn: { ...turn, id } } });
      if (events) {
        receive({
          method: "turn/started",
          params: { threadId, turn: { ...started.params.turn, id } },
        });
        pauseStream(receive);
      }
      const cells = mode === "ambiguous" && cell === "1" ? ["1", "3"] : [cell];
      for (const call_id of cells) {
        raw(id, {
          type: "custom_tool_call",
          name: "exec",
          namespace: mode === "functions.exec" ? "functions" : null,
          call_id,
        });
        raw(id, {
          type: "custom_tool_call_output",
          call_id,
          output: "Script running with cell ID " + call_id + "\nWall time 0.1 seconds\nOutput:\n",
        });
      }
      if (events && mode === "resumed interrupted") {
        receive({
          method: "turn/completed",
          params: { threadId, turn: { ...turn, id, status: "interrupted" } },
        });
      } else complete(id);
      await run;
      if (events) {
        const stopped = events.return(undefined);
        await new Promise(setImmediate);
        receive({ id: "turn/interrupt", error: { message: "no active turn" } });
        await stopped;
      }
    }

    const next = thread.run("Wait", {
      tools: mode.endsWith("omitted") ? [] : tools.map((t) => ({ ...t, execute: current })),
    });
    await new Promise(setImmediate);
    receive({ id: "turn/start", result: { turn: { ...turn, id: "next" } } });
    function call(id: number, startTurn = "turn-1", sentId = id, origin = "turn-1") {
      const callId = "exec-00000000-0000-4000-8000-" + String(id).padStart(12, "0");
      const params = { threadId, turnId: startTurn };
      const fields = {
        tool: "lookup",
        arguments: { id },
        namespace: namespaced ? scoped.namespace.name : null,
      };
      const item = { type: "dynamicToolCall", id: callId, status: "inProgress", ...fields };
      if (mode === "namespace mismatch") item.namespace = null;
      if (startTurn) receive({ method: "item/started", params: { ...params, item } });
      receive({
        id,
        method: "item/tool/call",
        params: { ...params, turnId: origin, ...fields, callId, arguments: { id: sentId } },
      });
      return (id = threadId) =>
        receive({
          method: "item/completed",
          params: { ...params, threadId: id, item: { ...item, status: "failed" } },
        });
    }
    const wait = (cell_id: string, terminate = false) =>
      raw("next", {
        type: "function_call",
        name: "wait",
        call_id: cell_id,
        namespace: mode === "functions.wait" ? "functions" : null,
        arguments: JSON.stringify({ cell_id, terminate }),
      });
    const finish = (call_id: string, output: string) =>
      raw("next", { type: "function_call_output", call_id, output });
    if (mode === "early parallel" || mode === "early parallel cancelled") {
      const cancel = call(7);
      call(8, "turn-2", 8, "turn-2");
      wait("2");
      // A malformed wait for the other cell must leave its request pending.
      raw("next", {
        type: "function_call",
        name: "wait",
        call_id: "bad",
        arguments: '{"cell_id":"1","yield_time_ms":-1}',
      });
      await new Promise(setImmediate);
      expect(current).toHaveBeenCalledTimes(1);
      finish("bad", "failed to parse function arguments");
      expect(current).toHaveBeenCalledWith({ id: 8 }, expect.anything());
      if (mode === "early parallel cancelled") cancel();
      wait("1");
      await new Promise(setImmediate);
      complete("next");
      await next;
      await thread.close();
      expect(original).not.toHaveBeenCalled();
      expect(current).toHaveBeenCalledTimes(mode === "early parallel" ? 2 : 1);
      expect(requests.slice(-2)).toMatchObject([
        { id: 8, result: { success: true } },
        mode === "early parallel"
          ? { id: 7, result: { success: true } }
          : { id: 7, error: { code: -32602 } },
      ]);
      return;
    }
    if (mode.startsWith("early") || mode === "no wait") {
      const cancel = call(7);
      if (mode === "early cancelled") cancel();
      await new Promise(setImmediate);
      expect(current).not.toHaveBeenCalled();
      if (mode === "early failure") {
        receive({
          method: "turn/completed",
          params: { threadId, turn: { ...turn, id: "next", status: "failed" } },
        });
        await expect(next).rejects.toThrow("turn failed");
      } else {
        if (mode === "early") {
          const nested = "[".repeat(128) + '{"cell_id":"2","terminate":true}' + "]".repeat(128);
          // Rust rejects these before it waits. Keep the request pending for the valid retry.
          for (const args of [
            '{"cell_id":"1","yield_time_ms":-1}',
            `{"cell_id":"1","yield_time_ms":${nested}}`,
            '{"cell_id":"1","yield_time_ms":-0}',
            '{"cell_id":"1","yield_time_ms":null}',
            '{"cell_id":"1","yield_time_ms":1e2}',
            '{"cell_id":"1","max_tokens":1.0}',
            '{"cell_id":"1","max_tokens":"4"}',
            '{"cell_id":"1","max_tokens":18446744073709551616}',
            '{"cell_id":"1","terminate":0}',
            '{"cell_id":"1","terminate":null}',
            '{"cell_id":"2","cell_\\u0069d":"1"}',
            '{"cell_id":"1","\\ud800":0}',
          ]) {
            raw("next", { type: "function_call", name: "wait", call_id: "bad", arguments: args });
            await new Promise(setImmediate);
            expect(current).not.toHaveBeenCalled();
            finish("bad", "failed to parse function arguments");
          }
          // Serde skips unknown values iteratively. The same nested arrays and escaped
          // surrogate are valid here, even beyond the usual JSON recursion limit.
          raw("next", {
            type: "function_call",
            name: "wait",
            call_id: "retry",
            arguments: `{"extra":"\\ud800","other":${nested},"max_tokens":null,"yield_time_ms":18446744073709551615,"cell_id":"1"}`,
          });
        } else if (mode !== "no wait") wait("1", mode === "early terminated");
        await new Promise(setImmediate);
        complete("next");
        await next;
      }
      await thread.close();
      if (mode !== "early")
        expect(requests).toContainEqual(
          expect.objectContaining({ id: 7, error: expect.anything() }),
        );
      expect(current).toHaveBeenCalledTimes(mode === "early" ? 1 : 0);
      expect(original).not.toHaveBeenCalled();
      return;
    }
    if (mode === "ambiguous") {
      wait("3", true);
      finish("3", "Invalid arguments");
    }
    wait("2");
    if (!resumed) call(0); // Wrong cell.
    if (mode === "terminated") {
      wait("1", true);
      call(1);
      finish("1", "Script terminated");
    }
    wait("1");
    call(2, "turn-2"); // Both waits are live, but the start belongs to the other turn.
    call(9, "unknown", 9, "unknown"); // Neither turn ran on this writer.
    call(3, ""); // No matching start.
    call(8, "turn-1", 9);
    call(8, ""); // A rejected argument mismatch cannot be replayed.
    const completeElsewhere = call(4);
    completeElsewhere("other");
    const cancel = call(5);
    cancel();
    await new Promise(setImmediate);
    finish("1", "Script completed");
    if (!resumed) call(6);
    await new Promise(setImmediate);
    complete("next");
    await next;
    await thread.close();
    expect(original).not.toHaveBeenCalled();
    const accepted =
      mode === "wait" ||
      mode === "resumed" ||
      mode.endsWith("namespaced") ||
      mode.startsWith("functions.") ||
      mode.endsWith("buffered");
    expect(current).toHaveBeenCalledTimes(accepted ? 1 : 0);
    if (accepted) {
      expect(current).toHaveBeenCalledWith({ id: 4 }, expect.anything());
      expect(requests).toContainEqual({
        id: 4,
        result: { success: true, contentItems: [{ type: "inputText", text: "new" }] },
      });
    }
  },
);

it("routes concurrent tool replies by request ID and ignores late calls", async () => {
  const { thread, requests, receive, child, delayTurnReply } = fakeServer();
  delayTurnReply();
  let finishFirst: (value: string) => void;
  const first = new Promise<string>((resolve) => {
    finishFirst = resolve;
  });
  const execute = jest.fn((args: unknown) => (args === "first" ? first : "second"));
  const { events } = await thread.runStreamed("Hello", {
    tools: [
      { name: "lookup", description: "Look up a value", inputSchema: { type: "object" }, execute },
    ],
  });
  await events.next();
  const call = (id: number, value: string) => ({
    id,
    method: "item/tool/call",
    params: {
      threadId: "thread",
      turnId: "t1",
      tool: "lookup",
      callId: "call_" + id,
      arguments: value,
    },
  });
  const stale = call(0, "stale");
  stale.params.turnId = "previous";
  receive(stale);
  receive(call(1, "first"));
  expect(execute).not.toHaveBeenCalled();
  receive({ id: "turn/start", result: { turn } });
  expect(requests.at(-1)).toMatchObject({ id: 0, error: { code: -32602 } });
  receive(call(2, "second"));
  await new Promise(setImmediate);
  finishFirst!("first");
  await new Promise(setImmediate);
  expect(requests.slice(-2)).toMatchObject([
    { id: 2, result: { success: true, contentItems: [{ text: "second" }] } },
    { id: 1, result: { success: true, contentItems: [{ text: "first" }] } },
  ]);
  child.stdout.write(JSON.stringify(completed) + "\n" + JSON.stringify(call(3, "late")) + "\n");
  expect((await events.next()).value.type).toBe("turn.completed");
  await events.next();
  expect(execute).toHaveBeenCalledTimes(2);
});

function queuedToolServer() {
  const server = fakeServer(null, undefined, "thread", undefined, {
    toolConcurrency: "read-write",
  });
  const started: string[] = [];
  const pending = new Map<string, { signal: AbortSignal; finish: (value: string) => void }>();
  const write: FunctionTool = {
    name: "write",
    description: "Update the value",
    inputSchema: { type: "object" },
    execute(_, { callId, signal }) {
      started.push(callId);
      if (callId === "failure") throw new Error("private");
      return new Promise<string>((finish) => pending.set(callId, { signal, finish }));
    },
  };
  const read = { ...write, name: "read", description: "Read the value", readOnly: true };
  return { ...server, started, pending, read, write };
}

function toolCall(tool: string, callId: string) {
  return {
    id: callId,
    method: "item/tool/call",
    params: { threadId: "thread", turnId: turn.id, tool, callId, arguments: {} },
  };
}

it("admits consecutive readers together but never skips a queued writer", async () => {
  const { thread, receive, requests, started, pending, read, write } = queuedToolServer();
  const namespace = { name: "stock", description: "Inventory" };
  const scoped = { ...read, name: write.name, namespace, deferLoading: true };
  const { events } = await thread.runStreamed("Update", { tools: [read, write, scoped] });
  await events.next();
  const start = requests.find((r) => r.method === "thread/start");
  expect(JSON.stringify(start?.params)).not.toContain("readOnly");
  const one = toolCall(scoped.name, "one");
  receive({ ...one, params: { ...one.params, namespace: namespace.name } });
  receive(toolCall("read", "two"));
  receive(toolCall("write", "failure"));
  receive(toolCall("write", "update"));
  receive(toolCall("read", "last"));
  await new Promise(setImmediate);
  expect(started).toEqual(["one", "two"]);
  pending.get("two")!.finish("2");
  await new Promise(setImmediate);
  expect(started).toEqual(["one", "two"]);
  pending.get("one")!.finish("1");
  await new Promise(setImmediate);
  expect(started).toEqual(["one", "two", "failure", "update"]);
  pending.get("update")!.finish("updated");
  await new Promise(setImmediate);
  expect(started.at(-1)).toBe("last");
  pending.get("last")!.finish("3");
  await new Promise(setImmediate);
  expect(requests.filter((r) => !r.method)).toMatchObject([
    { id: "two", result: { contentItems: [{ text: "2" }] } },
    { id: "one", result: { contentItems: [{ text: "1" }] } },
    { id: "failure", result: { success: false, contentItems: [{ text: "Tool failed" }] } },
    { id: "update", result: { contentItems: [{ text: "updated" }] } },
    { id: "last", result: { contentItems: [{ text: "3" }] } },
  ]);
  await events.return(undefined);
});

it("drops a cancelled waiter but holds a running callback's slot across threads", async () => {
  const { cli, thread, receive, start, started, pending, read, write } = queuedToolServer();
  const { events } = await thread.runStreamed("Read", { tools: [read, write] });
  await events.next();
  receive(toolCall("read", "running"));
  receive(toolCall("write", "cancelled"));
  receive(toolCall("read", "other"));
  await new Promise(setImmediate);
  expect(started).toEqual(["running"]);
  receive({
    method: "item/completed",
    params: {
      threadId: "thread",
      turnId: turn.id,
      item: { type: "dynamicToolCall", id: "cancelled", tool: "write", status: "failed" },
    },
  });
  await new Promise(setImmediate);
  expect(started).toEqual(["running", "other"]);
  pending.get("other")!.finish("done");
  receive(toolCall("write", "abandoned"));
  receive(toolCall("read", "abandoned-read"));
  await new Promise(setImmediate);
  await events.return(undefined);
  expect(pending.get("running")!.signal.aborted).toBe(true);

  const next = fakeServer();
  start.mockImplementationOnce(next.start.getMockImplementation()!);
  const resumed = new Thread(cli, { skipGitRepoCheck: true }, thread.id);
  // The thread remembers schemas, but only the current callback can opt into sharing.
  const second = await resumed.runStreamed("Write", {
    tools: [{ ...read, readOnly: false }, write],
  });
  await second.events.next();
  next.receive(toolCall("read", "first"));
  next.receive(toolCall("write", "second"));
  await new Promise(setImmediate);
  expect(started).toEqual(["running", "other"]);
  pending.get("running")!.finish("late");
  await new Promise(setImmediate);
  expect(started).toEqual(["running", "other", "first"]);
  pending.get("first")!.finish("ok");
  await new Promise(setImmediate);
  expect(started.at(-1)).toBe("second");
  pending.get("second")!.finish("ok");
  await second.events.return(undefined);
});

it("never invokes a tool cancelled before the turn/start reply", async () => {
  const { thread, receive, delayTurnReply } = fakeServer();
  delayTurnReply();
  const execute = jest.fn(() => "ok");
  const { events } = await thread.runStreamed("Hello", {
    tools: [
      { name: "lookup", description: "Look up a value", inputSchema: { type: "object" }, execute },
    ],
  });
  await events.next();
  const params = { threadId: "thread", turnId: turn.id };
  for (const id of ["stopped", "active"]) {
    receive({
      method: "item/tool/call",
      id,
      params: { ...params, tool: "lookup", callId: id, arguments: id },
    });
  }
  const item = { type: "dynamicToolCall", id: "stopped", tool: "lookup", status: "failed" };
  receive({ method: "item/completed", params: { ...params, item } });
  receive({ id: "turn/start", result: { turn } });
  await new Promise(setImmediate);
  await events.return(undefined);
  expect(execute).toHaveBeenCalledTimes(1);
  expect(execute).toHaveBeenCalledWith("active", expect.anything());
});

it("aborts only the host call that ended while the turn is still running", async () => {
  const { thread, requests, receive } = fakeServer();
  const calls = new Map<string, { signal: AbortSignal; finish: (value: string) => void }>();
  const { events } = await thread.runStreamed("Hello", {
    tools: [
      {
        name: "lookup",
        description: "Look up a value",
        inputSchema: { type: "object" },
        execute(_, { callId, signal }) {
          return new Promise<string>((finish) => calls.set(callId, { signal, finish }));
        },
      },
    ],
  });
  await events.next();
  for (const [id, callId] of ["stopped", "active"].entries()) {
    receive({
      id,
      method: "item/tool/call",
      params: { threadId: "thread", turnId: turn.id, callId, tool: "lookup", arguments: {} },
    });
  }
  await new Promise(setImmediate);
  const item = { type: "dynamicToolCall", id: "stopped", tool: "lookup", status: "failed" };
  receive({
    method: "item/completed",
    params: { threadId: "thread", turnId: turn.id, item },
  });
  const stopped = calls.get("stopped")!;
  const active = calls.get("active")!;
  expect(stopped.signal.aborted).toBe(true);
  expect(active.signal.aborted).toBe(false);
  stopped.finish("late");
  active.finish("ok");
  await new Promise(setImmediate);
  expect(requests.filter((r) => !r.method)).toMatchObject([
    { id: 1, result: { success: true, contentItems: [{ text: "ok" }] } },
  ]);
  receive(completed);
  for await (const event of events) expect(event.type).toMatch(/^(item|turn)\.completed$/);
});

it("cancels outstanding tool calls at each goal turn boundary", async () => {
  const { thread, requests, receive } = fakeServer();
  const signals: AbortSignal[] = [];
  const { events } = await thread.runStreamed("Hello", {
    tools: [
      {
        name: "lookup",
        description: "Look up a value",
        inputSchema: { type: "object" },
        execute(_, { signal }) {
          signals.push(signal);
          return signals.length === 1
            ? new Promise<string>((resolve) =>
                signal.addEventListener("abort", () => resolve("late")),
              )
            : "current";
        },
      },
    ],
  });
  await events.next();
  for (const id of ["t1", "t2"]) {
    const turn = { id, rootTurnId: "t1", status: "inProgress", items: [] };
    receive({ method: "turn/started", params: { threadId: "thread", turn } });
    receive({
      id,
      method: "item/tool/call",
      params: { threadId: "thread", turnId: id, callId: id, tool: "lookup", arguments: {} },
    });
    receive({
      method: "thread/goal/updated",
      params: {
        threadId: "thread",
        turnId: id,
        goal: { status: id === "t1" ? "active" : "complete" },
      },
    });
    await new Promise(setImmediate);
    receive({
      method: "turn/completed",
      params: { threadId: "thread", turn: { ...turn, status: "completed" } },
    });
  }
  for await (const event of events) expect(event.type).toMatch(/^turn\./);
  expect(signals).toHaveLength(2);
  expect(signals[0]).not.toBe(signals[1]);
  expect(signals.every((s) => s.aborted)).toBe(true);
  expect(requests.filter((r) => !r.method)).toMatchObject([
    { id: "t2", result: { contentItems: [{ text: "current" }] } },
  ]);
});

class Lookup {
  name = "lookup";
  inputSchema = { type: "object" };

  constructor(readonly description: string) {}

  execute() {
    return this.description;
  }
}

it("checks the hook after refreshing tool grants and restores the owner on denial", async () => {
  const server = fakeServer("thread");
  const { thread, cli, requests, receive, resume, child } = server;
  resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);

  cli.options.requiredPreToolUseHook = pinnedHook;
  resume.dynamicToolRegistrations = [{ name: "lookup" }];
  const other = new Thread(cli, { skipGitRepoCheck: true }, thread.id);
  const before = requests.length;
  const denied = other.run("Do not send", { tools: [new Lookup("denied")] });
  await new Promise(setImmediate);
  expect(requests.slice(before).map((r) => r.method)).toEqual(["thread/resume", "hooks/list"]);
  receive(hookList("untrusted"));
  await expect(denied).rejects.toThrow("not trusted");
  await other.close();
  expect(child.stdin.writableEnded).toBe(false);
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(1);

  // The original handle can use the refreshed grants, but must check the hook again.
  const after = requests.length;
  const retry = thread.run("Read the output", { tools: [new Lookup("current")] });
  await new Promise(setImmediate);
  expect(requests.slice(after).map((r) => r.method)).toEqual(["hooks/list"]);
  receive(hookList());
  await new Promise(setImmediate);
  expect(requests.at(-1)?.method).toBe("turn/start");
  receive(completed);
  await retry;
  expect(server.start).toHaveBeenCalledTimes(1);
  await thread.close();
});

it.each([
  { reason: "ungranted", grants: [] },
  { reason: "in another namespace", grants: [{ namespace: "other", name: "lookup" }] },
  { reason: "unavailable on this thread", grants: [{ name: "lookup", unavailableOnThread: true }] },
])("withholds the prompt when the requested tool is $reason", async ({ grants }) => {
  const { thread, requests, resume } = fakeServer("thread");
  resume.dynamicToolRegistrations = grants;
  const { events } = await thread.runStreamed("Lookup", { tools: [new Lookup("saved")] });
  await expect(events.next()).rejects.toThrow('App Server did not grant tool "lookup"');
  expect(requests.map((r) => r.method)).not.toContain("turn/start");
});

it.each([uuid, uuid.toUpperCase(), uuid.replaceAll("-", ""), "saved title"])(
  "leaves a command with the original handle when tool registration fails via %s",
  async (alias) => {
    const { thread, start, cli, receive, resume, child } = fakeServer(uuid);
    resume.dynamicToolRegistrations = [];
    const first = thread.run("Start");
    await new Promise(setImmediate);
    receive(command("item/started", uuid));
    receive({ method: "turn/completed", params: { threadId: uuid, turn } });
    await first;

    if (alias === "saved title") {
      const lookup = fakeServer();
      lookup.history.push({ id: uuid, name: alias, firstMessage: "Start" });
      start.mockImplementationOnce(lookup.start.getMockImplementation()!);
    }
    const resumed = new Thread(cli, { skipGitRepoCheck: true }, alias);
    await expect(resumed.run("Lookup", { tools: [new Lookup("denied")] })).rejects.toThrow(
      'App Server did not grant tool "lookup"',
    );
    await resumed.close();
    expect(child.stdin.writableEnded).toBe(false);
    await thread.close();
    expect(child.stdin.writableEnded).toBe(true);
  },
);

it.each([
  { outcome: "granted", grants: [{ name: "lookup" }], resumes: 2 },
  { outcome: "refused", grants: [], resumes: 3 },
])("keeps unread output when a cancelled registration is $outcome", async ({ grants, resumes }) => {
  const server = fakeServer("thread");
  const { thread, requests, receive, resume, child, cli } = server;
  resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);
  const other = new Thread(cli, { skipGitRepoCheck: true }, thread.id);
  const controller = new AbortController();
  resume.deferred = true;
  const tools = [new Lookup("cancelled")];
  const cancelled = other.run("Cancel this prompt", { tools, signal: controller.signal });
  await once(child.stdin, "data");
  expect(requests.at(-1)?.method).toBe("thread/resume");
  controller.abort();
  receive(command("item/completed"));
  receive({
    id: "thread/resume",
    result: { thread: { id: thread.id }, dynamicToolRegistrations: grants },
  });
  await expect(cancelled).rejects.toMatchObject({ name: "AbortError" });
  await other.close();
  expect(child.stdin.writableEnded).toBe(false);
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(1);

  // A successful reply changed the grants even though the caller cancelled.
  delete resume.deferred;
  resume.dynamicToolRegistrations = [{ name: "lookup" }];
  const poll = thread.run("Read the final output", { tools: [new Lookup("current")] });
  await new Promise(setImmediate);
  receive(completed);
  await poll;
  expect(server.start).toHaveBeenCalledTimes(1);
  expect(requests.filter((r) => r.method === "thread/resume")).toHaveLength(resumes);
  await thread.close();
});

it("keeps the command when a question stream closes during tool registration", async () => {
  const server = fakeServer("thread");
  const { thread, cli, receive, requests, resume, child } = server;
  resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);
  const other = new Thread(cli, { skipGitRepoCheck: true }, thread.id);
  resume.deferred = true;
  const tools = [new Lookup("current")];
  const onUserInput = jest.fn(() => null);
  const { events } = await other.runStreamed("Cancelled", { tools, onUserInput });
  const pending = events.next();
  await once(child.stdin, "data");
  expect(requests.at(-1)?.method).toBe("thread/resume");
  const closing = events.return(undefined);
  await new Promise(setImmediate);
  receive(ask);
  receive({
    id: "thread/resume",
    result: { thread: { id: thread.id }, dynamicToolRegistrations: [{ name: "lookup" }] },
  });
  await closing;
  expect((await pending).done).toBe(true);
  await other.close();
  expect(onUserInput).not.toHaveBeenCalled();
  expect(child.stdin.writableEnded).toBe(false);
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(1);

  // The grant belongs to this connection even though the cancelled prompt never ran.
  const poll = thread.run("Read the final output", { tools });
  await new Promise(setImmediate);
  expect(requests.at(-1)?.method).toBe("turn/start");
  receive(completed);
  await poll;
  expect(server.start).toHaveBeenCalledTimes(1);
  await thread.close();
});

it("discards the writer if a cancelled registration never replies", async () => {
  const server = fakeServer("thread");
  server.resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);
  server.resume.deferred = true;
  const controller = new AbortController();
  const tools = [new Lookup("cancelled")];
  const cancelled = server.thread.run("Cancel this prompt", { tools, signal: controller.signal });
  await once(server.child.stdin, "data");
  jest.useFakeTimers({ doNotFake: ["nextTick", "setImmediate"] });
  try {
    controller.abort();
    expect(server.child.stdin.writableEnded).toBe(false);
    jest.advanceTimersByTime(2000);
    await expect(cancelled).rejects.toMatchObject({ name: "AbortError" });
    expect(server.child.stdin.writableEnded).toBe(true);
  } finally {
    jest.useRealTimers();
  }
});

it("uses the submitted options with the roots returned by a tool registration", async () => {
  const server = fakeServer("thread");
  const { cli, resume, receive, child, requests } = server;
  let changed = false;
  const options = {
    skipGitRepoCheck: true,
    additionalDirectories: ["extra"],
    get modelReasoningEffort(): "low" | "high" {
      return changed ? "high" : "low";
    },
  };
  server.thread = new Thread(cli, options, "thread");
  resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);
  resume.dynamicToolRegistrations = [{ name: "lookup" }];
  resume.runtimeWorkspaceRoots = [path.resolve("restored")];

  const controller = new AbortController();
  const tools = [new Lookup("current")];
  const cancelled = server.thread.run("Cancel", {
    signal: controller.signal,
    tools,
    get onNotification() {
      controller.abort();
      return undefined;
    },
  });
  await expect(cancelled).rejects.toMatchObject({ name: "AbortError" });
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(1);

  // Change the caller's options after submission but before the server grants lookup.
  child.stdin.prependOnceListener("data", () => {
    changed = true;
  });
  const notified: string[] = [];
  const next = server.thread.run("Lookup", {
    tools,
    get outputSchema() {
      if (changed) throw new Error("Reading the submitted schema again");
      return { type: "object" };
    },
    get onNotification() {
      const owner = changed ? "replacement" : "original";
      return () => void notified.push(owner);
    },
  });
  await new Promise(setImmediate);
  receive(started);
  receive(completed);
  await next;
  expect(notified).toEqual(["original", "original"]);
  expect(requests.filter((r) => r.method === "turn/start").at(-1)?.params).toMatchObject({
    effort: "low",
    runtimeWorkspaceRoots: [path.resolve("restored"), path.resolve("extra")],
  });
  await server.thread.close();
});

it.each(["granted", "refused", "cancelled"])(
  "checks the refreshed sandbox after a tool registration is %s",
  async (outcome) => {
    const server = fakeServer("thread");
    const { cli, resume, child } = server;
    const options = { skipGitRepoCheck: true, networkAccessEnabled: false };
    server.thread = new Thread(cli, options, "thread");
    resume.dynamicToolRegistrations = [];
    resume.sandbox = { type: "readOnly", networkAccess: false };
    await leaveCommandRunning(server);

    const controller = new AbortController();
    if (outcome === "cancelled") child.stdin.prependOnceListener("data", () => controller.abort());
    resume.dynamicToolRegistrations = outcome === "refused" ? [] : [{ name: "lookup" }];
    resume.sandbox = { type: "dangerFullAccess" };
    const tools = [new Lookup("current")];
    let request = await server.thread.runStreamed("Lookup", { tools, signal: controller.signal });
    // A refused or cancelled prompt leaves the writer for the next turn.
    if (outcome !== "granted") {
      const reason = outcome === "cancelled" ? "operation was aborted" : "did not grant tool";
      await expect(request.events.next()).rejects.toThrow(reason);
      request = await server.thread.runStreamed("Read output");
    }
    await expect(request.events.next()).rejects.toThrow("Cannot disable network access");
    expect(server.requests.filter((r) => r.method === "turn/start")).toHaveLength(1);
    await server.thread.close();
  },
);

it("keeps the submitted steering callback and next prompt separate during registration", async () => {
  const server = fakeServer("thread");
  const { thread, resume, receive, requests } = server;
  resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);

  let active!: ActiveTurn;
  const options = {
    tools: [new Lookup("current")],
    onTurnStarted(handle: ActiveTurn) {
      expect(this).toBe(options);
      active = handle;
    },
  };
  resume.deferred = true;
  const lookup = thread.run("Lookup", options);
  await once(server.child.stdin, "data");
  expect(requests.at(-1)?.method).toBe("thread/resume");
  options.onTurnStarted = () => {};
  thread.queueContext("For the next prompt");
  receive({
    id: "thread/resume",
    result: { thread: { id: thread.id }, dynamicToolRegistrations: [{ name: "lookup" }] },
  });
  receive(started);
  await new Promise(setImmediate);
  expect(active).toMatchObject({ threadId: thread.id, turnId: turn.id });
  const correction = active.steer("Use metric units");
  const request = requests.at(-1)!;
  expect(request).toMatchObject({
    method: "turn/steer",
    params: { input: [{ type: "text", text: "Use metric units" }] },
  });
  receive({ id: request.id, result: { turnId: turn.id } });
  await correction;
  receive(completed);
  await lookup;

  const next = thread.run("Continue");
  await new Promise(setImmediate);
  expect(requests.at(-1)).toMatchObject({
    method: "turn/start",
    params: { input: [{ type: "text", text: "For the next prompt\n\nContinue" }] },
  });
  receive(completed);
  await next;
  await thread.close();
});

it("registers a newly enabled tool on the server holding a resumed command", async () => {
  const server = fakeServer("thread");
  const { thread, requests, receive, resume } = server;
  resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);

  const invalid = new Lookup("invalid");
  invalid.name = "bad\ud800name";
  await expect(thread.run("Invalid tool", { tools: [invalid] })).rejects.toThrow("Invalid Unicode");
  expect(server.child.stdin.writableEnded).toBe(false);

  resume.deferred = true;
  const rejected = thread.run("Lookup", { tools: [new Lookup("failed")] });
  await once(server.child.stdin, "data");
  receive({ id: "thread/resume", error: { message: "registration rejected" } });
  await expect(rejected).rejects.toThrow("thread/resume: registration rejected");
  expect(server.child.stdin.writableEnded).toBe(false);
  delete resume.deferred;

  // A partial grant must not start the turn or discard the live command.
  resume.dynamicToolRegistrations = [{ name: "other" }];
  const other = new Lookup("other");
  other.name = "other";
  const denied = await thread.runStreamed("Use both", { tools: [other, new Lookup("denied")] });
  await expect(denied.events.next()).rejects.toThrow('App Server did not grant tool "lookup"');
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(1);

  resume.dynamicToolRegistrations = [{ namespace: null, name: "lookup" }];
  const next = thread.run("Lookup", { tools: [new Lookup("current")] });
  await new Promise(setImmediate);
  receive({
    id: 1,
    method: "item/tool/call",
    params: { threadId: "thread", turnId: "t1", callId: "call", tool: "lookup", arguments: {} },
  });
  await new Promise(setImmediate);
  receive(completed);
  await next;
  expect(server.start).toHaveBeenCalledTimes(1);
  expect(requests.filter((r) => r.method === "thread/resume").map((r) => r.params)).toMatchObject([
    { dynamicToolRegistrations: [] },
    { dynamicToolRegistrations: [{ name: "lookup" }] },
    { dynamicToolRegistrations: [{ name: "other" }, { name: "lookup" }] },
    { dynamicToolRegistrations: [{ name: "lookup" }] },
  ]);
  expect(requests.filter((r) => !r.method)).toEqual([
    { id: 1, result: { success: true, contentItems: [{ type: "inputText", text: "current" }] } },
  ]);
  await thread.close();
});

it("checks grants per namespace member before reusing a resumed command", async () => {
  const server = fakeServer("thread");
  const { thread, requests, receive, resume } = server;
  resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);

  const namespace = { name: "north", description: "Northern warehouse." };
  const tools = ["lookup", "count"].map((name) =>
    Object.assign(new Lookup(name), { name, namespace, deferLoading: true }),
  );
  const grants = tools.map(({ name }) => ({ namespace: namespace.name, name }));
  resume.dynamicToolRegistrations = [
    grants[0],
    { name: "count" },
    { namespace: "south", name: "count" },
    { ...grants[1], unavailableOnThread: true },
  ];
  const denied = await thread.runStreamed("Use both", { tools });
  await expect(denied.events.next()).rejects.toThrow('App Server did not grant tool "north.count"');
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(1);

  resume.dynamicToolRegistrations = grants;
  const next = thread.run("Use both", { tools });
  await new Promise(setImmediate);
  receive(completed);
  await next;
  const claims = requests.filter((r) => r.method === "thread/resume");
  expect(claims[2]?.params).toMatchObject({ dynamicToolRegistrations: grants });
  expect(server.start).toHaveBeenCalledTimes(1);
  await thread.close();
});

it("calls execute with the registered tool as its receiver", async () => {
  const { thread, requests, receive } = fakeServer();
  const { events } = await thread.runStreamed("Hello", { tools: [new Lookup("original")] });
  await events.next();
  receive({
    id: 1,
    method: "item/tool/call",
    params: { threadId: "thread", turnId: "t1", callId: "call", tool: "lookup", arguments: {} },
  });
  await new Promise(setImmediate);
  await events.return(undefined);
  expect(requests).toContainEqual({
    id: 1,
    result: { success: true, contentItems: [{ type: "inputText", text: "original" }] },
  });
});

it("keeps the matching tools when overlapping starts reply out of order", async () => {
  const { thread, start, requests } = fakeServer();
  const slow = fakeServer();
  const fast = fakeServer();
  start
    .mockImplementationOnce(slow.start.getMockImplementation()!)
    .mockImplementationOnce(fast.start.getMockImplementation()!);
  // Let the first server initialize, then hold back its thread/start reply.
  slow.child.stdin.once("data", () => slow.child.stdin.pause());
  const first = thread.run("First", { tools: [new Lookup("slow")] });
  const second = thread.run("Second", { tools: [new Lookup("fast")] });
  await new Promise(setImmediate);
  fast.receive(completed);
  await second;
  expect(thread.id).toBe("thread");

  const slowId = "01000000-0000-7000-8000-000000000001";
  slow.receive({ id: "thread/start", result: { thread: { id: slowId } } });
  slow.receive({ id: "turn/start", result: { turn } });
  slow.receive({ method: "turn/completed", params: { threadId: slowId, turn } });
  await first;
  expect(thread.id).toBe(slowId);

  const stale = await thread.runStreamed("Wrong tool", { tools: [new Lookup("fast")] });
  await expect(stale.events.next()).rejects.toThrow("Start a new thread");
  const { events } = await thread.runStreamed("Continue", { tools: [new Lookup("slow")] });
  await events.next();
  await events.return(undefined);
  expect(requests.find((r) => r.method === "thread/resume")?.params).toMatchObject({
    threadId: slowId,
  });
});

const formRequest = {
  method: "mcpServer/elicitation/request",
  params: {
    threadId: "thread",
    turnId: turn.id,
    mode: "form",
    serverName: "calendar",
    message: "Pick a zone",
    requestedSchema: {
      type: "object",
      properties: { zone: { type: "string" } },
      required: ["zone"],
    },
  },
};
const cancelled = { action: "cancel", content: null, _meta: null };

it("keeps agent questions and MCP prompts separate when the server reuses a request ID", async () => {
  const { thread, receive, requests, delayTurnReply } = fakeServer("thread");
  delayTurnReply();
  let prompt: AbortSignal | undefined;
  const onUserInput = jest.fn(() => ({ color: "Blue" }));
  const { events } = await thread.runStreamed("Continue", {
    onUserInput,
    async onMcpElicitation(_, signal) {
      prompt = signal;
      await once(signal, "abort");
      return { action: "accept", content: { zone: "UTC" } };
    },
  });
  await events.next();
  receive({ id: ask.id, ...formRequest });
  receive(ask);
  receive({ id: "turn/start", result: { turn } });
  await new Promise(setImmediate);
  expect(prompt?.aborted).toBe(false);
  expect(onUserInput).not.toHaveBeenCalled();

  receive({ method: "serverRequest/resolved", params: { threadId: "thread", requestId: ask.id } });
  receive(ask);
  await new Promise(setImmediate);
  expect(prompt?.aborted).toBe(true);
  expect(onUserInput).toHaveBeenCalledTimes(1);
  expect(requests.filter((r) => !r.method)).toEqual([
    { id: ask.id, result: { answers: { color: { answers: ["Blue"] } } } },
  ]);
  await events.return(undefined);
});

it.each(["MCP", "question"])(
  "does not send a default reply over a pending %s request",
  async (kind) => {
    const { thread, receive, requests, delayTurnReply } = fakeServer();
    delayTurnReply();
    const mcp = { id: ask.id, ...formRequest };
    const options: TurnOptions =
      kind === "MCP"
        ? { onMcpElicitation: () => ({ action: "decline" }) }
        : { onUserInput: () => ({ color: "Blue" }) };
    const { events } = await thread.runStreamed("Continue", options);
    await events.next();
    const duplicate = kind === "MCP" ? ask : mcp;
    receive(kind === "MCP" ? mcp : ask);
    receive({ ...duplicate, params: { ...duplicate.params, threadId: "other" } });
    receive(duplicate);
    receive({ id: "turn/start", result: { turn } });
    receive(duplicate);
    await new Promise(setImmediate);
    const result =
      kind === "MCP"
        ? { action: "decline", content: null, _meta: null }
        : { answers: { color: { answers: ["Blue"] } } };
    expect(requests.filter((r) => !r.method)).toEqual([{ id: ask.id, result }]);
    await events.return(undefined);
  },
);

it("ignores MCP handler getters when claiming an isolated job", async () => {
  const { thread } = isolatedServer({});
  const options = {
    tools: [new Lookup("read")],
    get onMcpElicitation(): never {
      throw new Error("Unexpected MCP handler lookup");
    },
  };
  await expect(thread.run("Read", options)).rejects.toThrow("did not confirm isolatedDynamicTools");
  await expect(thread.run("Retry", options)).rejects.toThrow("Start a new thread");
});

it("cancels MCP prompts in an isolated job and closes a pending read", async () => {
  const { thread, requests, receive, delayTurnReply, child } = isolatedServer(confirmation);
  delayTurnReply();
  const answer = jest.fn(() => ({ action: "accept", content: { zone: "UTC" } }) as const);
  let lookup: AbortSignal | undefined;
  const { events } = await thread.runStreamed("Read", {
    tools: [
      {
        ...new Lookup("read"),
        async execute(_, { signal }) {
          lookup = signal;
          await once(signal, "abort");
          return "late";
        },
      },
    ],
    onMcpElicitation: answer,
  });
  await events.next();
  receive({ id: "early", ...formRequest });
  receive({ id: "turn/start", result: { turn } });
  receive({ id: "active", ...formRequest });
  receive({
    id: "tool",
    method: "item/tool/call",
    params: { threadId: "thread", turnId: turn.id, callId: "read", tool: "lookup", arguments: {} },
  });
  await new Promise(setImmediate);
  expect(lookup?.aborted).toBe(false);
  expect(answer).not.toHaveBeenCalled();
  expect(requests.slice(-2)).toEqual([
    { id: "early", result: cancelled },
    { id: "active", result: cancelled },
  ]);
  const pending = events.next();
  await events.return(undefined);
  expect((await pending).done).toBe(true);
  expect(lookup?.aborted).toBe(true);
  expect(requests).not.toContainEqual(expect.objectContaining({ id: "tool" }));
  expect(child.stdin.writableEnded).toBe(true);
});

it("does not opt an existing stream into MCP prompts when the caller reuses its options", async () => {
  const { thread, receive, requests } = fakeServer();
  const options: TurnOptions = {};
  const { events } = await thread.runStreamed("Hello", options);
  const answer = jest.fn(() => ({ action: "decline" }) as const);
  options.onMcpElicitation = answer;
  await events.next();
  receive({ id: "late", ...formRequest });
  await new Promise(setImmediate);
  expect(answer).not.toHaveBeenCalled();
  expect(requests.at(-1)).toEqual({ id: "late", result: cancelled });
  await events.return(undefined);
});

it("waits for the turn ID and only answers live MCP requests from that turn", async () => {
  const { thread, requests, receive, delayTurnReply } = fakeServer();
  delayTurnReply();
  const answer = jest.fn(() => ({ action: "accept", content: { zone: "UTC" } }) as const);
  const options: TurnOptions = Object.create({ onMcpElicitation: answer });
  const { events } = await thread.runStreamed("Hello", options);
  options.onMcpElicitation = () => ({ action: "decline" });
  options.toolConfirmation = { confirm: () => true };
  options.signal = AbortSignal.abort();
  await events.next();
  for (const [id, overrides] of [
    ["other", { threadId: "other" }],
    ["queued", { turnId: "queued" }],
    ["standalone", { turnId: null }],
    ["withdrawn", {}],
    ["live", { _meta: { private: "secret" } }],
  ] as const) {
    receive({ ...formRequest, id, params: { ...formRequest.params, ...overrides } });
  }
  receive({
    method: "serverRequest/resolved",
    params: { threadId: "thread", requestId: "withdrawn" },
  });
  await new Promise(setImmediate);
  expect(answer).not.toHaveBeenCalled();
  receive({ id: "turn/start", result: { turn } });
  await new Promise(setImmediate);
  expect(answer).toHaveBeenCalledTimes(1);
  expect(answer).toHaveBeenCalledWith(
    { ...formRequest.params, environmentId: null },
    expect.any(AbortSignal),
  );
  expect(requests.slice(-4)).toEqual([
    { id: "other", result: cancelled },
    { id: "queued", result: cancelled },
    { id: "standalone", result: cancelled },
    { id: "live", result: { action: "accept", content: { zone: "UTC" }, _meta: null } },
  ]);
  await events.return(undefined);
});

it("keeps reserved confirmations and unsupported forms out of MCP handlers", async () => {
  const { thread, receive, requests } = fakeServer();
  const answer = jest.fn(() => ({ action: "accept", content: {} }) as const);
  const { events } = await thread.runStreamed("Hello", { onMcpElicitation: answer });
  await events.next();
  const option = { const: "UTC", title: "Universal time" };
  const rejected = (field: object) => ({
    requestedSchema: { type: "object", properties: { zone: field } },
  });
  const cases = [
    { _meta: { codex_approval_kind: "mcp_tool_call" } },
    { _meta: { codex_approval_kind: "browser_auth" } },
    { _meta: { codex_request_type: "approval_request" } },
    { _meta: { codex_strict_auto_review: true } },
    { _meta: { codex_sensitive_action: true } },
    { _meta: { _codex_apps: { connector_auth_failure: {} } } },
    { serverName: "codex_settings" },
    { mode: "openai/form" },
    { mode: "openaiForm" },
    { mode: "url", url: "https://example.\ncom", elicitationId: "login" },
    { mode: "url", url: "javascript:alert(1)", elicitationId: "login" },
    { mode: "url", url: "https://user:password@example.com", elicitationId: "login" },
    { requestedSchema: { type: "object", properties: { apiKey: { type: "string" } } } },
    rejected({ type: "string", pattern: ".*" }),
    rejected({ type: "string", oneOf: [option, option] }),
    rejected({ type: "string", title: "Password" }),
    { requestedSchema: { type: "object", properties: {}, required: ["missing"] } },
  ];
  for (const [id, overrides] of cases.entries()) {
    receive({ ...formRequest, id, params: { ...formRequest.params, ...overrides } });
  }
  await new Promise(setImmediate);
  expect(answer).not.toHaveBeenCalled();
  expect(requests.slice(-cases.length)).toEqual(
    cases.map((_, id) => ({
      id,
      result:
        id === 0
          ? { ...cancelled, _meta: { codex_approval_cancellation_reason: "non_interactive" } }
          : cancelled,
    })),
  );
  await events.return(undefined);
});

it("cancels MCP lookups when a stream closes during authentication", async () => {
  const { cli, config, thread } = fakeServer();
  const home = process.env.CODEX_HOME!;
  cli.options.apiKey = "fixture";
  cli.options.env = { CODEX_HOME: home, CODEX_API_KEY: "fixture" };
  config.plugins = { "demo@test": { enabled: true } };
  const dir = path.join(home, "plugins/cache/test/demo/local");
  await mkdir(dir, { recursive: true });
  const calendar = { command: "fixture", env_vars: ["CODEX_API_KEY"] };
  await writeFile(path.join(dir, ".mcp.json"), JSON.stringify({ calendar }));

  let checking!: () => void;
  const ready = new Promise<void>((resolve) => {
    checking = resolve;
  });
  const stopped: string[] = [];
  jest
    .spyOn(cli, "mcpServerLookup")
    .mockImplementation((_launch, _key, _directory, signal) => async (name) => {
      checking();
      await once(signal!, "abort");
      stopped.push(name);
    });
  const caller = new AbortController();
  const { events } = await thread.runStreamed("Start", {
    signal: caller.signal,
    onMcpElicitation: () => ({ action: "decline" }),
  });
  const pending = events.next();
  await ready;
  await events.return(undefined);
  expect((await pending).done).toBe(true);
  expect(stopped).toEqual(["calendar"]);
  expect(caller.signal.aborted).toBe(false);
});

it.each(["return", "failure"])(
  "closes the linked worktree lookup before the MCP stream settles on %s",
  async (reason) => {
    const home = process.env.CODEX_HOME!;
    const project = path.join(home, "linked");
    await mkdir(project);
    await writeFile(path.join(project, ".git"), "gitdir: ../.git/worktrees/linked");
    await mkdir(path.join(home, ".codex"));
    await writeFile(path.join(home, ".codex/config.toml"), "");

    const { cli, start, child, requests } = fakeServer();
    const lookup = fakeServer();
    start
      .mockImplementationOnce(start.getMockImplementation()!)
      .mockImplementationOnce(lookup.start.getMockImplementation()!);
    // Stall initialization until the turn server fails or the caller closes the stream.
    lookup.child.stdout.pause();
    let closed = false;
    lookup.child.once("close", () => (closed = true));
    const thread = new Thread(cli, { workingDirectory: project, sandboxMode: "workspace-write" });
    const original = process.cwd();
    try {
      process.chdir(home);
      const { events } = await thread.runStreamed("Private", {
        onMcpElicitation: () => ({ action: "cancel" }),
      });
      const pending = events.next();
      await once(lookup.child.stdin, "data");
      if (reason === "failure") {
        child.stdout.end();
        await expect(pending).rejects.toThrow("closed stdout");
      } else {
        await events.return(undefined);
        expect((await pending).done).toBe(true);
      }
      expect(closed).toBe(true);
      expect(requests.some(({ method }) => method === "turn/start")).toBe(false);
    } finally {
      process.chdir(original);
      lookup.child.stdout.resume();
      await thread.close();
    }
  },
);

it("preserves the original command when an MCP stream closes during tool registration", async () => {
  const server = fakeServer("thread");
  const { thread, cli, child, receive, requests, resume } = server;
  resume.dynamicToolRegistrations = [];
  await leaveCommandRunning(server);
  resume.deferred = true;
  const other = new Thread(cli, { skipGitRepoCheck: true }, thread.id);
  const { events } = await other.runStreamed("Cancel this prompt", {
    tools: [new Lookup("cancelled")],
    onMcpElicitation: () => ({ action: "decline" }),
  });
  const pending = events.next();
  await once(child.stdin, "data");
  expect(requests.at(-1)?.method).toBe("thread/resume");
  const closing = events.return(undefined);
  receive({
    id: "thread/resume",
    result: { thread: { id: thread.id }, dynamicToolRegistrations: [{ name: "lookup" }] },
  });
  await closing;
  expect((await pending).done).toBe(true);
  await other.close();
  expect(child.stdin.writableEnded).toBe(false);
  expect(requests.filter((r) => r.method === "turn/start")).toHaveLength(1);

  delete resume.deferred;
  const poll = thread.run("Read the final output", { tools: [new Lookup("current")] });
  await new Promise(setImmediate);
  receive(completed);
  await poll;
  expect(server.start).toHaveBeenCalledTimes(1);
  expect(requests.filter((r) => r.method === "thread/resume")).toHaveLength(2);
  await thread.close();
});

it("closes a pending notification and MCP prompt before reusing their connection", async () => {
  const { thread, receive, requests, start } = fakeServer();
  let release!: () => void;
  const ready = new Promise<void>((resolve) => {
    release = resolve;
  });
  const notify = jest.fn(() => ready);
  let prompt: AbortSignal | undefined;
  const { events } = await thread.runStreamed("Start", {
    onNotification: notify,
    async onMcpElicitation(_, signal) {
      prompt = signal;
      await ready;
      return { action: "accept", content: { zone: "UTC" } };
    },
  });
  await events.next();
  receive(started);
  const item = {
    type: "mcpToolCall",
    id: "preview",
    server: "calendar",
    tool: "preview",
    status: "inProgress",
  };
  receive({ method: "item/started", params: { threadId: "thread", turnId: turn.id, item } });
  receive({ id: "prompt", ...formRequest });
  const pending = events.next();
  await new Promise(setImmediate);
  expect(notify).toHaveBeenCalledTimes(1);
  expect(prompt?.aborted).toBe(false);

  const closing = events.return(undefined);
  expect(prompt?.aborted).toBe(true);
  expect(requests.at(-1)?.method).toBe("turn/interrupt");
  receive({ id: "turn/interrupt", result: {} });
  await closing;
  expect((await pending).done).toBe(true);

  const next = thread.run("Retry");
  await new Promise(setImmediate);
  expect(start).toHaveBeenCalledTimes(1);
  receive({ id: "prompt", ...formRequest });
  release();
  await new Promise(setImmediate);
  expect(requests.filter(({ id }) => id === "prompt")).toEqual([
    { id: "prompt", result: cancelled },
  ]);
  receive(completed);
  await next;
  await thread.close();
});

it.each(["return", "abort"])("cancels outstanding MCP prompts on %s", async (reason) => {
  const controller = new AbortController();
  const { thread, receive, requests } = fakeServer();
  const signals: AbortSignal[] = [];
  let release!: () => void;
  const ready = new Promise<void>((resolve) => {
    release = resolve;
  });
  const { events } = await thread.runStreamed("Hello", {
    signal: controller.signal,
    async onMcpElicitation(_, signal) {
      signals.push(signal);
      await ready;
      return { action: "accept", content: { zone: "UTC" } };
    },
  });
  await events.next();
  const start = requests.length;
  for (const id of [1, 1, "1"]) receive({ id, ...formRequest });
  await new Promise(setImmediate);
  receive({ method: "serverRequest/resolved", params: { threadId: "other", requestId: "1" } });
  receive({ method: "serverRequest/resolved", params: { threadId: "thread", requestId: 1 } });
  expect(signals.map((s) => s.aborted)).toEqual([true, false]);
  const pending = events.next();
  if (reason === "return") {
    await events.return(undefined);
    expect((await pending).done).toBe(true);
  } else {
    controller.abort();
    await expect(pending).rejects.toMatchObject({ name: "AbortError" });
  }
  expect(signals[1]!.aborted).toBe(true);
  release();
  await new Promise(setImmediate);
  expect(requests.slice(start)).toEqual([expect.objectContaining({ method: "turn/interrupt" })]);
});
