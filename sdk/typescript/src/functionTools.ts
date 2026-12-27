import { isDeepStrictEqual, toUSVString } from "node:util";
import type { DynamicToolCallParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/DynamicToolCallParams";
import type { DynamicToolCallResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/DynamicToolCallResponse";

type ToolNamespace = { name: string; description: string };

export type FunctionTool = {
  name: string;
  description: string;
  /** Functions in the same namespace must share its description. */
  namespace?: ToolNamespace;
  /** Ask Codex to discover this function on demand. Requires a namespace. Defaults to false. */
  deferLoading?: boolean;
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

type FunctionDefinition = Pick<FunctionTool, "name" | "description" | "inputSchema"> & {
  type: "function";
  deferLoading: boolean;
};
type NamespaceDefinition = ToolNamespace & { type: "namespace"; tools: FunctionDefinition[] };
type Definition = FunctionDefinition | NamespaceDefinition;

export function toolKey(namespace: string | null | undefined, name: string) {
  return JSON.stringify([namespace ?? null, name]);
}

/** Keep the serializable catalog separate from the per-turn callbacks. */
export class TurnTools {
  readonly definitions: Definition[] = [];
  // Start groups definitions by namespace. Resume registers individual functions.
  readonly registrations: { name: string; namespace?: string }[] = [];
  private readonly handlers = new Map<string, FunctionTool["execute"]>();

  constructor(
    tools: readonly FunctionTool[] = [],
    public registered?: readonly Definition[],
    queue?: ToolCallQueue,
    isolated = false,
  ) {
    const namespaces = new Map<string, NamespaceDefinition>();
    for (const tool of tools) {
      const { namespace: scope, deferLoading = false } = tool;
      if (isolated && (scope !== undefined || deferLoading)) {
        throw new Error("isolatedDynamicTools does not support namespaces or deferred functions");
      }
      const { name, description, inputSchema } = tool;
      const namespace = scope && { name: scope.name, description: scope.description };
      if ((deferLoading || namespace !== undefined) && !namespace?.name) {
        throw new Error(`Tool "${name}" requires a namespace with a name.`);
      }
      const key = toolKey(namespace?.name, name);
      const label = namespace ? `${namespace.name}.${name}` : name;
      if (this.handlers.has(key)) throw new Error(`Duplicate tool name: ${label}`);
      const definition: FunctionDefinition = {
        type: "function",
        name,
        description,
        inputSchema: structuredClone(inputSchema),
        deferLoading,
      };
      if (namespace) {
        let group = namespaces.get(namespace.name);
        if (!group) {
          group = { type: "namespace", ...namespace, tools: [] };
          namespaces.set(namespace.name, group);
          this.definitions.push(group);
        } else if (group.description !== namespace.description) {
          throw new Error(`Conflicting descriptions for tool namespace "${namespace.name}".`);
        }
        group.tools.push(definition);
      } else {
        this.definitions.push(definition);
      }
      this.registrations.push({ name, namespace: namespace?.name });
      const execute = tool.execute.bind(tool);
      this.handlers.set(key, queue ? queue.wrap(tool.readOnly === true, execute) : execute);
    }
    if (registered) this.checkDefinitions(registered);
  }

  checkDefinitions(registered: readonly Definition[]) {
    for (const spec of this.definitions) {
      const initial = registered.find((item) => item.type === spec.type && item.name === spec.name);
      let label = spec.name;
      if (spec.type === "namespace") {
        // A later turn can enable just one member of a registered namespace.
        const members =
          initial?.type === "namespace" && initial.description === spec.description
            ? initial.tools
            : [];
        const changed = spec.tools.find(
          (tool) => !members.some((member) => isDeepStrictEqual(member, tool)),
        );
        if (!changed) continue;
        label += `.${changed.name}`;
      } else if (isDeepStrictEqual(initial, spec)) continue;
      throw new Error(
        `Tool "${label}" differs from this thread's initial tools. Start a new thread to change tool definitions.`,
      );
    }
  }

  keys() {
    return [...this.handlers.keys()];
  }

  async call(params: DynamicToolCallParams, signal: AbortSignal): Promise<DynamicToolCallResponse> {
    const execute = this.handlers.get(toolKey(params.namespace, params.tool));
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
