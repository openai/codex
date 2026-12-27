#!/usr/bin/env node

import { Codex, type StartThreadOptions } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const options: StartThreadOptions = {
  developerInstructions: "Give one concise revision and explain the change.",
};

// Keep the built-in coding guidance unless the caller explicitly requests a replacement.
if (process.argv.includes("--replace-base")) {
  options.baseInstructions = "You are a copy editor. Suggest edits to the supplied text only.";
}

const thread = codex.startThread(options);
const turn = await thread.run("Improve this sentence: The tests were run by the team.");
console.log(turn.finalResponse);
