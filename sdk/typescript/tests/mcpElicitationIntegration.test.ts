import path from "node:path";

import { appServerSpy } from "./appServerSpy";
import { expect, it } from "@jest/globals";

import type { McpElicitationRequest, ThreadItem } from "../src";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

function decisions(items: ThreadItem[]) {
  const result = items.find((item) => item.type === "mcp_tool_call");
  expect(result).toMatchObject({ status: "completed", server: "meetings" });
  const first = result?.result?.content[0];
  return first?.type === "text" ? JSON.parse(first.text) : undefined;
}

it("answers MCP prompts through App Server and requires a fresh handler on resume", async () => {
  const ask = sse(
    responseStarted("ask"),
    {
      type: "response.output_item.done",
      item: {
        type: "function_call",
        namespace: "mcp__meetings",
        name: "preview",
        call_id: "preview",
        arguments: "{}",
      },
    },
    responseCompleted("ask"),
  );
  const done = sse(responseStarted("done"), assistantMessage("Done"), responseCompleted("done"));
  const responseBodies = [ask, done, ask, done, ask, done];
  const proxy = await startResponsesTestProxy({ responseBodies });
  const home = process.env.CODEX_HOME!;
  const args = [path.resolve("samples/meeting_server.mjs")];
  const meetings = { command: process.execPath, args, required: true };
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    inheritEnv: false,
    env: { HOME: home, CODEX_HOME: home, PATH: process.env.PATH ?? "" },
    config: { mcp_servers: { meetings } },
  });
  const spy = appServerSpy();
  const settings = { model: "fixture", approvalPolicy: "on-request" } as const;
  const thread = client.startThread(settings);
  let resumed = thread;
  try {
    const signal = AbortSignal.timeout(60000);
    const prompts: McpElicitationRequest[] = [];
    const first = await thread.run("Preview the meeting.", {
      signal,
      onMcpElicitation(request) {
        prompts.push(request);
        if (request.mode === "url") return { action: "decline" };
        return { action: "accept", content: { zone: "UTC" } };
      },
    });
    expect(prompts).toMatchObject([
      { mode: "form", threadId: thread.id, serverName: "meetings" },
      { mode: "url", threadId: thread.id, elicitationId: "preview" },
    ]);
    expect(decisions(first.items)).toEqual({ form: "accept", zone: "UTC", link: "decline" });

    // Resume on the server retained after the first MCP call.
    resumed = client.resumeThread(thread.id!, settings);
    const { events } = await resumed.runStreamed("Try again.", {
      signal,
      async onMcpElicitation(request) {
        return { action: request.mode === "form" ? "decline" : "accept" };
      },
    });
    const items: ThreadItem[] = [];
    for await (const event of events) if (event.type === "item.completed") items.push(event.item);
    expect(decisions(items)).toEqual({ form: "decline", link: "accept" });
    expect(spy.params("thread/resume")).toHaveLength(0);

    // A fresh process also needs an explicit handler.
    await resumed.close();
    const last = await resumed.run("Once more.", { signal });
    expect(decisions(last.items)).toEqual({ form: "cancel", link: "cancel" });
    expect(spy.params("thread/resume")).toHaveLength(1);
  } finally {
    await resumed.close();
    if (resumed !== thread) await thread.close();
    spy.restore();
    cleanup();
    await proxy.close();
  }
}, 65000);
