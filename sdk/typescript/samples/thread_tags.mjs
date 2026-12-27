#!/usr/bin/env node

import path from "node:path";
import { stdin, stdout } from "node:process";
import { createInterface } from "node:readline/promises";

import { Codex } from "@openai/codex-sdk";

const id = process.argv[2];
if (!id) {
  throw new Error("Run node samples/thread_tags.mjs <saved-thread-uuid>");
}

const codex = new Codex({
  codexPathOverride:
    process.env.CODEX_EXECUTABLE ?? path.resolve("../../codex-rs/target/debug/codex"),
});
codex.threadTags.set(id, ["demo", "review"]);
console.log("Threads tagged for review", codex.threadTags.find("review"));

if (stdin.isTTY && stdout.isTTY) {
  const prompt = createInterface({ input: stdin, output: stdout });
  try {
    console.log(
      "Deletion is permanent for everyone sharing the Codex store and can include subagent threads.",
    );
    const answer = await prompt.question(`Type ${id} to delete it, or press Enter to keep it: `);
    if (answer === id) {
      await codex.deleteThread(id, { confirm: true });
      console.log("Deleted thread", id);
    }
  } finally {
    prompt.close();
  }
}
