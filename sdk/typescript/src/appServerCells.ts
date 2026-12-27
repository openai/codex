import { isDeepStrictEqual } from "node:util";
import type { FunctionCallOutputBody } from "../../../codex-rs/app-server-protocol/schema/typescript/FunctionCallOutputBody";
import type { ResponseItem } from "../../../codex-rs/app-server-protocol/schema/typescript/ResponseItem";
import type { DynamicToolCallParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/DynamicToolCallParams";
import type { ThreadItem } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadItem";
import { toolKey } from "./functionTools";

// The connection keeps only cell ownership and tool keys, never a previous turn's handlers.
export type CellHistory = {
  yielded: Map<string, { turnId: string; tools: string[] }>;
  resumedTurns?: Map<string, string[]>;
};
type Starts = Map<string, Extract<ThreadItem, { type: "dynamicToolCall" }>>;
type Wait = {
  cellId: string;
  starts?: Starts;
};

function header(output: FunctionCallOutputBody) {
  const first =
    typeof output === "string" ? output : output[0]?.type === "input_text" ? output[0].text : "";
  return first.split("\n", 1)[0]!;
}

function parseWait(input: string): { cell_id: string; terminate?: boolean } | undefined {
  const args = JSON.parse(input);
  if (typeof args?.cell_id !== "string") return;
  if (args.terminate !== undefined && typeof args.terminate !== "boolean") return;

  // JSON.parse discards duplicate keys and reads 1.0 and 1e0 as integers. Rust's
  // ExecWaitArgs rejects all three before waiting. Check the original top-level
  // fields, skipping strings and nested values belonging to unknown options.
  const seen = new Set<string>();
  let depth = 0;
  for (const token of input.matchAll(/"(?:[^"\\]|\\.)*"|[{}[\]]/g)) {
    const value = token[0];
    if (value[0] !== '"') {
      depth += value === "{" || value === "[" ? 1 : -1;
      continue;
    }
    if (depth !== 1) continue;
    const rest = input.slice(token.index + value.length);
    if (!/^\s*:/.test(rest)) continue;
    const name: string = JSON.parse(value);
    // Serde decodes field names as UTF-8 but skips unknown values without decoding them.
    if (/[\uD800-\uDFFF]/u.test(name)) return;
    if (!["cell_id", "terminate", "yield_time_ms", "max_tokens"].includes(name)) continue;
    if (seen.has(name)) return;
    seen.add(name);
    if (name === "yield_time_ms" || (name === "max_tokens" && args.max_tokens !== null)) {
      const digits = /^\s*:\s*(\d{1,20})\s*[,}]/.exec(rest)?.[1];
      if (!digits || BigInt(digits) > 0xffff_ffff_ffff_ffffn) return;
    }
  }
  return { cell_id: args.cell_id, terminate: args.terminate };
}

export class AppServerCells {
  private readonly execs = new Set<string>();
  private readonly early = new Map<string, Starts>();
  private readonly waits = new Map<string, Wait>();

  constructor(
    private readonly history: CellHistory,
    private readonly tools: string[],
  ) {}

  observe(item: ResponseItem, turnId: string) {
    if ("namespace" in item && item.namespace && item.namespace !== "functions") return;
    if (item.type === "custom_tool_call" && item.name === "exec") {
      this.history.resumedTurns = undefined;
      this.execs.add(item.call_id);
    } else if (item.type === "custom_tool_call_output" && this.execs.delete(item.call_id)) {
      const id = /^Script running with cell ID (\d+)$/.exec(header(item.output))?.[1];
      if (id) this.history.yielded.set(id, { turnId, tools: this.tools });
    } else if (item.type === "function_call" && item.name === "wait") {
      try {
        const args = parseWait(item.arguments);
        if (!args) return;
        const cell = this.history.yielded.get(args.cell_id);
        if (!cell) return;
        this.waits.set(item.call_id, {
          cellId: args.cell_id,
          starts: args.terminate ? undefined : (this.early.get(cell.turnId) ?? new Map()),
        });
        this.early.delete(cell.turnId);
        return true;
      } catch {
        // Invalid model arguments cannot authorize a callback.
      }
    } else if (item.type === "function_call_output" && item.call_id) {
      const wait = this.waits.get(item.call_id);
      if (!wait) return;
      this.waits.delete(item.call_id);
      // A rejected wait leaves the cell running.
      if (/^Script (completed|failed|terminated)$/.test(header(item.output)))
        this.history.yielded.delete(wait.cellId);
    }
  }

  private pendingStarts(id: string) {
    if (!this.early.has(id)) this.early.set(id, new Map());
    return this.early.get(id);
  }

  private starts(turnId: string, tool: string, callId: string) {
    // thread/resume omits raw exec and wait events. Match the live start and RPC
    // only for tools enabled on both turns on this connection.
    if (this.history.resumedTurns) {
      if (!this.tools.includes(tool) || !this.history.resumedTurns.get(turnId)?.includes(tool))
        return;
      return this.pendingStarts(turnId);
    }

    // Nested requests carry the originating turn but no cell ID. Never guess
    // between two cells from the same turn.
    const matches = [...this.history.yielded].filter(([, cell]) => cell.turnId === turnId);
    if (matches.length !== 1) return;
    const [id, cell] = matches[0]!;
    if (!cell.tools.includes(tool)) return;
    // Parallel cells can both request a tool before either wait arrives. While
    // another wait is active, keep only calls we already saw for this cell.
    if (!this.waits.size) return this.pendingStarts(turnId);
    const early = this.early.get(turnId);
    if (early?.has(callId)) return early;
    return [...this.waits.values()].find((wait) => wait.cellId === id)?.starts;
  }

  track(item: ThreadItem, turnId: string, started: boolean) {
    if (
      item.type !== "dynamicToolCall" ||
      !/^exec-[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(item.id)
    )
      return;
    const starts = this.starts(turnId, toolKey(item.namespace, item.tool), item.id);
    if (started && item.status === "inProgress") starts?.set(item.id, item);
    else starts?.delete(item.id);
  }

  accept(params: DynamicToolCallParams) {
    const key = toolKey(params.namespace, params.tool);
    const starts = this.starts(params.turnId, key, params.callId);
    const item = starts?.get(params.callId);
    const match =
      item !== undefined &&
      toolKey(item.namespace, item.tool) === key &&
      isDeepStrictEqual(item.arguments, params.arguments);
    if (match && !this.history.resumedTurns && this.early.has(params.turnId)) return "pending";
    starts?.delete(params.callId);
    return match;
  }

  complete(turnId: string) {
    if (this.tools.length) this.history.resumedTurns?.set(turnId, this.tools);
    this.execs.clear();
    this.waits.clear();
    this.early.clear();
  }
}
