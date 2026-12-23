import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";

import { expect, it } from "@jest/globals";

import { appServerOptions } from "../src/appServerOptions";

it("checks ancestor repositories and recognizes worktree files", async () => {
  const root = process.env.CODEX_HOME!;
  const workingDirectory = path.join(root, "subdir");
  await mkdir(workingDirectory);
  await writeFile(path.join(root, ".git"), "gitdir: ../repo/.git/worktrees/checkout");
  const { threadParams } = await appServerOptions("hello", { workingDirectory }, {}, false);
  expect(threadParams).toEqual({ threadSource: "user" });
});

it.each([null, true, "schema", []])(
  "rejects a non-object output schema (%j)",
  async (outputSchema) => {
    await expect(appServerOptions("hello", {}, { outputSchema }, false)).rejects.toThrow(
      "outputSchema must be a plain JSON object",
    );
  },
);

it("appends additional directories only after the server restores workspace roots", async () => {
  const { turnParams } = await appServerOptions(
    "hello",
    {
      skipGitRepoCheck: true,
      additionalDirectories: ["extra", "extra"],
    },
    {},
    true,
  );
  const cwd = process.cwd();
  const extra = path.resolve("extra");
  const restored = path.resolve("saved");
  expect(turnParams([cwd, restored]).runtimeWorkspaceRoots).toEqual([cwd, restored, extra]);
  expect(turnParams().runtimeWorkspaceRoots).toEqual([cwd, extra]);
});
