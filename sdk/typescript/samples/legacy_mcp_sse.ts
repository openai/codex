#!/usr/bin/env node

import { Codex, legacyMcpSse } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const url = process.env.MCP_SSE_URL;
if (!url) throw new Error("Set MCP_SSE_URL to your legacy MCP server's SSE endpoint");

const legacy = legacyMcpSse({
  url,
  bearerTokenEnvVar: "MCP_SSE_TOKEN",
});
const codex = new Codex({
  codexPathOverride: codexPathOverride(),
  config: { mcp_servers: { legacy: { ...legacy, required: true } } },
});
const turn = await codex.startThread().run("List the tools available from the legacy MCP server.");
console.log(turn.finalResponse);
