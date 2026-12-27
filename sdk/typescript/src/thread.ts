import { runAppServerTurn } from "./appServer";
import { AppServerSession } from "./appServerConnection";
import { missingUsage, summaryAnswer, willRetry } from "./appServerEvents";
import { ThreadEvent, Usage } from "./events";
import { abortError, type CodexCli } from "./cli";
import { TurnTools } from "./functionTools";
import { AgentMessageItem, ThreadItem } from "./items";
import { StartThreadOptions, ThreadInstructions, ThreadOptions } from "./threadOptions";
import { StructuredRunOptions, TurnOptions } from "./turnOptions";

const emptyCatalog: TurnTools["definitions"] = [];

/** Completed turn. */
export type Turn = {
  items: ThreadItem[];
  /** The server's selected answer, or the last final answer, unphased message or empty string. */
  finalResponse: string;
  usage: Usage | null;
};

/** Alias for `Turn` to describe the result of `run()`. */
export type RunResult = Turn;

/** A completed turn with its original finalResponse and the outcome of local validation. */
export type StructuredRunResult<T> = RunResult & {
  output:
    | { ok: true; value: T; repaired: boolean }
    | { ok: false; error: unknown; repairError?: unknown };
};

type OutputCallbacks<T> = Partial<Pick<StructuredRunOptions<T>, "parseOutput" | "repairOutput">>;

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
  prompts: Pick<TurnOptions, "onUserInput" | "onMcpElicitation"> | undefined,
): TurnOptions {
  const {
    onNotification,
    onTurnStarted,
    cyberAccessProgram,
    outputSchema,
    preserveInputOrder,
    tools,
  } = options;
  return {
    onNotification: onNotification?.bind(options),
    onTurnStarted: onTurnStarted?.bind(options),
    cyberAccessProgram,
    outputSchema,
    preserveInputOrder,
    tools,
    onUserInput: prompts?.onUserInput,
    onMcpElicitation: prompts?.onMcpElicitation,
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
  private readonly _instructions?: ThreadInstructions;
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
    } else if (id === null) {
      this._instructions = {
        developerInstructions: validateInstructions(
          "developerInstructions",
          threadOptions.developerInstructions,
        ),
        baseInstructions: validateInstructions("baseInstructions", threadOptions.baseInstructions),
      };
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

  private promptHandlers(options: TurnOptions) {
    // Isolated jobs allow only app functions. Don't even read prompt getters.
    if (this._isolation) return;
    const { onUserInput, onMcpElicitation } = options;
    if (onUserInput !== undefined || onMcpElicitation !== undefined)
      return { onUserInput, onMcpElicitation };
  }

  /** Provides the input to the agent and streams events as they are produced during the turn. */
  async runStreamed(input: Input, turnOptions: TurnOptions = {}): Promise<StreamedTurn> {
    let options: TurnOptions | undefined;
    try {
      const { toolConfirmation } = turnOptions;
      const prompts = this.promptHandlers(turnOptions);
      if (toolConfirmation !== undefined || prompts) {
        // Pin the signal even if a later getter throws. Never retry a failed getter.
        options = {};
        options.signal = turnOptions.signal;
        options = snapshotOptions(turnOptions, options.signal, toolConfirmation, prompts);
      }
    } catch (error) {
      if (!options) {
        // A handler getter failed before we read the signal. Reusing the caller's
        // options could make a failed turn look pre-aborted and replay its queue.
        options = {};
        try {
          options.signal = turnOptions.signal;
        } catch {
          // Preserve the first setup error without retrying either getter.
        }
      }
      // Only the first read claims the queue and any isolated job attempt.
      return { events: this.runStreamedInternal(input, options, { error }) };
    }

    // Async generators queue return/throw behind a pending next(). Interrupt
    // the read even when it is waiting for a server event or a notification handler.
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

  private async *runStreamedInternal<T>(
    input: Input,
    turnOptions: TurnOptions | StructuredRunOptions<T>,
    stream?: { options?: TurnOptions; closed?: AbortSignal; error?: unknown },
    callbacks?: OutputCallbacks<T>,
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

    // Streams already checked the prompt handlers. Keep ordinary streams lazy
    // and take the queue before reading any setup options for run().
    const options =
      stream?.options ??
      snapshotOptions(
        turnOptions,
        signal,
        stream ? undefined : turnOptions.toolConfirmation,
        stream ? undefined : this.promptHandlers(turnOptions),
      );
    const known = resumeId ? this._cli.toolDefinitions.get(resumeId) : undefined;
    const tools = new TurnTools(options.tools, known, this._cli.toolCallQueue, !!this._isolation);
    // Claim the job, context and tools before any output callback getter can re-enter run().
    if (callbacks && options.outputSchema !== undefined && "parseOutput" in turnOptions) {
      const { parseOutput } = turnOptions;
      if (typeof parseOutput === "function") {
        callbacks.parseOutput = parseOutput;
        callbacks.repairOutput = turnOptions.repairOutput;
      }
    }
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
      this._instructions,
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

  /** Run the turn, then decode and validate the final response with `parseOutput`. */
  async run<T>(
    input: Input,
    turnOptions: StructuredRunOptions<T>,
  ): Promise<StructuredRunResult<Awaited<T>>>;
  /** Provides the input to the agent and returns the completed turn. */
  async run(input: Input, turnOptions?: TurnOptions): Promise<Turn>;
  async run<T>(
    input: Input,
    turnOptions: TurnOptions | StructuredRunOptions<T> = {},
  ): Promise<Turn | StructuredRunResult<Awaited<T>>> {
    const callbacks: OutputCallbacks<T> = {};
    const generator = this.runStreamedInternal(input, turnOptions, undefined, callbacks);
    const items: ThreadItem[] = [];
    let finalAnswer: string | undefined;
    let fallback: string | undefined;
    let blank: AgentMessageItem | undefined;
    let usage: Usage | null = null;
    let retrying = false;
    for await (const event of generator) {
      if (event.type === "error" && willRetry in event) retrying = true;
      const answer =
        event.type === "item.completed" &&
        event.item.type === "agent_message" &&
        (event.item.phase === "final_answer" || event.item.phase === undefined)
          ? event.item
          : undefined;
      // A retry may only produce progress or compact the turn. Wait for a replacement answer.
      if (event.type === "turn.started" || (retrying && answer)) {
        retrying = false;
        finalAnswer = undefined;
        fallback = undefined;
        blank = undefined;
      }
      if (event.type === "item.completed") {
        if (answer) {
          const { phase, text } = answer;
          // When all candidates are blank, use the same phase precedence.
          if (!/[\S\uFEFF]/u.test(text)) {
            if (phase === "final_answer" || !blank?.phase) blank = answer;
          } else if (phase === "final_answer") finalAnswer = text;
          else fallback = text;
        }
        items.push(event.item);
      } else if (event.type === "turn.completed") {
        if (fallback && summaryAnswer in event && event[summaryAnswer] === fallback) {
          finalAnswer = fallback;
        }
        if (missingUsage in event.usage) continue;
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
    const finalResponse = finalAnswer ?? fallback ?? blank?.text ?? "";
    const turn = { items, finalResponse, usage };
    const { parseOutput, repairOutput } = callbacks;
    if (parseOutput) {
      const output = await parseStructuredOutput(finalResponse, parseOutput, repairOutput);
      return { ...turn, output };
    }
    return turn;
  }
}

async function parseStructuredOutput<T>(
  finalResponse: string,
  parseOutput: StructuredRunOptions<T>["parseOutput"],
  repairOutput: StructuredRunOptions<T>["repairOutput"],
): Promise<StructuredRunResult<Awaited<T>>["output"]> {
  const parse = (text: string) => parseOutput(JSON.parse(text));
  try {
    return { ok: true, value: await parse(finalResponse), repaired: false };
  } catch (error) {
    if (!repairOutput) {
      return { ok: false, error };
    }
    try {
      const replacement = await repairOutput(finalResponse, error);
      return { ok: true, value: await parse(replacement), repaired: true };
    } catch (repairError) {
      return { ok: false, error, repairError };
    }
  }
}

function validateInstructions(name: keyof ThreadInstructions, value?: string): string | undefined {
  if (value === undefined) {
    return undefined;
  }
  // Include Unicode NEXT LINE in addition to JavaScript whitespace.
  if (typeof value !== "string" || /^[\s\u0085]*$/u.test(value)) {
    throw new Error(`${name} must be a non-empty string`);
  }
  // In Unicode mode a valid pair matches one code point outside the surrogate range.
  if (/[\uD800-\uDFFF]/u.test(value)) {
    throw new Error(`${name} must be well-formed Unicode`);
  }
  return value;
}
