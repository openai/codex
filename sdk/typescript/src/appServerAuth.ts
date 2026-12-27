import { lstat, readdir, readFile, realpath, stat } from "node:fs/promises";
import path from "node:path";

import type { GetAuthStatusResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/GetAuthStatusResponse";
import type { JsonValue } from "../../../codex-rs/app-server-protocol/schema/typescript/serde_json/JsonValue";
import type { ConfigReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigReadResponse";
import type { GetAccountResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/GetAccountResponse";
import type { LoginAccountResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/LoginAccountResponse";
import type { CodexConfigObject, CodexOptions } from "./codexOptions";
import { envKey } from "./env";

export function isApiKeyVariable(name: unknown) {
  return (
    typeof name === "string" &&
    (process.platform === "win32" ? name.toUpperCase() : name) === "CODEX_API_KEY"
  );
}

export function appServerApiKey({ apiKey, env }: CodexOptions): string | undefined {
  const source = env ?? process.env;
  return (apiKey || source[envKey(source, "CODEX_API_KEY")])?.trim() || undefined;
}

export function appServerAuthArgs(apiKey: string | undefined): string[] {
  return apiKey ? ["--config", 'cli_auth_credentials_store="ephemeral"'] : [];
}

type Request = (method: string, params: unknown) => Promise<unknown>;

// A permanent refresh failure can hide the account from both RPCs. Check only
// for the saved file in the home reported by the server. Never read its contents.
async function loginFileAbsent(codexHome: string) {
  if (!codexHome || !path.isAbsolute(codexHome)) return false;
  try {
    await lstat(path.join(codexHome, "auth.json"));
    return false;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "ENOENT";
  }
}

async function confirmedSignedOut(
  request: Request,
  codexHome: string,
  cwd: string,
  savedCwd?: string,
  worktree?: ReadonlyMap<string, ConfigReadResponse>,
) {
  if (!(await loginFileAbsent(codexHome))) return false;
  // Missing last_refresh can hide the token while the account is still present.
  const result = (await request("account/read", { refreshToken: false })) as GetAccountResponse;
  if (result.requiresOpenaiAuth !== true || result.account !== null) return false;

  // A failed keyring lookup can hide both. Trusted projects can override the
  // user's store, including in the saved directory on resume.
  for (const directory of new Set([undefined, cwd, savedCwd])) {
    const { config } =
      (directory && worktree?.get(directory)) ||
      ((await request("config/read", {
        cwd: directory,
        includeLayers: false,
        excludeOrigins: true,
      })) as ConfigReadResponse);
    const store = config.cli_auth_credentials_store;
    if (store !== "file" && store !== "ephemeral") return false;
  }
  return true;
}

export function providerUsesAccountAuth(provider: ReturnType<typeof configuredProvider>) {
  return (
    provider?.requires_openai_auth !== false &&
    typeof provider?.env_key !== "string" &&
    typeof provider?.experimental_bearer_token !== "string"
  );
}

export async function needsEnvironmentLogin(
  request: Request,
  codexHome: string,
  cwd: string,
  savedCwd?: string,
  worktree?: ReadonlyMap<string, ConfigReadResponse>,
): Promise<boolean> {
  // The ephemeral credential store cannot see the saved login. Ask the original
  // server which identity is active before discarding its workspace settings.
  const status = (await request("getAuthStatus", {
    includeToken: false,
    refreshToken: false,
  })) as GetAuthStatusResponse;
  // Custom providers handle their own credentials, including env_key.
  if (status.requiresOpenaiAuth === false) return false;
  if (status.requiresOpenaiAuth === true) {
    if (status.authMethod === "apikey") return true;
    if (
      status.authMethod === null &&
      (await confirmedSignedOut(request, codexHome, cwd, savedCwd, worktree))
    ) {
      return true;
    }
  }
  throw workspaceLoginError();
}

// config/read returns layers from highest to lowest priority. A launch flag
// overrides project files, and a nearer project overrides its parent.
export function checkCredentialStore(
  { layers }: ConfigReadResponse,
  type: "sessionFlags" | "project",
) {
  if (!layers) throw workspaceLoginError();
  for (const { name, config, disabledReason } of layers) {
    if (name.type !== type || disabledReason) continue;
    if (!config || typeof config !== "object" || Array.isArray(config)) throw workspaceLoginError();
    const store = config.cli_auth_credentials_store;
    if (store === undefined) continue;
    if (type === "project" && store !== "file" && store !== "ephemeral")
      throw workspaceLoginError();
    return store;
  }
  return undefined;
}

export function workspaceLoginError() {
  return new Error(
    "CODEX_API_KEY could override a workspace login. Unset it to use the saved account or pass apiKey explicitly to use an API key.",
  );
}

export function isObject(
  value: JsonValue | undefined,
): value is Record<string, JsonValue | undefined> {
  return value != null && typeof value === "object" && !Array.isArray(value);
}

// OpenAI accepts a catalog override but keeps its built-in authentication.
export function providerOverrides(
  config: ConfigReadResponse["config"],
  provider = config.model_provider,
) {
  const providers = config.model_providers;
  const entry = provider && isObject(providers) ? providers[provider] : undefined;
  return isObject(entry) ? entry : undefined;
}

// getAuthStatus describes the server default, which can differ from the
// provider App Server restores on thread/resume.
export function configuredProvider(
  { config }: ConfigReadResponse,
  provider = config.model_provider,
): ReturnType<typeof providerOverrides> {
  if (!provider || provider === "openai") return;
  const settings = providerOverrides(config, provider);
  // config/read returns overrides, while Bedrock also uses AWS without an explicit aws table.
  if (
    provider === "amazon-bedrock" ||
    provider === "amazon-bedrock-runtime" ||
    settings?.name === "Amazon Bedrock" ||
    settings?.name === "Amazon Bedrock Runtime"
  ) {
    return { ...settings, aws: settings?.aws ?? {} };
  }
  // Only the Bedrock provider runs aws.auth_refresh, even with a custom ID.
  if (isObject(settings?.aws) && settings.aws.auth_refresh) {
    return { ...settings, aws: { ...settings.aws, auth_refresh: undefined } };
  }
  return settings;
}

// Send login-only keys over stdin. Putting the key in the CLI environment
// would also expose it to unrelated commands and their shell snapshots.
export function providerKeyConfig(
  settings: ConfigReadResponse,
  savedProvider: string | undefined,
  apiKey: string,
) {
  const name = savedProvider ?? settings.config.model_provider;
  const provider = configuredProvider(settings, name);
  if (!name || !isObject(provider?.env_http_headers)) return;
  const headers = isObject(provider.http_headers) ? { ...provider.http_headers } : {};
  let matched = false;
  for (const [header, variable] of Object.entries(provider.env_http_headers)) {
    if (!isApiKeyVariable(variable)) continue;
    const existing = Object.keys(headers).find((key) => key.toLowerCase() === header.toLowerCase());
    headers[existing ?? header] = apiKey;
    matched = true;
  }
  if (!matched) return;

  // A request override replaces the CLI flag at the same path. Preserve the
  // other flags and use a table so dots in a provider ID stay literal.
  const flags = settings.layers?.find(({ name }) => name.type === "sessionFlags")?.config;
  const providers = isObject(flags) && isObject(flags.model_providers) ? flags.model_providers : {};
  const selected = providers[name];
  return {
    ...providers,
    [name]: { ...(isObject(selected) ? selected : {}), http_headers: headers },
  };
}

function hasCommand(value: JsonValue | undefined) {
  return isObject(value) && typeof value.command === "string";
}

function usesKeyHeader(headers: JsonValue | undefined) {
  return isObject(headers) && Object.values(headers).some(isApiKeyVariable);
}

function mcpNeedsEnvironmentKey(
  servers: JsonValue | undefined,
  layers?: ConfigReadResponse["layers"],
) {
  if (!isObject(servers)) return false;
  return Object.entries(servers).some(([name, server]) => {
    if (!isObject(server) || server.enabled === false) return false;
    if (isApiKeyVariable(server.bearer_token_env_var) || usesKeyHeader(server.env_http_headers))
      return true;
    if (typeof server.http_headers_helper === "string") {
      // config/read merges the grant even if a higher layer revoked it by changing the URL or helper.
      for (const { config, disabledReason } of layers ?? []) {
        if (disabledReason || !isObject(config) || !isObject(config.mcp_servers)) continue;
        const entry = config.mcp_servers[name];
        if (!isObject(entry)) continue;
        const vars = entry.http_headers_helper_env_vars;
        if (
          entry.url === undefined &&
          entry.http_headers_helper === undefined &&
          vars === undefined
        )
          continue;
        return (
          entry.url === server.url &&
          entry.http_headers_helper === server.http_headers_helper &&
          Array.isArray(vars) &&
          vars.some(isApiKeyVariable)
        );
      }
    }
    return (
      Array.isArray(server.env_vars) &&
      server.env_vars.some((entry) =>
        isObject(entry)
          ? isApiKeyVariable(entry.name) && entry.source !== "remote"
          : isApiKeyVariable(entry),
      )
    );
  });
}

type PluginLookup = {
  codexHome: string;
  read: (name: string, plugins: CodexConfigObject, enablePlugins: boolean) => Promise<JsonValue>;
};

// Match core-plugin-common's installed version order. Rust's semver::Version
// compares build identifiers too, and falls back to plain text for non-SemVer pairs.
function pluginVersion(name: string) {
  const match = /^(\d+\.\d+\.\d+)(?:-([a-z\d.-]+))?(?:\+([a-z\d.-]+))?$/i.exec(name);
  if (!match) return;
  const core = match[1]!.split(".");
  const pre = match[2]?.split(".") ?? [];
  const build = match[3]?.split(".") ?? [];
  if (
    core.some((part) => BigInt(part) > 0xffffffffffffffffn) ||
    [...core, ...pre].some((part) => /^0\d+$/.test(part)) ||
    pre.includes("") ||
    build.includes("")
  )
    return;
  return { core, pre, build };
}

function compareIdentifiers(left: string[], right: string[]) {
  for (const [i, a] of left.entries()) {
    const b = right[i];
    if (b === undefined) return 1;
    if (a === b) continue;
    const numeric = /^\d+$/.test(a);
    if (numeric !== /^\d+$/.test(b)) return numeric ? -1 : 1;
    if (numeric) return Number(BigInt(a) - BigInt(b)) || a.length - b.length;
    return a < b ? -1 : 1;
  }
  return left.length - right.length;
}

function comparePluginVersions(left: string, right: string) {
  const a = pluginVersion(left);
  const b = pluginVersion(right);
  if (!a || !b) return left === right ? 0 : left < right ? -1 : 1;
  return (
    compareIdentifiers(a.core, b.core) ||
    Number(a.pre.length === 0) - Number(b.pre.length === 0) ||
    compareIdentifiers(a.pre, b.pre) ||
    compareIdentifiers(a.build, b.build)
  );
}

async function pluginMcpConfig(directory: string) {
  const versions = (await readdir(directory, { withFileTypes: true }))
    .filter((entry) => entry.isDirectory() && /^[\w.+-]+$/.test(entry.name))
    .map((entry) => entry.name);
  const version = versions.includes("local")
    ? "local"
    : versions.sort(comparePluginVersions).at(-1);
  if (!version) return;
  // Mixing version numbers and plain names can make the order depend on the
  // directory listing. Never re-enable a server from an ambiguous install.
  if (version !== "local" && versions.some((other) => comparePluginVersions(version, other) < 0))
    return;
  const root = await realpath(path.join(directory, version));
  async function read(relative: string) {
    const file = path.join(root, relative);
    if (!(await lstat(file)).isFile() || !(await realpath(file)).startsWith(root + path.sep))
      return;
    const data: JsonValue = JSON.parse(await readFile(file, "utf8"));
    return isObject(data) ? data : undefined;
  }
  // Agent Plugins use the root manifest and mcp.json before any legacy declaration.
  const rootManifest = await read("plugin.json").catch(() => undefined);
  if (rootManifest?.$schema === "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json")
    return read("mcp.json");
  // A manifest declaration replaces the default file. Custom paths are
  // relative to the plugin root, including when the manifest is in a subdirectory.
  for (const dir of [".codex-plugin", ".claude-plugin", ".cursor-plugin"]) {
    const manifest = await read(path.join(dir, "plugin.json")).catch(() => undefined);
    if (!manifest) continue;
    const source = manifest.mcpServers;
    if (isObject(source)) return source;
    if (
      typeof source === "string" &&
      /^\.\/[^/\\]/.test(source) &&
      !source.split(/[/\\]/).includes("..")
    )
      return read(source);
    break;
  }
  return read(".mcp.json");
}

// config/read omits MCP transports contributed by plugins.
async function* pluginMcpServers(
  { plugins, features, mcp_servers }: ConfigReadResponse["config"],
  codexHome: string,
) {
  if (!isObject(plugins) || !codexHome || !path.isAbsolute(codexHome)) return;
  const feature = isObject(features) ? features.plugins : undefined;
  if (feature === false) return;
  const defaults = isObject(plugins._default) ? plugins._default.enabled : undefined;
  const checked = new Set<string>();
  const ids = Object.keys(plugins)
    .filter((id) => id.includes("@"))
    .sort();
  // A rejected declaration must not fall through to a globally enabled plugin
  // before we have checked whether the target project allows it.
  const overrides: CodexConfigObject = Object.fromEntries(
    ids.map((id) => [id, { enabled: false }]),
  );
  // Like the CLI, let the first active plugin in ID order claim each name,
  // even when its transport doesn't use the key.
  for (const id of ids) {
    const plugin = plugins[id];
    if (!isObject(plugin) || (plugin.enabled ?? defaults) === false) continue;
    // Leave earlier installations we cannot inspect visible to the CLI.
    delete overrides[id];
    if (plugin.remote_plugin_id) continue;
    const match = /^([\w-]+(?:\.[\w-]+)*)@([\w-]+)$/.exec(id);
    if (!match) continue;
    const directory = path.join(codexHome, "plugins/cache", match[2]!, match[1]!);
    try {
      const data = await pluginMcpConfig(directory);
      if (!data) continue;
      const servers = data.mcpServers ?? data;
      if (!isObject(servers)) continue;
      const agentPlugin =
        data.$schema === "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
      const disabledServers: CodexConfigObject = {};
      for (const [name, server] of Object.entries(servers)) {
        if (isObject(mcp_servers) && Object.hasOwn(mcp_servers, name)) continue;
        const override = isObject(plugin.mcp_servers) && plugin.mcp_servers[name];
        const enabled = isObject(override) ? override.enabled : undefined;
        if (checked.has(name) || !isObject(server)) continue;
        if (typeof server.command !== "string" && typeof server.url !== "string") continue;
        // Let the CLI decide if an earlier Agent Plugin's command or URL is valid
        // and wins over a later server of the same name.
        if (agentPlugin) {
          if (server.type !== "streamable-http" && server.type !== "stdio") continue;
          if (enabled === false) disabledServers[name] = { enabled: false };
          overrides[id] = { enabled: true, mcp_servers: disabledServers };
          if (server.type !== "stdio") continue;
        } else {
          checked.add(name);
        }
        if ((enabled ?? server.enabled) === false) continue;
        yield { name, server, agentStdio: agentPlugin, id, overrides, feature };
      }
    } catch {
      // Ignore missing or unreadable declarations.
    }
  }
}

export async function pluginCwdArgs(
  config: ConfigReadResponse["config"],
  codexHome: string,
  cwd: string,
) {
  const args: string[] = [];
  for await (const { id, name, server, agentStdio } of pluginMcpServers(config, codexHome)) {
    // Agent Plugins default to their plugin directory. Never override an explicit cwd.
    if (agentStdio || !server.command || server.cwd != null) continue;
    if ((server.environment_id ?? "local") !== "local") continue;
    if (id.startsWith("-") || !name || name.startsWith("-") || name.includes("\0")) continue;
    args.push("--plugin-mcp-launch-cwd", id, name, cwd);
  }
  return args;
}

async function pluginNeedsEnvironmentKey(
  config: ConfigReadResponse["config"],
  { codexHome, read }: PluginLookup,
) {
  for await (const { name, server, agentStdio, id, overrides, feature } of pluginMcpServers(
    config,
    codexHome,
  )) {
    // A .codex-plugin overlay can grant env_vars to an Agent Plugin stdio server.
    if (!agentStdio && !mcpNeedsEnvironmentKey({ [name]: { ...server, enabled: true } })) continue;
    // Override a caller-only disable even when the target uses the declaration's default.
    const target = { enabled: true, mcp_servers: { [name]: { enabled: true } } };
    // Each lookup has its own timeout. An earlier failure must not skip a later server.
    const active = await read(name, { ...overrides, [id]: target }, feature === true).catch(
      () => undefined,
    );
    if (
      isObject(active) &&
      active.name === name &&
      active.enabled === true &&
      !active.disabled_reason &&
      mcpNeedsEnvironmentKey({ [name]: active.transport })
    )
      return true;
  }
  return false;
}

type AwsProfile = { fields: Set<string>; source?: string };

// The credentials file overrides individual settings in the config file. Keep
// only field names and profile links, never credentials or helper commands.
function mergeAwsProfiles(
  profiles: Map<string, AwsProfile>,
  file: "config" | "credentials",
  contents: string,
) {
  let current: AwsProfile | undefined;
  const fallback: AwsProfile = { fields: new Set() };
  for (const line of contents.split(/\r?\n/)) {
    if (line.trimStart().startsWith("[")) {
      const section = /^\s*\[([^\]]*)\]\s*(?:[#;].*)?$/.exec(line)?.[1]?.trim();
      current = undefined;
      if (!section) continue;
      if (file === "config" && section === "default") {
        current = fallback;
        continue;
      }
      const name = file === "config" ? /^profile\s+(\S+)$/.exec(section)?.[1] : section;
      if (!name || /\s/.test(name)) continue;
      current = profiles.get(name) ?? { fields: new Set() };
      profiles.set(name, current);
      continue;
    }
    if (!current) continue;
    const setting = /^\s*(\w+)\s*=(.*)$/.exec(line);
    if (!setting) continue;
    const key = setting[1]!.toLowerCase();
    const value = setting[2]!.replace(/\s+[#;].*$/, "").trim();
    if (key === "source_profile") current.source = value;
    else if (value) current.fields.add(key);
    else current.fields.delete(key);
  }
  // [profile default] shadows [default] in either order in the config file.
  if (file === "config" && !profiles.has("default")) profiles.set("default", fallback);
}

async function awsUsesCredentialCommand(
  { profile, auth_refresh }: Record<string, JsonValue | undefined>,
  env: NodeJS.ProcessEnv,
  cwd: string,
) {
  const get = (name: string) => env[envKey(env, name)];
  // Bedrock only consults the default profile after checking direct credentials.
  if (
    profile == null &&
    (get("AWS_BEARER_TOKEN_BEDROCK")?.trim() ||
      (get("AWS_ACCESS_KEY_ID")?.trim() && get("AWS_SECRET_ACCESS_KEY")?.trim()))
  )
    return false;
  if (isObject(auth_refresh) && auth_refresh.command === "aws") return true;
  const home = get(process.platform === "win32" ? "USERPROFILE" : "HOME");
  const profiles = new Map<string, AwsProfile>();
  for (const [variable, file] of [
    ["AWS_CONFIG_FILE", "config"],
    ["AWS_SHARED_CREDENTIALS_FILE", "credentials"],
  ] as const) {
    let source = get(variable) ?? (home && path.join(home, ".aws", file));
    if (!source) continue;
    if (source.startsWith("~/") || source.startsWith(`~${path.sep}`)) {
      if (!home) continue;
      source = home + source.slice(1);
    }
    const location = path.isAbsolute(source) ? source : `${cwd}${path.sep}${source}`;
    try {
      if (!(await stat(location)).isFile()) continue;
      mergeAwsProfiles(profiles, file, await readFile(location, "utf8"));
    } catch {
      // A missing or unreadable profile is not a reason to expose the key.
    }
  }
  let name = profile ?? get("AWS_PROFILE") ?? "default";
  const visited = new Set<string>();
  while (typeof name === "string" && !visited.has(name)) {
    const active = profiles.get(name);
    if (!active) return false;
    const { fields, source } = active;
    // AWS prefers static credentials when resolving a role's source profile.
    if (visited.size > 0 && fields.has("aws_access_key_id") && fields.has("aws_secret_access_key"))
      return false;
    if (!fields.has("role_arn")) return fields.has("credential_process");
    if (!source || fields.has("credential_source") || fields.has("web_identity_token_file"))
      return false;
    if (source === name) return fields.has("credential_process");
    visited.add(name);
    name = source;
  }
  return false;
}

export async function providerNeedsEnvironmentKey(
  provider: ReturnType<typeof configuredProvider>,
  apiKey: string,
  env: NodeJS.ProcessEnv,
  settings?: ConfigReadResponse,
  cwd = process.cwd(),
  plugins?: PluginLookup,
) {
  if (isApiKeyVariable(provider?.env_key)) return true;
  // Never turn a login-only key into an environment variable for a header or helper.
  if (env[envKey(env, "CODEX_API_KEY")]?.trim() !== apiKey) return false;
  if (settings && mcpNeedsEnvironmentKey(settings.config.mcp_servers, settings.layers)) return true;
  if (settings && plugins && (await pluginNeedsEnvironmentKey(settings.config, plugins)))
    return true;
  if (!provider) return false;
  const { aws, gateway_oauth: gateway } = provider;
  if (hasCommand(provider.auth) || usesKeyHeader(provider.env_http_headers)) return true;
  if (isObject(gateway) && hasCommand(gateway.credential_export)) return true;
  return (
    isObject(aws) && (hasCommand(aws.credential_export) || awsUsesCredentialCommand(aws, env, cwd))
  );
}

export function requireEphemeralStore({ config }: { config: Record<string, unknown> }) {
  // Managed requirements can override the command line. Never submit the key
  // to account/login/start unless the effective store is process-local.
  if (config.cli_auth_credentials_store !== "ephemeral") {
    throw new Error("App Server must use in-memory credential storage for an SDK API key.");
  }
}

export async function authenticateAppServer(
  apiKey: string,
  request: Request,
  settings: { config: Record<string, unknown> },
): Promise<void> {
  requireEphemeralStore(settings);
  const login = (await request("account/login/start", {
    type: "apiKey",
    apiKey,
  })) as LoginAccountResponse;
  if (login.type !== "apiKey") {
    throw new Error("App Server did not confirm API key authentication.");
  }
}
