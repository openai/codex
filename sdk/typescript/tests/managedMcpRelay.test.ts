import { once } from "node:events";
import { createServer } from "node:http";

import { expect, it } from "@jest/globals";
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { StreamableHTTPServerTransport } from "@modelcontextprotocol/sdk/server/streamableHttp.js";

import { ManagedMcpServer } from "../src/index";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

it("routes calls to a replacement behind the same MCP endpoint during a turn", async () => {
  let generation = 0;
  const managed = new ManagedMcpServer(async () => {
    const id = ++generation;
    return { callTool: async () => `connection ${id}`, close: async () => {} };
  });

  const relay = createServer((req, res) => {
    if (req.method !== "POST") {
      res.writeHead(405).end();
      return;
    }
    const server = new McpServer({ name: "relay", version: "1" });
    server.registerTool("identify", { annotations: { readOnlyHint: true } }, async () => {
      const text = await managed.callTool({ name: "identify" });
      if (generation === 1) {
        await managed.reconnect();
      }
      return { content: [{ type: "text", text }] };
    });
    const transport = new StreamableHTTPServerTransport({
      sessionIdGenerator: undefined,
      enableJsonResponse: true,
    });
    res.on("close", () => void server.close());
    server
      .connect(transport)
      .then(() => transport.handleRequest(req, res))
      .catch(() => res.destroy());
  });

  const proxy = await startResponsesTestProxy({
    responseBodies: [
      ...["first", "second"].map((id) =>
        sse(
          responseStarted(id),
          {
            type: "response.output_item.done",
            item: {
              type: "function_call",
              namespace: "mcp__relay",
              name: "identify",
              arguments: "{}",
              call_id: id,
            },
          },
          responseCompleted(id),
        ),
      ),
      sse(responseStarted(), assistantMessage("Done"), responseCompleted()),
    ],
  });
  try {
    await managed.enable();
    relay.listen(0, "127.0.0.1");
    await once(relay, "listening");
    const address = relay.address();
    if (!address || typeof address === "string") throw new Error("No MCP relay address");
    // Keep both local endpoints independent of ambient proxy settings.
    const home = process.env.CODEX_HOME!;
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      inheritEnv: false,
      env: { CODEX_HOME: home, HOME: home },
      config: {
        mcp_servers: { relay: { required: true, url: `http://127.0.0.1:${address.port}/mcp` } },
      },
    });
    const turn = await client
      .startThread({ approvalPolicy: "never", workingDirectory: home, skipGitRepoCheck: true })
      .run("Identify twice")
      .finally(cleanup);
    expect(
      turn.items
        .filter((item) => item.type === "mcp_tool_call")
        .map((item) => item.result?.content),
    ).toEqual([[{ type: "text", text: "connection 1" }], [{ type: "text", text: "connection 2" }]]);
  } finally {
    await new Promise<void>((resolve) => relay.close(() => resolve()));
    await Promise.all([managed.disable(), proxy.close()]);
  }
}, 30_000);
