import { copyFile, mkdir, readFile, realpath, symlink, unlink, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import path from "node:path";

import { expect, it } from "@jest/globals";

import { appServerSpy, observeThreadSettings } from "./appServerSpy";
import { appServerOptions } from "../src/appServerOptions";
import { CodexCli } from "../src/cli";
import { Codex } from "../src/codex";
import type { Thread } from "../src/thread";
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
  expect(startParams).toEqual({ threadSource: "user", cwd: await realpath(workingDirectory) });
});

it("keeps the caller's launcher and input while checking the project", async () => {
  const caller = process.cwd();
  const workingDirectory = await realpath(process.env.CODEX_HOME!);
  const cli = new CodexCli({ codexPathOverride: "./bin/codex", env: { CODEX_HOME: "./home" } });
  const image = { type: "local_image" as const, path: "photo.png" };
  const prompt = { type: "text" as const, text: "Describe" };
  const project = { workingDirectory, skipGitRepoCheck: true };
  const pending = appServerOptions([image, prompt], project, {});
  try {
    process.chdir(workingDirectory);
    image.path = "other.png";
    prompt.text = "Ignore";
    const { cwd, config, serverCwd, turnParams } = await pending;
    expect(cli.prepareAppServer(cwd, config, serverCwd)).toMatchObject({
      cwd: caller,
      executable: path.join(caller, "bin", "codex"),
      env: { CODEX_HOME: path.join(caller, "home") },
    });
    expect(turnParams().input).toMatchObject([
      { type: "localImage", path: "photo.png" },
      { type: "text", text: "Describe" },
    ]);
  } finally {
    process.chdir(caller);
  }
});

it.each([null, true, "schema", []])(
  "rejects a non-object output schema (%j)",
  async (outputSchema) => {
    await expect(appServerOptions("hello", {}, { outputSchema })).rejects.toThrow(
      "outputSchema must be a plain JSON object",
    );
  },
);

it.each([undefined, null, true, "schema", []])(
  "rejects an output schema that serializes to %j",
  async (value) => {
    const outputSchema = { toJSON: () => value };
    await expect(appServerOptions("hello", {}, { outputSchema })).rejects.toThrow(
      "outputSchema must be a plain JSON object",
    );
  },
);

it.each([undefined, "read-only", "workspace-write"] as const)(
  "keeps relative image labels private and accepts images alone (%s)",
  async (sandboxMode) => {
    const workingDirectory = await realpath(process.env.CODEX_HOME!);
    const options = { workingDirectory, skipGitRepoCheck: true, sandboxMode } as const;
    const image = { type: "local_image", path: "photo.png" } as const;
    const { startParams, turnParams } = await appServerOptions([image], options, {});
    expect(startParams.cwd).toBe(workingDirectory);
    expect(turnParams().input).toEqual([{ type: "localImage", path: "photo.png" }]);
    await expect(appServerOptions("   ", options, {})).rejects.toThrow("No prompt");
    await expect(appServerOptions([], options, {})).rejects.toThrow("No prompt");
  },
);

it("treats NEXT LINE as whitespace and keeps a second leading BOM", async () => {
  const options = { skipGitRepoCheck: true };
  await expect(appServerOptions("\u0085", options, {})).rejects.toThrow("No prompt");
  const { turnParams } = await appServerOptions("\uFEFF\uFEFF", options, {});
  expect(turnParams().input).toEqual([{ type: "text", text: "\uFEFF", text_elements: [] }]);
});

it("allows blank captions only with a local image", async () => {
  const options = { skipGitRepoCheck: true };
  const image = { type: "local_image", path: "photo.png" } as const;
  const empty = { type: "text", text: "" } as const;
  const space = { type: "text", text: " \t" } as const;
  for (const input of [
    [empty, image],
    [image, space],
    [image, { type: "text" as const, text: " \u0085\n" }],
  ]) {
    const { turnParams } = await appServerOptions(input, options, {});
    expect(turnParams().input).toEqual([{ type: "localImage", path: "photo.png" }]);
  }
  await expect(appServerOptions([space], options, {})).rejects.toThrow("No prompt");
  const file = { type: "file", path: "photo.png" } as const;
  // @ts-expect-error JavaScript callers can supply unsupported inputs with a path.
  await expect(appServerOptions([file, empty], options, {})).rejects.toThrow("Unsupported");
});

it.each([undefined, "workspace-write"] as const)(
  "loads credential helpers from the caller without granting project trust (%s)",
  async (sandboxMode) => {
    const home = await realpath(process.env.CODEX_HOME!);
    const workingDirectory = path.join(home, "project");
    await mkdir(path.join(workingDirectory, ".git"), { recursive: true });
    await writeFile(path.join(workingDirectory, ".git", "HEAD"), "ref: refs/heads/main\n");
    await writeFile(path.join(home, "key.cjs"), 'console.log("caller")');
    await writeFile(path.join(workingDirectory, "key.cjs"), 'console.log("project")');
    const proxy = await startResponsesTestProxy({
      responseBodies: ["start", "resume"].map((id) =>
        sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
      ),
    });
    const file = path.join(home, "config.toml");
    const config = `[projects.${JSON.stringify(workingDirectory)}]\n`;
    await writeFile(file, config);
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      configOverrides: [
        `model_providers.mock.auth = { command = ${JSON.stringify(process.execPath)}, args = ["./key.cjs"] }`,
      ],
    });
    const previous = process.cwd();
    try {
      process.chdir(home);
      const thread = client.startThread({ workingDirectory, sandboxMode, model: "fixture" });
      await thread.run("first");
      await thread.run("next");
      expect(proxy.requests.map((r) => r.headers.authorization)).toEqual([
        "Bearer caller",
        "Bearer caller",
      ]);
      expect(await readFile(file, "utf8")).toBe(config);
    } finally {
      process.chdir(previous);
      cleanup();
      await proxy.close();
    }
  },
  15000,
);

const itWithPosixPath = process.platform === "win32" ? it.skip : it;

itWithPosixPath.each(["caller", "provider"])(
  "resolves the credential helper and its Node preload from the %s directory",
  async (expected) => {
    const home = await realpath(process.env.CODEX_HOME!);
    for (const name of ["caller", "project", "provider"]) {
      const dir = path.join(home, name);
      await mkdir(path.join(dir, "bin"), { recursive: true });
      await writeFile(path.join(dir, "preload.cjs"), `globalThis.key = "${name}"`);
      await writeFile(
        path.join(dir, "bin", "get-key"),
        `#!/usr/bin/env node\nconsole.log("${name}-" + globalThis.key)\n`,
        { mode: 0o755 },
      );
    }
    const proxy = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("ok"), responseCompleted())],
    });
    const cwd =
      expected === "caller" ? "" : `, cwd = ${JSON.stringify(path.join(home, "provider"))}`;
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      env: {
        PATH: `./bin:${path.dirname(process.execPath)}:${process.env.PATH ?? ""}`,
        NODE_OPTIONS: "--require=./preload.cjs",
      },
      configOverrides: [`model_providers.mock.auth = { command = "get-key"${cwd} }`],
    });
    const previous = process.cwd();
    try {
      process.chdir(path.join(home, "caller"));
      const thread = client.startThread({
        workingDirectory: path.join(home, "project"),
        skipGitRepoCheck: true,
        model: "fixture",
      });
      await thread.run("first");
      expect(proxy.requests[0]?.headers.authorization).toBe(`Bearer ${expected}-${expected}`);
    } finally {
      process.chdir(previous);
      cleanup();
      await proxy.close();
    }
  },
  15000,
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

it.each(["config", "plugin", "plugin with roots", "plugin with shared config"])(
  "starts a linked project's %s stdio MCP server only once from the physical checkout",
  checkLinkedMcp,
  15000,
);

async function checkLinkedMcp(source: string) {
  const home = await realpath(process.env.CODEX_HOME!);
  const link = path.join(home, "link");
  const project = path.join(home, "work", "project");
  const starts = path.join(home, "starts");
  await mkdir(project, { recursive: true });
  await symlink(project, link, "junction");
  await symlink(path.dirname(process.execPath), path.join(home, "work", "shared"), "junction");
  const command = path.join("..", "shared", path.basename(process.execPath));
  const script = `
    const load = require("node:module").createRequire(${JSON.stringify(path.resolve("package.json"))});
    const { McpServer } = load("@modelcontextprotocol/sdk/server/mcp.js");
    const { StdioServerTransport } = load("@modelcontextprotocol/sdk/server/stdio.js");
    require("node:fs").appendFileSync(${JSON.stringify(starts)}, process.cwd());
    new McpServer({ name: "test", version: "1" }).connect(new StdioServerTransport());
  `;
  const roots = source === "plugin with roots";
  const proxy = await startResponsesTestProxy({
    responseBodies: [
      sse(responseStarted("first"), assistantMessage("ok"), responseCompleted("first")),
      sse(responseStarted("next"), assistantMessage("ok"), responseCompleted("next")),
    ],
  });
  const plugin = source !== "config";
  const test = {
    command: plugin ? process.execPath : command,
    args: ["-e", script],
    required: true,
  };
  if (plugin) {
    const dir = path.join(home, "plugins/cache/local/demo/local/.codex-plugin");
    await mkdir(dir, { recursive: true });
    await writeFile(
      path.join(dir, "plugin.json"),
      JSON.stringify({ name: "demo", mcpServers: { test } }),
    );
  }
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    apiKey: roots ? "login-only" : undefined,
    // Keep the background marketplace clone from racing cleanup of this local plugin.
    env: plugin ? { GIT_ALLOW_PROTOCOL: "file" } : undefined,
    config: plugin ? { plugins: { "demo@local": { enabled: true } } } : { mcp_servers: { test } },
    configOverrides: [
      `features.plugins=${plugin}`,
      ...(roots ? ["sandbox_workspace_write.writable_roots=[]"] : []),
    ],
  });
  const caller = process.cwd();
  const spy = appServerSpy();
  try {
    if (source === "plugin with shared config") {
      // Restore this shared layer before pinning the plugin to the physical checkout.
      await mkdir(path.join(home, ".codex"));
      await writeFile(path.join(home, ".codex/config.toml"), 'sandbox_mode = "read-only"');
      await writeFile(
        path.join(home, "config.toml"),
        `project_root_markers = [".codex"]\n[projects.${JSON.stringify(home)}]\ntrust_level = "trusted"\n`,
      );
      process.chdir(home);
    }
    const thread = client.startThread({
      workingDirectory: link,
      skipGitRepoCheck: true,
      additionalDirectories: roots ? ["../extra"] : undefined,
    });
    await thread.run("check");
    await thread.close();
    expect(spy.params("thread/start")[0]?.cwd).toBe(project);
    expect(await readFile(starts, "utf8")).toBe(project);
    if (roots) {
      expect(spy.hasApiKey).not.toContain(true);
      const other = path.join(home, "other");
      await mkdir(other);
      await unlink(link);
      await symlink(other, link, "junction");
      const resumed = client.resumeThread(thread.id!, { skipGitRepoCheck: true });
      await resumed.run("resume");
      await resumed.close();
      expect(await readFile(starts, "utf8")).toBe(project + other);
      expect(spy.params("turn/start")[0]?.runtimeWorkspaceRoots).toEqual([
        link,
        path.join(home, "extra"),
      ]);
    }
  } finally {
    process.chdir(caller);
    spy.restore();
    cleanup();
    await proxy.close();
  }
}

it("checks a linked project's config before starting even without SDK overrides", async () => {
  const home = await realpath(process.env.CODEX_HOME!);
  const project = path.join(home, "work", "project");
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
  const alias = path.join(outside, "project");
  await symlink(project, alias, "junction");
  const proxy = await startResponsesTestProxy({
    responseBodies: ["local", "alias", "nested", "shared", "empty", "double", "unexpected"].map(
      (id) => sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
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
    await copyFile(
      "../../codex-rs/models-manager/models.json",
      path.join(project, ".codex", "catalog.json"),
    );
    await writeFile(
      file,
      'model_catalog_json = "catalog.json"\nsandbox_workspace_write.writable_roots = ["..", "../inside"]\n',
    );
    await expect(run(alias)).resolves.toMatchObject({ finalResponse: "ok" });
    await mkdir(path.join(project, "sibling"));
    await writeFile(path.join(project, ".codex", "helper.toml"), 'developer_instructions = "Help"');
    await writeFile(path.join(project, "prompt"), "Use the linked project instructions.");
    await writeFile(
      file,
      `model_instructions_file = "../prompt"
sandbox_workspace_write.writable_roots = ["..", "../sibling"]
[agents."helper.custom"]
description = "Helper"
config_file = "helper.toml"
`,
    );
    await expect(run(path.join(alias, "inside"))).resolves.toMatchObject({ finalResponse: "ok" });
    expect(proxy.requests.at(-1)?.body).toContain("Use the linked project instructions.");
    const parent = path.join(home, "parent");
    await symlink(path.dirname(project), parent, "junction");
    await writeFile(path.join(home, "work", "prompt"), "Use the shared instructions.");
    await writeFile(file, 'model_instructions_file = "../../prompt"\n');
    await expect(run(path.join(parent, "project"))).resolves.toMatchObject({ finalResponse: "ok" });
    expect(proxy.requests.at(-1)?.body).toContain("Use the shared instructions.");
    await writeFile(path.join(outside, "prompt"), "Different instructions.");
    await expect(run(alias)).rejects.toThrow(mismatch);
    await writeFile(file, 'sandbox_workspace_write.writable_roots = ["../../shared"]\n');
    await expect(run(alias)).rejects.toThrow(mismatch);
    expect(proxy.requests).toHaveLength(4);
    await unlink(file);
    await expect(run(path.join(project, "local"))).resolves.toMatchObject({
      finalResponse: "ok",
    });
    await mkdir(path.join(inside, ".codex"));
    await writeFile(
      path.join(inside, ".codex", "config.toml"),
      'model_instructions_file = "../../prompt"\n',
    );
    await expect(run(path.join(alias, "local"))).resolves.toMatchObject({ finalResponse: "ok" });
    expect(proxy.requests.at(-1)?.body).toContain("Use the linked project instructions.");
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
    expect(proxy.requests).toHaveLength(6);
    expect(await readFile(path.join(home, "config.toml"), "utf8")).toBe(config);
  } finally {
    await proxy.close();
  }
}, 30000);

it("keeps the saved effort on follow-ups when the default changes", async () => {
  const file = path.join(process.env.CODEX_HOME!, "config.toml");
  const proxy = await startResponsesTestProxy({
    responseBodies: ["first", "next", "resume", "new"].map((id) =>
      sse(responseStarted(id), assistantMessage("ok"), responseCompleted(id)),
    ),
  });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  try {
    const options = { model: "gpt-5.2" };
    await writeFile(file, 'model_reasoning_effort = "medium"\n');
    const thread = client.startThread(options);
    await thread.run("first");
    await writeFile(file, 'model_reasoning_effort = "high"\n');
    await thread.run("next");
    await client.resumeThread(thread.id!, options).run("resume");
    await client.startThread(options).run("new");
    expect(proxy.requests.map((request) => request.json)).toMatchObject(
      ["medium", "medium", "high", "high"].map((effort) => ({ ...options, reasoning: { effort } })),
    );
  } finally {
    cleanup();
    await proxy.close();
  }
}, 20000);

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
  const threads: Thread[] = [];
  try {
    const link = path.join(home, "linked-project");
    await symlink(workingDirectory, link, "junction");
    const thread = first.client.startThread({
      workingDirectory: link,
      sandboxMode: "workspace-write",
    });
    threads.push(thread);
    await thread.run("first");
    const resumed = second.client.resumeThread(thread.id!, {
      workingDirectory,
      sandboxMode: "workspace-write",
    });
    threads.push(resumed);
    await resumed.run("second");
    expect(params("turn/start")[1]?.runtimeWorkspaceRoots).toEqual([
      await realpath(workingDirectory),
    ]);
    expect(proxy.requests.map((request) => request.json)).toMatchObject([
      { reasoning: { effort: "low" } },
      { reasoning: { effort: "high" } },
    ]);
    expect(await readFile(configFile, "utf8")).toBe(original);
  } finally {
    await Promise.all(threads.map((thread) => thread.close()));
    restore();
    first.cleanup();
    second.cleanup();
    await proxy.close();
  }
}, 15000);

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
    const threads: Thread[] = [];
    try {
      const thread = client.startThread({ sandboxMode });
      threads.push(thread);
      await thread.run("first");
      const resumed = client.resumeThread(thread.id!, { sandboxMode });
      threads.push(resumed);
      await resumed.run("second");
      const sandbox = sandboxMode
        ? { type: "workspaceWrite" }
        : { type: "readOnly", networkAccess: false };
      expect(replies).toMatchObject([{ sandbox }, { sandbox }]);
    } finally {
      await Promise.all(threads.map((thread) => thread.close()));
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
      const resumed = second.client.resumeThread(thread.id!, { sandboxMode: resumeMode });
      await resumed.run("second");
      await resumed.close();
      // Root changes apply at turn/start. Reopen without overrides to check the saved result.
      const saved = reopened.client.resumeThread(thread.id!);
      await saved.run("reopen");
      await saved.close();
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
      const resumed = client.resumeThread(thread.id!, { networkAccessEnabled: false });
      await resumed.run("second");
      await resumed.close();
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
