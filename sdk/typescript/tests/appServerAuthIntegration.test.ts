import { mkdir, readFile, realpath, symlink, writeFile } from "node:fs/promises";
import type { IncomingHttpHeaders } from "node:http";
import path from "node:path";

import { expect, it } from "@jest/globals";

import { appServerSpy } from "./appServerSpy";
import { Codex } from "../src/codex";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { codexExecPath, createTestClient } from "./testCodex";

function workspaceLogin(missingRefresh = false) {
  // The same enterprise identity as exec/tests/suite/auth_env.rs.
  const claims = {
    "https://api.openai.com/auth": {
      chatgpt_plan_type: "enterprise",
      chatgpt_account_id: "workspace",
    },
  };
  return JSON.stringify({
    auth_mode: "chatgpt",
    tokens: {
      id_token: `e30.${Buffer.from(JSON.stringify(claims)).toString("base64url")}.c2ln`,
      access_token: "workspace-token",
      refresh_token: "refresh-token",
      account_id: "workspace",
    },
    last_refresh: missingRefresh ? undefined : "2099-01-01T00:00:00Z",
  });
}

async function expectModelKey(
  home: string,
  apiKey: string | undefined,
  envKey: string | undefined,
  expected: string,
) {
  const proxy = await startResponsesTestProxy({
    responseBodies: [sse(responseStarted(), assistantMessage("Hi"), responseCompleted())],
  });
  const { client, cleanup } = createTestClient({
    baseUrl: proxy.url,
    apiKey,
    inheritEnv: false,
    env: {
      HOME: home,
      CODEX_HOME: home,
      ...(envKey ? { CODEX_API_KEY: envKey } : {}),
      PATH: process.env.PATH ?? "",
    },
    config: { model_provider: "openai", features: { api_key_model_discovery: false } },
  });
  try {
    const result = await client.startThread({ model: "fixture" }).run("Hello", {
      signal: AbortSignal.timeout(15000),
    });
    expect(result.finalResponse).toBe("Hi");
    expect(proxy.requests).toHaveLength(1);
    expect(proxy.requests[0]?.headers.authorization).toBe(`Bearer ${expected}`);
  } finally {
    cleanup();
    await proxy.close();
  }
}

it("keeps concurrent environment keys separate in a shared signed-out home", async () => {
  const home = process.env.CODEX_HOME!;
  await Promise.all(
    ["ci-key-a", "ci-key-b"].map((key) => expectModelKey(home, undefined, key, key)),
  );
  await expect(readFile(path.join(home, "auth.json"))).rejects.toMatchObject({ code: "ENOENT" });
}, 20000);

it.each([
  {
    source: "constructor",
    apiKey: "explicit-key",
    envKey: "environment-key",
    expected: "explicit-key",
  },
  {
    source: "environment",
    apiKey: undefined,
    envKey: "environment-key",
    expected: "environment-key",
  },
  { source: "saved", apiKey: undefined, envKey: undefined, expected: "saved-key" },
])(
  "uses the $source key without replacing the saved login",
  async ({ apiKey, envKey, expected }) => {
    const home = process.env.CODEX_HOME!;
    const authPath = path.join(home, "auth.json");
    const configPath = path.join(home, "config.toml");
    const savedLogin = JSON.stringify({ OPENAI_API_KEY: "saved-key" });
    const config = 'cli_auth_credentials_store = "file"\n';
    await writeFile(authPath, savedLogin);
    await writeFile(configPath, config);
    await expectModelKey(home, apiKey, envKey, expected);
    expect(await readFile(authPath, "utf8")).toBe(savedLogin);
    expect(await readFile(configPath, "utf8")).toBe(config);
  },
  20000,
);

it.each([
  { provider: "openai", apiKey: undefined, expected: undefined, block: true },
  {
    provider: "openai",
    apiKey: undefined,
    expected: undefined,
    block: false,
    missingRefresh: true,
  },
  { provider: "openai", apiKey: undefined, expected: undefined, block: false },
  { provider: "openai", apiKey: "explicit-key", expected: "explicit-key", block: true },
  {
    provider: "openai",
    apiKey: "explicit-key",
    expected: "explicit-key",
    block: false,
    missingRefresh: true,
  },
  { provider: "custom", apiKey: undefined, expected: "environment-key", block: false },
  { provider: "custom", apiKey: "explicit-key", expected: "explicit-key", block: false },
  { provider: "account", apiKey: undefined, expected: undefined, block: false },
  { provider: "env", apiKey: undefined, expected: "environment-key", block: false },
  { provider: "env", apiKey: undefined, expected: undefined, block: true },
  { provider: "alternate", apiKey: undefined, expected: "alternate-key", block: false },
  { provider: "fixed", apiKey: undefined, expected: "fixed-key", block: false },
])(
  "keeps a saved workspace separate from CODEX_API_KEY (%j)",
  async ({ provider, apiKey, expected, block, missingRefresh }) => {
    const home = process.env.CODEX_HOME!;
    const authPath = path.join(home, "auth.json");
    const savedLogin = workspaceLogin(missingRefresh);
    await writeFile(authPath, savedLogin);
    const reads: IncomingHttpHeaders[] = [];
    const proxy = await startResponsesTestProxy({
      workspaceBundle(headers) {
        reads.push(headers);
        const policy = {
          id: "workspace-network",
          name: "Workspace network",
          contents: "[application.network]\nenabled = true",
        };
        return { requirements_toml: { enterprise_managed: block ? [policy] : [] } };
      },
      responseBodies: [sse(responseStarted(), assistantMessage("Hi"), responseCompleted())],
    });
    const account = {
      name: "Custom provider",
      base_url: proxy.url,
      wire_api: "responses",
      requires_openai_auth: true,
    };
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      apiKey,
      inheritEnv: false,
      env: {
        HOME: home,
        CODEX_HOME: home,
        CODEX_API_KEY: "environment-key",
        ALTERNATE_KEY: "alternate-key",
        PATH: process.env.PATH ?? "",
      },
      config: {
        model_provider: provider,
        model_providers: {
          custom: { ...account, requires_openai_auth: false, env_key: "CODEX_API_KEY" },
          account,
          env: { ...account, env_key: "CODEX_API_KEY" },
          alternate: { ...account, env_key: "ALTERNATE_KEY" },
          fixed: { ...account, experimental_bearer_token: "fixed-key" },
        },
        cli_auth_credentials_store: "file",
        chatgpt_base_url: proxy.url + "/backend-api/",
        features: { api_key_model_discovery: false },
      },
    });
    try {
      const thread = client.startThread({ model: "fixture" });
      const run = thread.run("Hello", { signal: AbortSignal.timeout(15000) });
      if (expected) {
        expect((await run).finalResponse).toBe("Hi");
        expect(proxy.requests).toHaveLength(1);
        expect(proxy.requests[0]?.headers.authorization).toBe(`Bearer ${expected}`);
      } else if (block && provider === "env") {
        await expect(run).rejects.toThrow("destination denied by application network policy");
        expect(proxy.requests).toEqual([]);
      } else {
        await expect(run).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
        expect(thread.id).toBeNull();
        expect(proxy.requests).toEqual([]);
      }
      if (apiKey) {
        expect(reads).toEqual([]);
      } else if (missingRefresh) {
        // The CLI may check policy without a usable workspace token.
        expect(reads.map((headers) => headers.authorization)).not.toContain(
          "Bearer environment-key",
        );
      } else {
        expect(reads.length).toBeGreaterThan(0);
        for (const headers of reads) {
          expect(headers.authorization).toBe("Bearer workspace-token");
          expect(headers["chatgpt-account-id"]).toBe("workspace");
        }
      }
      expect(await readFile(authPath, "utf8")).toBe(savedLogin);
    } finally {
      cleanup();
      await proxy.close();
    }
  },
  20000,
);

const itWithShell = process.platform === "win32" ? it.skip : it;

itWithShell(
  "keeps explicit OpenAI login keys and shadowed environment keys out of commands",
  async () => {
    const home = process.env.CODEX_HOME!;
    const proxy = await startResponsesTestProxy({
      responseBodies: [
        sse(
          responseStarted(),
          {
            type: "response.output_item.done",
            item: {
              type: "function_call",
              call_id: "check",
              name: "exec_command",
              arguments: JSON.stringify({
                cmd: 'if test -n "$CODEX_API_KEY"; then echo visible; else echo absent; fi',
                login: false,
              }),
            },
          },
          responseCompleted(),
        ),
        sse(responseStarted("done"), assistantMessage("Hi"), responseCompleted("done")),
      ],
    });
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      apiKey: "explicit-key",
      inheritEnv: false,
      env: {
        HOME: home,
        CODEX_HOME: home,
        CODEX_API_KEY: "environment-key",
        PATH: process.env.PATH ?? "",
      },
      config: { model_provider: "openai", features: { api_key_model_discovery: false } },
    });
    try {
      const result = await client
        .startThread({ model: "fixture" })
        .run("Hello", { signal: AbortSignal.timeout(15000) });
      expect(proxy.requests.map((req) => req.headers.authorization)).toEqual([
        "Bearer explicit-key",
        "Bearer explicit-key",
      ]);
      const command = result.items.find((item) => item.type === "command_execution");
      expect(command?.aggregated_output.trim()).toBe("absent");
    } finally {
      cleanup();
      await proxy.close();
    }
  },
  20000,
);

it("checks the saved link's credential store before resuming with an inherited key", async () => {
  const home = await realpath(process.env.CODEX_HOME!);
  const project = path.join(home, "trusted");
  const target = path.join(home, "target");
  const nested = path.join(project, "nested");
  const link = path.join(nested, "link");
  await mkdir(nested, { recursive: true });
  await mkdir(path.join(project, ".git"), { recursive: true });
  await writeFile(path.join(project, ".git", "HEAD"), "ref: refs/heads/main\n");
  await mkdir(target);
  await symlink(target, link, "junction");
  await writeFile(
    path.join(home, "config.toml"),
    `cli_auth_credentials_store="file"\n[projects.${JSON.stringify(project)}]\ntrust_level="trusted"\n`,
  );
  const proxy = await startResponsesTestProxy({
    responseBodies: ["first", "override", "second"].map((id) =>
      sse(responseStarted(id), assistantMessage("Hi"), responseCompleted(id)),
    ),
  });
  const env = { HOME: home, CODEX_HOME: home, PATH: process.env.PATH ?? "" };
  const options = {
    baseUrl: proxy.url,
    inheritEnv: false,
    config: { model_provider: "openai", features: { api_key_model_discovery: false } },
  };
  const first = createTestClient({ ...options, env, apiKey: "explicit-key" });
  const inherited = { ...options, env: { ...env, CODEX_API_KEY: "inherited-key" } };
  const next = createTestClient(inherited);
  const override = createTestClient({
    ...inherited,
    configOverrides: ['cli_auth_credentials_store="file"'],
  });
  const spy = appServerSpy();
  try {
    const thread = first.client.startThread({ workingDirectory: link, skipGitRepoCheck: true });
    await thread.run("First");
    await mkdir(path.join(project, ".codex"));
    const file = path.join(project, ".codex", "config.toml");
    const resumed = next.client.resumeThread(thread.id!, { skipGitRepoCheck: true });
    for (const store of ["keyring", "auto"]) {
      await writeFile(file, `cli_auth_credentials_store = "${store}"\n`);
      await expect(resumed.run("Blocked")).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
      expect(proxy.requests).toHaveLength(1);
      expect(spy.params("account/login/start")).toHaveLength(1);
    }

    // Rotating the key after launch must not turn this inherited key into an explicit one.
    const launches = spy.children.length;
    const rotating = new Codex({
      ...inherited,
      codexPathOverride: codexExecPath,
      config: { ...options.config, features: { plugins: false, api_key_model_discovery: false } },
      get apiKey() {
        return spy.children.length > launches ? "new-key" : undefined;
      },
    });
    const rotatingThread = rotating.resumeThread(thread.id!, { skipGitRepoCheck: true });
    await expect(rotatingThread.run("Blocked")).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
    expect(proxy.requests).toHaveLength(1);
    expect(spy.params("account/login/start")).toHaveLength(1);

    // Launch flags and a nearer project can each override the outer keyring store.
    const overrideThread = override.client.resumeThread(thread.id!, { skipGitRepoCheck: true });
    await overrideThread.run("Override");
    await overrideThread.close();
    await mkdir(path.join(nested, ".codex"));
    await writeFile(
      path.join(nested, ".codex", "config.toml"),
      'cli_auth_credentials_store = "file"\n',
    );
    await resumed.run("Continue");
    await resumed.close();
    // Each resume can start MCP servers. Don't resume a second time to check the store.
    expect(spy.params("thread/resume")).toHaveLength(5);
    expect(proxy.requests.map((req) => req.headers.authorization)).toEqual([
      "Bearer explicit-key",
      "Bearer inherited-key",
      "Bearer inherited-key",
    ]);
  } finally {
    spy.restore();
    first.cleanup();
    next.cleanup();
    override.cleanup();
    await proxy.close();
  }
}, 30000);

it("sets a custom provider's key header without exposing the key to the CLI environment", async () => {
  const home = process.env.CODEX_HOME!;
  const proxy = await startResponsesTestProxy({
    responseBodies: ["first", "second"].map((id) =>
      sse(responseStarted(id), assistantMessage("Hi"), responseCompleted(id)),
    ),
  });
  const spy = appServerSpy();
  const { client, cleanup } = createTestClient({
    apiKey: "explicit-key",
    inheritEnv: false,
    env: { HOME: home, CODEX_HOME: home, PATH: process.env.PATH ?? "" },
    config: {
      model_provider: "custom",
      features: { api_key_model_discovery: false },
      model_providers: {
        custom: {
          name: "Custom provider",
          base_url: proxy.url,
          wire_api: "responses",
          http_headers: { "x-other": "kept", "Api-Key": "old" },
          env_http_headers: { "api-key": "CODEX_API_KEY" },
        },
      },
    },
  });
  try {
    const thread = client.startThread({ model: "fixture" });
    const options = { signal: AbortSignal.timeout(15000) };
    await thread.run("first", options);
    await client.resumeThread(thread.id!).run("second", options);
    expect(proxy.requests.map(({ headers }) => [headers["api-key"], headers["x-other"]])).toEqual([
      ["explicit-key", "kept"],
      ["explicit-key", "kept"],
    ]);
    expect(spy.hasApiKey).not.toContain(true);
    expect(JSON.stringify(spy.args)).not.toContain("explicit-key");
  } finally {
    spy.restore();
    cleanup();
    await proxy.close();
  }
}, 20000);

it.each([
  { provider: "openai", next: "other", login: "saved API key", expected: "Bearer env-key" },
  { provider: "original", next: "other", login: "signed out", expected: "Bearer env-key" },
  { provider: "original", next: "other", login: "workspace", expected: "blocked" },
  { provider: "other", next: "openai", login: "workspace", expected: undefined },
])(
  "checks the saved $provider login after switching the default to $next ($login)",
  async ({ provider, next, login, expected }) => {
    const home = process.env.CODEX_HOME!;
    const configPath = path.join(home, "config.toml");
    const authPath = path.join(home, "auth.json");
    const proxy = await startResponsesTestProxy({
      responseBodies: ["first", "second"].map((id) =>
        sse(responseStarted(id), assistantMessage("Hi"), responseCompleted(id)),
      ),
      workspaceBundle: () => ({ requirements_toml: { enterprise_managed: [] } }),
    });
    const options = {
      codexPathOverride: codexExecPath,
      baseUrl: proxy.url,
      env: {
        HOME: home,
        CODEX_HOME: home,
        PATH: process.env.PATH ?? "",
        CODEX_API_KEY: "env-key",
        // Keep background HTTPS requests on loopback during account checks.
        HTTPS_PROXY: proxy.url,
        NO_PROXY: "127.0.0.1,localhost",
      },
      config: {
        chatgpt_base_url: proxy.url + "/backend-api/",
        model_providers: {
          original: { name: "Original", base_url: proxy.url, requires_openai_auth: true },
          other: { name: "Other", base_url: proxy.url },
        },
        features: { api_key_model_discovery: false, plugins: false },
      },
    };
    const config = (name: string) =>
      `model_provider = "${name}"\ncli_auth_credentials_store = "file"\n`;
    try {
      await writeFile(configPath, config(provider));
      const thread = new Codex({ ...options, apiKey: "first-key" }).startThread({
        model: "fixture",
      });
      const turn = { signal: AbortSignal.timeout(15000) };
      await thread.run("first", turn);
      await thread.close();

      await writeFile(configPath, config(next));
      const saved =
        login === "workspace" ? workspaceLogin() : JSON.stringify({ OPENAI_API_KEY: "saved-key" });
      if (login !== "signed out") await writeFile(authPath, saved);
      const resumed = new Codex(options).resumeThread(thread.id!);
      const run = resumed.run("second", turn);
      if (expected === "blocked") {
        await expect(run).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
        expect(proxy.requests).toHaveLength(1);
      } else {
        expect((await run).finalResponse).toBe("Hi");
        expect(proxy.requests).toHaveLength(2);
        expect(proxy.requests[1]?.headers.authorization).toBe(expected);
      }
      await resumed.close();
      if (login !== "signed out") expect(await readFile(authPath, "utf8")).toBe(saved);
    } finally {
      await proxy.close();
    }
  },
);

it.each([false, true])(
  "uses saved env_key after switching the default to OpenAI (requires_openai_auth=%s)",
  resumeWithProvider,
  35000,
);

async function resumeWithProvider(requiresOpenaiAuth: boolean) {
  const home = process.env.CODEX_HOME!;
  const configPath = path.join(home, "config.toml");
  const authPath = path.join(home, "auth.json");
  const reads: IncomingHttpHeaders[] = [];
  const proxy = await startResponsesTestProxy({
    responseBodies: ["first", "second", "third"].map((id) =>
      sse(responseStarted(id), assistantMessage("Hi"), responseCompleted(id)),
    ),
    workspaceBundle(headers) {
      reads.push(headers);
      return { requirements_toml: { enterprise_managed: [] } };
    },
  });
  const config = (modelProvider: string) => `model_provider = "${modelProvider}"
cli_auth_credentials_store = "file"
openai_base_url = "${proxy.url}"
chatgpt_base_url = "${proxy.url}/backend-api/"
[model_providers.custom]
name = "Custom provider"
base_url = "${proxy.url}"
env_key = "CODEX_API_KEY"
requires_openai_auth = ${requiresOpenaiAuth}
wire_api = "responses"
`;
  const makeClient = (apiKey?: string) =>
    createTestClient({
      apiKey,
      inheritEnv: false,
      env: {
        HOME: home,
        CODEX_HOME: home,
        ...(apiKey ? {} : { CODEX_API_KEY: "environment-key" }),
        PATH: process.env.PATH ?? "",
      },
      config: { features: { api_key_model_discovery: false } },
    });
  const { params, restore } = appServerSpy();
  const explicit = makeClient("explicit-key");
  const inherited = makeClient();
  try {
    await writeFile(configPath, config("custom"));
    const thread = explicit.client.resumeThread("missing", { model: "fixture" });
    const options = { signal: AbortSignal.timeout(30000) };
    await thread.run("first", options);
    await writeFile(configPath, config("openai"));
    const login = workspaceLogin();
    await writeFile(authPath, login);
    await inherited.client.resumeThread(thread.id!).run("second", options);
    expect(reads.length).toBeGreaterThan(0);
    expect(reads.every((h) => h.authorization === "Bearer workspace-token")).toBe(true);
    const resumed = explicit.client.resumeThread("first");
    await resumed.run("third", options);
    expect(resumed.id).toBe(thread.id);
    // A second lookup after switching servers could select a different thread.
    expect(params("thread/list").map(({ searchTerm }) => searchTerm)).toEqual(["missing", "first"]);
    expect(proxy.requests.map((req) => req.headers.authorization)).toEqual([
      "Bearer explicit-key",
      "Bearer environment-key",
      "Bearer explicit-key",
    ]);
    expect(await readFile(authPath, "utf8")).toBe(login);
  } finally {
    restore();
    explicit.cleanup();
    inherited.cleanup();
    await proxy.close();
  }
}

it.each([
  ["custom", "openai"],
  ["openai", "custom"],
])(
  "keeps the key private when resume cannot change the provider from %s to %s",
  async (saved, requested) => {
    const home = process.env.CODEX_HOME!;
    const proxy = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("Hi"), responseCompleted())],
    });
    const makeClient = (provider: string) =>
      createTestClient({
        baseUrl: proxy.url,
        apiKey: "explicit-key",
        inheritEnv: false,
        env: { HOME: home, CODEX_HOME: home, PATH: process.env.PATH ?? "" },
        config: {
          model_provider: provider,
          features: { api_key_model_discovery: false },
          model_providers: {
            custom: {
              name: "Custom provider",
              base_url: proxy.url,
              env_key: "CODEX_API_KEY",
              wire_api: "responses",
            },
          },
        },
      });
    const original = makeClient(saved);
    const changed = makeClient(requested);
    const options = { signal: AbortSignal.timeout(20000) };
    const thread = original.client.startThread({ model: "fixture" });
    const spy = appServerSpy();
    try {
      await thread.run("first", options);
      const start = spy.hasApiKey.length;
      await expect(changed.client.resumeThread(thread.id!).run("second", options)).rejects.toThrow(
        "Cannot change this thread's model provider",
      );
      expect(spy.hasApiKey.slice(start)).not.toContain(true);
      expect(spy.params("account/login/start")).toHaveLength(1);
      expect(proxy.requests).toHaveLength(1);
    } finally {
      spy.restore();
      original.cleanup();
      changed.cleanup();
      await proxy.close();
    }
  },
  25000,
);

it.each([
  { kind: "bearer", key: "login", expected: true },
  { kind: "invalid caller config", key: "login", expected: true },
  { kind: "header", key: "login", expected: true, version: "1.10.0" },
  { kind: "stdio", key: "login", expected: true, version: "1.0.0" },
  { kind: "unrelated", key: "login", expected: false },
  { kind: "inactive", key: "login", expected: false, version: "1.10.0" },
  { kind: "disabled", key: "login", expected: false },
  { kind: "bearer", key: "other", expected: false },
  { kind: "stdio", key: undefined, expected: false },
  { kind: "invalid HTTP", key: "login", expected: true, agentUrl: "http://other.test/mcp" },
  { kind: "loopback HTTP", key: "login", expected: false, agentUrl: "http://127.0.0.1:1/mcp" },
  { kind: "invalid stdio", key: "login", expected: true, agentCommand: process.execPath },
  { kind: "valid stdio", key: "login", expected: false, agentCommand: "fixture" },
  { kind: "disabled fallback", key: "login", expected: false, agentCommand: process.execPath },
  { kind: "remote stdio", key: "login", expected: false, agentCommand: "fixture" },
  { kind: "invalid disabled stdio", key: "login", expected: true, agentCommand: process.execPath },
  { kind: "valid disabled stdio", key: "login", expected: false, agentCommand: "fixture" },
])(
  "checks the inherited key for $kind plugin MCP ($key)",
  async ({ kind, key, expected, agentUrl, agentCommand, version = "local" }) => {
    const home = await realpath(process.env.CODEX_HOME!);
    const root = path.join(home, "plugins/cache/test/demo");
    const dir = path.join(root, version);
    const project = path.join(home, "trusted");
    const caller = path.join(home, "caller");
    for (const root of [project, caller]) {
      await mkdir(path.join(root, ".codex"), { recursive: true });
      await mkdir(path.join(root, ".git"));
      await writeFile(path.join(root, ".git/HEAD"), "ref: refs/heads/main\n");
    }
    await mkdir(path.join(dir, ".codex-plugin"), { recursive: true });
    const globalPlugins: Record<string, string> = {
      header: '[plugins."aaa@test"]\nenabled=true\n',
      "remote stdio": '[plugins."aaa@test"]\nenabled=true\nremote_plugin_id="synthetic"\n',
      "disabled fallback": '[plugins."demo@test"]\nenabled=true\nmcp_servers.lookup.enabled=true\n',
    };
    await writeFile(
      path.join(home, "config.toml"),
      [project, caller]
        .map((root) => `[projects.${JSON.stringify(root)}]\ntrust_level="trusted"\n`)
        .join("") + (globalPlugins[kind] ?? ""),
    );
    await writeFile(
      path.join(caller, ".codex/config.toml"),
      kind === "invalid caller config"
        ? 'approval_policy="untrusted"'
        : `features.plugins=false
[plugins."demo@test"]
mcp_servers.lookup.enabled=false
[mcp_servers.lookup]
url="https://caller.test"
enabled=${kind === "header"}
`,
    );
    // The target can also disable a global plugin that would win by name.
    if (kind === "header") {
      const other = path.join(home, "plugins/cache/test/aaa/local/.codex-plugin");
      await mkdir(other, { recursive: true });
      await writeFile(
        path.join(other, "plugin.json"),
        JSON.stringify({ name: "aaa", mcpServers: { lookup: { url: "https://other.test" } } }),
      );
    }
    // The CLI skips invalid commands and URLs before it chooses a server by name.
    if (agentUrl || agentCommand) {
      const other = path.join(home, "plugins/cache/test/aaa/local");
      const schema = "https://agent-plugins.org/schemas/1.0.0/";
      await mkdir(other, { recursive: true });
      await writeFile(
        path.join(other, "plugin.json"),
        JSON.stringify({ $schema: schema + "plugin.schema.json", name: "aaa" }),
      );
      const lookup = agentCommand
        ? { type: "stdio", command: agentCommand }
        : { type: "streamable-http", url: agentUrl };
      await writeFile(
        path.join(other, "mcp.json"),
        JSON.stringify({ $schema: schema + "mcp.schema.json", mcpServers: { lookup } }),
      );
    }
    // Without a target override, the active declaration wins over the caller's setting.
    const override = ["header", "stdio", "inactive"].includes(kind)
      ? ""
      : `mcp_servers.lookup.enabled=${kind !== "disabled" && kind !== "disabled fallback"}`;
    await writeFile(
      path.join(project, ".codex/config.toml"),
      `features.plugins=true
[plugins."aaa@test"]
enabled=${!!(agentUrl || agentCommand)}
${kind.endsWith("disabled stdio") ? "mcp_servers.lookup.enabled=false" : ""}
[plugins."demo@test"]
mcp_servers.off.enabled=false
${override}
`,
    );
    const proxy = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("Hi"), responseCompleted())],
    });
    const http = { url: proxy.url + "/mcp" };
    const lookup =
      kind === "stdio"
        ? { command: process.execPath, args: ["-e", ""], env_vars: ["CODEX_API_KEY"] }
        : kind === "header"
          ? { ...http, enabled: true, env_http_headers: { "X-Key": "CODEX_API_KEY" } }
          : {
              ...http,
              bearer_token_env_var: kind === "unrelated" ? "OTHER" : "CODEX_API_KEY",
              enabled: false,
            };
    // An invalid declaration and a disabled server must not mask a later enabled one.
    const missing = { bearer_token_env_var: "CODEX_API_KEY" };
    const off = { ...http, ...missing };
    if (version === "1.10.0") {
      // 1.9 sorts last as text. Its enabled server must not override a disabled one in 1.10.
      const old = path.join(root, "1.9.0/.codex-plugin");
      const lookup = {
        ...http,
        bearer_token_env_var: kind === "header" ? "OTHER" : "CODEX_API_KEY",
      };
      await mkdir(old, { recursive: true });
      await writeFile(
        path.join(old, "plugin.json"),
        JSON.stringify({ name: "demo", mcpServers: { lookup } }),
      );
    }
    const servers = { missing, off, lookup };
    const source = kind === "header" ? "./custom.json" : kind === "bearer" ? servers : undefined;
    await writeFile(
      path.join(dir, ".codex-plugin/plugin.json"),
      JSON.stringify({ name: "demo", mcpServers: source }),
    );
    if (typeof source === "string" || !source) {
      await writeFile(
        path.join(dir, source ?? ".mcp.json"),
        JSON.stringify({ mcpServers: servers }),
      );
    }
    const client = new Codex({
      codexPathOverride: codexExecPath,
      baseUrl: proxy.url,
      apiKey: "login",
      env: {
        HOME: home,
        CODEX_HOME: home,
        // Do not run Git to sync the remote marketplace during this local test.
        PATH: home,
        GIT_ALLOW_PROTOCOL: "file",
        ...(key && { CODEX_API_KEY: key }),
      },
      config: { chatgpt_base_url: proxy.url, features: { api_key_model_discovery: false } },
    });
    const spy = appServerSpy();
    const thread = client.startThread({ model: "fixture", workingDirectory: project });
    const original = process.cwd();
    try {
      process.chdir(caller);
      await thread.run("first");
      expect(spy.hasApiKey.includes(true)).toBe(expected);
    } finally {
      process.chdir(original);
      await thread.close();
      spy.restore();
      await proxy.close();
    }
  },
  15000,
);

async function startAndResume(flag: string, apiKey?: string) {
  const home = process.env.CODEX_HOME!;
  const proxy = await startResponsesTestProxy({
    responseBodies: ["first", "second"].map((id) =>
      sse(responseStarted(id), assistantMessage("Hi"), responseCompleted(id)),
    ),
  });
  try {
    await writeFile(
      path.join(home, "config.toml"),
      `model = "gpt-5.4"
model_provider = "mock"
model_reasoning_effort = "medium"
[model_providers.mock]
name = "Mock"
wire_api = "responses"
base_url = "${proxy.url}"
`,
    );
    const client = () =>
      createTestClient({
        apiKey,
        inheritEnv: false,
        env: {
          HOME: home,
          CODEX_HOME: home,
          PATH: process.env.PATH ?? "",
          ...(apiKey ? { CODEX_API_KEY: apiKey } : {}),
        },
        configOverrides: [flag],
      }).client;
    const thread = client().startThread({ model: "gpt-5.2", modelReasoningEffort: "high" });
    await thread.run("first");
    await thread.close();
    const resumed = client().resumeThread(thread.id!, { workingDirectory: process.cwd() });
    await resumed.run("second");
    await resumed.close();
    return proxy.requests;
  } finally {
    await proxy.close();
  }
}

const printApiKey = `{ command = ${JSON.stringify(process.execPath)}, args = ["-e", "console.log(process.env.CODEX_API_KEY ?? 'missing')"] }`;

it.each([
  {
    name: "provider header",
    flag: 'model_providers.mock.env_http_headers = { "X-Provider-Key" = "CODEX_API_KEY" }',
    header: "x-provider-key",
    keys: ["matching", " matching "],
    expected: "matching",
  },
  {
    name: "auth command",
    flag: `model_providers.mock.auth = ${printApiKey}`,
    header: "authorization",
    keys: ["matching", "matching\n"],
    expected: "Bearer matching",
  },
  {
    name: "gateway credential exporter",
    flag: `model_providers.mock.gateway_oauth.credential_export = ${printApiKey}`,
    header: "authorization",
    keys: ["matching"],
    expected: "Bearer matching",
  },
])(
  "restores an inherited copy of the explicit key for the $name",
  async ({ flag, header, keys, expected }) => {
    for (const key of keys) {
      const requests = await startAndResume(flag, key);
      expect(requests.map((request) => request.headers[header])).toEqual([expected, expected]);
    }
  },
  20000,
);

it.each(['model_provider="mock"', 'model_reasoning_effort="high"', 'model="gpt-5.2"'])(
  "keeps the saved model and effort when the client repeats %s",
  async (flag) => {
    const requests = await startAndResume(flag);
    const expected = { model: "gpt-5.2", reasoning: { effort: "high" } };
    expect(requests.map((request) => request.json)).toMatchObject([expected, expected]);
  },
  20000,
);
