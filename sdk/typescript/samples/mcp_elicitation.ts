#!/usr/bin/env node

import { createInterface } from "node:readline/promises";
import { fileURLToPath } from "node:url";

import { Codex } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const args = [fileURLToPath(new URL("./meeting_server.mjs", import.meta.url))];
const meetings = { command: process.execPath, args, required: true };
const codex = new Codex({
  codexPathOverride: codexPathOverride(),
  config: { mcp_servers: { meetings } },
});

const input = createInterface({ input: process.stdin, output: process.stdout });
const thread = codex.startThread({ approvalPolicy: "on-request" });
try {
  const turn = await thread.run("Use the meetings preview tool once.", {
    signal: AbortSignal.timeout(120_000),
    async onMcpElicitation(request, signal) {
      if (request.serverName !== "meetings") return { action: "decline" };
      if (request.mode === "form") {
        if (request.requestedSchema.properties.zone?.type !== "string")
          return { action: "decline" };
        const zone = await input.question("Share UTC or America/Chicago with meetings? ", {
          signal,
        });
        if (!zone) return { action: "cancel" };
        if (zone !== "UTC" && zone !== "America/Chicago") return { action: "decline" };
        return { action: "accept", content: { zone } };
      }
      if (request.url !== "https://example.com/preview") return { action: "decline" };
      const reply = await input.question("Accept the example.com preview link? [y/N] ", { signal });
      return { action: reply === "y" ? "accept" : "decline" };
    },
  });
  console.log(turn.finalResponse);
} finally {
  input.close();
  await thread.close();
}
