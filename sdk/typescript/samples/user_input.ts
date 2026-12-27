#!/usr/bin/env node

import { stdin, stdout } from "node:process";
import { createInterface } from "node:readline/promises";
import { stripVTControlCharacters } from "node:util";
import { Codex, type UserInputHandler } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();
const terminal = createInterface({ input: stdin, output: stdout });
let asking = false;

const onUserInput: UserInputHandler = async ({ questions }, signal) => {
  // This terminal can show one prompt at a time and echoes typed answers.
  if (asking || questions.some((q) => q.isSecret)) return null;
  asking = true;
  try {
    const answers: Record<string, string> = Object.create(null);
    for (const { id, question, options, isOther } of questions) {
      console.log(stripVTControlCharacters(question));
      for (const option of options ?? []) {
        console.log(stripVTControlCharacters(`  ${option.label} — ${option.description}`));
      }
      const hint = !options?.length ? "Your answer" : isOther ? "Label or write-in" : "Exact label";
      const answer = await terminal.question(`${hint} (Enter to skip): `, { signal });
      if (!answer.trim()) return null;
      answers[id] = answer;
    }
    return answers;
  } finally {
    asking = false;
  }
};

try {
  const result = await thread.run(
    "Use request_user_input to ask which language to greet me in. Then greet me.",
    {
      onUserInput,
      signal: AbortSignal.timeout(120_000),
    },
  );
  console.log(stripVTControlCharacters(result.finalResponse));
} finally {
  terminal.close();
  await thread.close();
}
