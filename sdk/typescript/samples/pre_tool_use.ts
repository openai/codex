#!/usr/bin/env node

import { fileURLToPath } from "node:url";
import { Codex, PreToolUseHookReviewError, runPreToolUseHook } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";
import { preToolUseConfig } from "./pre_tool_use_config.ts";

const script = fileURLToPath(import.meta.url);

function run(pin?: { key: string; hash: string }) {
  const codex = new Codex({
    codexPathOverride: codexPathOverride(),
    ...preToolUseConfig(script, pin),
  });
  return codex
    .startThread({ sandboxMode: "read-only", approvalPolicy: "never" })
    .run("Run ls -la, then run ls -a. Report what happened.");
}

if (process.argv[2] === "--hook") {
  await runPreToolUseHook(new URL("./pre_tool_use_policy.ts", import.meta.url));
} else {
  // Inspect without granting trust. Use only the key for this exact declaration.
  const review = await run().catch((error: unknown) => error);
  if (!(review instanceof PreToolUseHookReviewError)) throw review;
  if (process.argv[2] !== review.hash) {
    console.log("Review the declaration, script and policy before passing the hash.");
    console.log(JSON.stringify(preToolUseConfig(script).config));
    console.log(review.hash);
  } else {
    console.log((await run({ key: review.key, hash: review.hash })).finalResponse);
  }
}
