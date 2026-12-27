// based on item types from codex-rs/exec/src/exec_events.rs

import type { JsonValue } from "../../../codex-rs/app-server-protocol/schema/typescript/serde_json/JsonValue";
import type { WebSearchAction } from "../../../codex-rs/app-server-protocol/schema/typescript/WebSearchAction";

/** The status of a command execution. */
export type CommandExecutionStatus = "in_progress" | "completed" | "failed";

/** A command executed by the agent. */
export type CommandExecutionItem = {
  id: string;
  type: "command_execution";
  /** The command line executed by the agent. */
  command: string;
  /** Aggregated stdout and stderr captured while the command was running. */
  aggregated_output: string;
  /** Exit code of the command, omitted when unavailable. */
  exit_code?: number;
  /** Current status of the command execution. */
  status: CommandExecutionStatus;
};

/** Indicates the type of the file change. */
export type PatchChangeKind = "add" | "delete" | "update";

/** One changed file. Older servers may provide only the native path. */
export type FileUpdateChange = {
  path: string;
  /** Environment-qualified source and rename destination, when known. */
  path_uri?: string;
  move_path_uri?: string;
  kind: PatchChangeKind;
};

/** The status of a file change. */
export type PatchApplyStatus = "completed" | "failed";

/** A set of file changes by the agent. Emitted once the patch succeeds or fails. */
export type FileChangeItem = {
  id: string;
  type: "file_change";
  /** Individual file changes that comprise the patch. */
  changes: FileUpdateChange[];
  /** Whether the patch ultimately succeeded or failed. */
  status: PatchApplyStatus;
};

/** The status of an MCP tool call. */
export type McpToolCallStatus = "in_progress" | "completed" | "failed";

// Mirror the MCP SDK without requiring consumers to install it. Its optional
// fields allow explicit undefined even with exactOptionalPropertyTypes enabled.
type McpAnnotations = {
  audience?: ("user" | "assistant")[] | undefined;
  priority?: number | undefined;
  lastModified?: string | undefined;
};

type McpIcon = {
  src: string;
  mimeType?: string | undefined;
  sizes?: string[] | undefined;
  theme?: "light" | "dark" | undefined;
};

type McpContentBlock = {
  annotations?: McpAnnotations | undefined;
  _meta?: Record<string, unknown> | undefined;
} & (
  | { type: "text"; text: string }
  | { type: "image"; data: string; mimeType: string }
  | { type: "audio"; data: string; mimeType: string }
  | {
      type: "resource";
      resource: {
        uri: string;
        mimeType?: string | undefined;
        _meta?: Record<string, unknown> | undefined;
      } & ({ text: string } | { blob: string });
    }
  | {
      type: "resource_link";
      uri: string;
      name: string;
      title?: string | undefined;
      description?: string | undefined;
      mimeType?: string | undefined;
      size?: number | undefined;
      icons?: McpIcon[] | undefined;
    }
);

/**
 * Represents a call to an MCP tool. The item starts when the invocation is dispatched
 * and completes when the MCP server reports success or failure.
 */
export type McpToolCallItem = {
  id: string;
  type: "mcp_tool_call";
  /** Name of the MCP server handling the request. */
  server: string;
  /** The tool invoked on the MCP server. */
  tool: string;
  /** Arguments forwarded to the tool invocation. */
  arguments: unknown;
  /** Latest task status message on `item.updated` events. */
  progress?: string;
  /** Result payload when the MCP server returns one, including tool errors. */
  result?: {
    content: McpContentBlock[];
    _meta?: unknown;
    structured_content: unknown;
  };
  /** Error details when the server reports a failure. */
  error?: {
    message: string;
  };
  /** Current status of the tool invocation. */
  status: McpToolCallStatus;
};

/** A tool attempt without a richer exec item. Inputs and outputs are omitted. */
export type ToolCallItem = {
  id: string;
  type: "tool_call";
  tool: string;
};

/** A tool call that coordinates agents across threads. */
export type CollabToolCallItem = {
  id: string;
  type: "collab_tool_call";
  tool:
    | "spawn_agent"
    | "send_input"
    | "wait"
    | "close_agent"
    | "send_message"
    | "followup_task"
    | "interrupt_agent"
    | "list_agents";
  sender_thread_id: string;
  receiver_thread_ids: string[];
  prompt: string | null;
  agents_states: Record<
    string,
    {
      status:
        | "pending_init"
        | "running"
        | "interrupted"
        | "completed"
        | "errored"
        | "shutdown"
        | "not_found";
      message: string | null;
    }
  >;
  status: "in_progress" | "completed" | "failed" | "interrupted";
};

/** A named result supplied to the thread, independent of a new tool invocation. */
export type FunctionCallOutputItem = {
  id: string;
  type: "function_call_output";
  name: string;
};

export type MessagePhase = "commentary" | "partial_answer" | "final_answer";

/** Response from the agent. Either natural-language text or JSON when structured output is requested. */
export type AgentMessageItem = {
  id: string;
  type: "agent_message";
  /** Either natural-language text or JSON when structured output is requested. */
  text: string;
  /** Message phase, when reported by the model. */
  phase?: MessagePhase;
};

/** Agent's reasoning summary. */
export type ReasoningItem = {
  id: string;
  type: "reasoning";
  text: string;
};

/** Captures a web search request. Completes when results are returned to the agent. */
export type WebSearchItem = {
  /** Exec item ID. With older CLIs, JSON.parse kept the search call ID here instead. */
  id: string;
  type: "web_search";
  /**
   * Search call ID, generated by Codex if the provider omits it.
   * Use `item.call_id ?? item.id` to read it across CLI versions.
   */
  call_id?: string;
  query: string;
  /** The operation Codex performed. Older CLIs may omit it. */
  action?: WebSearchAction;
  /** Raw JSON results when the search returns them. */
  results?: JsonValue[];
};

/** Describes a non-fatal error surfaced as an item. */
export type ErrorItem = {
  id: string;
  type: "error";
  message: string;
  severity?: "warning";
};

/** An item in the agent's to-do list. */
export type TodoItem = {
  text: string;
  completed: boolean;
};

/**
 * Tracks the agent's running to-do list. Starts when the plan is issued, updates as steps change,
 * and completes when the turn ends.
 */
export type TodoListItem = {
  id: string;
  type: "todo_list";
  items: TodoItem[];
};

/** Canonical union of thread items and their type-specific payloads. */
export type ThreadItem =
  | AgentMessageItem
  | ReasoningItem
  | CommandExecutionItem
  | FileChangeItem
  | McpToolCallItem
  | ToolCallItem
  | CollabToolCallItem
  | FunctionCallOutputItem
  | { id: string; type: "hook_prompt" }
  | {
      id: string;
      type: "sub_agent_activity";
      /** The agent identified by the parent notification, when available. */
      agent_thread_id?: string;
      /** Spawns use collab_tool_call. A child can complete without a new tool call. */
      kind: "interacted" | "interrupted" | "completed";
    }
  | WebSearchItem
  | TodoListItem
  | ErrorItem;
