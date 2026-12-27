import { isDeepStrictEqual, toUSVString } from "node:util";
import type { DynamicToolCallParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/DynamicToolCallParams";
import type { DynamicToolCallResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/DynamicToolCallResponse";

export type FunctionTool = {
  name: string;
  description: string;
  /** JSON Schema for the argument object sent by the model. */
  inputSchema: Record<string, unknown>;
  /** With toolConcurrency: "read-write", only callbacks marked true can share access. */
  readOnly?: boolean;
  /** Runs in the host process. Validate arguments and respect cancellation before doing work. */
  execute: (
    args: unknown,
    context: { callId: string; signal: AbortSignal },
  ) => string | Promise<string>;
};

type Definition = Omit<FunctionTool, "execute" | "readOnly"> & {
  type: "function";
  deferLoading: false;
};

/** Keep the serializable catalog separate from the per-turn callbacks. */
export class TurnTools {
  readonly definitions: Definition[] = [];
  private readonly handlers = new Map<string, FunctionTool["execute"]>();

  constructor(
    tools: readonly FunctionTool[] = [],
    public registered?: readonly Definition[],
    queue?: ToolCallQueue,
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
      const execute = tool.execute.bind(tool);
      this.handlers.set(name, queue ? queue.wrap(tool.readOnly === true, execute) : execute);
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

/** Admit calls in arrival order. Only consecutive readers can share the queue. */
export class ToolCallQueue {
  private readonly waiting = new Set<{ readOnly: boolean; start: () => void }>();
  private readers = 0;
  private writing = false;

  wrap(readOnly: boolean, execute: FunctionTool["execute"]): FunctionTool["execute"] {
    return async (args, context) => {
      const { signal } = context;
      await new Promise<void>((resolve, reject) => {
        const call = {
          readOnly,
          start() {
            signal.removeEventListener("abort", cancel);
            resolve();
          },
        };
        const cancel = () => {
          this.waiting.delete(call);
          reject(signal.reason);
          this.drain();
        };
        signal.addEventListener("abort", cancel, { once: true });
        this.waiting.add(call);
        this.drain();
      });
      try {
        // The call may have been cancelled between admission and this continuation.
        signal.throwIfAborted();
        return await execute(args, context);
      } finally {
        // Cancellation alone cannot stop a callback that is already running.
        if (readOnly) this.readers--;
        else this.writing = false;
        this.drain();
      }
    };
  }

  private drain() {
    for (const call of this.waiting) {
      if (this.writing || (!call.readOnly && this.readers > 0)) return;
      this.waiting.delete(call);
      if (call.readOnly) this.readers++;
      else this.writing = true;
      call.start();
    }
  }
}
