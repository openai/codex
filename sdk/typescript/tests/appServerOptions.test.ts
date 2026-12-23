import { mkdir, readFile, realpath, writeFile } from "node:fs/promises";
import path from "node:path";
import { createInterface } from "node:readline";

import { expect, it, jest } from "@jest/globals";

import { appServerSpy } from "./appServerSpy";
import { appServerOptions } from "../src/appServerOptions";
import { CodexCli } from "../src/cli";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

it("checks ancestor repositories and recognizes worktree files", async () => {
  const root = process.env.CODEX_HOME!;
  const workingDirectory = path.join(root, "subdir");
  await mkdir(workingDirectory);
  await writeFile(path.join(root, ".git"), "gitdir: ../repo/.git/worktrees/checkout");
  const { startParams } = await appServerOptions("hello", { workingDirectory }, {});
  expect(startParams).toEqual({ threadSource: "user" });
});

it.each([null, true, "schema", []])(
  "rejects a non-object output schema (%j)",
  async (outputSchema) => {
    await expect(appServerOptions("hello", {}, { outputSchema })).rejects.toThrow(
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
  );
  const cwd = process.cwd();
  const extra = path.resolve("extra");
  const restored = path.resolve("saved");
  expect(turnParams([cwd, restored]).runtimeWorkspaceRoots).toEqual([cwd, restored, extra]);
  expect(turnParams().runtimeWorkspaceRoots).toEqual([cwd, extra]);
});

it("keeps project trust unchanged and honors explicit overrides on resume", async () => {
  const home = process.env.CODEX_HOME!;
  const configFile = path.join(home, "config.toml");
  const original = 'approval_policy = "on-request"\n';
  await writeFile(configFile, original);
  const workingDirectory = path.join(home, "project");
  await mkdir(path.join(workingDirectory, ".git"), { recursive: true });
  await writeFile(path.join(workingDirectory, ".git", "HEAD"), "ref: refs/heads/main\n");

  const proxy = await startResponsesTestProxy({
    responseBodies: ["first", "second"].map((id) =>
      sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
    ),
  });
  const { params, restore } = appServerSpy();
  const first = createTestClient({
    baseUrl: proxy.url,
    config: {
      model_reasoning_effort: "low",
      sandbox_workspace_write: { writable_roots: [home] },
    },
  });
  const second = createTestClient({
    baseUrl: proxy.url,
    config: { model_reasoning_effort: "medium" },
    configOverrides: ['model_reasoning_effort="high"', "sandbox_workspace_write.writable_roots=[]"],
  });
  try {
    const thread = first.client.startThread({ workingDirectory, sandboxMode: "workspace-write" });
    await thread.run("first");
    await second.client
      .resumeThread(thread.id!, { workingDirectory, sandboxMode: "workspace-write" })
      .run("second");
    expect(params("thread/resume")[0]?.runtimeWorkspaceRoots).toEqual([
      await realpath(workingDirectory),
    ]);
    expect(proxy.requests.map((request) => request.json)).toMatchObject([
      { reasoning: { effort: "low" } },
      { reasoning: { effort: "high" } },
    ]);
    expect(await readFile(configFile, "utf8")).toBe(original);
  } finally {
    restore();
    first.cleanup();
    second.cleanup();
    await proxy.close();
  }
}, 15000);

// Observe the policies the server actually selected, including restored permissions.
function observeThreadSettings() {
  const replies: unknown[] = [];
  const start = CodexCli.prototype.startAppServer;
  const spy = jest.spyOn(CodexCli.prototype, "startAppServer").mockImplementation(function (
    this: CodexCli,
    ...args
  ) {
    const child = start.call(this, ...args);
    createInterface({ input: child.stdout }).on("line", (line) => {
      const reply = JSON.parse(line);
      if (reply.id === "thread/start" || reply.id === "thread/resume") {
        replies.push(reply.result);
      }
    });
    return child;
  });
  return { replies, restore: spy.mockRestore };
}

it.each([
  { sandboxMode: "workspace-write", resumeMode: undefined },
  { sandboxMode: "read-only", resumeMode: undefined },
  { sandboxMode: "read-only", resumeMode: "read-only" },
] as const)(
  "clears extra roots in the saved directory ($sandboxMode, resume mode $resumeMode)",
  async ({ sandboxMode, resumeMode }) => {
    const home = await realpath(process.env.CODEX_HOME!);
    const extra = path.join(home, "extra");
    const cwd = path.join(home, "project");
    await mkdir(cwd);
    await mkdir(extra);
    await writeFile(path.join(home, "config.toml"), 'sandbox_mode = "workspace-write"\n');
    const proxy = await startResponsesTestProxy({
      responseBodies: ["first", "second"].map((id) =>
        sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
      ),
    });
    const first = createTestClient({
      baseUrl: proxy.url,
      config: { sandbox_workspace_write: { writable_roots: [extra] } },
    });
    const second = createTestClient({
      baseUrl: proxy.url,
      configOverrides: ["sandbox_workspace_write.writable_roots=[]"],
    });
    const { replies, restore } = observeThreadSettings();
    try {
      const thread = first.client.startThread({
        sandboxMode,
        workingDirectory: cwd,
        skipGitRepoCheck: true,
      });
      await thread.run("first");
      await second.client.resumeThread(thread.id!, { sandboxMode: resumeMode }).run("second");
      const sandbox = (writableRoots: string[]) =>
        sandboxMode === "workspace-write"
          ? { type: "workspaceWrite", writableRoots }
          : { type: "readOnly" };
      expect(replies).toMatchObject([
        { cwd, runtimeWorkspaceRoots: [cwd, extra], sandbox: sandbox([extra]) },
        { cwd, runtimeWorkspaceRoots: [cwd], sandbox: sandbox([]) },
      ]);
    } finally {
      restore();
      first.cleanup();
      second.cleanup();
      await proxy.close();
    }
  },
  15000,
);

it.each([
  { defaultMode: "danger-full-access", savedMode: "read-only" },
  { defaultMode: "workspace-write", savedMode: "read-only" },
  { defaultMode: "workspace-write", savedMode: "workspace-write" },
] as const)(
  "disables network on resume without changing $savedMode under a $defaultMode default",
  async ({ defaultMode, savedMode }) => {
    await writeFile(
      path.join(process.env.CODEX_HOME!, "config.toml"),
      `sandbox_mode = "${defaultMode}"\n[sandbox_workspace_write]\nnetwork_access = true\n`,
    );
    const proxy = await startResponsesTestProxy({
      responseBodies: ["first", "second"].map((id) =>
        sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
      ),
    });
    const { replies, restore } = observeThreadSettings();
    const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
    try {
      const thread = client.startThread({ sandboxMode: savedMode });
      await thread.run("first");
      await client.resumeThread(thread.id!, { networkAccessEnabled: false }).run("second");
      const type = savedMode === "workspace-write" ? "workspaceWrite" : "readOnly";
      expect(replies).toMatchObject([
        { sandbox: { type, networkAccess: savedMode === "workspace-write" } },
        { sandbox: { type, networkAccess: false } },
      ]);
    } finally {
      restore();
      cleanup();
      await proxy.close();
    }
  },
  15000,
);

it("stops before turn/start when a restored full-access sandbox still allows network", async () => {
  const proxy = await startResponsesTestProxy({
    responseBodies: ["first", "second"].map((id) =>
      sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
    ),
  });
  const { params, restore } = appServerSpy();
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  try {
    const thread = client.startThread({ sandboxMode: "danger-full-access" });
    await thread.run("first");
    await writeFile(
      path.join(process.env.CODEX_HOME!, "config.toml"),
      'sandbox_mode = "workspace-write"\n',
    );
    const resumed = client.resumeThread(thread.id!, { networkAccessEnabled: false });
    await expect(resumed.run("second")).rejects.toThrow("Cannot disable network access");
    expect(params("turn/start")).toHaveLength(1);
    expect(proxy.requests).toHaveLength(1);
  } finally {
    restore();
    cleanup();
    await proxy.close();
  }
}, 15000);
