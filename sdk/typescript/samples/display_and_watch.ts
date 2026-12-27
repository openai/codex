#!/usr/bin/env node

import { Codex, getDisplayText, watchLocalFile } from "@openai/codex-sdk";

import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();
const controller = new AbortController();
const cancel = () => controller.abort();
const { signal } = controller;

const watch = watchLocalFile(process.argv[2] ?? "README.md", {
  signal,
  onChange: ({ path, type }) => console.log(type, path),
  onError: (error) => console.error("Watch stopped", error),
});

process.once("SIGINT", cancel);
try {
  const { events } = await thread.runStreamed("Summarize this project in one sentence.", {
    signal,
  });
  for await (const event of events) {
    if (event.type === "item.completed") {
      const display = getDisplayText(event.item, (text, context) =>
        context.type === "reasoning" ? null : text.replaceAll(process.cwd(), "."),
      );
      if (display !== null) {
        console.log(display);
      }
    } else if (event.type === "turn.failed") {
      throw new Error(event.error.message);
    }
  }
} finally {
  process.off("SIGINT", cancel);
  watch.close();
  await thread.close();
}
