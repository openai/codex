#!/usr/bin/env node

import { Codex, type FunctionTool } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const quantity: FunctionTool = {
  name: "quantity",
  description: "Look up the available quantity of an inventory item.",
  inputSchema: {
    type: "object",
    properties: { item: { type: "string", enum: ["bolts", "nuts"] } },
    required: ["item"],
    additionalProperties: false,
  },
  execute(args) {
    if (args && typeof args === "object" && "item" in args) {
      if (args.item === "bolts") return "21";
      if (args.item === "nuts") return "34";
    }
    throw new Error("Unknown inventory item");
  },
};

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const job = codex.startThread({
  isolatedDynamicTools: {
    baseInstructions: "Answer inventory questions using the quantity function.",
    developerInstructions: "Report the available quantity in one sentence.",
  },
});
const result = await job.run("How many bolts are available?", {
  tools: [quantity],
  signal: AbortSignal.timeout(60_000),
});
console.log(result.finalResponse);
