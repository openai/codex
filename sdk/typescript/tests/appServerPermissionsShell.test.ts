import { mkdir, realpath, rename, symlink, unlink, writeFile } from "node:fs/promises";
import path from "node:path";

import { expect, it } from "@jest/globals";

import type { CodexConfigObject } from "../src/codexOptions";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

const itWithShell = process.platform === "win32" ? it.skip : it;

itWithShell.each([
  { name: "a read-only profile", profile: ":read-only", expected: "readonly readonly readonly" },
  { name: "a named workspace profile", profile: "scoped", expected: "writable readonly readonly" },
  { name: "relative legacy roots", profile: undefined, expected: "writable writable readonly" },
  {
    name: "roots relative to a linked project",
    profile: undefined,
    linked: true,
    expected: "writable readonly writable",
  },
  {
    name: "an additional directory and a retargeted symlink",
    linked: true,
    retarget: true,
    expected: "writable readonly writable",
  },
])(
  "keeps $name effective in the shell across turns and a fresh resume",
  async ({ profile, expected, linked, retarget }) => {
    const root = await realpath(process.env.CODEX_HOME!);
    const home = path.join(root, "codex");
    const project = path.join(root, "work", "project");
    const workingDirectory = linked ? path.join(root, "link") : project;
    await mkdir(home, { mode: 0o700 });
    await mkdir(project, { recursive: true });
    if (linked) await symlink(project, workingDirectory, "dir");
    const sibling = path.join(root, "work", "shared");
    await mkdir(sibling);
    await mkdir(path.join(root, "shared"));
    await writeFile(
      path.join(home, "config.toml"),
      'sandbox_mode = "workspace-write"\nsandbox_workspace_write.writable_roots = []\n[permissions.scoped.filesystem]\n":root" = "read"\n":workspace_roots" = "write"\n',
    );
    await writeFile(path.join(workingDirectory, "fixture"), "");
    // Check the project, its physical sibling and the sibling of CODEX_HOME.
    const cmd = `test -f fixture || exit 2
for dir in ../project ../shared ../../shared; do
  test -d "$dir" || exit 3
  if (echo test > "$dir/probe-$$") 2>/dev/null; then echo writable; else echo readonly; fi
done`;
    // An explicit follow-up would mask an incorrect cwd saved on the first turn.
    const steps = retarget
      ? ["initial"]
      : linked
        ? ["initial", "fresh", "second"]
        : ["initial", "second", "fresh"];
    if (linked) steps.push("explicit");
    const proxy = await startResponsesTestProxy({
      responseBodies: steps.flatMap((step) => [
        sse(
          responseStarted(step),
          {
            type: "response.output_item.done",
            item: {
              type: "function_call",
              call_id: step,
              name: "exec_command",
              arguments: JSON.stringify({ cmd, login: false }),
            },
          },
          responseCompleted(step),
        ),
        sse(
          responseStarted(step + "-done"),
          assistantMessage("ok"),
          responseCompleted(step + "-done"),
        ),
      ]),
    });
    const makeClient = (config: CodexConfigObject) =>
      createTestClient({
        baseUrl: proxy.url,
        config: {
          ...config,
          sandbox_workspace_write: {
            ...(retarget ? {} : { writable_roots: ["../shared"] }),
            exclude_slash_tmp: true,
            exclude_tmpdir_env_var: true,
          },
        },
        inheritEnv: false,
        env: { CODEX_HOME: home, HOME: home, PATH: process.env.PATH ?? "" },
      });
    const selectors: CodexConfigObject = linked ? {} : { sandbox_mode: "workspace-write" };
    if (profile) selectors.default_permissions = profile;
    const first = makeClient(selectors);
    // A fresh client can inherit a named profile without repeating its selector.
    const second = makeClient(profile === "scoped" ? {} : selectors);
    const options = {
      model: "fixture",
      workingDirectory,
      skipGitRepoCheck: true,
      additionalDirectories: retarget ? [path.join(root, "shared")] : undefined,
    };
    const thread = first.client.startThread(options);
    try {
      const outcomes = [];
      for (const step of steps) {
        if (retarget && step === "explicit") {
          await unlink(workingDirectory);
          await symlink(sibling, workingDirectory, "dir");
          await rename(path.join(project, "fixture"), path.join(sibling, "fixture"));
        }
        const current =
          step === "fresh"
            ? second.client.resumeThread(thread.id!, { skipGitRepoCheck: true })
            : step === "explicit"
              ? second.client.resumeThread(thread.id!, options)
              : thread;
        const result = await current.run(step, { signal: AbortSignal.timeout(15000) });
        const command = result.items.find((item) => item.type === "command_execution");
        outcomes.push([
          step,
          command?.exit_code,
          command?.aggregated_output.trim().replace(/\s+/g, " "),
        ]);
      }
      expect(outcomes).toEqual(
        steps.map((step) => [
          step,
          0,
          retarget && step === "explicit" ? "readonly writable writable" : expected,
        ]),
      );
    } finally {
      first.cleanup();
      second.cleanup();
      await proxy.close();
    }
  },
  50000,
);
