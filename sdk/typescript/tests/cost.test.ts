import { describe, expect, it } from "@jest/globals";
import { estimateCost, type CostUsage, type Usage } from "../src/index";

const usage: Usage = {
  input_tokens: 100,
  cached_input_tokens: 20,
  cache_write_input_tokens: 10,
  output_tokens: 40,
  reasoning_output_tokens: 30,
};
const thread = {
  source: "turn",
  threadId: "parent",
  model: "a",
  before: "new",
  after: usage,
} as const;
const rates = () => ({ input: 2, cachedInput: 1, cacheWriteInput: 4, output: 5 });
const group = {
  model: "a",
  speed: null,
  reasoningEffort: null,
  inputTokens: 100n,
  cachedInputTokens: 20n,
  outputTokens: 40n,
};
const snapshot = { threadId: "parent", groups: [group] };
const account = {
  source: "account",
  threadId: "parent",
  before: snapshot,
  after: snapshot,
} as const;
const lag = { threadId: "parent", model: null, reason: "snapshot_lag" };

describe("estimateCost", () => {
  it("subtracts prior usage and charges each token once", () => {
    const after = {
      ...usage,
      input_tokens: 200,
      cached_input_tokens: 40,
      cache_write_input_tokens: 20,
      output_tokens: 80,
      reasoning_output_tokens: 60,
    };
    expect(estimateCost({ thread: { ...thread, before: usage, after }, rates })).toEqual({
      estimatedUsd: 0.0004,
      byModel: { a: 0.0004 },
      byThread: { parent: 0.0004 },
      warnings: [],
    });
  });

  it("combines distinct children by model while keeping parent usage separate", () => {
    const id = "019fc8ab-1fb2-7000-8000-000000000123";
    const compact = id.replaceAll("-", "").toUpperCase();
    const child = { ...thread, threadId: id, disjoint: true };
    expect(
      estimateCost({
        thread,
        rates,
        subagents: [
          child,
          { ...child, threadId: compact },
          { ...child, threadId: "other", disjoint: false },
          { ...child, threadId: "parent" },
          { ...child, threadId: "missing", after: null },
        ],
      }),
    ).toEqual({
      estimatedUsd: 0.0008,
      byModel: { a: 0.0008 },
      byThread: { parent: 0.0004, [id]: 0.0004 },
      warnings: [
        { threadId: compact, model: null, reason: "overlap" },
        { threadId: "other", model: null, reason: "overlap" },
        { threadId: "parent", model: null, reason: "overlap" },
        { threadId: "missing", model: null, reason: "missing_usage" },
      ],
    });
  });

  it("matches snapshot groups across reordering and prices only growth, including new child models", () => {
    const fast = { ...group, speed: "fast" };
    const before = { ...snapshot, groups: [group, fast] };
    const after = { ...snapshot, groups: [{ ...fast, inputTokens: 110 }, group] };
    const child = {
      threadId: "child",
      groups: [
        { ...group, model: "b" },
        { ...group, model: "c" },
      ],
    };
    expect(
      estimateCost({
        thread: { ...account, before, after },
        subagents: [{ ...account, threadId: "child", before: "new", after: child, disjoint: true }],
        rates: ({ model, speed }) =>
          model === "c" ? undefined : { ...rates(), input: speed === "fast" ? 8 : 2 },
      }),
    ).toEqual({
      estimatedUsd: 0.00046,
      byModel: { a: 0.00008, b: 0.00038 },
      byThread: { parent: 0.00008, child: 0.00038 },
      warnings: [
        lag,
        { ...lag, threadId: "child" },
        { reason: "missing_rate", threadId: "child", model: "c" },
      ],
    });
  });

  it("does not count usage reassigned between groups as new spending", () => {
    const after = {
      ...snapshot,
      groups: [
        { ...group, model: "b", inputTokens: 50, cachedInputTokens: 0, outputTokens: 0 },
        { ...group, inputTokens: 50 },
      ],
    };
    expect(estimateCost({ thread: { ...account, after }, rates })).toEqual({
      estimatedUsd: null,
      byThread: {},
      byModel: {},
      warnings: [lag, { ...lag, reason: "invalid_usage" }],
    });
  });

  it.each([5, 41, 51, NaN])("rejects inconsistent reasoning usage %s", (reasoning) => {
    const after = { ...usage, output_tokens: 50, reasoning_output_tokens: reasoning };
    expect(estimateCost({ thread: { ...thread, before: usage, after }, rates })).toEqual({
      estimatedUsd: null,
      byThread: {},
      byModel: {},
      warnings: [{ threadId: "parent", model: null, reason: "invalid_usage" }],
    });
  });

  it.each<[CostUsage, string]>([
    [{ ...thread, before: null }, "missing_usage"],
    [{ ...thread, model: null }, "missing_model"],
    [{ ...thread, before: usage, after: { ...usage, output_tokens: 10 } }, "invalid_usage"],
    [{ ...thread, after: { ...usage, cached_input_tokens: 95 } }, "invalid_usage"],
    [{ ...account, after: undefined }, "missing_usage"],
    [account, "missing_usage"],
    [{ ...account, before: { ...snapshot, groups: [] } }, "missing_usage"],
    [{ ...account, before: { ...snapshot, threadId: "other" } }, "invalid_usage"],
    [{ ...account, after: { ...snapshot, groups: [group, group] } }, "invalid_usage"],
    [{ ...account, after: { ...snapshot, groups: [{ ...group, model: "b" }] } }, "invalid_usage"],
    [
      { ...account, after: { ...snapshot, groups: [{ ...group, outputTokens: null }] } },
      "invalid_usage",
    ],
    [
      { ...account, after: { ...snapshot, groups: [{ ...group, inputTokens: 2n ** 54n }] } },
      "invalid_usage",
    ],
  ])("doesn't price incomplete or ambiguous usage %#", (thread, reason) => {
    expect(estimateCost({ thread, rates })).toEqual({
      estimatedUsd: null,
      byThread: {},
      byModel: {},
      warnings: expect.arrayContaining([expect.objectContaining({ reason })]),
    });
  });

  it.each([undefined, NaN, -1, Infinity])("flags unusable write rate %s", (cacheWriteInput) => {
    expect(estimateCost({ thread, rates: () => ({ ...rates(), cacheWriteInput }) })).toEqual({
      estimatedUsd: null,
      byThread: {},
      byModel: {},
      warnings: [{ threadId: "parent", model: "a", reason: "missing_rate" }],
    });
  });
});
