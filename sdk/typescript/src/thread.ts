import { runAppServerTurn } from "./appServer";
import { ThreadEvent, Usage } from "./events";
import type { CodexCli } from "./cli";
import { TurnTools } from "./functionTools";
import { AgentMessageItem, ThreadItem } from "./items";
import { ThreadOptions } from "./threadOptions";
import { TurnOptions } from "./turnOptions";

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

/** Represent a thread of conversation with the agent. One thread can have multiple consecutive turns. */
export class Thread {
  private readonly _cli: CodexCli;
  private _id: string | null;
  private _registeredTools?: TurnTools["registered"];
  private _threadOptions: ThreadOptions;

  /** Returns the ID of the thread. Populated after the first turn starts. */
  public get id(): string | null {
    return this._id;
  }

  /* @internal */
  constructor(cli: CodexCli, threadOptions: ThreadOptions, id: string | null = null) {
    this._cli = cli;
    this._id = id;
    this._threadOptions = threadOptions;
  }

  /** Provides the input to the agent and streams events as they are produced during the turn. */
  async runStreamed(input: Input, turnOptions: TurnOptions = {}): Promise<StreamedTurn> {
    return { events: this.runStreamedInternal(input, turnOptions) };
  }

  private async *runStreamedInternal(
    input: Input,
    turnOptions: TurnOptions = {},
  ): AsyncGenerator<ThreadEvent> {
    // Another run can start a different thread while this one waits for a reply.
    const resumeId = this._id;
    const tools = new TurnTools(turnOptions.tools, this._registeredTools);
    const events = runAppServerTurn(
      this._cli,
      resumeId,
      this._threadOptions,
      input,
      turnOptions,
      tools,
    );
    for await (const event of events) {
      if (event.type === "thread.started") {
        // A resume response does not include the saved schemas. Only a new
        // thread can validate future calls against its complete catalog.
        this._registeredTools = tools.registered;
        this._id = event.thread_id;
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
            if (!text.trim()) {
              if (phase === "final_answer" || !blank?.phase) blank = event.item;
            } else if (phase === "final_answer") finalAnswer = text;
            else fallback = text;
          }
        }
        items.push(event.item);
      } else if (event.type === "turn.completed") {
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
