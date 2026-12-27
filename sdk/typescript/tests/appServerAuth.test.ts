import { mkdir, realpath, writeFile } from "node:fs/promises";
import path from "node:path";
import { expect, it, jest } from "@jest/globals";

import type { JsonValue } from "../../../codex-rs/app-server-protocol/schema/typescript/serde_json/JsonValue";
import type { ConfigReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigReadResponse";
import {
  appServerApiKey,
  authenticateAppServer,
  configuredProvider,
  needsEnvironmentLogin,
  providerNeedsEnvironmentKey,
} from "../src/appServerAuth";

it("prefers the constructor key and respects explicit environment isolation", () => {
  const inherited = jest.replaceProperty(process, "env", {
    ...process.env,
    CODEX_API_KEY: "inherited-key",
  });
  try {
    const env = { CODEX_API_KEY: "environment-key" };
    expect(appServerApiKey({ apiKey: "explicit-key", env })).toBe("explicit-key");
    expect(appServerApiKey({ env })).toBe("environment-key");
    expect(appServerApiKey({})).toBe("inherited-key");
    expect(appServerApiKey({ env: {} })).toBeUndefined();
    expect(appServerApiKey({ env: { CODEX_API_KEY: "  " } })).toBeUndefined();
  } finally {
    inherited.restore();
  }
});

it("gives provider helpers only a matching key already in the environment", async () => {
  const command = { command: "get-key" };
  const exporter = { credential_export: command };
  const header = { env_http_headers: { "X-Provider-Key": "CODEX_API_KEY" } };
  for (const provider of [
    { auth: command },
    header,
    { gateway_oauth: exporter },
    { aws: exporter },
  ]) {
    expect(await providerNeedsEnvironmentKey(provider, "login", { CODEX_API_KEY: "login" })).toBe(
      true,
    );
    expect(await providerNeedsEnvironmentKey(provider, "login", {})).toBe(false);
    expect(await providerNeedsEnvironmentKey(provider, "login", { CODEX_API_KEY: "other" })).toBe(
      false,
    );
  }
  for (const provider of [undefined, { aws: { profile: "local" } }, { gateway_oauth: {} }]) {
    expect(await providerNeedsEnvironmentKey(provider, "login", { CODEX_API_KEY: "login" })).toBe(
      false,
    );
  }
});

it("keeps the login key private for GCP unless the caller configures a helper", async () => {
  const settings = { config: { model_provider: "gcp" } } as ConfigReadResponse;
  const needsKey = () =>
    providerNeedsEnvironmentKey(configuredProvider(settings), "login", { CODEX_API_KEY: "login" });
  expect(await needsKey()).toBe(false);
  settings.config.model_providers = { gcp: { auth: { command: "custom-helper" } } };
  expect(await needsKey()).toBe(true);
});

it("keeps a matching key for Bedrock refresh only when AWS can run it", async () => {
  const auth_refresh = {
    command: "aws",
    args: ["configure", "export-credentials", "--profile", "renew"],
  };
  const settings = { config: { model_provider: "amazon-bedrock" } } as ConfigReadResponse;
  const needsKey = (env: NodeJS.ProcessEnv, profile?: string, name = "amazon-bedrock") => {
    const aws = { auth_refresh, profile };
    settings.config.model_providers = {
      "amazon-bedrock": { aws },
      custom: { name: "Custom", aws },
    };
    return providerNeedsEnvironmentKey(configuredProvider(settings, name), "login", env);
  };
  const env = { CODEX_API_KEY: "login" };
  expect(await needsKey(env)).toBe(true);
  expect(await needsKey(env, undefined, "custom")).toBe(false);
  expect(await needsKey({})).toBe(false);
  expect(await needsKey({ CODEX_API_KEY: "other" })).toBe(false);
  const direct = { ...env, AWS_BEARER_TOKEN_BEDROCK: "token" };
  expect(await needsKey(direct)).toBe(false);
  expect(await needsKey(direct, "team")).toBe(true);
});

function mcpConfig(server: object, project: object = {}) {
  const config = (lookup: object) => ({ mcp_servers: { lookup } });
  return {
    config: config({ ...server, ...project }),
    layers: [
      { name: { type: "project" }, config: config(project) },
      { name: { type: "user" }, config: config(server) },
    ],
  } as unknown as ConfigReadResponse;
}

const helper = {
  url: "https://example.org/mcp",
  http_headers_helper: "/get-headers",
  http_headers_helper_env_vars: ["CODEX_API_KEY"],
};

it.each([
  { bearer_token_env_var: "CODEX_API_KEY" },
  { env_http_headers: { Authorization: "CODEX_API_KEY" } },
  helper,
  { env_vars: ["CODEX_API_KEY"] },
  { env_vars: [{ name: "CODEX_API_KEY", source: "local" }] },
])("preserves a matching inherited key for an enabled MCP server %j", async (server) => {
  const needsKey = (key?: string, enabled = true) =>
    providerNeedsEnvironmentKey(
      undefined,
      "login",
      { CODEX_API_KEY: key },
      mcpConfig({ ...server, enabled }),
    );
  expect(await needsKey("login")).toBe(true);
  expect(await needsKey("login", false)).toBe(false);
  expect(await needsKey("other")).toBe(false);
  expect(await needsKey()).toBe(false);
});

it.each([
  { bearer_token_env_var: "Codex_Api_Key" },
  { env_http_headers: { Authorization: "Codex_Api_Key" } },
  { env_vars: ["Codex_Api_Key"] },
  { env_vars: [{ name: "Codex_Api_Key", source: "local" }] },
])("matches mixed-case MCP key references only on Windows %j", async (server) => {
  const original = Object.getOwnPropertyDescriptor(process, "platform")!;
  const needsKey = (key: string) =>
    providerNeedsEnvironmentKey(undefined, "login", { CODEX_API_KEY: key }, mcpConfig(server));
  try {
    Object.defineProperty(process, "platform", { value: "win32" });
    expect(await needsKey("login")).toBe(true);
    expect(await needsKey("other")).toBe(false);
    Object.defineProperty(process, "platform", { value: "linux" });
    expect(await needsKey("login")).toBe(false);
  } finally {
    Object.defineProperty(process, "platform", original);
  }
});

it("withholds the key when version numbers and names have no unambiguous winner", async () => {
  const codexHome = process.env.CODEX_HOME!;
  const transport = { command: "fixture", env_vars: ["CODEX_API_KEY"] };
  for (const version of ["2.1.0", "10.0.0", "15-next"]) {
    const dir = path.join(codexHome, "plugins/cache/test/demo", version);
    await mkdir(dir, { recursive: true });
    await writeFile(path.join(dir, ".mcp.json"), JSON.stringify({ lookup: transport }));
  }
  const settings = mcpConfig({});
  settings.config.plugins = { "demo@test": { enabled: true } };
  const read = async (name: string) => ({ name, enabled: true, transport });
  expect(
    await providerNeedsEnvironmentKey(
      undefined,
      "login",
      { CODEX_API_KEY: "login" },
      settings,
      process.cwd(),
      { codexHome, read },
    ),
  ).toBe(false);
});

it("checks a later active plugin server after two timed-out lookups", async () => {
  const codexHome = process.env.CODEX_HOME!;
  const dir = path.join(codexHome, "plugins/cache/test/demo/local");
  await mkdir(path.join(dir, ".codex-plugin"), { recursive: true });
  await writeFile(path.join(dir, ".codex-plugin/plugin.json"), '{"name":"demo"}');
  const transport = { command: "fixture", env_vars: ["CODEX_API_KEY"] };
  const mcpServers = { first: transport, second: transport, active: transport };
  await writeFile(path.join(dir, ".mcp.json"), JSON.stringify({ mcpServers }));
  const settings = mcpConfig({});
  settings.config.plugins = { "demo@test": { enabled: true } };
  const read = async (name: string) => {
    if (name === "active") return { name, enabled: true, transport };
    await new Promise((resolve) => setTimeout(resolve, 1510));
    throw new Error("lookup timed out");
  };
  expect(
    await providerNeedsEnvironmentKey(
      undefined,
      "login",
      { CODEX_API_KEY: "login" },
      settings,
      process.cwd(),
      { codexHome, read },
    ),
  ).toBe(true);
});

it("requires an effective server lookup before exporting a required plugin key", async () => {
  const codexHome = await realpath(process.env.CODEX_HOME!);
  const dir = path.join(codexHome, "plugins/cache/test/demo/local");
  await mkdir(dir, { recursive: true });
  const ping = {
    url: "https://example.test",
    required: true,
    env_http_headers: { "X-Key": "CODEX_API_KEY" },
  };
  await writeFile(path.join(dir, ".mcp.json"), JSON.stringify({ mcpServers: { ping } }));
  const settings = mcpConfig({});
  const id = "demo@test";
  settings.config.plugins = { [id]: { enabled: true } };
  const summary = { id, name: "demo", installed: true, enabled: true, installedPath: dir };
  const request = async (method: string) =>
    method === "plugin/list"
      ? { marketplaces: [{ path: "/marketplace.json", plugins: [summary] }] }
      : { plugin: { summary, mcpServers: ["ping"] } };
  const active = { name: "ping", enabled: true, transport: ping };
  const lookup = {
    codexHome,
    request,
    directory: dir,
    read: async (): Promise<JsonValue> => active,
  };
  const needsKey = (key = "login") =>
    providerNeedsEnvironmentKey(
      undefined,
      "login",
      { CODEX_API_KEY: key },
      settings,
      process.cwd(),
      lookup,
    );
  expect(await needsKey()).toBe(true);
  expect(await needsKey("different")).toBe(false);
  lookup.read = async () => ({ ...active, enabled: false, disabled_reason: "managed policy" });
  expect(await needsKey()).toBe(false);
  lookup.read = async () => {
    throw new Error("app-server only");
  };
  expect(await needsKey()).toBe(false);
  lookup.read = async () => active;
  // The CLI sorts plugin IDs before choosing the first declaration of each name.
  const other = path.join(codexHome, "plugins/cache/test/aaa/local");
  await mkdir(other, { recursive: true });
  await writeFile(
    path.join(other, ".mcp.json"),
    JSON.stringify({ ping: { url: "https://other.test" } }),
  );
  settings.config.plugins = { [id]: {}, "aaa@test": {} };
  expect(await needsKey()).toBe(false);
  settings.config.plugins = { [id]: {}, "aaa@test": { enabled: false } };
  expect(await needsKey()).toBe(true);

  // The root Agent Plugin manifest takes precedence over the legacy .mcp.json.
  settings.config.plugins = { [id]: {}, "aaa@test": {} };
  const schema = "https://agent-plugins.org/schemas/1.0.0/";
  await writeFile(
    path.join(other, "plugin.json"),
    JSON.stringify({ $schema: schema + "plugin.schema.json", name: "aaa" }),
  );
  const writeServers = (mcpServers: object) =>
    writeFile(
      path.join(other, "mcp.json"),
      JSON.stringify({ $schema: schema + "mcp.schema.json", mcpServers }),
    );
  await writeServers({});
  expect(await needsKey()).toBe(true);
  await writeServers({ ping: { type: "sse", url: "https://other.test" } });
  expect(await needsKey()).toBe(true);
  const http = { url: "https://other.test" };
  await writeServers({ ping: { type: "streamable-http", ...http } });
  lookup.read = async () => ({ ...active, transport: http });
  expect(await needsKey()).toBe(false);

  // A stdio overlay can request the key only if the CLI confirms its grant.
  await writeServers({ ping: { type: "stdio", command: "tool" } });
  const transport = { command: "tool", env_vars: [] as string[] };
  lookup.read = async () => ({ ...active, transport });
  expect(await needsKey()).toBe(false);
  transport.env_vars.push("CODEX_API_KEY");
  expect(await needsKey()).toBe(true);
});

it("does not export a key after a project revokes the MCP header helper grant", async () => {
  const env = { CODEX_API_KEY: "login" };
  for (const project of [
    { url: helper.url },
    { http_headers_helper: "/other" },
    { http_headers_helper_env_vars: [] },
  ]) {
    expect(
      await providerNeedsEnvironmentKey(undefined, "login", env, mcpConfig(helper, project)),
    ).toBe(false);
  }
});

it("keeps the key private for a remote MCP variable", async () => {
  const lookup = { env_vars: [{ name: "CODEX_API_KEY", source: "remote" }] };
  const env = { CODEX_API_KEY: "login" };
  expect(await providerNeedsEnvironmentKey(undefined, "login", env, mcpConfig(lookup))).toBe(false);
});

it("preserves a matching inherited key only for the active AWS credential process", async () => {
  const file = path.join(process.env.CODEX_HOME!, "config");
  await writeFile(
    file,
    "[default]\n# credential_process = ignored\n[profile work]\ncredential_process = get-key\n",
  );
  const env = { CODEX_API_KEY: "login", AWS_CONFIG_FILE: file, AWS_PROFILE: "work" };
  const needsKey = (profile?: string) =>
    providerNeedsEnvironmentKey({ aws: { profile } }, "login", env);
  expect(await needsKey()).toBe(true);
  expect(await needsKey("default")).toBe(false);
  expect(await needsKey("other")).toBe(false);
  expect(await providerNeedsEnvironmentKey({ aws: {} }, "other", env)).toBe(false);
  Object.assign(env, { AWS_BEARER_TOKEN_BEDROCK: "token" });
  expect(await needsKey()).toBe(false);
  expect(await needsKey("work")).toBe(true);
});

it("recognizes AWS helpers for built-in and custom Bedrock provider IDs", async () => {
  const file = path.join(process.env.CODEX_HOME!, "config");
  const env = { CODEX_API_KEY: "login", AWS_CONFIG_FILE: file };
  const settings = { config: { model_provider: "amazon-bedrock" } } as ConfigReadResponse;
  const needsKey = (name?: string) =>
    providerNeedsEnvironmentKey(configuredProvider(settings, name), "login", env);
  await writeFile(file, "[ profile  default ] # local\nCredential_Process=get-key\n");
  expect(await needsKey()).toBe(true);
  for (const name of ["Amazon Bedrock", "Amazon Bedrock Runtime", "Custom"]) {
    settings.config.model_providers = { custom: { name } };
    expect(await needsKey("custom")).toBe(name !== "Custom");
  }
  await writeFile(
    file,
    "[default]\ncredential_process=get-key\n[profile default]\nregion=us-east-1\n",
  );
  expect(await needsKey()).toBe(false);
  await writeFile(file, "[ default ] ; local\ncredential_process=get-key\n");
  expect(await needsKey()).toBe(true);
  Object.assign(env, { AWS_ACCESS_KEY_ID: "id", AWS_SECRET_ACCESS_KEY: "secret" });
  expect(await needsKey()).toBe(false);
});

it("checks the shared AWS credentials file using its own profile names", async () => {
  const file = path.join(process.env.CODEX_HOME!, "credentials");
  const env = { CODEX_API_KEY: "login", AWS_SHARED_CREDENTIALS_FILE: file };
  await writeFile(file, "[work]\ncredential_process = get-key\n");
  const provider = { aws: { profile: "work" } };
  expect(await providerNeedsEnvironmentKey(provider, "login", env)).toBe(true);
  expect(await providerNeedsEnvironmentKey(provider, "other", env)).toBe(false);
  expect(await providerNeedsEnvironmentKey({ aws: {} }, "login", env)).toBe(false);
});

it.each([
  ["AWS_CONFIG_FILE", "[profile work]"],
  ["AWS_SHARED_CREDENTIALS_FILE", "[work]"],
])("expands ~/ in %s using the CLI's home", async (variable, section) => {
  const home = process.env.CODEX_HOME!;
  await writeFile(path.join(home, "profiles"), `${section}\r\ncredential_process = get-key\r\n`);
  const env = { CODEX_API_KEY: "login", HOME: home, USERPROFILE: home, [variable]: "~/profiles" };
  const provider = { aws: { profile: "work" } };
  expect(await providerNeedsEnvironmentKey(provider, "login", env)).toBe(true);
  expect(await providerNeedsEnvironmentKey(provider, "other", env)).toBe(false);
  expect(
    await providerNeedsEnvironmentKey(provider, "login", { ...env, CODEX_API_KEY: undefined }),
  ).toBe(false);
});

it("follows the selected AWS role through source profiles across both files", async () => {
  const home = process.env.CODEX_HOME!;
  const env = {
    CODEX_API_KEY: "login",
    AWS_PROFILE: "service",
    AWS_CONFIG_FILE: path.join(home, "config"),
    AWS_SHARED_CREDENTIALS_FILE: path.join(home, "credentials"),
  };
  const role = "role_arn = arn:aws:iam::123456789012:role/test";
  await writeFile(
    env.AWS_CONFIG_FILE,
    `[profile service]\n${role}\nsource_profile = middle\n` +
      `[profile middle]\n${role}\nSource_Profile = backing # local\n` +
      `[profile self]\n${role}\nsource_profile = self\ncredential_process = get-key\n` +
      `[profile unrelated]\nsource_profile = backing\n`,
  );
  await writeFile(env.AWS_SHARED_CREDENTIALS_FILE, "[backing]\ncredential_process = get-key\n");
  const needsKey = (profile?: string) =>
    providerNeedsEnvironmentKey({ aws: { profile } }, "login", env);
  expect(await needsKey()).toBe(true);
  expect(await needsKey("self")).toBe(true);
  expect(await needsKey("unrelated")).toBe(false);
  expect(await providerNeedsEnvironmentKey({ aws: {} }, "other", env)).toBe(false);

  // The credentials file can replace a source with a cycle or a static identity.
  await writeFile(
    env.AWS_SHARED_CREDENTIALS_FILE,
    "[middle]\nsource_profile = service\n[backing]\ncredential_process = get-key\n",
  );
  expect(await needsKey()).toBe(false);
  await writeFile(
    env.AWS_SHARED_CREDENTIALS_FILE,
    "[backing]\ncredential_process = get-key\naws_access_key_id = id\naws_secret_access_key = test\n",
  );
  expect(await needsKey()).toBe(false);
});

it("submits the API key to the process-local credential store", async () => {
  const request = jest.fn<() => Promise<unknown>>().mockResolvedValue({ type: "apiKey" });
  const response = { config: { cli_auth_credentials_store: "ephemeral" } };
  await authenticateAppServer("test-key", request, response);
  expect(request).toHaveBeenCalledTimes(1);
  expect(request).toHaveBeenCalledWith("account/login/start", {
    type: "apiKey",
    apiKey: "test-key",
  });
});

it("does not submit a key when policy overrides in-memory storage", async () => {
  const request = jest.fn<() => Promise<unknown>>();
  const response = { config: { cli_auth_credentials_store: "file" } };
  await expect(authenticateAppServer("test-key", request, response)).rejects.toThrow("in-memory");
  expect(request).not.toHaveBeenCalled();
});

it("does not request tokens or replace an unknown identity with an environment key", async () => {
  const request = jest.fn<() => Promise<unknown>>().mockResolvedValue({
    requiresOpenaiAuth: true,
    authMethod: "future-auth-mode",
  });
  await expect(
    needsEnvironmentLogin(request, process.env.CODEX_HOME!, process.cwd()),
  ).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
  expect(request).toHaveBeenCalledWith("getAuthStatus", {
    includeToken: false,
    refreshToken: false,
  });
});

it.each([
  { account: { type: "chatgpt" }, requiresOpenaiAuth: true },
  { account: null, requiresOpenaiAuth: false },
  { account: undefined, requiresOpenaiAuth: true },
])("requires a confirmed signed-out account when the token is unavailable (%j)", async (result) => {
  const request = jest
    .fn<(method: string, params: unknown) => Promise<unknown>>()
    .mockResolvedValueOnce({ requiresOpenaiAuth: true, authMethod: null })
    .mockResolvedValueOnce(result);
  await expect(
    needsEnvironmentLogin(request, process.env.CODEX_HOME!, process.cwd()),
  ).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
  expect(request).toHaveBeenLastCalledWith("account/read", { refreshToken: false });
});

function checkUnavailableAccount(
  store: string | undefined,
  projectStore = store,
  savedStore = store,
) {
  const home = process.env.CODEX_HOME!;
  const project = path.join(home, "project");
  const saved = path.join(home, "saved");
  async function request(method: string, params: unknown) {
    switch (method) {
      case "getAuthStatus":
        return { requiresOpenaiAuth: true, authMethod: null };
      case "account/read":
        return { requiresOpenaiAuth: true, account: null };
      case "config/read": {
        const { cwd } = params as { cwd?: string };
        return {
          config: {
            cli_auth_credentials_store:
              cwd === project ? projectStore : cwd === saved ? savedStore : store,
          },
        };
      }
      default:
        throw new Error(`Unexpected request: ${method}`);
    }
  }
  return needsEnvironmentLogin(request, home, project, saved);
}

it.each(["keyring", "auto", "unknown", undefined])(
  "refuses an inherited key when both account checks report null with %s storage",
  async (store) => {
    await expect(checkUnavailableAccount(store)).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
  },
);

it.each(["file", "ephemeral"])(
  "allows an inherited key in a signed-out home with %s storage",
  async (store) => {
    await expect(checkUnavailableAccount(store)).resolves.toBe(true);
  },
);

it.each([
  ["file", "keyring"],
  ["auto", "file"],
])(
  "checks both user (%s) and project (%s) stores before accepting a key",
  async (user, project) => {
    await expect(checkUnavailableAccount(user, project)).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
  },
);

it("keeps a saved login when token refresh fails and both account checks report null", async () => {
  const home = process.env.CODEX_HOME!;
  await writeFile(path.join(home, "auth.json"), "{}");
  await expect(checkUnavailableAccount("file")).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
});

it("checks a saved project's keyring before switching to an inherited key", async () => {
  await expect(checkUnavailableAccount("file", "file", "keyring")).rejects.toThrow(
    /CODEX_API_KEY.*apiKey/,
  );
});
