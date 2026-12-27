import { toUSVString } from "node:util";
import type { ToolRequestUserInputParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ToolRequestUserInputParams";
import type { ToolRequestUserInputResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ToolRequestUserInputResponse";

/** Questions from the agent, with the thread, turn and item that requested them. */
export type UserInputRequest = ToolRequestUserInputParams;

type Answers = Record<string, string> | null;

/** Return one answer per question ID, or null to skip the whole request. */
export type UserInputHandler = (
  request: UserInputRequest,
  signal: AbortSignal,
) => Answers | Promise<Answers>;

function nonblank(value: unknown): value is string {
  // JavaScript's \s omits Unicode NEXT LINE.
  return typeof value === "string" && /[^\s\u0085]/u.test(value) && toUSVString(value) === value;
}

function validQuestions({ itemId, questions, isBlocking }: UserInputRequest) {
  if (!nonblank(itemId) || typeof isBlocking !== "boolean" || !Array.isArray(questions))
    return false;
  const ids = new Set<string>();
  for (const question of questions) {
    if (
      !nonblank(question?.id) ||
      ids.has(question.id) ||
      typeof question.header !== "string" ||
      !nonblank(question.question) ||
      typeof question.isSecret !== "boolean" ||
      typeof question.isOther !== "boolean" ||
      (question.options !== null &&
        (!Array.isArray(question.options) ||
          question.options.some(
            (option) => !nonblank(option?.label) || typeof option.description !== "string",
          )))
    )
      return false;
    ids.add(question.id);
  }
  return ids.size > 0;
}

export async function answerUserInput(
  request: UserInputRequest,
  handler: UserInputHandler,
  signal: AbortSignal,
): Promise<ToolRequestUserInputResponse> {
  const skipped = { answers: {} };
  if (signal.aborted || !validQuestions(request)) return skipped;
  try {
    // Validate against the original choices even if the host edits its copy.
    const values = await handler(structuredClone(request), signal);
    if (
      signal.aborted ||
      !values ||
      typeof values !== "object" ||
      Array.isArray(values) ||
      Object.keys(values).length !== request.questions.length
    )
      return skipped;
    // Question IDs come from the model and can include "__proto__".
    const answers: ToolRequestUserInputResponse["answers"] = Object.create(null);
    for (const { id, options, isOther } of request.questions) {
      if (!Object.hasOwn(values, id)) return skipped;
      const value = values[id];
      if (!nonblank(value)) return skipped;
      if (options?.length && !isOther && !options.some(({ label }) => label === value))
        return skipped;
      answers[id] = { answers: [value] };
    }
    return { answers };
  } catch {
    // Keep host exceptions and partial answers out of the conversation.
    return skipped;
  }
}
