#!/usr/bin/env node

import { setImmediate } from "node:timers/promises";

import { Codex, type FunctionTool } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

// Simulate an asynchronous inventory lookup with a local stock count.
let stock = 21;
function readStock(signal: AbortSignal) {
  return setImmediate(stock, { signal });
}

const inputSchema = { type: "object", properties: {}, additionalProperties: false };
const tools: FunctionTool[] = [
  {
    name: "quantity",
    description: "Read the number of bolts in stock.",
    inputSchema,
    readOnly: true,
    async execute(_, { signal }) {
      return String(await readStock(signal));
    },
  },
  {
    name: "reserve_one",
    description: "Reserve one bolt and return the remaining quantity.",
    inputSchema,
    async execute(_, { signal }) {
      const count = await readStock(signal);
      if (count < 1) return "Out of stock";
      signal.throwIfAborted();
      stock = count - 1;
      return String(stock);
    },
  },
];

const codex = new Codex({
  codexPathOverride: codexPathOverride(),
  toolConcurrency: "read-write",
});
const thread = codex.startThread({ sandboxMode: "read-only" });
try {
  const turn = await thread.run(
    "Check quantity twice, then call reserve_one once. Report the initial and remaining counts.",
    { tools, signal: AbortSignal.timeout(60000) },
  );
  console.log(turn.finalResponse);
} finally {
  await thread.close();
}
