#!/usr/bin/env node

import { Codex } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();
try {
  await thread.run("Remember that our project is called Iris.");
} finally {
  await thread.close();
}
const id = thread.id;
if (!id) {
  throw new Error("No saved thread ID was returned.");
}

await codex.archiveThread(id);
console.log("Archived", id);
await codex.unarchiveThread(id);

const restored = codex.resumeThread(id);
try {
  const turn = await restored.run("What is our project called?");
  if (restored.id !== id) {
    throw new Error("The resumed thread has a different ID.");
  }
  console.log("Resumed", restored.id, turn.finalResponse);
} finally {
  await restored.close();
}
