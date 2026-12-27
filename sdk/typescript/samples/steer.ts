#!/usr/bin/env node

import { createInterface } from "node:readline";
import { stdin, stdout } from "node:process";
import { Codex, type ActiveTurn } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread({ sandboxMode: "read-only" });
const lines = createInterface({ input: stdin, output: stdout });
let active: ActiveTurn | undefined;

lines.on("line", async (line) => {
  const target = active;
  if (!target || !line.trim()) return;
  try {
    await target.steer(line);
    console.log(`Turn ${target.turnId} accepted the correction.`);
  } catch (error) {
    console.error("Could not steer the turn.", error);
  }
});

try {
  const result = await thread.run(process.argv[2] ?? "Review this repository's test coverage.", {
    onTurnStarted(turn) {
      active = turn;
      console.log(`Turn ${turn.turnId} started. Type a correction and press Enter.`);
    },
  });
  console.log(result.finalResponse);
} finally {
  lines.close();
}
