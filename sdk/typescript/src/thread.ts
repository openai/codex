import { runAppServerTurn } from "./appServer";
import { AppServerSession } from "./appServerConnection";
import { missingUsage } from "./appServerEvents";
import { ThreadEvent, Usage } from "./events";
import { abortError, type CodexCli } from "./cli";
import { TurnTools } from "./functionTools";
import { AgentMessageItem, ThreadItem } from "./items";
import { StartThreadOptions, ThreadOptions } from "./threadOptions";
import { TurnOptions } from "./turnOptions";

const emptyCatalog: TurnTools["definitions"] = [];

/** Completed turn. */
export type Turn = {
  items: ThreadItem[];
  /** The last final answer, falling back to the last message without a phase or an empty string. */
  finalResponse: string;
  usage: Usage | null;
};

/** Alias for `Turn` to describe the result of `run()`. */
export type RunResult = Turn;

/** The result of the `runStreamed` method. */
export type StreamedTurn = {
  events: AsyncGenerator<ThreadEvent>;
};

/** Alias for `StreamedTurn` to describe the result of `runStreamed()`. */
export type RunStreamedResult = StreamedTurn;

/** An input to send to the agent. */
export type UserInput =
  | {
      type: "text";
      text: string;
    }
  | {
      type: "local_image";
      path: string;
    };

export type Input = string | UserInput[];

// Pin the caller's callbacks and cancellation signal for this turn. In
// particular, never re-read a mutable toolConfirmation option during startup.
function snapshotOptions(
  options: TurnOptions,
  signal: AbortSignal | undefined,
  toolConfirmation: TurnOptions["toolConfirmation"],
  onUserInput: TurnOptions["onUserInput"],
): TurnOptions {
  const { onNotification, cyberAccessProgram, outputSchema, tools } = options;
  return {
    onNotification: onNotification?.bind(options),
    cyberAccessProgram,
    outputSchema,
    tools,
    onUserInput,
    toolConfirmation:
      toolConfirmation === undefined
        ? undefined
        : {
            confirm: toolConfirmation.confirm.bind(toolConfirmation),
            timeoutMs: toolConfirmation.timeoutMs,
          },
    signal,
  };
}

// Keep pending user text out of JSON while allowing proxied Thread instances.
const queuedContext = Symbol("queuedContext");

/** Represent a thread of conversation with the agent. One thread can have multiple consecutive turns. */
export class Thread {
  private readonly _cli: CodexCli;
  private readonly _session: AppServerSession;
  private readonly _threadOptions: ThreadOptions;
  private readonly _isolation?: StartThreadOptions["isolatedDynamicTools"];
  private _isolationUsed = false;
  private [queuedContext]: UserInput[] = [];

  /** Returns the ID of the thread. Populated after the first turn starts. */
  public get id(): string | null {
    return this._session.threadId;
  }

  /* @internal */
  constructor(cli: CodexCli, threadOptions: StartThreadOptions, id: string | null = null) {
    this._cli = cli;
    this._session = new AppServerSession(id, cli);
    this._threadOptions = threadOptions;
    const isolation = threadOptions.isolatedDynamicTools;
    if (isolation !== undefined) {
      const { baseInstructions, developerInstructions } = isolation ?? {};
      for (const [name, value] of Object.entries({ baseInstructions, developerInstructions })) {
        if (typeof value !== "string" || !value.trim()) {
          throw new Error(`isolatedDynamicTools requires a nonblank ${name} string`);
        }
      }
      // Capture both strings now, even if the caller later reuses the options object.
      this._isolation = { baseInstructions, developerInstructions };
    }
  }

  /**
   * Prepend trusted user input to the next prompt on this instance.
   * Queued text has the same authority as the question. Return untrusted data from a tool.
   * The first run() or first read of a stream claims all queued text in order,
   * unless already aborted. Later failure or cancellation does not restore it.
   */
  queueContext(text: string): void {
    this[queuedContext].push({ type: "text", text });
  }

  /** Release a command left running between turns. The saved thread can still be resumed. */
  async close(): Promise<void> {
    await this._session.close();
  }

  private userInputHandler(options: TurnOptions) {
    // Isolated jobs allow only app functions, even when callers reuse turn options.
    return this._isolation ? undefined : options.onUserInput;
  }

  /** Provides the input to the agent and streams events as they are produced during the turn. */
  async runStreamed(input: Input, turnOptions: TurnOptions = {}): Promise<StreamedTurn> {
    let options: TurnOptions | undefined;
    try {
      const { toolConfirmation } = turnOptions;
      const onUserInput = this.userInputHandler(turnOptions);
      if (toolConfirmation === undefined && onUserInput === undefined)
        return { events: this.runStreamedInternal(input, turnOptions, {}) };

      // Pin the signal even if a later getter throws. Never retry a failed getter.
      options = {};
      options.signal = turnOptions.signal;
      options = snapshotOptions(turnOptions, options.signal, toolConfirmation, onUserInput);
    } catch (error) {
      // Only the first read claims the queue and any isolated job attempt.
      return { events: this.runStreamedInternal(input, options ?? turnOptions, { error }) };
    }

    // Async generators queue return/throw behind a pending next(). Revoke a
    // live prompt immediately, even when the next event depends on it.
    const closed = new AbortController();
    const events = this.runStreamedInternal(input, turnOptions, {
      options,
      closed: closed.signal,
    });
    const finish = events.return.bind(events);
    const fail = events.throw.bind(events);
    events.return = (value) => {
      closed.abort();
      return finish(value);
    };
    events.throw = (error) => {
      closed.abort();
      return fail(error);
    };
    return { events };
  }

  private async *runStreamedInternal(
    input: Input,
    turnOptions: TurnOptions = {},
    stream?: { options?: TurnOptions; closed?: AbortSignal; error?: unknown },
  ): AsyncGenerator<ThreadEvent> {
    // Another run can start a different thread while this one waits for a reply.
    const resumeId = this.id;
    if (this._isolation) {
      // A failed setup still consumes the attempt, even if a getter threw during submission.
      if (resumeId !== null || this._isolationUsed) {
        throw new Error("Start a new thread for each isolated job.");
      }
      this._isolationUsed = true;
    }

    // A throwing signal getter is a setup failure. Only a pre-aborted turn keeps the queue.
    const context = this[queuedContext];
    this[queuedContext] = [];
    const { signal } = stream?.options ?? turnOptions;
    if (signal?.aborted) {
      this[queuedContext] = context.concat(this[queuedContext]);
      throw abortError(signal);
    }
    if (stream && "error" in stream) throw stream.error;
    if (context.length > 0) {
      input = context.concat(typeof input === "string" ? { type: "text", text: input } : input);
    }

    // Streams already captured both callbacks. Keep ordinary streams lazy
    // and take the queue before reading any setup options for run().
    const options =
      stream?.options ??
      snapshotOptions(
        turnOptions,
        signal,
        stream ? undefined : turnOptions.toolConfirmation,
        stream ? undefined : this.userInputHandler(turnOptions),
      );
    const known = resumeId ? this._cli.toolDefinitions.get(resumeId) : undefined;
    let suppliedTools = options.tools;
    if (this._isolation) {
      // Register the same tools we validate, even if the caller uses array accessors.
      suppliedTools = [...(suppliedTools ?? [])];
      for (const tool of suppliedTools) {
        if (
          ("namespace" in tool && tool.namespace !== undefined) ||
          ("deferLoading" in tool && tool.deferLoading)
        ) {
          throw new Error("isolatedDynamicTools does not support namespaces or deferred functions");
        }
      }
    }
    const tools = new TurnTools(suppliedTools, known, this._cli.toolCallQueue);
    const events = runAppServerTurn(
      this._cli,
      this._session,
      resumeId,
      this._threadOptions,
      input,
      options,
      tools,
      this._isolation,
      stream?.closed,
    );
    for await (const event of events) {
      if (event.type === "thread.started") {
        if (
          !this._isolation &&
          !options.toolConfirmation &&
          tools.registered === tools.definitions
        ) {
          const catalog = tools.definitions.length ? tools.definitions : emptyCatalog;
          this._cli.toolDefinitions.set(event.thread_id, catalog);
        }
        this._session.select(event.thread_id);
      }
      yield event;
    }
  }

  /** Provides the input to the agent and returns the completed turn. */
  async run(input: Input, turnOptions: TurnOptions = {}): Promise<Turn> {
    const generator = this.runStreamedInternal(input, turnOptions);
    const items: ThreadItem[] = [];
    let finalAnswer: string | undefined;
    let fallback: string | undefined;
    let blank: AgentMessageItem | undefined;
    let usage: Usage | null = null;
    for await (const event of generator) {
      if (event.type === "turn.started") {
        finalAnswer = undefined;
        fallback = undefined;
        blank = undefined;
      } else if (event.type === "item.completed") {
        if (event.item.type === "agent_message") {
          const { phase, text } = event.item;
          if (phase === "final_answer" || phase === undefined) {
            // When all candidates are blank, use the same phase precedence.
            if (!/[\S\uFEFF]/u.test(text)) {
              if (phase === "final_answer" || !blank?.phase) blank = event.item;
            } else if (phase === "final_answer") finalAnswer = text;
            else fallback = text;
          }
        }
        items.push(event.item);
      } else if (event.type === "turn.completed" && !(missingUsage in event.usage)) {
        if (usage === null) {
          usage = event.usage;
        } else {
          usage.input_tokens += event.usage.input_tokens;
          usage.cached_input_tokens += event.usage.cached_input_tokens;
          usage.cache_write_input_tokens += event.usage.cache_write_input_tokens;
          usage.output_tokens += event.usage.output_tokens;
          usage.reasoning_output_tokens += event.usage.reasoning_output_tokens;
        }
      }
    }
    return { items, finalResponse: finalAnswer ?? fallback ?? blank?.text ?? "", usage };
  }
}
