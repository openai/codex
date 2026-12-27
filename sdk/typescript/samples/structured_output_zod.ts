#!/usr/bin/env node

import { Codex } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";
import z from "zod";
import zodToJsonSchema from "zod-to-json-schema";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();

const schema = z.object({
  summary: z.string(),
  status: z.enum(["ok", "action_required"]),
});

const turn = await thread.run("Summarize repository status", {
  outputSchema: zodToJsonSchema(schema, { target: "openAi" }),
  parseOutput: schema.parse,
});

if (turn.output.ok) {
  console.log(turn.output.value.status, turn.output.value.summary);
} else {
  console.error(turn.output.error);
  process.exitCode = 1;
}
