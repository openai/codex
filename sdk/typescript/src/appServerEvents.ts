import type { ResponseItem } from "../../../codex-rs/app-server-protocol/schema/typescript/ResponseItem";
import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";
import type { ThreadItem as ServerItem } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadItem";
import type { TokenUsageBreakdown } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/TokenUsageBreakdown";
import type { Turn } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/Turn";
import type { TurnError } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/TurnError";

import type { ThreadError, ThreadEvent, Usage } from "./events";
import type {
  CollabToolCallItem,
  CommandExecutionItem,
  FileChangeItem,
  McpToolCallItem,
  ThreadItem,
  TodoListItem,
} from "./items";

// Keep retry and answer selection private to run() so streamed events retain their public shape.
export const summaryAnswer = Symbol("summaryAnswer");
export const willRetry = Symbol("willRetry");
// The stream always exposes counts, but run() distinguishes missing usage from zero.
export const missingUsage = Symbol("missingUsage");
const emptyUsage: Usage = {
  input_tokens: 0,
  cached_input_tokens: 0,
  cache_write_input_tokens: 0,
  output_tokens: 0,
  reasoning_output_tokens: 0,
};

function withDetails(message: string, details: string | null): string {
  return details ? `${message} (${details})` : message;
}

function threadError({ message, additionalDetails, codexErrorInfo }: TurnError): ThreadError {
  const error: ThreadError = { message: withDetails(message, additionalDetails) };
  if (codexErrorInfo != null) error.codexErrorInfo = structuredClone(codexErrorInfo);
  return error;
}

function toolName(namespace: string | null | undefined, name: string): string {
  if (!namespace || namespace === "functions") return name;
  // App Server reserves the legacy mcp__ prefix and disallows dots in dynamic tool identifiers.
  return namespace.startsWith("mcp__") ? namespace + name : `${namespace}.${name}`;
}

function inProgressEvent(type: "item.started" | "item.updated", item: ThreadItem): ThreadEvent {
  // Consumers can edit streamed items. Keep the data used by later events private.
  return { type, item: structuredClone(item) };
}

type PendingCall = {
  output: "function_call_output" | "custom_tool_call_output" | "tool_search_output";
  callId: string;
  tool: string;
  startedId?: string;
};

/**
 * Converts notifications for one thread to the SDK's existing event stream.
 * Keep item IDs and ordering consistent with exec/src/event_processor_with_jsonl_output.rs.
 */
export class AppServerEvents {
  private nextId = 0;
  private running = new Map<string, ThreadItem>();
  private pending: PendingCall[] = [];
  private spawned = new Set<string>();
  private plan?: TodoListItem;
  private completedMessageIds = new Set<string>();
  private lastError?: ThreadError;
  private inTurn = false;
  private total = emptyUsage;
  private usage = { ...emptyUsage };

  handle({ method, params }: ServerNotification): ThreadEvent[] {
    switch (method) {
      case "turn/started":
        this.inTurn = true;
        this.completedMessageIds.clear();
        this.lastError = undefined;
        return [{ type: "turn.started" }];
      case "thread/tokenUsage/updated":
        // A replay before turn/started belongs to the old turn. As in exec, the
        // first live snapshot includes totals from the resumed conversation.
        if (this.inTurn) this.updateUsage(params.tokenUsage.total);
        return [];
      case "turn/plan/updated": {
        const type = this.plan ? "item.updated" : "item.started";
        this.plan = {
          type: "todo_list",
          id: this.plan?.id ?? this.id(),
          items: params.plan.map(({ step, status }) => ({
            text: step,
            completed: status === "completed",
          })),
        };
        return [inProgressEvent(type, this.plan)];
      }
      case "item/mcpToolCall/progress": {
        const call = this.running.get(params.itemId);
        if (
          call?.type !== "mcp_tool_call" ||
          !params.message.trim() ||
          params.message === call.progress
        ) {
          return [];
        }
        const item = { ...call, progress: params.message };
        this.running.set(params.itemId, item);
        return [inProgressEvent("item.updated", item)];
      }
      case "rawResponseItem/completed":
        return this.rawTool(params.item);
      case "item/started":
      case "item/completed":
        return this.itemEvents(
          params.threadId,
          params.item,
          method === "item/started" ? "item.started" : "item.completed",
        );
      case "warning":
      case "configWarning":
      case "deprecationNotice": {
        const message =
          "message" in params ? params.message : withDetails(params.summary, params.details);
        return [this.warning(message)];
      }
      case "model/rerouted": {
        const reason = params.reason.charAt(0).toUpperCase() + params.reason.slice(1);
        const message = `model rerouted: ${params.fromModel} -> ${params.toModel} (${reason})`;
        return [{ type: "item.completed", item: { id: this.id(), type: "error", message } }];
      }
      case "error": {
        const error = threadError(params.error);
        const event: ThreadEvent = { type: "error", ...error };
        if (params.willRetry) Object.defineProperty(event, willRetry, { value: true });
        else this.lastError = structuredClone(error);
        return [event];
      }
      case "turn/completed":
        return this.finish(params.threadId, params.turn);
      default:
        return [];
    }
  }

  warning(message: string): ThreadEvent {
    return {
      type: "item.completed",
      item: { id: this.id(), type: "error", message, severity: "warning" },
    };
  }

  private id(): string {
    return `item_${this.nextId++}`;
  }

  private updateUsage(total: TokenUsageBreakdown) {
    const next = {
      input_tokens: total.inputTokens,
      cached_input_tokens: total.cachedInputTokens,
      cache_write_input_tokens: total.cacheWriteInputTokens ?? 0,
      output_tokens: total.outputTokens,
      reasoning_output_tokens: total.reasoningOutputTokens,
    };
    // Count each token once even if compaction resets counters mid-turn.
    for (const key of Object.keys(next) as (keyof Usage)[]) {
      this.usage[key] += Math.max(0, next[key] - this.total[key]);
    }
    this.total = next;
  }

  private finish(threadId: string, turn: Turn): ThreadEvent[] {
    const events: ThreadEvent[] = [];
    // Calls without output were attempted, but did not finish.
    for (const { tool, startedId } of this.pending) {
      if (!startedId) {
        events.push(this.toolEvent("item.started", tool));
      }
    }
    if (this.plan) events.push({ type: "item.completed", item: this.plan });
    // A final turn snapshot may supply items missing from the live stream.
    let finalMessage: Extract<ServerItem, { type: "agentMessage" }> | undefined;
    for (const item of turn.items ?? []) {
      if (item.type === "agentMessage") finalMessage = item;
      else if (
        this.running.has(item.id) ||
        (item.type === "subAgentActivity" && item.kind === "started")
      ) {
        events.push(...this.itemEvents(threadId, item, "item.completed"));
      }
    }
    if (turn.status === "completed") {
      // The summary can select an earlier answer when commentary followed it.
      if (finalMessage && !this.completedMessageIds.has(finalMessage.id)) {
        events.push(...this.itemEvents(threadId, finalMessage, "item.completed"));
      }
      if (this.total === emptyUsage)
        Object.defineProperty(this.usage, missingUsage, { value: true });
      const event: ThreadEvent = { type: "turn.completed", usage: this.usage };
      // A summary names the answer, even when App Server retried a WebSocket silently.
      if (turn.itemsView === "summary" && finalMessage && finalMessage.phase == null) {
        Object.defineProperty(event, summaryAnswer, { value: finalMessage.text });
      }
      events.push(event);
    } else if (turn.status === "failed") {
      const error = turn.error
        ? threadError(turn.error)
        : (this.lastError ?? { message: "turn failed" });
      events.push({ type: "turn.failed", error });
    }
    this.inTurn = false;
    this.usage = { ...emptyUsage };
    this.pending = [];
    this.running.clear();
    this.spawned.clear();
    this.plan = undefined;
    return events;
  }

  private toolEvent(
    type: "item.started" | "item.completed",
    tool: string,
    id = this.id(),
  ): ThreadEvent {
    return { type, item: { id, type: "tool_call", tool } };
  }

  private rawTool(raw: ResponseItem): ThreadEvent[] {
    // Prefer the typed item when one exists. Raw calls cover Code Mode's outer
    // exec and tools that have no typed event. Never expose raw arguments or results.
    let output: PendingCall["output"];
    let tool: string;
    switch (raw.type) {
      case "custom_tool_call_output":
      case "function_call_output":
      case "tool_search_output": {
        const index = this.pending.findIndex(
          (call) => call.callId === raw.call_id && call.output === raw.type,
        );
        if (index < 0) return [];
        const call = this.pending.splice(index, 1)[0]!;
        return [this.toolEvent("item.completed", call.tool, call.startedId)];
      }
      case "custom_tool_call":
      case "function_call":
        output =
          raw.type === "custom_tool_call" ? "custom_tool_call_output" : "function_call_output";
        tool = toolName(raw.namespace, raw.name);
        break;
      case "tool_search_call":
        output = "tool_search_output";
        tool = "tool_search";
        break;
      case "local_shell_call":
        if (!raw.call_id || raw.status === "completed") {
          const type = raw.status === "completed" ? "item.completed" : "item.started";
          return [this.toolEvent(type, "local_shell")];
        }
        output = "function_call_output";
        tool = "local_shell";
        break;
      case "image_generation_call":
        return [this.toolEvent("item.completed", "image_generation")];
      default:
        return [];
    }
    if (raw.call_id == null) {
      return [this.toolEvent("item.completed", tool)];
    }
    const startedId = raw.type === "custom_tool_call" && tool === "exec" ? this.id() : undefined;
    this.pending.push({ output, callId: raw.call_id, tool, startedId });
    return startedId ? [this.toolEvent("item.started", tool, startedId)] : [];
  }

  private itemEvents(
    threadId: string,
    raw: ServerItem,
    type: "item.started" | "item.completed",
  ): ThreadEvent[] {
    // Text messages can reuse a tool's call ID. They have no matching start event.
    if (raw.type === "agentMessage" || raw.type === "reasoning") {
      if (type === "item.started") return [];
      if (raw.type === "reasoning") {
        const text = raw.summary.join("\n");
        if (!/[\S\uFEFF]/u.test(text)) return [];
        return [{ type, item: { id: this.id(), type: "reasoning", text } }];
      }
      this.completedMessageIds.add(raw.id);
      return [
        {
          type,
          item: {
            id: this.id(),
            type: "agent_message",
            text: raw.text,
            ...(raw.phase && { phase: raw.phase }),
          },
        },
      ];
    }

    if (raw.type === "subAgentActivity" && raw.kind === "started") {
      if (this.spawned.has(raw.agentThreadId)) return [];
      this.spawned.add(raw.agentThreadId);
      const item: CollabToolCallItem = {
        type: "collab_tool_call",
        id: this.typedId(raw.id),
        tool: "spawn_agent",
        status: "in_progress",
        sender_thread_id: threadId,
        receiver_thread_ids: [raw.agentThreadId],
        agents_states: {},
        prompt: null,
      };
      // The child exists already. Cancellation can suppress the second notification.
      return [
        inProgressEvent("item.started", item),
        { type: "item.completed", item: { ...item, status: "completed" } },
      ];
    }
    // Keep exec's wire values without widening the published unions for exhaustive callers.
    const item = mapItem(raw, () => this.typedId(raw.id)) as ThreadItem | undefined;
    if (!item) return [];
    if (type === "item.started") {
      this.running.set(raw.id, item);
      return [inProgressEvent(type, item)];
    }
    this.running.delete(raw.id);
    return [{ type, item }];
  }

  private typedId(rawId: string): string {
    const previous = this.running.get(rawId);
    if (previous) return previous.id;
    // Only a new typed item can replace a raw invocation. Searches and
    // Code Mode's outer exec never have a corresponding typed item.
    const index = this.pending.findIndex(
      (call) => !call.startedId && call.output !== "tool_search_output" && call.callId === rawId,
    );
    if (index >= 0) this.pending.splice(index, 1);
    return this.id();
  }
}

const collabTools = {
  spawnAgent: "spawn_agent",
  sendInput: "send_input",
  resumeAgent: "wait",
  wait: "wait",
  closeAgent: "close_agent",
  sendMessage: "send_message",
  followupTask: "followup_task",
  interruptAgent: "interrupt_agent",
  listAgents: "list_agents",
} as const;

// The previous SDK passed these two additional statuses through from exec's JSONL.
type ExecItem =
  | ThreadItem
  | (Omit<CommandExecutionItem, "status"> & { status: "declined" })
  | (Omit<FileChangeItem, "status"> & { status: "in_progress" });

function mapItem(raw: ServerItem, makeId: () => string): ExecItem | undefined {
  switch (raw.type) {
    case "commandExecution":
      return {
        id: makeId(),
        type: "command_execution",
        command: raw.command,
        aggregated_output: raw.aggregatedOutput ?? "",
        ...(raw.exitCode != null && { exit_code: raw.exitCode }),
        status: raw.status === "inProgress" ? "in_progress" : raw.status,
      };
    case "fileChange":
      return {
        id: makeId(),
        type: "file_change",
        changes: raw.changes.map(({ path, pathUri, kind }) => ({
          path,
          kind: kind.type,
          ...(pathUri && { path_uri: pathUri }),
          ...(kind.type === "update" && kind.movePathUri && { move_path_uri: kind.movePathUri }),
        })),
        status:
          raw.status === "inProgress"
            ? "in_progress"
            : raw.status === "declined"
              ? "failed"
              : raw.status,
      };
    case "mcpToolCall": {
      const { server, tool, result, error } = raw;
      return {
        id: makeId(),
        type: "mcp_tool_call",
        server,
        tool,
        arguments: raw.arguments,
        ...(result && {
          result: {
            content: result.content as NonNullable<McpToolCallItem["result"]>["content"],
            structured_content: result.structuredContent,
            ...(result._meta != null && { _meta: result._meta }),
          },
        }),
        ...(error && { error: { message: error.message } }),
        status: raw.status === "inProgress" ? "in_progress" : raw.status,
      };
    }
    case "collabAgentToolCall": {
      const states: CollabToolCallItem["agents_states"] = {};
      for (const [threadId, state] of Object.entries(raw.agentsStates)) {
        if (!state) continue;
        const { message, status } = state;
        states[threadId] = {
          message,
          status:
            status === "pendingInit"
              ? "pending_init"
              : status === "notFound"
                ? "not_found"
                : status,
        };
      }
      return {
        id: makeId(),
        type: "collab_tool_call",
        tool: collabTools[raw.tool],
        sender_thread_id: raw.senderThreadId,
        receiver_thread_ids: raw.receiverThreadIds,
        prompt: raw.prompt,
        agents_states: states,
        status: raw.status === "inProgress" ? "in_progress" : raw.status,
      };
    }
    case "webSearch": {
      const { action } = raw;
      return {
        id: makeId(),
        type: "web_search",
        call_id: raw.id,
        query: raw.query,
        action: action
          ? {
              type:
                action.type === "openPage"
                  ? "open_page"
                  : action.type === "findInPage"
                    ? "find_in_page"
                    : action.type,
              ...Object.fromEntries(
                Object.entries(action).filter(([key, value]) => key !== "type" && value != null),
              ),
            }
          : { type: "other" },
        ...(raw.results && { results: raw.results }),
      };
    }
    case "dynamicToolCall":
      return { id: makeId(), type: "tool_call", tool: toolName(raw.namespace, raw.tool) };
    case "imageView":
      return { id: makeId(), type: "tool_call", tool: "view_image" };
    case "imageGeneration":
      return { id: makeId(), type: "tool_call", tool: "image_generation" };
    case "sleep":
      return { id: makeId(), type: "tool_call", tool: "sleep" };
    case "functionCallOutput":
      return {
        id: makeId(),
        type: "function_call_output",
        name: toolName(raw.namespace, raw.name),
      };
    case "hookPrompt":
      return { id: makeId(), type: "hook_prompt" };
    case "subAgentActivity":
      if (raw.kind !== "started") {
        return {
          id: makeId(),
          type: "sub_agent_activity",
          kind: raw.kind,
          ...(raw.agentThreadId && { agent_thread_id: raw.agentThreadId }),
        };
      }
  }
}
