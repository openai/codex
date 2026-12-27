import { execFileSync } from "node:child_process";
import { randomInt } from "node:crypto";
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";

import { expect, it } from "@jest/globals";

import type { ActiveTurn } from "../src";
import type { CodexConfigObject } from "../src/codexOptions";
import { appServerSpy, observeThreadSettings } from "./appServerSpy";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { codexExecPath, createTestClient } from "./testCodex";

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

function lookupCall(callId: string, namespace?: string) {
  return {
    type: "response.output_item.done",
    item: {
      type: "function_call",
      name: "lookup",
      namespace,
      call_id: callId,
      arguments: JSON.stringify({ key: "first" }),
    },
  };
}

const direct = sse(responseStarted("r1"), lookupCall("direct"), responseCompleted("r1"));
const done = sse(responseStarted("done"), assistantMessage("Done"), responseCompleted("done"));

it("discovers a deferred function by description alongside an eager namespace member", async () => {
  const search = sse(
    responseStarted("search"),
    {
      type: "response.output_item.done",
      item: {
        type: "tool_search_call",
        call_id: "search",
        execution: "client",
        arguments: { query: "grommets" },
      },
    },
    responseCompleted("search"),
  );
  const namespace = { name: "hardware", description: "Check warehouse stock." };
  const deferred = {
    ...lookup,
    namespace,
    description: "Look up inventory for rubber grommets.",
    deferLoading: true,
    execute: () => "21",
  };
  const call = (id: string) =>
    sse(responseStarted(id), lookupCall(id, namespace.name), responseCompleted(id));
  const proxy = await startResponsesTestProxy({
    responseBodies: [search, call("stock"), done, call("again"), done],
  });
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    config: { model_catalog_json: await modelCatalog() },
  });
  let thread = client.startThread({ model: "code_mode-direct" });
  try {
    const signal = AbortSignal.timeout(20000);
    const result = await thread.run("Check stock", {
      signal,
      tools: [deferred, { ...lookup, namespace, name: "count", execute: () => "0" }],
    });
    expect(result.finalResponse).toBe("Done");
    const [initial, afterSearch, afterCall] = proxy.requests;
    expect(initial!.json).toMatchObject({
      tools: expect.arrayContaining([
        expect.objectContaining({ type: "tool_search" }),
        expect.objectContaining({
          type: "namespace",
          ...namespace,
          tools: [expect.objectContaining({ name: "count" })],
        }),
      ]),
    });
    expect(afterSearch!.json.input).toContainEqual(
      expect.objectContaining({
        type: "tool_search_output",
        call_id: "search",
        tools: expect.arrayContaining([
          expect.objectContaining({
            name: namespace.name,
            tools: expect.arrayContaining([
              expect.objectContaining({ name: lookup.name, description: deferred.description }),
            ]),
          }),
        ]),
      }),
    );
    expect(afterCall!.json.input).toContainEqual(
      expect.objectContaining({ type: "function_call_output", call_id: "stock", output: "21" }),
    );
    for (const [id, change] of [
      [thread.id!, { deferLoading: false }],
      ["Check stock", { namespace: { ...namespace, description: "Different stock." } }],
      [thread.id!, { namespace: { ...namespace, name: "other" } }],
    ] as const) {
      await expect(
        client.resumeThread(id).run("Change", { tools: [{ ...deferred, ...change }], signal }),
      ).rejects.toThrow("Start a new thread");
    }
    expect(proxy.requests).toHaveLength(3);

    // Rebind only the deferred member of the saved namespace.
    thread = client.resumeThread(thread.id!);
    await thread.run("Check again", { tools: [{ ...deferred, execute: () => "22" }], signal });
    expect(proxy.requests.at(-1)!.json.input).toContainEqual(
      expect.objectContaining({ type: "function_call_output", call_id: "again", output: "22" }),
    );
  } finally {
    await thread.close();
    cleanup();
    await proxy.close();
  }
}, 25000);

it("dispatches by namespace and name without falling back to another callback on resume", async () => {
  const north = { name: "north", description: "Northern warehouse." };
  const south = { name: "south", description: "Southern warehouse." };
  const calls = (turn: string) =>
    sse(
      responseStarted(turn),
      lookupCall(`${turn}-flat`),
      lookupCall(`${turn}-north`, north.name),
      lookupCall(`${turn}-south`, south.name),
      responseCompleted(turn),
    );
  const proxy = await startResponsesTestProxy({
    responseBodies: [calls("first"), done, calls("next"), done],
  });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const spy = appServerSpy();
  const flat = { ...lookup, execute: () => "flat" };
  const first = { ...lookup, namespace: north, execute: () => "north" };
  const second = { ...lookup, namespace: south, deferLoading: false, execute: () => "south" };
  let thread = client.startThread({ model: "fixture" });
  try {
    const signal = AbortSignal.timeout(20000);
    const result = await thread.run("Check both", { tools: [first, flat, second], signal });
    const expectedTools = ["lookup", "north.lookup", "south.lookup"];
    const returned = result.items.flatMap((item) => (item.type === "tool_call" ? [item.tool] : []));
    expect(returned.sort()).toEqual(expectedTools);

    await thread.close();
    thread = client.resumeThread(thread.id!);
    const { events } = await thread.runStreamed("Check again", {
      tools: [flat, { ...second, execute: () => "updated" }],
      signal,
    });
    const streamed = [];
    for await (const event of events) {
      if (event.type === "item.started" && event.item.type === "tool_call") {
        streamed.push(event.item.tool);
      }
    }
    expect(streamed.sort()).toEqual(expectedTools);
    expect(spy.params("thread/resume").map((r) => r.dynamicToolRegistrations)).toEqual([
      [{ name: "lookup" }, { namespace: "south", name: "lookup" }],
    ]);

    const expected = {
      "first-flat": "flat",
      "first-north": "north",
      "first-south": "south",
      "next-flat": "flat",
      "next-north": "Tool failed",
      "next-south": "updated",
    };
    for (const [callId, output] of Object.entries(expected)) {
      expect(proxy.requests.at(-1)!.json.input).toContainEqual(
        expect.objectContaining({ type: "function_call_output", call_id: callId, output }),
      );
    }
  } finally {
    await thread.close();
    spy.restore();
    cleanup();
    await proxy.close();
  }
}, 25000);

it("rejects ambiguous registrations and deferred functions without a namespace", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const thread = client.startThread({ model: "fixture" });
  const namespace = { name: "store", description: "Store inventory." };
  const tool = { ...lookup, namespace, execute: () => "unused" };
  try {
    await expect(thread.run("Duplicate", { tools: [tool, tool] })).rejects.toThrow(
      "Duplicate tool name",
    );
    await expect(
      thread.run("Conflict", {
        tools: [
          tool,
          { ...tool, name: "count", namespace: { ...namespace, description: "Other." } },
        ],
      }),
    ).rejects.toThrow("Conflicting descriptions");
    await expect(
      thread.run("No namespace", {
        tools: [{ ...tool, namespace: undefined, deferLoading: true }],
      }),
    ).rejects.toThrow("requires a namespace");
    await expect(
      thread.run("Empty namespace", {
        tools: [{ ...tool, namespace: { ...namespace, name: "" } }],
      }),
    ).rejects.toThrow("requires a namespace");
    expect(thread.id).toBeNull();
    expect(proxy.requests).toHaveLength(0);
  } finally {
    cleanup();
    await proxy.close();
  }
});

it("steers a running lookup without starting a new turn or steering its follow-up", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [direct, done, done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const thread = client.startThread({ model: "fixture" });
  try {
    const handles: ActiveTurn[] = [];
    const signal = AbortSignal.timeout(15000);
    const correction = "Include the quantity in boxes of six.";
    const answer = await thread.run("Look up the quantity", {
      signal,
      onTurnStarted: (handle) => handles.push(handle),
      tools: [
        {
          ...lookup,
          async execute() {
            // App Server cannot finish the tool call until the host replies.
            await handles[0]!.steer(correction);
            return "42";
          },
        },
      ],
    });
    expect(answer.finalResponse).toBe("Done");
    expect(handles).toHaveLength(1);
    expect(handles[0]!.threadId).toBe(thread.id);
    expect(proxy.requests).toHaveLength(2);
    expect(proxy.requests[1]!.json.input).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ type: "function_call_output", call_id: "direct", output: "42" }),
        expect.objectContaining({
          role: "user",
          content: [{ type: "input_text", text: correction }],
        }),
      ]),
    );

    const { events } = await thread.runStreamed("Check the answer", {
      signal,
      onTurnStarted: (handle) => handles.push(handle),
    });
    const types = [];
    for await (const event of events) types.push(event.type);
    expect(types.at(-1)).toBe("turn.completed");
    expect(handles).toHaveLength(2);
    expect(handles[1]!.threadId).toBe(thread.id);
    expect(handles[1]!.turnId).not.toBe(handles[0]!.turnId);
    await expect(handles[0]!.steer("Too late")).rejects.toThrow("no longer active");
    expect(proxy.requests).toHaveLength(3);
  } finally {
    await thread.close();
    cleanup();
    await proxy.close();
  }
}, 20000);

const instructions = {
  baseInstructions: "Look up the requested value.",
  developerInstructions: "Return just the number.",
};

it.each([undefined, true])(
  "accepts only text corrections during an isolated job (preserveInputOrder: %s)",
  async (preserveInputOrder) => {
    const proxy = await startResponsesTestProxy({ responseBodies: [direct, done] });
    const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
    try {
      const job = client.startThread({ model: "fixture", isolatedDynamicTools: instructions });
      let active!: ActiveTurn;
      let imageError: unknown;
      const correction = "Report the quantity in pairs.";
      await job.run("Look up the quantity", {
        signal: AbortSignal.timeout(15000),
        preserveInputOrder,
        onTurnStarted(turn) {
          active = turn;
        },
        tools: [
          {
            ...lookup,
            async execute() {
              const image = active.steer([{ type: "local_image", path: "chart.png" }]);
              imageError = await image.catch((error) => error);
              await active.steer(correction);
              return "42";
            },
          },
        ],
      });
      expect(imageError).toMatchObject({ message: "isolatedDynamicTools requires text input" });
      expect(proxy.requests[1]!.json.input).toContainEqual(
        expect.objectContaining({
          role: "user",
          content: [{ type: "input_text", text: correction }],
        }),
      );
    } finally {
      cleanup();
      await proxy.close();
    }
  },
  20000,
);

it("runs only the app tool with explicit instructions in a fresh temporary thread", async () => {
  await writeFile(path.join(process.env.CODEX_HOME!, "AGENTS.md"), "Ambient home instructions");
  const proxy = await startResponsesTestProxy({ responseBodies: [direct, done] });
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    config: {
      features: { code_mode: true },
      developer_instructions: "Ambient developer instructions",
    },
  });
  const spy = appServerSpy();
  try {
    const options = { model: "fixture", isolatedDynamicTools: { ...instructions } };
    const thread = client.startThread(options);
    options.isolatedDynamicTools.baseInstructions = "Changed";
    const signal = AbortSignal.timeout(30000);
    // Registration must use the same namespace value that passed the isolation check.
    const namespaces = [undefined, { name: "other", description: "Changed" }];
    const tools = [
      {
        ...lookup,
        get namespace() {
          return namespaces.shift();
        },
        execute: () => "42",
      },
    ];
    const pending = thread.run("Look up first", { tools, signal });
    await expect(thread.run("Concurrent run", { tools })).rejects.toThrow("Start a new thread");
    expect((await pending).finalResponse).toBe("Done");
    expect(spy.params("thread/start")).toEqual([
      expect.objectContaining({
        ...instructions,
        ephemeral: true,
        environments: [],
        isolatedDynamicTools: true,
      }),
    ]);
    expect(proxy.requests).toHaveLength(2);
    for (const { json, body } of proxy.requests) {
      expect(json).toMatchObject({ tools: [{ type: "function", name: "lookup" }] });
      expect(body).not.toMatch(/Ambient|<environment_context>/);
    }
    const developer = proxy.requests[0]!.json.input.filter(
      (item) => item.role === "developer",
    ).flatMap((item) => item.content?.map((part) => part.text));
    expect(developer).toEqual([instructions.baseInstructions, instructions.developerInstructions]);
    expect(proxy.requests[1]!.json.input).toContainEqual(
      expect.objectContaining({ type: "function_call_output", call_id: "direct", output: "42" }),
    );
    const { events } = await thread.runStreamed("Follow up", { tools });
    await expect(events.next()).rejects.toThrow("Start a new thread");
    expect(spy.children).toHaveLength(1);
    await expect(client.resumeThread(thread.id!).run("Resume", { signal })).rejects.toThrow(
      /thread\/(?:read|resume)/,
    );
    expect(spy.params("turn/start")).toHaveLength(1);
  } finally {
    spy.restore();
    cleanup();
    await proxy.close();
  }
}, 40000);

it("repairs locally without replaying or expanding an isolated tool call", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [direct, done] });
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    toolConcurrency: "read-write",
  });
  const spy = appServerSpy();
  try {
    const thread = client.startThread({ model: "fixture", isolatedDynamicTools: instructions });
    const calls: string[] = [];
    const tools = [
      {
        ...lookup,
        execute() {
          calls.push("lookup");
          return "42";
        },
      },
    ];
    const result = await thread.run("Look up first", {
      tools,
      outputSchema: { type: "number" },
      parseOutput(value) {
        if (typeof value !== "number") throw new Error("Expected a number");
        return value;
      },
      get repairOutput() {
        tools.push({ ...lookup, name: "extra", execute: () => "extra" });
        return (text: string) => {
          calls.push(text);
          return "42";
        };
      },
    });
    expect(result.finalResponse).toBe("Done");
    expect(result.output).toEqual({ ok: true, value: 42, repaired: true });
    expect(calls).toEqual(["lookup", "Done"]);
    expect(spy.params("turn/start")).toHaveLength(1);
    expect(proxy.requests).toHaveLength(2);
    for (const { json } of proxy.requests) {
      expect(json).toMatchObject({ tools: [{ type: "function", name: "lookup" }] });
    }
  } finally {
    spy.restore();
    cleanup();
    await proxy.close();
  }
});

it("rejects missing instructions, resume and conflicting inputs before launching the CLI", async () => {
  const { client, cleanup } = createTestClient();
  const spy = appServerSpy();
  try {
    const options = { model: "fixture", isolatedDynamicTools: instructions };
    const tools = [{ ...lookup, execute: () => "ok" }];
    // A missing ID from JavaScript must not fall back to starting an isolated job.
    for (const id of ["unmatched title", undefined, null]) {
      expect(() => client.resumeThread(id!, options)).toThrow("resumeThread");
    }
    for (const name of ["baseInstructions", "developerInstructions"]) {
      for (const value of [undefined, "  ", 42]) {
        expect(() =>
          client.startThread({ isolatedDynamicTools: { ...instructions, [name]: value } }),
        ).toThrow(name);
      }
    }
    await expect(client.startThread(options).run("Hello")).rejects.toThrow("at least one app tool");
    await expect(
      client.startThread(options).run([{ type: "local_image", path: "file.png" }], { tools }),
    ).rejects.toThrow("text input");
    const imageJob = client.startThread(options);
    imageJob.queueContext("Describe the diagram.");
    await expect(
      imageJob.run([{ type: "local_image", path: "diagram.png" }], {
        tools,
        preserveInputOrder: true,
      }),
    ).rejects.toThrow("text input");
    const job = client.startThread(options);
    const unavailableTools = {
      get tools(): never {
        throw new Error("Tool catalog unavailable");
      },
    };
    await expect(job.run("Hello", unavailableTools)).rejects.toThrow("Tool catalog unavailable");
    await expect(job.run("Retry", unavailableTools)).rejects.toThrow("Start a new thread");
    const namespace = { name: "warehouse", description: "Check inventory." };
    for (const extra of [
      { namespace },
      { namespace, deferLoading: true },
      { deferLoading: true },
    ]) {
      const stock = { ...lookup, name: "stock", ...extra, execute: () => "ok" };
      await expect(
        client.startThread(options).run("Hello", { tools: [...tools, stock] }),
      ).rejects.toThrow("isolatedDynamicTools does not support namespaces or deferred functions");
    }
    for (const conflict of [
      { additionalDirectories: ["extra"] },
      { networkAccessEnabled: true },
      { webSearchEnabled: true },
      { webSearchMode: "cached" as const },
      { sandboxMode: "danger-full-access" as const },
    ]) {
      const thread = client.startThread({ ...options, ...conflict });
      await expect(thread.run("Hello", { tools })).rejects.toThrow("isolatedDynamicTools");
    }
    expect(spy.children).toHaveLength(0);
  } finally {
    spy.restore();
    cleanup();
  }
});

function testModels() {
  return ["code_mode", "code_mode_only", "direct"].map((mode) => ({
    slug: mode === "direct" ? "code_mode-direct" : mode,
    display_name: mode,
    base_instructions: "Answer the user.",
    supported_reasoning_levels: [],
    shell_type: "shell_command",
    visibility: "list",
    supported_in_api: true,
    priority: 1,
    support_verbosity: false,
    truncation_policy: { mode: "tokens", limit: 10000 },
    experimental_supported_tools: [],
    supports_search_tool: mode === "direct",
    tool_mode: mode,
  }));
}

async function modelCatalog() {
  const catalog = path.join(process.env.CODEX_HOME!, "catalog.json");
  await writeFile(catalog, JSON.stringify({ models: testModels() }));
  return catalog;
}

const appServerOnly = process.platform === "win32" ? [] : ["bundled without debug"];

async function launcher(mode: string) {
  if (!appServerOnly.includes(mode)) return {};
  const wrapper = path.join(process.env.CODEX_HOME!, "wrapper");
  await writeFile(wrapper, '#!/bin/sh\n[ "$1" = app-server ] && exec "$TEST_CODEX" "$@"\n', {
    mode: 0o755,
  });
  return { codexPathOverride: wrapper, env: { TEST_CODEX: codexExecPath } };
}

it.each([
  "feature",
  "code_mode",
  "code_mode_only",
  "vendor/code_mode-v2",
  "remote",
  "bundled",
  "remote without cache",
  ...appServerOnly,
])(
  "keeps a value stored after a text-only turn with Code Mode selected by %s",
  async (mode) => {
    const cell = (id: string, input: string) =>
      sse(
        responseStarted(id),
        {
          type: "response.output_item.done",
          item: { type: "custom_tool_call", call_id: id, name: "exec", input },
        },
        responseCompleted(id),
      );
    const store = cell("save", 'store("key", "violet")');
    const read = cell("read", 'text("got=" + load("key"))');
    const remote = mode.startsWith("remote");
    let model = remote ? "remote" : mode;
    if (mode.startsWith("bundled")) {
      const catalog = execFileSync(codexExecPath, ["debug", "models", "--bundled"], {
        encoding: "utf8",
        maxBuffer: 8 * 1024 * 1024,
      });
      const selected = JSON.parse(catalog).models.find(
        ({ tool_mode }: { tool_mode?: string }) =>
          tool_mode === "code_mode_only" || tool_mode === "code_mode",
      );
      if (!selected) throw new Error("Expected a CLI with a bundled Code Mode model");
      model = selected.slug;
      // A stale remote entry must not override the bundled model.
      await writeFile(
        path.join(process.env.CODEX_HOME!, "models_cache.json"),
        JSON.stringify({ fetched_at: new Date(), models: [{ slug: model, tool_mode: "direct" }] }),
      );
    }
    if (mode === "remote without cache") {
      // Block cache writes even when running as root.
      await mkdir(path.join(process.env.CODEX_HOME!, "models_cache.json"));
    }
    const proxy = await startResponsesTestProxy({
      responseBodies: [done, store, done, read, done],
      models: remote ? [{ ...testModels()[0], slug: model }] : undefined,
    });
    const config: CodexConfigObject = {};
    if (remote) config["model_providers.mock.model_catalog_url"] = proxy.url + "/models";
    else if (mode === "feature") config.features = { code_mode_only: true };
    else if (!mode.startsWith("bundled")) config.model_catalog_json = await modelCatalog();
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      config,
      ...(await launcher(mode)),
    });
    const thread = client.startThread({ model });
    try {
      await thread.run("Hello");
      await thread.run("Save the value");
      await thread.run("Read it back");
      expect(proxy.requests.at(-1)!.json.input).toContainEqual(
        expect.objectContaining({
          call_id: "read",
          output: expect.arrayContaining([{ type: "input_text", text: "got=violet" }]),
        }),
      );
    } finally {
      await thread.close();
      cleanup();
      await proxy.close();
    }
  },
  15000,
);

it.each(["direct override", "expired cache", "remote", "warm cache", ...appServerOnly])(
  "closes a resumed server using direct tools (%s)",
  async (source) => {
    const model = "code_mode-direct-v2";
    if (source === "expired cache") {
      await writeFile(
        path.join(process.env.CODEX_HOME!, "models_cache.json"),
        JSON.stringify({ fetched_at: new Date(0), models: [{ ...testModels()[1], slug: model }] }),
      );
    }
    const options = {
      responseBodies: [done, done],
      models:
        source === "remote" || source === "warm cache"
          ? [{ ...testModels()[2], slug: model, base_instructions: "Use direct tools." }]
          : undefined,
    };
    const proxy = await startResponsesTestProxy(options);
    const config: CodexConfigObject = {};
    if (options.models) config["model_providers.mock.model_catalog_url"] = proxy.url + "/models";
    else if (source !== "expired cache") {
      config.model_catalog_json = await modelCatalog();
      config.features = { code_mode_only: true };
    }
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      ...(await launcher(source)),
      config,
    });
    const spy = appServerSpy();
    const thread = client.startThread({ model });
    try {
      await thread.run("Hello");
      // A 404 on the background refresh leaves the server's own warm entry in use.
      if (source === "warm cache") options.models = undefined;
      await thread.run("Continue");
      if (source === "warm cache") expect(proxy.requests[1]!.body).toContain("Use direct tools.");
      expect(spy.children).toHaveLength(2);
      expect(spy.children[1]!.stdin!.writableEnded).toBe(true);
    } finally {
      await thread.close();
      spy.restore();
      cleanup();
      await proxy.close();
    }
  },
);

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

it("waits for a cancelled direct write before sharing reads in Code Mode", async () => {
  const nested = sse(
    responseStarted("r2"),
    {
      type: "response.output_item.done",
      item: {
        type: "custom_tool_call",
        call_id: "outer",
        name: "exec",
        input: `const pair = await Promise.all([
          tools.lookup({key: "left"}), tools.lookup({key: "right"})
        ]); text(pair.join("/"));`,
      },
    },
    responseCompleted("r2"),
  );
  const proxy = await startResponsesTestProxy({ responseBodies: [direct, nested, done] });
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    config: { features: { code_mode: true } },
    toolConcurrency: "read-write",
  });
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 10000);
  let finishWrite: () => void;
  const write = new Promise<void>((resolve) => (finishWrite = resolve));
  let value = "before";
  const writer = client.startThread({ model: "fixture" });
  const reader = client.startThread({ model: "fixture" });
  try {
    const interrupted = writer.run("Update the value", {
      signal: controller.signal,
      tools: [
        {
          ...lookup,
          async execute() {
            controller.abort();
            await write;
            value = "after";
            throw new Error("private host details");
          },
        },
      ],
    });
    await expect(interrupted).rejects.toMatchObject({ name: "AbortError" });

    let releaseReads: () => void;
    const bothReading = new Promise<void>((resolve) => (releaseReads = resolve));
    const reads: string[] = [];
    const { events } = await reader.runStreamed("Read both", {
      signal: AbortSignal.timeout(10000),
      tools: [
        {
          ...lookup,
          readOnly: true,
          async execute(args) {
            const result = value + "-" + (args as { key: string }).key;
            reads.push(result);
            if (reads.length === 2) releaseReads();
            await bothReading;
            return result;
          },
        },
      ],
    });
    let requested = 0;
    for await (const event of events) {
      if (
        event.type === "item.started" &&
        event.item.type === "tool_call" &&
        event.item.tool === "lookup"
      ) {
        if (++requested === 2) finishWrite!();
      }
    }
    expect(reads.sort()).toEqual(["after-left", "after-right"]);
    expect(proxy.requests.at(-1)!.json.input).toContainEqual(
      expect.objectContaining({
        type: "custom_tool_call_output",
        call_id: "outer",
        output: expect.arrayContaining([{ type: "input_text", text: "after-left/after-right" }]),
      }),
    );
  } finally {
    finishWrite!();
    clearTimeout(timer);
    await writer.close();
    await reader.close();
    cleanup();
    await proxy.close();
  }
}, 25000);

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
  const thread = client.startThread({ model: "fixture" });
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 10000);
  try {
    let callbackSignal: AbortSignal | undefined;
    let active!: ActiveTurn;
    let steering: Promise<unknown> | undefined;
    const answer = thread.run("Run the lookup", {
      signal: controller.signal,
      onTurnStarted(turn) {
        active = turn;
      },
      tools: [
        {
          ...lookup,
          execute(_args, { signal }) {
            callbackSignal = signal;
            return new Promise<string>((resolve) => {
              signal.addEventListener("abort", () => resolve("cancelled"), { once: true });
              steering = active.steer("Check the next key").catch((error) => error);
              controller.abort();
            });
          },
        },
      ],
    });
    await expect(answer).rejects.toMatchObject({ name: "AbortError" });
    await expect(steering).resolves.toMatchObject({ name: "AbortError" });
    await expect(active.steer("Too late")).rejects.toThrow("no longer active");
    expect(callbackSignal?.aborted).toBe(true);
    expect(proxy.requests).toHaveLength(1);
    const followUp = await thread.run("Continue", { signal: AbortSignal.timeout(10000) });
    expect(followUp.finalResponse).toBe("Done");
    expect(thread.id).toBe(active.threadId);
  } finally {
    clearTimeout(timer);
    await thread.close();
    cleanup();
    await proxy.close();
  }
}, 25000);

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
