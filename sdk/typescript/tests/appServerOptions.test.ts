import { mkdir, readFile, realpath, symlink, unlink, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";

import { expect, it, jest } from "@jest/globals";

import { appServerSpy } from "./appServerSpy";
import { appServerOptions } from "../src/appServerOptions";
import { CodexCli } from "../src/cli";
import { Codex } from "../src/codex";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { codexExecPath, createTestClient } from "./testCodex";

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

it("expands the inherited home but never falls back to it for a custom environment", async () => {
  const options = { skipGitRepoCheck: true, additionalDirectories: ["~/shared"] };
  const inherited = await appServerOptions("hello", options, {});
  expect(inherited.turnParams().runtimeWorkspaceRoots).toContain(path.join(homedir(), "shared"));
  await expect(appServerOptions("hello", options, {}, {})).rejects.toThrow(/additionalDirectories/);
});

it("resolves parent components before following working directory symlinks", async () => {
  const root = await realpath(process.env.CODEX_HOME!);
  const linked = path.join(root, "link");
  const target = path.join(root, "other", "child");
  const sibling = path.join(root, "sibling");
  await mkdir(target, { recursive: true });
  await mkdir(sibling);
  await mkdir(path.join(root, "other", "sibling"));
  await symlink(target, linked, "junction");

  const options = { skipGitRepoCheck: true, workingDirectory: `${linked}/../sibling` };
  const resolved = await appServerOptions("hello", options, {});
  expect(resolved.cwd).toBe(sibling);
  expect(resolved.resumeParams.cwd).toBe(sibling);
  const linkedCwd = await appServerOptions(
    "hello",
    { ...options, workingDirectory: linked, additionalDirectories: ["../sibling"] },
    {},
  );
  expect(linkedCwd.turnParams([target]).runtimeWorkspaceRoots).toEqual([linked, sibling]);
  // Windows normalizes parent components before checking the path.
  if (process.platform !== "win32") {
    await expect(
      appServerOptions("hello", { ...options, workingDirectory: `${root}/missing/../sibling` }, {}),
    ).rejects.toThrow(/ENOENT/);
  }
});

it("checks a linked project's config before starting even without SDK overrides", async () => {
  const home = await realpath(process.env.CODEX_HOME!);
  const project = path.join(home, "project");
  const inside = path.join(project, "inside");
  const outside = path.join(home, "outside");
  await mkdir(path.join(project, ".git"), { recursive: true });
  await writeFile(path.join(project, ".git", "HEAD"), "ref: refs/heads/main\n");
  await mkdir(path.join(project, ".codex"));
  await writeFile(
    path.join(project, ".codex", "config.toml"),
    'default_permissions = ":read-only"\n',
  );
  await mkdir(inside);
  await mkdir(path.join(outside, "child"), { recursive: true });
  await symlink(inside, path.join(project, "local"), "junction");
  await symlink(path.join(outside, "child"), path.join(project, "external"), "junction");
  const alias = path.join(outside, "alias");
  await symlink(project, alias, "junction");
  const proxy = await startResponsesTestProxy({
    responseBodies: ["local", "alias", "nested", "empty", "unexpected"].map((id) =>
      sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
    ),
  });
  try {
    const config = `model_provider = "mock"
features.plugins = false
sandbox_mode = "workspace-write"
[model_providers.mock]
name = "Mock"
base_url = "${proxy.url}"
wire_api = "responses"
supports_websockets = false
[projects.${JSON.stringify(project)}]
trust_level = "trusted"
[projects.${JSON.stringify(alias)}]
trust_level = "trusted"
[projects.${JSON.stringify(outside)}]
trust_level = "trusted"
`;
    await writeFile(path.join(home, "config.toml"), config);
    const client = new Codex({
      codexPathOverride: codexExecPath,
      env: { CODEX_HOME: home, HOME: home, PATH: process.env.PATH ?? "" },
    });
    const run = (workingDirectory: string) =>
      client.startThread({ workingDirectory, skipGitRepoCheck: true }).run("check");
    const mismatch = "different Codex project settings";
    await expect(run(path.join(project, "external"))).rejects.toThrow(mismatch);
    expect(proxy.requests).toHaveLength(0);
    await expect(run(path.join(project, "local"))).resolves.toMatchObject({ finalResponse: "ok" });

    // Both spellings refer to the same root inside the project, but have different parents.
    const file = path.join(project, ".codex", "config.toml");
    await writeFile(file, 'sandbox_workspace_write.writable_roots = ["..", "../inside"]\n');
    await expect(run(alias)).resolves.toMatchObject({ finalResponse: "ok" });
    await mkdir(path.join(project, "sibling"));
    await writeFile(path.join(project, "prompt"), "Use the linked project instructions.");
    await writeFile(
      file,
      'model_instructions_file = "../prompt"\nsandbox_workspace_write.writable_roots = ["..", "../sibling"]\n',
    );
    await expect(run(path.join(alias, "inside"))).resolves.toMatchObject({ finalResponse: "ok" });
    expect(proxy.requests.at(-1)?.body).toContain("Use the linked project instructions.");
    await writeFile(file, 'sandbox_workspace_write.writable_roots = ["../../shared"]\n');
    await expect(run(alias)).rejects.toThrow(mismatch);
    expect(proxy.requests).toHaveLength(3);
    await unlink(file);
    await expect(run(path.join(project, "local"))).resolves.toMatchObject({
      finalResponse: "ok",
    });
    // Empty config objects can still load different execution rules.
    await mkdir(path.join(outside, ".git"));
    await writeFile(path.join(outside, ".git", "HEAD"), "ref: refs/heads/main\n");
    await mkdir(path.join(outside, ".codex"));
    await mkdir(path.join(project, ".codex", "rules"));
    await writeFile(
      path.join(project, ".codex", "rules", "test.rules"),
      'prefix_rule(pattern=["echo"], decision="forbidden")\n',
    );
    await expect(run(path.join(project, "external"))).rejects.toThrow(mismatch);
    expect(proxy.requests).toHaveLength(4);
    expect(await readFile(path.join(home, "config.toml"), "utf8")).toBe(config);
  } finally {
    await proxy.close();
  }
}, 30000);

it("keeps project trust unchanged and honors explicit overrides on resume", async () => {
  const home = await realpath(process.env.CODEX_HOME!);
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
    const link = path.join(home, "linked-project");
    await symlink(workingDirectory, link, "junction");
    const thread = first.client.startThread({
      workingDirectory: link,
      sandboxMode: "workspace-write",
    });
    await thread.run("first");
    await second.client
      .resumeThread(thread.id!, { workingDirectory, sandboxMode: "workspace-write" })
      .run("second");
    expect(params("turn/start")[1]?.runtimeWorkspaceRoots).toEqual([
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
  { source: "config", sandboxMode: undefined },
  { source: "configOverrides", sandboxMode: undefined },
  { source: "config", sandboxMode: "workspace-write" },
] as const)(
  "keeps permission precedence from $source on resume (thread sandbox $sandboxMode)",
  async ({ source, sandboxMode }) => {
    const proxy = await startResponsesTestProxy({
      responseBodies: ["first", "second"].map((id) =>
        sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
      ),
    });
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      config: {
        sandbox_mode: "workspace-write",
        ...(source === "config" && { default_permissions: ":read-only" }),
      },
      configOverrides: source === "configOverrides" ? ['default_permissions=":read-only"'] : [],
    });
    const { replies, restore } = observeThreadSettings();
    try {
      const thread = client.startThread({ sandboxMode });
      await thread.run("first");
      await client.resumeThread(thread.id!, { sandboxMode }).run("second");
      const sandbox = sandboxMode
        ? { type: "workspaceWrite" }
        : { type: "readOnly", networkAccess: false };
      expect(replies).toMatchObject([{ sandbox }, { sandbox }]);
    } finally {
      restore();
      cleanup();
      await proxy.close();
    }
  },
  15000,
);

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
    await writeFile(
      path.join(home, "config.toml"),
      'sandbox_mode = "workspace-write"\nsandbox_workspace_write.writable_roots = []\n',
    );
    const proxy = await startResponsesTestProxy({
      responseBodies: ["first", "second", "reopen"].map((id) =>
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
    const reopened = createTestClient({ baseUrl: proxy.url });
    const { replies, restore } = observeThreadSettings();
    try {
      const thread = first.client.startThread({
        sandboxMode,
        workingDirectory: cwd,
        skipGitRepoCheck: true,
      });
      await thread.run("first");
      await second.client.resumeThread(thread.id!, { sandboxMode: resumeMode }).run("second");
      // Root changes apply at turn/start. Reopen without overrides to check the saved result.
      await reopened.client.resumeThread(thread.id!).run("reopen");
      const type = sandboxMode === "workspace-write" ? "workspaceWrite" : "readOnly";
      const sandbox = (writableRoots: string[]) =>
        type === "workspaceWrite" ? { type, writableRoots } : { type };
      expect(replies).toMatchObject([
        { cwd, runtimeWorkspaceRoots: [cwd, extra], sandbox: sandbox([extra]) },
        { cwd, sandbox: { type } },
        { cwd, runtimeWorkspaceRoots: [cwd], sandbox: sandbox([]) },
      ]);
    } finally {
      restore();
      first.cleanup();
      second.cleanup();
      reopened.cleanup();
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

it("checks the effective network policy even when the host cannot grant full access", async () => {
  const { turnParams } = await appServerOptions("hello", { networkAccessEnabled: false }, {});
  expect(() => turnParams([], { type: "dangerFullAccess" })).toThrow(
    "Cannot disable network access",
  );
  expect(() => turnParams([], { type: "readOnly", networkAccess: false })).not.toThrow();
});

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
