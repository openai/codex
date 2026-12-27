import { randomInt } from "node:crypto";

import { expect, it } from "@jest/globals";

import { appServerSpy, observeThreadSettings } from "./appServerSpy";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

const lookup = {
  name: "lookup",
  description: "Look up a number by key.",
  inputSchema: {
    type: "object",
    properties: { key: { type: "string" } },
    required: ["key"],
    additionalProperties: false,
  },
};

const direct = sse(
  responseStarted("r1"),
  {
    type: "response.output_item.done",
    item: {
      type: "function_call",
      name: "lookup",
      call_id: "direct",
      arguments: JSON.stringify({ key: "first" }),
    },
  },
  responseCompleted("r1"),
);
const done = sse(responseStarted("done"), assistantMessage("Done"), responseCompleted("done"));

it("returns a host function's result directly and keeps Code Mode state across turns", async () => {
  const nested = sse(
    responseStarted("r2"),
    {
      type: "response.output_item.done",
      item: {
        type: "custom_tool_call",
        call_id: "outer",
        name: "exec",
        input:
          'const n = await tools.lookup({key: "second"}); store("n", n); text("double=" + 2 * Number(n));',
      },
    },
    responseCompleted("r2"),
  );
  const read = sse(
    responseStarted("r3"),
    {
      type: "response.output_item.done",
      item: { type: "custom_tool_call", call_id: "read", name: "exec", input: 'text(load("n"));' },
    },
    responseCompleted("r3"),
  );
  const proxy = await startResponsesTestProxy({
    responseBodies: [direct, nested, done, read, done],
  });
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    config: { features: { code_mode: true } },
  });
  const thread = client.startThread({ model: "fixture" });
  try {
    const calls: unknown[] = [];
    let value = 0;
    const answer = await thread.run("Run both lookups", {
      signal: AbortSignal.timeout(10000),
      tools: [
        {
          ...lookup,
          async execute(args) {
            calls.push(args);
            if (calls.length === 1) return "42";
            // Only the host knows this value when the script starts.
            value = randomInt(100000, 500000);
            return String(value);
          },
        },
      ],
    });
    expect(answer.finalResponse).toBe("Done");
    expect(calls).toEqual([{ key: "first" }, { key: "second" }]);
    expect(proxy.requests).toHaveLength(3);
    const [initial, afterDirect, afterExec] = proxy.requests;
    expect(initial!.json).toMatchObject({
      tools: expect.arrayContaining([
        expect.objectContaining({ type: "function", name: "lookup" }),
        expect.objectContaining({ type: "custom", name: "exec" }),
      ]),
    });
    expect(afterDirect!.json.input).toContainEqual(
      expect.objectContaining({ type: "function_call_output", call_id: "direct", output: "42" }),
    );
    expect(afterExec!.json.input).toContainEqual(
      expect.objectContaining({
        type: "custom_tool_call_output",
        call_id: "outer",
        output: expect.arrayContaining([{ type: "input_text", text: `double=${2 * value}` }]),
      }),
    );
    await thread.run("Read the saved lookup", { signal: AbortSignal.timeout(10000) });
    expect(proxy.requests.at(-1)!.json.input).toContainEqual(
      expect.objectContaining({
        call_id: "read",
        output: expect.arrayContaining([{ type: "input_text", text: String(value) }]),
      }),
    );
  } finally {
    await thread.close();
    cleanup();
    await proxy.close();
  }
}, 15000);

it("counts the full App Server request when checking schema depth", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const thread = client.startThread({ model: "fixture" });
  function schema(depth: number) {
    let result: Record<string, unknown> = { type: "string" };
    for (let i = 1; i < depth; i++) result = { type: "object", additionalProperties: result };
    return result;
  }
  const tool = (depth: number) => ({ ...lookup, inputSchema: schema(depth), execute: () => "ok" });
  try {
    const signal = AbortSignal.timeout(10000);
    const tooDeep = expect.objectContaining({
      name: "TypeError",
      message: expect.stringContaining("JSON nesting limit"),
    });
    // thread/start adds four containers around inputSchema. turn/start adds two around outputSchema.
    await expect(thread.run("Hello", { tools: [tool(124)], signal })).rejects.toThrow(tooDeep);
    expect(thread.id).toBeNull();
    await expect(thread.run("Hello", { outputSchema: schema(126), signal })).rejects.toThrow(
      tooDeep,
    );
    expect(thread.id).toBeNull();
    expect(proxy.requests).toHaveLength(0);

    const turn = await thread.run("Hello", {
      tools: [tool(123)],
      outputSchema: schema(125),
      signal,
    });
    expect(turn.finalResponse).toBe("Done");
  } finally {
    cleanup();
    await proxy.close();
  }
}, 15000);

it("rejects clipped tool definitions before starting the thread", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const thread = client.startThread({ model: "fixture" });
  const clipped = "😀".slice(0, 1);
  const tool = { ...lookup, execute: () => "ok" };
  try {
    const signal = AbortSignal.timeout(10000);
    for (const invalid of [
      { description: clipped },
      { inputSchema: { type: "object", description: Object(clipped) } },
      { inputSchema: { type: "object", properties: { key: { description: clipped } } } },
      { inputSchema: { type: "object", properties: { [clipped]: { type: "string" } } } },
    ]) {
      await expect(
        thread.run("Hello", { tools: [{ ...tool, ...invalid }], signal }),
      ).rejects.toThrow("Invalid Unicode");
      expect(thread.id).toBeNull();
    }
    expect(proxy.requests).toHaveLength(0);
    await thread.run("Hello", { tools: [{ ...tool, description: "Lookup 😀" }], signal });
    expect(proxy.requests).toHaveLength(1);
  } finally {
    cleanup();
    await proxy.close();
  }
}, 15000);

it("keeps the turn running when a tool clips emoji at UTF-16 boundaries", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [direct, done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  try {
    const answer = await client.startThread({ model: "fixture" }).run("Run the lookup", {
      signal: AbortSignal.timeout(10000),
      tools: [{ ...lookup, execute: () => "😀😀😀".slice(1, -1) }],
    });
    expect(answer.finalResponse).toBe("Done");
    expect(proxy.requests[1]!.json.input).toContainEqual(
      expect.objectContaining({
        type: "function_call_output",
        call_id: "direct",
        output: "\uFFFD😀\uFFFD",
      }),
    );
  } finally {
    cleanup();
    await proxy.close();
  }
}, 15000);

it("lets the turn continue after a callback fails without leaking the exception", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [direct, done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  try {
    const answer = await client.startThread({ model: "fixture" }).run("Run the lookup", {
      signal: AbortSignal.timeout(10000),
      tools: [
        {
          ...lookup,
          execute() {
            throw new Error("private host details");
          },
        },
      ],
    });
    expect(answer.finalResponse).toBe("Done");
    const followUp = proxy.requests[1]!;
    expect(followUp.json.input).toContainEqual(
      expect.objectContaining({
        type: "function_call_output",
        call_id: "direct",
        output: "Tool failed",
      }),
    );
    expect(followUp.body).not.toContain("private host details");
  } finally {
    cleanup();
    await proxy.close();
  }
}, 15000);

it("signals an outstanding callback when the caller cancels the turn", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [direct, done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 10000);
  try {
    let callbackSignal: AbortSignal | undefined;
    const answer = client.startThread({ model: "fixture" }).run("Run the lookup", {
      signal: controller.signal,
      tools: [
        {
          ...lookup,
          execute(_args, { signal }) {
            callbackSignal = signal;
            return new Promise<string>((resolve) => {
              signal.addEventListener("abort", () => resolve("cancelled"), { once: true });
              controller.abort();
            });
          },
        },
      ],
    });
    await expect(answer).rejects.toMatchObject({ name: "AbortError" });
    expect(callbackSignal?.aborted).toBe(true);
    expect(proxy.requests).toHaveLength(1);
  } finally {
    clearTimeout(timer);
    cleanup();
    await proxy.close();
  }
}, 15000);

it("uses only the current turn's callback when resuming a thread", async () => {
  const proxy = await startResponsesTestProxy({
    responseBodies: [direct, done, direct, done, direct, done],
  });
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    // Exercise the resume path that reads project settings at the restored cwd.
    config: { sandbox_workspace_write: { writable_roots: [process.env.CODEX_HOME!] } },
  });
  const spy = appServerSpy();
  const { replies, restore } = observeThreadSettings();
  const calls: string[] = [];
  const bindLookup = (value: string) => ({
    ...lookup,
    execute() {
      calls.push(value);
      return value;
    },
  });
  // Resumed requests include earlier outputs from the same thread.
  function expectLatestOutput(output: string) {
    const outputs = proxy.requests
      .at(-1)!
      .json.input.filter((item) => "type" in item && item.type === "function_call_output");
    expect(outputs.at(-1)).toMatchObject({ call_id: "direct", output });
  }

  try {
    const signal = AbortSignal.timeout(20000);
    const thread = client.startThread({ model: "fixture" });
    const first = await thread.run("First lookup", {
      tools: [bindLookup("original"), { ...bindLookup("unused"), name: "unused" }],
      signal,
    });
    expect(first.finalResponse).toBe("Done");
    expectLatestOutput("original");
    await thread.close();

    const changed = { ...bindLookup("wrong schema"), inputSchema: { type: "object" } };
    for (const id of [thread.id!, "First lookup"]) {
      await expect(
        client.resumeThread(id).run("Wrong tool", { tools: [changed], signal }),
      ).rejects.toThrow("Start a new thread");
    }
    expect(proxy.requests).toHaveLength(2);
    expect(spy.params("thread/resume")).toHaveLength(0);

    const before = spy.children.length;
    const resumed = client.resumeThread(thread.id!);
    const { events } = await resumed.runStreamed("Next lookup", {
      tools: [bindLookup("updated")],
      signal,
    });
    const received = [];
    for await (const event of events) received.push(event);
    expect(received).toContainEqual({ type: "thread.started", thread_id: thread.id });
    expect(received).toContainEqual({
      type: "item.completed",
      item: expect.objectContaining({ type: "tool_call", tool: "lookup" }),
    });
    expect(received.at(-1)?.type).toBe("turn.completed");
    expectLatestOutput("updated");
    expect(spy.params("thread/resume").map((r) => r.dynamicToolRegistrations)).toEqual([
      [{ name: "lookup" }],
    ]);
    // Older servers broadcast calls without reporting grants.
    expect(replies).toHaveLength(2);
    const grants = replies[1]!.dynamicToolRegistrations;
    if (grants !== undefined) expect(grants).toMatchObject([{ name: "lookup" }]);

    await resumed.run("Lookup without a callback", { signal });
    expect(resumed.id).toBe(thread.id);
    expectLatestOutput("Tool failed");
    expect(calls).toEqual(["original", "updated"]);
    expect(spy.children).toHaveLength(before + 1);
    await resumed.close();
  } finally {
    restore();
    spy.restore();
    cleanup();
    await proxy.close();
  }
}, 25000);

it("rejects tools added to an initially empty catalog on the same client", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [done, done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const options = { model: "fixture" };
  try {
    const original = client.startThread(options);
    await original.run("Empty catalog");
    for (const id of [original.id!, "Empty catalog"]) {
      const resumed = client.resumeThread(id, options);
      await expect(
        resumed.run("Follow up", { tools: [{ ...lookup, execute: () => "ok" }] }),
      ).rejects.toThrow("Start a new thread");
    }
    expect(proxy.requests).toHaveLength(1);
  } finally {
    cleanup();
    await proxy.close();
  }
}, 15000);

it.each(["new", "unmatched title"])(
  "rejects duplicate names and changed schemas for a %s thread",
  async (source) => {
    const proxy = await startResponsesTestProxy({ responseBodies: [done] });
    const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
    const thread =
      source === "new"
        ? client.startThread({ model: "fixture" })
        : client.resumeThread("unmatched", { model: "fixture" });
    const tool = { ...lookup, execute: () => "ok" };
    try {
      await expect(thread.run("hello", { tools: [tool, tool] })).rejects.toThrow(
        "Duplicate tool name",
      );
      await thread.run("hello", { tools: [tool] });
      await expect(
        thread.run("change", { tools: [{ ...tool, inputSchema: { type: "object" } }] }),
      ).rejects.toThrow("Start a new thread");
      expect(proxy.requests).toHaveLength(1);
    } finally {
      cleanup();
      await proxy.close();
    }
  },
  15000,
);
