#!/usr/bin/env node

import { readLocalFile } from "@openai/codex-sdk";

const [, , root, relativePath] = process.argv;
if (!root || !relativePath) {
  throw new Error(
    "Usage (Node.js 24): node samples/read_local_file.ts <absolute-workspace> <relative-file>",
  );
}

const text = await readLocalFile(relativePath, {
  root,
  maxBytes: 64 * 1024,
  encoding: "utf8",
});
process.stdout.write(text);
