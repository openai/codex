import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";
import type { ThreadItem as ServerItem } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadItem";
import type { ToolConfirmationOptions } from "./toolConfirmation";
import type { FunctionTool } from "./functionTools";
import type { McpElicitationHandler } from "./mcpElicitation";
import type { UserInputHandler } from "./userInput";
import type { Input } from "./thread";

/** A handle to one running turn on the connection that started it. */
export type ActiveTurn = {
  readonly threadId: string;
  readonly turnId: string;
  /** Resolves when App Server accepts the input. Rejects if this turn has ended. */
  steer(input: Input): Promise<void>;
};

export type CyberAccessProgram = "standard" | "daybreak_blue" | "daybreak_red";

// Opt in only to messages tied to the requested turn. New protocol methods,
// raw model items, reasoning text and moderation metadata stay private by default.
const notificationMethods = [
  "turn/started",
  "turn/completed",
  "turn/plan/updated",
  "turn/diff/updated",
  "thread/compacted",
  "thread/goal/updated",
  "thread/tokenUsage/updated",
  "hook/started",
  "hook/completed",
  "model/rerouted",
  "model/safetyBuffering/updated",
  "model/verification",
  "modelProvider/authRecoveryStarted",
  "modelProvider/authRecoveryCompleted",
  "autoApprovalReview/strictReviewRequired",
  "item/autoApprovalReview/started",
  "item/autoApprovalReview/completed",
  "error",
  "item/started",
  "item/completed",
  "item/agentMessage/delta",
  "item/plan/delta",
  "item/commandExecution/outputDelta",
  "item/commandExecution/terminalInteraction",
  "item/fileChange/outputDelta",
  "item/fileChange/patchUpdated",
  "item/mcpToolCall/progress",
  "item/reasoning/summaryTextDelta",
  "item/reasoning/summaryPartAdded",
] as const satisfies readonly ServerNotification["method"][];

export type ServerTurnNotification = Extract<
  ServerNotification,
  { method: (typeof notificationMethods)[number] }
>;

// The generated hook types use bigint for timestamps and counters.
// The stdio transport parses those fields as JSON numbers.
type JsonNumbers<T> = T extends bigint ? number : { [K in keyof T]: JsonNumbers<T[K]> };
type HookEvent = Extract<ServerTurnNotification, { method: "hook/started" | "hook/completed" }>;
export type TurnNotification = Exclude<ServerTurnNotification, HookEvent> | JsonNumbers<HookEvent>;

export function isTurnNotification(message: ServerNotification): message is ServerTurnNotification {
  return (notificationMethods as readonly string[]).includes(message.method);
}

function redactItem(item: ServerItem) {
  if (item.type === "reasoning") item.content = [];
  if (item.type === "agentMessage") item.moderation = null;
}

export function cloneTurnNotification(message: TurnNotification): TurnNotification {
  const copy = structuredClone(message);
  // The same private fields can arrive on a single item or in a turn snapshot.
  const { params } = copy;
  if ("item" in params) redactItem(params.item);
  if ("turn" in params) params.turn.items?.forEach(redactItem);
  return copy;
}

export type TurnOptions = {
  /** Receives a fresh handle when the turn or an automatic goal continuation starts. */
  onTurnStarted?: (turn: ActiveTurn) => void;
  /**
   * Receive typed App Server notifications for this turn in order. These can
   * include sensitive command and hook output, file contents and tool arguments.
   * Reasoning items retain summaries with empty content. Agent message moderation is null.
   * A rejected handler stops the run.
   */
  onNotification?: (notification: TurnNotification) => void | Promise<void>;
  /**
   * Experimental Cyber selection for this turn with the built-in OpenAI provider.
   * Omit to use server defaults.
   */
  cyberAccessProgram?: CyberAccessProgram;
  /** JSON schema describing the expected agent output. */
  outputSchema?: unknown;
  /**
   * Send the prompt and each correction in array order, keeping text entries separate.
   * By default, images come first and text entries are joined with a blank line.
   */
  preserveInputOrder?: boolean;
  /**
   * Experimental host functions for this turn. The first turn defines the thread's
   * tool schemas. Pass callbacks again on each turn that may run them.
   */
  tools?: readonly FunctionTool[];
  /** Experimental. Answer agent questions during this run, including on resumed threads. */
  onUserInput?: UserInputHandler;
  /** Answer standard MCP forms and URL prompts for this turn. Omit to cancel them. */
  onMcpElicitation?: McpElicitationHandler;
  /**
   * Experimental Linux-only confirmation for a new read-only thread with a trusted PreToolUse hook.
   * Incompatible with tools and isolatedDynamicTools.
   */
  toolConfirmation?: ToolConfirmationOptions;
  /** AbortSignal to cancel the turn. */
  signal?: AbortSignal;
};

/** Options for validating the final JSON response of a buffered turn. */
export type StructuredRunOptions<T> = TurnOptions & {
  outputSchema: object;
  /** Validate the decoded JSON and return the typed value. Throw or reject on invalid input. */
  parseOutput: (value: unknown) => T | Promise<T>;
  /** Optionally return replacement JSON once. The SDK validates it without rerunning the turn. */
  repairOutput?: (finalResponse: string, error: unknown) => string | Promise<string>;
};
