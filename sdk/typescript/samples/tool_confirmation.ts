#!/usr/bin/env node
import { randomInt } from "node:crypto";
import { createInterface } from "node:readline/promises";
import { Codex } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

// Escape bidirectional controls and other invisible characters.
function printable(value: unknown) {
  return JSON.stringify(value).replace(
    /[^ -~]/g,
    (unit) => `\\u${unit.charCodeAt(0).toString(16).padStart(4, "0")}`,
  );
}

// Install and trust the README's PreToolUse hook in a dedicated Codex home first.
const controller = new AbortController();
process.once("SIGINT", () => controller.abort());
try {
  const codex = new Codex({ codexPathOverride: codexPathOverride() });
  const thread = codex.startThread({ sandboxMode: "read-only" });
  let prompting = false;
  let sequence = 0;
  const result = await thread.run("Run pwd to check the current directory.", {
    signal: controller.signal,
    toolConfirmation: {
      timeoutMs: 15_000,
      async confirm(request, signal) {
        // One terminal cannot safely answer two concurrent questions.
        if (prompting) return false;
        prompting = true;
        const ui = createInterface({ input: process.stdin, output: process.stderr });
        ui.once("SIGINT", () => controller.abort());
        try {
          const code = `${++sequence}-${randomInt(100000, 1000000)}`;
          const answer = await ui.question(
            `${printable(request)}\nType ${code} to continue, or press Enter to deny. `,
            { signal },
          );
          return answer.trim() === code;
        } finally {
          ui.close();
          prompting = false;
        }
      },
    },
  });
  console.log(printable(result.finalResponse));
} catch (error) {
  console.error(printable(error instanceof Error ? error.message : "Turn failed"));
  process.exitCode = 1;
}
