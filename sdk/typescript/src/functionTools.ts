import { isDeepStrictEqual, toUSVString } from "node:util";
import type { DynamicToolCallParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/DynamicToolCallParams";
import type { DynamicToolCallResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/DynamicToolCallResponse";

export type FunctionTool = {
  name: string;
  description: string;
  /** JSON Schema for the argument object sent by the model. */
  inputSchema: Record<string, unknown>;
  /** Runs in the host process. Validate arguments and respect cancellation before doing work. */
  execute: (
    args: unknown,
    context: { callId: string; signal: AbortSignal },
  ) => string | Promise<string>;
};

type Definition = Omit<FunctionTool, "execute"> & { type: "function"; deferLoading: false };

/** Keep the serializable catalog separate from the per-turn callbacks. */
export class TurnTools {
  readonly definitions: Definition[] = [];
  private readonly handlers = new Map<string, FunctionTool["execute"]>();

  constructor(
    tools: readonly FunctionTool[] = [],
    public registered?: readonly Definition[],
  ) {
    for (const tool of tools) {
      const { name, description, inputSchema } = tool;
      if (this.handlers.has(name)) throw new Error(`Duplicate tool name: ${name}`);
      const definition = {
        type: "function",
        name,
        description,
        inputSchema: structuredClone(inputSchema),
        deferLoading: false,
      } as const;
      this.definitions.push(definition);
      this.handlers.set(name, tool.execute.bind(tool));
    }
    if (registered) this.checkDefinitions(registered);
  }

  checkDefinitions(registered: readonly Definition[]) {
    for (const definition of this.definitions) {
      if (!registered.some((spec) => isDeepStrictEqual(spec, definition))) {
        throw new Error(
          `Tool "${definition.name}" differs from this thread's initial tools. Start a new thread to change tool definitions.`,
        );
      }
    }
  }

  async call(params: DynamicToolCallParams, signal: AbortSignal): Promise<DynamicToolCallResponse> {
    const execute = !params.namespace && this.handlers.get(params.tool);
    if (execute && !signal.aborted) {
      try {
        const text = await execute(params.arguments, { callId: params.callId, signal });
        if (typeof text === "string") {
          // Rust rejects JSON strings containing unpaired UTF-16 surrogates.
          return { success: true, contentItems: [{ type: "inputText", text: toUSVString(text) }] };
        }
      } catch {
        // Never expose a host exception or stack trace to the model.
      }
    }
    return { success: false, contentItems: [{ type: "inputText", text: "Tool failed" }] };
  }
}
