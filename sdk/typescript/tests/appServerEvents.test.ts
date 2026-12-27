import { expect, it } from "@jest/globals";

import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";
import { AppServerEvents } from "../src/appServerEvents";

// Wire fixtures omit unrelated metadata, e.g. item lifecycle timestamps.
function notification(method: ServerNotification["method"], params: object): ServerNotification {
  return {
    method,
    params: { threadId: "parent", turnId: "turn", ...params },
  } as ServerNotification;
}

function events(...notifications: ServerNotification[]) {
  const adapter = new AppServerEvents();
  return notifications.flatMap((message) => adapter.handle(message));
}

const raw = (item: object) => notification("rawResponseItem/completed", { item });
const started = notification("turn/started", { turn: { id: "turn" } });
const completed = notification("turn/completed", {
  turn: { id: "turn", status: "completed", items: [] },
});

it("preserves cumulative usage on resume and accounts for compaction resets", () => {
  function usage(inputTokens: number, outputTokens: number, cacheWriteInputTokens?: number) {
    return notification("thread/tokenUsage/updated", {
      tokenUsage: {
        total: {
          inputTokens,
          outputTokens,
          cachedInputTokens: 1,
          reasoningOutputTokens: 2,
          cacheWriteInputTokens,
        },
      },
    });
  }
  expect(
    events(
      usage(42, 8),
      started,
      usage(45, 12, 3),
      usage(45, 12, 3),
      usage(0, 0),
      usage(7, 3, 2),
      completed,
      started,
      usage(8, 7, 2),
      completed,
    ),
  ).toEqual([
    { type: "turn.started" },
    {
      type: "turn.completed",
      usage: {
        input_tokens: 52,
        output_tokens: 15,
        cached_input_tokens: 1,
        cache_write_input_tokens: 5,
        reasoning_output_tokens: 2,
      },
    },
    { type: "turn.started" },
    {
      type: "turn.completed",
      usage: {
        input_tokens: 1,
        output_tokens: 4,
        cached_input_tokens: 0,
        cache_write_input_tokens: 0,
        reasoning_output_tokens: 0,
      },
    },
  ]);
});

it("exposes the outer exec and one typed tool call without leaking arguments or raw output", () => {
  const item = {
    id: "nested",
    type: "dynamicToolCall",
    tool: "lookup",
    arguments: { key: "private" },
  };
  const outer = { id: "item_0", type: "tool_call", tool: "exec" };
  const nested = { id: "item_1", type: "tool_call", tool: "lookup" };
  expect(
    events(
      raw({ type: "custom_tool_call", name: "exec", call_id: "outer", input: "private" }),
      raw({ type: "function_call", name: "lookup", call_id: "nested", arguments: "private" }),
      notification("item/started", { item }),
      notification("item/completed", { item }),
      raw({ type: "function_call_output", call_id: "nested", output: "private" }),
      raw({ type: "custom_tool_call_output", call_id: "outer", output: "private" }),
    ),
  ).toEqual([
    { type: "item.started", item: outer },
    { type: "item.started", item: nested },
    { type: "item.completed", item: nested },
    { type: "item.completed", item: outer },
  ]);
});

it.each([
  ["ab", "c", "ab.c"],
  ["a", "bc", "a.bc"],
  ["functions", "abc", "abc"],
  ["mcp__store__", "lookup", "mcp__store__lookup"],
])("names raw calls and named outputs for %s and %s", (namespace, name, expected) => {
  expect(
    events(
      raw({ type: "function_call", namespace, name, call_id: "call", arguments: "{}" }),
      raw({ type: "function_call_output", call_id: "call", output: "private" }),
      notification("item/completed", {
        item: { type: "functionCallOutput", id: "result", namespace, name, output: "private" },
      }),
    ),
  ).toEqual([
    { type: "item.completed", item: { id: "item_0", type: "tool_call", tool: expected } },
    {
      type: "item.completed",
      item: { id: "item_1", type: "function_call_output", name: expected },
    },
  ]);
});

it("reports typed command and file changes with stable IDs and environment paths", () => {
  const command = { id: "cmd", type: "commandExecution", command: "list" };
  const change = {
    path: "/a",
    pathUri: "env://host/a",
    kind: { type: "update", movePathUri: "env://host/b" },
  };
  expect(
    events(
      notification("item/started", { item: { ...command, status: "inProgress", exitCode: null } }),
      notification("item/completed", {
        item: { ...command, status: "completed", exitCode: 0, aggregatedOutput: "ok" },
      }),
      notification("item/completed", {
        item: { type: "fileChange", id: "patch", changes: [change], status: "completed" },
      }),
    ),
  ).toEqual([
    {
      type: "item.started",
      item: {
        type: "command_execution",
        id: "item_0",
        command: "list",
        aggregated_output: "",
        status: "in_progress",
      },
    },
    {
      type: "item.completed",
      item: {
        type: "command_execution",
        id: "item_0",
        command: "list",
        aggregated_output: "ok",
        exit_code: 0,
        status: "completed",
      },
    },
    {
      type: "item.completed",
      item: {
        type: "file_change",
        id: "item_1",
        status: "completed",
        changes: [
          { kind: "update", path: "/a", path_uri: "env://host/a", move_path_uri: "env://host/b" },
        ],
      },
    },
  ]);
});

it.each([
  { type: "commandExecution", command: "ls" },
  { type: "webSearch", query: "example" },
  { type: "dynamicToolCall", tool: "lookup" },
])("keeps the $type ID when a consumer edits the start event", (raw) => {
  const adapter = new AppServerEvents();
  const item = { ...raw, id: "call" };
  const [start] = adapter.handle(notification("item/started", { item }));
  if (start?.type !== "item.started") throw new Error("Missing start event");
  const id = start.item.id;
  start.item.id = "edited";
  expect(adapter.handle(notification("item/completed", { item }))).toMatchObject([
    { type: "item.completed", item: { id } },
  ]);
});

it("keeps the original exec statuses and IDs for pending patches and declined commands", () => {
  const patch = { type: "fileChange", id: "patch", changes: [] };
  const command = { type: "commandExecution", id: "cmd", command: "list" };
  const emitted = events(
    notification("item/started", { item: { ...patch, status: "inProgress" } }),
    notification("item/completed", { item: { ...command, status: "declined" } }),
    notification("item/completed", { item: { ...patch, status: "declined" } }),
  );
  expect(emitted).toMatchObject([
    { type: "item.started", item: { type: "file_change", id: "item_0", status: "in_progress" } },
    {
      type: "item.completed",
      item: { type: "command_execution", id: "item_1", status: "declined" },
    },
    { type: "item.completed", item: { type: "file_change", id: "item_0", status: "failed" } },
  ]);
  expect(emitted[1]).not.toHaveProperty("item.exit_code");
});

it("preserves MCP metadata and emits distinct progress updates without changing earlier events", () => {
  const item = { type: "mcpToolCall", id: "m", server: "server", tool: "query", arguments: {} };
  const content = [{ type: "text", text: "done" }];
  const result = { content, structuredContent: { count: 1 }, _meta: { source: "test" } };
  const progress = notification("item/mcpToolCall/progress", { itemId: "m", message: "working" });
  const sdk = {
    ...item,
    type: "mcp_tool_call",
    id: "item_0",
    status: "in_progress",
  };
  expect(
    events(
      notification("item/started", {
        item: { ...item, status: "inProgress", result: null, error: null },
      }),
      progress,
      progress,
      notification("item/completed", { item: { ...item, status: "completed", result } }),
      progress,
    ),
  ).toEqual([
    { type: "item.started", item: sdk },
    { type: "item.updated", item: { ...sdk, progress: "working" } },
    {
      type: "item.completed",
      item: {
        ...sdk,
        status: "completed",
        result: { content, structured_content: { count: 1 }, _meta: { source: "test" } },
      },
    },
  ]);
});

it("omits the unavailable result on a failed MCP call", () => {
  const error = { message: "Query failed" };
  const item = { type: "mcpToolCall", id: "m", server: "server", tool: "query", arguments: {} };
  expect(
    events(
      notification("item/completed", { item: { ...item, status: "failed", result: null, error } }),
    ),
  ).toEqual([
    {
      type: "item.completed",
      item: { ...item, type: "mcp_tool_call", id: "item_0", status: "failed", error },
    },
  ]);
});

it("keeps MCP progress and nested arguments independent of earlier updates", () => {
  const adapter = new AppServerEvents();
  const item = { type: "mcpToolCall", id: "m", status: "inProgress", arguments: { key: "a" } };
  const progress = (message: string) =>
    notification("item/mcpToolCall/progress", { itemId: "m", message });
  adapter.handle(notification("item/started", { item }));
  const [update] = adapter.handle(progress("Reading"));
  if (update?.type !== "item.updated" || update.item.type !== "mcp_tool_call") {
    throw new Error("Missing progress event");
  }
  update.item.progress = "Edited";
  (update.item.arguments as { key: string }).key = "edited";
  expect(adapter.handle(progress("Reading"))).toEqual([]);
  expect(adapter.handle(progress("Done"))).toMatchObject([
    { type: "item.updated", item: { arguments: { key: "a" }, progress: "Done" } },
  ]);
});

it("emits only public reasoning summaries and recovers a missing final message once", () => {
  const reasoning = { type: "reasoning", id: "r", content: ["private"] };
  const message = { type: "agentMessage", id: "m", phase: "final_answer", text: "answer" };
  const end = notification("turn/completed", { turn: { status: "completed", items: [message] } });
  const expected = [
    { type: "item.completed", item: { type: "reasoning", id: "item_0", text: "one\ntwo" } },
    { type: "item.completed", item: { type: "reasoning", id: "item_1", text: "\uFEFF" } },
    { type: "item.completed", item: { ...message, type: "agent_message", id: "item_2" } },
    { type: "turn.completed", usage: expect.any(Object) },
  ];
  const summaries = [
    notification("item/completed", { item: { ...reasoning, summary: [] } }),
    notification("item/completed", { item: { ...reasoning, summary: ["one", "two"] } }),
    notification("item/completed", { item: { ...reasoning, summary: ["\uFEFF"] } }),
  ];
  expect(events(...summaries, end)).toEqual(expected);
  expect(events(...summaries, notification("item/completed", { item: message }), end)).toEqual(
    expected,
  );
});

it("does not replay an earlier answer from the turn summary after commentary", () => {
  const answer = { type: "agentMessage", id: "a", phase: "final_answer", text: "Answer" };
  const comment = { type: "agentMessage", id: "b", phase: "commentary", text: "Progress" };
  expect(
    events(
      notification("item/completed", { item: answer }),
      notification("item/completed", { item: comment }),
      notification("turn/completed", { turn: { status: "completed", items: [answer] } }),
    ),
  ).toEqual([
    { type: "item.completed", item: { ...answer, type: "agent_message", id: "item_0" } },
    { type: "item.completed", item: { ...comment, type: "agent_message", id: "item_1" } },
    { type: "turn.completed", usage: expect.any(Object) },
  ]);
});

it("finishes plans on failure and keeps nonfatal warnings distinct from turn errors", () => {
  const plan = (status: string) =>
    notification("turn/plan/updated", { plan: [{ step: "Read", status }] });
  const item = { type: "todo_list", id: "item_1", items: [{ text: "Read", completed: true }] };
  const message = "Failed (missing file)";
  expect(
    events(
      notification("configWarning", { summary: "Obsolete setting", details: "ignored" }),
      plan("inProgress"),
      plan("completed"),
      notification("error", { error: { message: "Failed", additionalDetails: "missing file" } }),
      notification("turn/completed", { turn: { status: "failed", items: [] } }),
    ),
  ).toEqual([
    {
      type: "item.completed",
      item: {
        id: "item_0",
        type: "error",
        severity: "warning",
        message: "Obsolete setting (ignored)",
      },
    },
    { type: "item.started", item: { ...item, items: [{ text: "Read", completed: false }] } },
    { type: "item.updated", item },
    { type: "error", message },
    { type: "item.completed", item },
    { type: "turn.failed", error: { message } },
  ]);
});

it("keeps the final plan independent of edits to streamed steps", () => {
  const adapter = new AppServerEvents();
  const plan = [{ step: "Read", status: "inProgress" }];
  const [start] = adapter.handle(notification("turn/plan/updated", { plan }));
  if (start?.type !== "item.started" || start.item.type !== "todo_list") {
    throw new Error("Missing plan");
  }
  start.item.items.length = 0;
  expect(adapter.handle(completed)).toMatchObject([
    { type: "item.completed", item: { items: [{ text: "Read", completed: false }] } },
    { type: "turn.completed" },
  ]);
});

it("reports one child spawn even if both notifications and the final snapshot include it", () => {
  const item = { id: "spawn", type: "subAgentActivity", kind: "started", agentThreadId: "child" };
  const spawn = {
    type: "collab_tool_call",
    id: "item_0",
    tool: "spawn_agent",
    sender_thread_id: "parent",
    receiver_thread_ids: ["child"],
    agents_states: {},
    prompt: null,
  };
  expect(
    events(
      notification("item/started", { item }),
      notification("item/completed", { item }),
      notification("turn/completed", { turn: { status: "completed", items: [item] } }),
    ),
  ).toEqual([
    { type: "item.started", item: { ...spawn, status: "in_progress" } },
    { type: "item.completed", item: { ...spawn, status: "completed" } },
    { type: "turn.completed", usage: expect.any(Object) },
  ]);
});
