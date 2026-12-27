import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { once } from "node:events";
import http from "node:http";
import type { AddressInfo } from "node:net";

import { afterEach, beforeEach, describe, expect, it } from "@jest/globals";

import { legacyMcpSse } from "../src/index";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

describe("legacyMcpSse", () => {
  let server: http.Server;
  let url: string;
  let child: ChildProcessWithoutNullStreams | undefined;
  const bearerTokenEnvVar = "TEST_MCP_TOKEN";
  const env = { TEST_MCP_TOKEN: "fixture-token" };

  beforeEach(async () => {
    server = http.createServer();
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    url = `http://127.0.0.1:${(server.address() as AddressInfo).port}/sse`;
  });

  afterEach(() => {
    child?.kill();
    child = undefined;
    server.close();
    server.closeAllConnections();
  });

  function launch(variables: NodeJS.ProcessEnv = env) {
    const { command, args } = legacyMcpSse({ url, bearerTokenEnvVar });
    child = spawn(command, args, { env: variables });
    let stderr = "";
    child.stderr.on("data", (chunk) => (stderr += chunk));
    const done = once(child, "close").then(([code]) => ({ code, stderr }));
    return { input: child.stdin, done };
  }

  it("calls a tool via the CLI after a transient disconnect", async () => {
    const requests: (string | undefined)[][] = [];
    let stream: http.ServerResponse;
    server.on("request", async (req, res) => {
      const auth = req.headers.authorization;
      if (req.method === "GET") {
        requests.push([req.url, auth]);
        res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8" });
        if (requests.length === 1) return res.end(": disconnected\n\n");
        stream = res;
        res.write(": hello\r\nevent: endpoint\r\ndata: /messages?id=42\r\n\r\n");
        return;
      }
      let body = "";
      for await (const chunk of req) body += chunk;
      const { method, id, params } = JSON.parse(body);
      requests.push([req.url, auth, method]);
      res.writeHead(202).end();
      if (id === undefined) return;
      const tool = {
        name: "echo",
        inputSchema: { type: "object" },
        annotations: { readOnlyHint: true, openWorldHint: false, destructiveHint: false },
      };
      const results: Record<string, unknown> = {
        initialize: {
          protocolVersion: params?.protocolVersion,
          capabilities: { tools: {} },
          serverInfo: { name: "legacy", version: "1" },
        },
        "tools/list": { tools: [tool] },
        "tools/call": { content: [{ type: "text", text: "legacy result" }] },
      };
      const result = results[method];
      if (!result) {
        const error = { code: -32601, message: "Unknown method" };
        stream.write(`data: ${JSON.stringify({ jsonrpc: "2.0", id, error })}\n\n`);
        return;
      }
      stream.write(
        `event: message\ndata: {"jsonrpc":"2.0",\ndata: "id":${JSON.stringify(id)},"result":${JSON.stringify(result)}}\n\n`,
      );
    });
    const proxy = await startResponsesTestProxy({
      responseBodies: [
        sse(
          responseStarted("r1"),
          {
            type: "response.output_item.done",
            item: {
              type: "function_call",
              call_id: "call1",
              namespace: "mcp__legacy",
              name: "echo",
              arguments: "{}",
            },
          },
          responseCompleted("r1"),
        ),
        sse(responseStarted("r2"), assistantMessage("OK"), responseCompleted("r2")),
      ],
    });
    const legacy = legacyMcpSse({ url, bearerTokenEnvVar });
    expect(JSON.stringify(legacy)).not.toContain(env.TEST_MCP_TOKEN);
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      env,
      config: { mcp_servers: { legacy: { ...legacy, required: true } } },
    });
    try {
      const turn = await client.startThread().run("Call echo");
      expect(turn.items.find((item) => item.type === "mcp_tool_call")).toMatchObject({
        status: "completed",
        result: { content: [{ type: "text", text: "legacy result" }] },
      });
      const auth = "Bearer fixture-token";
      // Some CLI launchers start with legacy initialization directly.
      expect(requests.filter(([, , method]) => method !== "server/discover")).toEqual([
        ["/sse", auth],
        ["/sse", auth],
        ["/messages?id=42", auth, "initialize"],
        ["/messages?id=42", auth, "notifications/initialized"],
        ["/messages?id=42", auth, "tools/list"],
        ["/messages?id=42", auth, "tools/call"],
      ]);
    } finally {
      cleanup();
      await proxy.close();
    }
  }, 60000);

  it("keeps replies and cancellations moving during a pending POST and aborts on EOF", async () => {
    const { input, done } = launch();
    const [, stream] = await once(server, "request");
    const closed = [once(stream, "close")];
    stream.writeHead(200, { "content-type": "text/event-stream" });
    stream.write("event: endpoint\ndata: messages\n\n");
    const call = { jsonrpc: "2.0", method: "tools/call", id: 1 };
    const cancel = { jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId: 1 } };

    async function expectPost(message: object) {
      const request = once(server, "request");
      input.write(JSON.stringify(message) + "\n");
      const [req, res] = await request;
      closed.push(once(res, "close"));
      let body = "";
      for await (const chunk of req) body += chunk;
      expect(JSON.parse(body)).toEqual(message);
    }

    await expectPost(call);
    // A queued call and a reply to a server request may have the same ID.
    input.write(JSON.stringify({ ...call, id: 2 }) + "\n");
    await expectPost({ jsonrpc: "2.0", id: 2, result: {} });
    input.write(JSON.stringify({ ...cancel, params: { requestId: 2 } }) + "\n");
    await expectPost(cancel);
    input.end();
    expect(await done).toEqual({ code: 0, stderr: "" });
    await Promise.all(closed);
  });

  it("bypasses environment proxies and times out a missing POST acknowledgement", async () => {
    const proxy = http.createServer();
    let connections = 0;
    proxy.on("connection", (socket) => {
      connections++;
      socket.destroy();
    });
    proxy.listen(0, "127.0.0.1");
    await once(proxy, "listening");
    const proxyUrl = `http://127.0.0.1:${(proxy.address() as AddressInfo).port}`;
    try {
      const { input, done } = launch({ ...env, NODE_USE_ENV_PROXY: "1", HTTP_PROXY: proxyUrl });
      const [, stream] = await once(server, "request");
      stream.writeHead(200, { "content-type": "text/event-stream" });
      stream.write("event: endpoint\ndata: /messages\n\n");
      input.write('{"jsonrpc":"2.0","method":"tools/call","id":1}\n');
      const [req] = await once(server, "request");
      expect(req.url).toBe("/messages");
      // Leave the POST open even though the server already sent its result.
      stream.write('data: {"jsonrpc":"2.0","id":1,"result":{}}\n\n');
      expect((await done).code).toBe(1);
      expect(connections).toBe(0);
    } finally {
      proxy.close();
    }
  }, 30_000);

  it.each([
    ["GET redirect", ["/sse"]],
    ["POST redirect", ["/sse", "/messages"]],
    ["cross-origin endpoint", ["/sse"]],
    ["401", ["/sse"]],
    ["disconnect", ["/sse", "/messages"]],
    ["retry limit", ["/sse", "/sse", "/sse"]],
    ["missing token", []],
  ])("fails closed on %s", async (scenario, expected) => {
    const paths: string[] = [];
    server.on("request", (req, res) => {
      paths.push(req.url!);
      if (scenario === "401") return res.writeHead(401).end();
      if (scenario === "retry limit") return res.writeHead(503).end();
      if (scenario === "GET redirect" || (scenario === "POST redirect" && req.method === "POST")) {
        return res.writeHead(307, { Location: "/secret" }).end();
      }
      if (req.method === "POST") return res.writeHead(202).end();
      res.writeHead(200, { "content-type": "text/event-stream" });
      const target =
        scenario === "cross-origin endpoint" ? url.replace("127.0.0.1", "localhost") : "/messages";
      res.write(`event: endpoint\ndata: ${target}\n\n`);
      if (scenario === "disconnect") server.once("request", () => res.end());
    });
    const { input, done } = launch(scenario === "missing token" ? {} : env);
    input.write('{"jsonrpc":"2.0","method":"initialize","id":0}\n');
    expect(await done).toEqual({ code: 1, stderr: "Legacy MCP SSE connection failed\n" });
    expect(paths).toEqual(expected);
  });

  it.each([
    "http://example.org",
    "https://user:password@example.org",
    "https://example.org/?token=private",
    "file:///etc/passwd",
  ])("rejects unsafe server URL %s", (url) => {
    expect(() => legacyMcpSse({ url })).toThrow("MCP SSE URL");
  });
});
