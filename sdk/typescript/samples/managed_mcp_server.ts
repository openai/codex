#!/usr/bin/env node

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { CallToolResultSchema } from "@modelcontextprotocol/sdk/types.js";
import { ManagedMcpServer } from "@openai/codex-sdk";

// Use in-memory transports on both sides so the example runs offline.
async function connect(server: McpServer) {
  const client = new Client({ name: "example", version: "1" });
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  await server.connect(serverTransport);
  try {
    await client.connect(clientTransport);
    return client;
  } catch (error) {
    await server.close();
    throw error;
  }
}

let generation = 0;
const managed = new ManagedMcpServer(async () => {
  const id = ++generation;
  const upstream = new McpServer({ name: "upstream", version: "1" });
  upstream.registerTool("identify", {}, () => ({
    content: [{ type: "text", text: `Connection ${id}` }],
  }));
  return connect(upstream);
});

// Keep the relay connected and its tool list stable across upstream changes.
const relay = new McpServer({ name: "relay", version: "1" });
relay.registerTool("identify", {}, async () => {
  try {
    return CallToolResultSchema.parse(await managed.callTool({ name: "identify" }));
  } catch {
    return { isError: true, content: [{ type: "text", text: "Tool unavailable" }] };
  }
});

const caller = await connect(relay);
async function identify() {
  const result = await caller.callTool({ name: "identify" });
  console.log(result.content);
}

try {
  await managed.enable();
  await identify(); // Connection 1
  await managed.reconnect();
  await identify(); // Connection 2
  await managed.disable();
  await identify(); // Tool unavailable
  await managed.enable();
  await identify(); // Connection 3
} finally {
  await Promise.all([caller.close(), managed.disable()]);
}
