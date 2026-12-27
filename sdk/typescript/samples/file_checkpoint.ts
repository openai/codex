#!/usr/bin/env node

import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { Codex, runWithFileCheckpoint } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const workingDirectory = fs.realpathSync.native(
  fs.mkdtempSync(path.join(os.tmpdir(), "codex-draft-")),
);
try {
  const draft = path.join(workingDirectory, "draft.md");
  fs.writeFileSync(draft, "Unpublished notes\n");
  const codex = new Codex({
    codexPathOverride: codexPathOverride(),
    // Keep the parent of the disposable workspace outside the writable roots.
    config: {
      sandbox_workspace_write: { exclude_slash_tmp: true, exclude_tmpdir_env_var: true },
    },
  });
  const thread = codex.startThread({
    workingDirectory,
    sandboxMode: "workspace-write",
    skipGitRepoCheck: true,
  });
  const { checkpoint } = await runWithFileCheckpoint(
    { workingDirectory, paths: ["draft.md"] },
    () => thread.run("Use apply_patch to add a heading to draft.md.").finally(() => thread.close()),
  );

  const [change] = checkpoint.preview();
  if (change && !change.conflict && change.after) {
    console.log("Proposed draft", new TextDecoder().decode(change.after));
    // Only restore while the app has exclusive access. In a shared editor,
    // stop any remaining workspace writers before the user requests undo.
    console.log(checkpoint.restore());
  } else {
    console.log("No restorable draft", change);
  }
} finally {
  fs.rmSync(workingDirectory, { recursive: true, force: true });
}
