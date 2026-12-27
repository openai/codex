import type { Usage } from "./events";

/** USD per million tokens in each mutually exclusive category. */
export type ModelRates = {
  input: number;
  cachedInput: number;
  cacheWriteInput?: number;
  output: number;
};

type ModelGroup = { model: string | null; speed: string | null; reasoningEffort: string | null };
type Count = number | bigint | null;

/** The token counters from account/usage/read's threadUsage, in JSON or typed form. */
export type ThreadUsageSnapshot = {
  threadId: string;
  groups: readonly (ModelGroup & {
    inputTokens: Count;
    cachedInputTokens: Count;
    outputTokens: Count;
  })[];
};

/** One source per thread. Use "new" only when there is no prior usage. */
export type CostUsage = {
  threadId: string;
} & (
  | {
      source: "turn";
      /** The model known to have handled the entire interval. */
      model: string | null;
      before: Usage | "new" | null;
      after: Usage | null;
    }
  | {
      source: "account";
      before: ThreadUsageSnapshot | "new" | null | undefined;
      after: ThreadUsageSnapshot | null | undefined;
    }
);

export type CostEstimateOptions = {
  thread: CostUsage;
  /** Set disjoint only for usage verified to exclude all the other supplied threads. */
  subagents?: readonly (CostUsage & { disjoint: boolean })[];
  rates: (group: ModelGroup & { model: string }) => ModelRates | undefined;
};

export type CostEstimate = {
  /** Subtotal of priced usage only. Null when none could be priced. */
  estimatedUsd: number | null;
  byModel: Record<string, number>;
  byThread: Record<string, number>;
  warnings: {
    threadId: string;
    model: string | null;
    reason:
      | "missing_usage"
      | "invalid_usage"
      | "missing_model"
      | "missing_rate"
      | "overlap"
      | "snapshot_lag";
  }[];
};

type Group = ThreadUsageSnapshot["groups"][number] & { cacheWriteInputTokens?: Count };

function turnGroup(model: string | null, usage: Usage): Group {
  return {
    model,
    speed: null,
    reasoningEffort: null,
    inputTokens: usage.input_tokens,
    cachedInputTokens: usage.cached_input_tokens,
    cacheWriteInputTokens: usage.cache_write_input_tokens,
    outputTokens: usage.output_tokens,
  };
}

function validReasoningDelta(before: Usage | "new", after: Usage): boolean {
  const previous = before === "new" ? 0 : before.reasoning_output_tokens;
  const output = before === "new" ? 0 : before.output_tokens;
  const reasoning = after.reasoning_output_tokens;
  return (
    Number.isSafeInteger(previous) &&
    Number.isSafeInteger(reasoning) &&
    previous >= 0 &&
    previous <= output &&
    reasoning >= previous &&
    reasoning - previous <= after.output_tokens - output
  );
}

function threadKey(threadId: string): string {
  const id = threadId.trim().toLowerCase();
  const uuid = id.replace(/^urn:uuid:|^\{|\}$/g, "");
  return /^[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(uuid) ? uuid.replaceAll("-", "") : id;
}

function groupKey({ model, speed, reasoningEffort }: Group): string {
  return JSON.stringify([model, speed, reasoningEffort]);
}

const categories = ["input", "cachedInput", "cacheWriteInput", "output"] as const;

function tokens(group: Group) {
  const { inputTokens, cachedInputTokens, outputTokens, cacheWriteInputTokens = 0 } = group;
  const counters = [inputTokens, cachedInputTokens, outputTokens, cacheWriteInputTokens];
  if (counters.some((n) => n == null || !Number.isSafeInteger(Number(n)) || n < 0)) return null;

  // Cached reads and writes are part of input. Reasoning is already in output.
  const input = Number(inputTokens) - Number(cachedInputTokens) - Number(cacheWriteInputTokens);
  if (input < 0) return null;
  return {
    input,
    cachedInput: Number(cachedInputTokens),
    cacheWriteInput: Number(cacheWriteInputTokens),
    output: Number(outputTokens),
  };
}

// A disappearing or shrinking group can mean history was reassigned to
// another group. Validate the whole thread before pricing any of its growth.
function usageDeltas(start: readonly Group[], end: readonly Group[]) {
  const baseline = new Map(start.map((group) => [groupKey(group), group]));
  const seen = new Set<string>();
  if (baseline.size !== start.length) return null;

  const deltas: { group: Group; delta: Record<keyof ModelRates, number> }[] = [];
  for (const group of end) {
    const key = groupKey(group);
    if (seen.has(key)) return null;
    seen.add(key);
    const previous = baseline.get(key);
    baseline.delete(key);
    const old = previous ? tokens(previous) : undefined;
    const delta = tokens(group);
    if (!delta || old === null) return null;
    for (const category of categories) {
      delta[category] -= old?.[category] ?? 0;
      if (delta[category] < 0) return null;
    }
    if (categories.some((category) => delta[category] > 0)) deltas.push({ group, delta });
  }
  return baseline.size ? null : deltas;
}

function costUsd(counts: Record<keyof ModelRates, number>, rates: ModelRates | undefined) {
  let total = 0;
  for (const category of categories) {
    if (!counts[category]) continue;
    const rate = rates?.[category];
    if (rate == null || !Number.isFinite(rate) || rate < 0) return null;
    total += counts[category] * rate;
  }
  return Number.isFinite(total) ? total / 1_000_000 : null;
}

/** Estimate the cost of a usage interval without fetching prices or account data. */
export function estimateCost({ thread, subagents = [], rates }: CostEstimateOptions): CostEstimate {
  const warnings: CostEstimate["warnings"] = [];
  const byModel = new Map<string, number>();
  const byThread = new Map<string, number>();
  const seen = new Set<string>();
  let estimatedUsd: number | null = null;

  for (const input of [{ ...thread, disjoint: true }, ...subagents]) {
    const { threadId, source, before, after } = input;
    const warn = (
      reason: CostEstimate["warnings"][number]["reason"],
      model: string | null = null,
    ) => warnings.push({ threadId, model, reason });
    const id = threadKey(threadId);
    if (!id || seen.has(id) || !input.disjoint) {
      warn(id ? "overlap" : "invalid_usage");
      continue;
    }
    seen.add(id);
    if (before == null || after == null) {
      warn("missing_usage");
      continue;
    }

    let start: readonly Group[];
    let end: readonly Group[];
    if (source === "account") {
      // These snapshots have no turn IDs. Updates can lag or include concurrent work.
      warn("snapshot_lag");
      if (
        threadKey(after.threadId) !== id ||
        (before !== "new" && threadKey(before.threadId) !== id)
      ) {
        warn("invalid_usage");
        continue;
      }
      start = before === "new" ? [] : before.groups;
      end = after.groups;
    } else {
      if (!validReasoningDelta(before, after)) {
        warn("invalid_usage");
        continue;
      }
      start = before === "new" ? [] : [turnGroup(input.model, before)];
      end = [turnGroup(input.model, after)];
    }
    if (!end.length || (before !== "new" && !start.length)) {
      warn("missing_usage");
      continue;
    }
    const deltas = usageDeltas(start, end);
    if (!deltas) {
      warn("invalid_usage");
      continue;
    }
    if (!deltas.length) warn("missing_usage");
    for (const { group, delta } of deltas) {
      const { model, speed, reasoningEffort } = group;
      if (!model) {
        warn("missing_model");
        continue;
      }
      const usd = costUsd(delta, rates({ model, speed, reasoningEffort }));
      if (usd === null) {
        warn("missing_rate", model);
        continue;
      }
      estimatedUsd = (estimatedUsd ?? 0) + usd;
      byModel.set(model, (byModel.get(model) ?? 0) + usd);
      byThread.set(threadId, (byThread.get(threadId) ?? 0) + usd);
    }
  }

  return {
    estimatedUsd,
    byModel: Object.fromEntries(byModel),
    byThread: Object.fromEntries(byThread),
    warnings,
  };
}
