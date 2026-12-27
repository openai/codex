#!/usr/bin/env node
import { estimateCost, type ModelRates, type ThreadUsageSnapshot } from "@openai/codex-sdk";

// Illustrative prices in USD per million tokens.
const prices = new Map<string, ModelRates>([
  ["large", { input: 5, cachedInput: 0.5, output: 20 }],
  ["small", { input: 1, cachedInput: 0.1, output: 4 }],
]);

// Example threadUsage fields from account/usage/read before and after a run.
function snapshot(threadId: string, model: string, inputTokens: number): ThreadUsageSnapshot {
  return {
    threadId,
    groups: [
      {
        model,
        speed: null,
        reasoningEffort: null,
        inputTokens,
        cachedInputTokens: 20,
        outputTokens: 50,
      },
    ],
  };
}

const estimate = estimateCost({
  thread: {
    source: "account",
    threadId: "parent",
    before: snapshot("parent", "large", 100),
    after: snapshot("parent", "large", 400),
  },
  subagents: [
    {
      source: "account",
      threadId: "worker",
      before: "new",
      after: snapshot("worker", "small", 200),
      disjoint: true, // This worker was created during the run and billed separately.
    },
  ],
  rates: ({ model }) => prices.get(model),
});

console.log(estimate);
