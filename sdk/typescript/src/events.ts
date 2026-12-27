// based on event types from codex-rs/exec/src/exec_events.rs

import type { CodexErrorInfo } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/CodexErrorInfo";
import type { ThreadItem } from "./items";

/** Emitted when a new thread is started as the first event. */
export type ThreadStartedEvent = {
  type: "thread.started";
  /** The identifier of the new thread. Can be used to resume the thread later. */
  thread_id: string;
};

/**
 * Emitted when a turn is started by sending a new prompt to the model.
 * A turn encompasses all events that happen while the agent is processing the prompt.
 */
export type TurnStartedEvent = {
  type: "turn.started";
};

/** Describes the usage of tokens during a turn. */
export type Usage = {
  /** The number of input tokens used during the turn. */
  input_tokens: number;
  /** The number of cached input tokens used during the turn. */
  cached_input_tokens: number;
  /** The number of input tokens written to the prompt cache during the turn. */
  cache_write_input_tokens: number;
  /** The number of output tokens used during the turn. */
  output_tokens: number;
  /** The number of reasoning output tokens used during the turn. */
  reasoning_output_tokens: number;
};

/** Emitted when a turn is completed. Typically right after the assistant's response. */
export type TurnCompletedEvent = {
  type: "turn.completed";
  usage: Usage;
};

/** Indicates that a turn failed with an error. */
export type TurnFailedEvent = {
  type: "turn.failed";
  error: ThreadError;
};

/** Emitted when a new item is added to the thread. Typically the item is initially "in progress". */
export type ItemStartedEvent = {
  type: "item.started";
  item: ThreadItem;
};

/** Emitted when an item is updated. */
export type ItemUpdatedEvent = {
  type: "item.updated";
  item: ThreadItem;
};

/** Signals that an item has reached a terminal state—either success or failure. */
export type ItemCompletedEvent = {
  type: "item.completed";
  item: ThreadItem;
};

/** Details supplied by the server for an error or a failed turn. */
export type ThreadError = {
  message: string;
  /** The server's error classification, including the HTTP status when available. */
  codexErrorInfo?: CodexErrorInfo;
};

/** An error can precede a retry. Use turn.failed to detect terminal failure. */
export type ThreadErrorEvent = ThreadError & {
  type: "error";
};

/** Thrown by run() or by the next stream read after turn.failed. */
export class TurnFailedError extends Error {
  readonly codexErrorInfo?: CodexErrorInfo;

  constructor(error: ThreadError) {
    super(error.message);
    this.name = "TurnFailedError";
    this.codexErrorInfo = structuredClone(error.codexErrorInfo);
  }
}

/** Events yielded by Thread.runStreamed(). */
export type ThreadEvent =
  | ThreadStartedEvent
  | TurnStartedEvent
  | TurnCompletedEvent
  | TurnFailedEvent
  | ItemStartedEvent
  | ItemUpdatedEvent
  | ItemCompletedEvent
  | ThreadErrorEvent;
