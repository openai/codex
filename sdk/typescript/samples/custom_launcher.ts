#!/usr/bin/env node

import { spawn } from "node:child_process";
import path from "node:path";
import { Codex, type CodexLauncher } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

// From sdk/typescript after building, run CODEX_EXECUTABLE=/path/to/codex node samples/custom_launcher.ts
const executable = path.resolve(codexPathOverride());
const launcher: CodexLauncher = ({ args, cwd, env }) => {
  const child = spawn(executable, args, { cwd, env, windowsHide: true });
  child.once("spawn", () => console.error("Started Codex process", child.pid));
  child.once("close", () => console.error("Closed Codex process", child.pid));
  return child;
};

const codex = new Codex({ launcher });
const thread = codex.startThread();
try {
  const turn = await thread.run("Summarize this repository");
  console.log(turn.finalResponse);
} finally {
  await thread.close();
}
