#!/usr/bin/env node

import { Codex, SubagentTracker } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread({ sandboxMode: "read-only" });
const tracker = new SubagentTracker();
const { events } = await thread.runStreamed(
  "Ask a subagent to summarize the README in one sentence and wait for its answer.",
);

for await (const event of events) {
  for (const update of tracker.update(event)) {
    const { message, ...activity } = update;
    console.log(activity);
    if (message !== null) {
      console.log(message);
    } else if (update.agentStatus === "completed" || update.activity === "completed") {
      console.log("This completion event included no result text.");
    }
  }
}
