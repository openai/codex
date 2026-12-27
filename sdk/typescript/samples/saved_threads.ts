#!/usr/bin/env node

import { Codex } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const [id, name] = process.argv.slice(2);

if (!id) {
  const { data } = await codex.listThreads({ limit: 10 });
  for (const thread of data) {
    console.log(thread.id, thread.name ?? thread.preview);
  }
} else {
  if (name !== undefined) {
    await codex.renameThread(id, name);
  }
  const thread = await codex.readThread(id);
  console.log(thread.name ?? thread.preview, thread.cwd);

  let cursor: string | null = null;
  do {
    const page = await codex.listThreadTurns(id, {
      cursor: cursor ?? undefined,
      limit: 10,
      sortDirection: "asc",
    });
    for (const turn of page.data) {
      for (const message of turn.messages) {
        console.log(message.role, message.text);
      }
    }
    cursor = page.nextCursor;
  } while (cursor !== null);
}
