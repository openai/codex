#!/usr/bin/env node

import { Codex, type FunctionTool } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const quantity: FunctionTool = {
  namespace: { name: "warehouse", description: "Check inventory and stock levels." },
  name: "quantity",
  description: "Return the number of bolts or washers in stock.",
  deferLoading: true,
  inputSchema: {
    type: "object",
    properties: { item: { type: "string", enum: ["bolts", "washers"] } },
    required: ["item"],
    additionalProperties: false,
  },
  execute(args, { signal }) {
    signal.throwIfAborted();
    if (args && typeof args === "object" && "item" in args) {
      if (args.item === "bolts") return "21";
      if (args.item === "washers") return "42";
    }
    throw new Error("Unknown item");
  },
};

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();
try {
  const result = await thread.run("Use the warehouse tools to check how many bolts are in stock.", {
    tools: [quantity],
    signal: AbortSignal.timeout(60_000),
  });
  console.log(result.finalResponse);
} finally {
  await thread.close();
}
