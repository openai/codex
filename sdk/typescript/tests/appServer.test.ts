import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { expect, it, jest } from "@jest/globals";

import { CodexCli } from "../src/cli";
import { Thread } from "../src/thread";

function fakeServer(resumeId: string | null = null, startup?: object) {
  let deferTurnReply = false;
  const child = Object.assign(new EventEmitter(), {
    stdin: new PassThrough(),
    stdout: new PassThrough(),
    stderr: new PassThrough(),
    kill: jest.fn(),
  });
  const cli = new CodexCli({ codexPathOverride: "unused", env: {} });
  const start = jest
    .spyOn(cli, "startAppServer")
    .mockReturnValue(child as unknown as ReturnType<CodexCli["startAppServer"]>);
  const thread = new Thread(cli, { skipGitRepoCheck: true }, resumeId);
  const receive = (message: unknown) => child.stdout.write(JSON.stringify(message) + "\n");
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
      receive({ id, result: {} });
      if (startup) receive(startup);
    }
    if (id === "thread/start" || id === "thread/resume") {
      receive({ id, result: { thread: { id: request.params.threadId ?? "thread" } } });
    }
  });
  child.stdin.on("finish", () => setImmediate(() => child.emit("close", 0)));
  function delayTurnReply() {
    deferTurnReply = true;
  }
  return { child, thread, requests, receive, start, delayTurnReply, history };
}

const turn = { id: "t1", status: "completed", items: [] };
const completed = { method: "turn/completed", params: { threadId: "thread", turn } };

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

it("pauses a slow reader's stream and drains every item in order", async () => {
  const { thread, child, receive } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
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

it("keeps events before the turn/start reply and waits for shutdown", async () => {
  const { child, thread, receive, delayTurnReply } = fakeServer();
  delayTurnReply();
  let closed = false;
  child.on("close", () => {
    closed = true;
  });
  const result = thread.run("Hello");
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
  const { events } = await thread.runStreamed("Hello", { signal: controller.signal });
  await events.next();
  receive({ method: "warning", params: { message: "buffered" } });
  controller.abort();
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

it("keeps streaming after a retryable error", async () => {
  const { thread, receive } = fakeServer();
  const { events } = await thread.runStreamed("Hello");
  await events.next();
  receive({
    method: "error",
    params: { threadId: "thread", turnId: "t1", error: { message: "Retrying" }, willRetry: true },
  });
  receive(completed);
  expect((await events.next()).value).toEqual({ type: "error", message: "Retrying" });
  expect((await events.next()).value.type).toBe("turn.completed");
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
])("selects the final response for %j", async ({ phases, texts, expected }) => {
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
  receive(completed);
  await expect(result).resolves.toMatchObject({
    finalResponse: expected,
    items: items.map(({ text }) => ({ type: "agent_message", text })),
  });
});

it.each([
  { phase: null, blank: "" },
  { phase: null, blank: " \t\n" },
  { phase: "final_answer", blank: "" },
  { phase: "final_answer", blank: " \t\n" },
])("keeps the answer before a blank message %j", async ({ phase, blank }) => {
  const { thread, receive } = fakeServer();
  const result = thread.run("Hello");
  await new Promise(setImmediate);
  const answer = { type: "agentMessage", id: "a", text: "  Answer\n", phase };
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
