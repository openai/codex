import { lstat, readFile, stat } from "node:fs/promises";
import path from "node:path";

import type { GetAuthStatusResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/GetAuthStatusResponse";
import type { JsonValue } from "../../../codex-rs/app-server-protocol/schema/typescript/serde_json/JsonValue";
import type { ConfigReadResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ConfigReadResponse";
import type { GetAccountResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/GetAccountResponse";
import type { LoginAccountResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/LoginAccountResponse";
import type { CodexOptions } from "./codexOptions";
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
) {
  if (!(await loginFileAbsent(codexHome))) return false;
  // Missing last_refresh can hide the token while the account is still present.
  const result = (await request("account/read", { refreshToken: false })) as GetAccountResponse;
  if (result.requiresOpenaiAuth !== true || result.account !== null) return false;

  // A failed keyring lookup can hide both. Trusted projects can override the
  // user's store, including in the saved directory on resume.
  for (const directory of new Set([undefined, cwd, savedCwd])) {
    const { config } = (await request("config/read", {
      cwd: directory,
      includeLayers: false,
      excludeOrigins: true,
    })) as ConfigReadResponse;
    const store = config.cli_auth_credentials_store;
    if (store !== "file" && store !== "ephemeral") return false;
  }
  return true;
}

export async function needsEnvironmentLogin(
  request: Request,
  codexHome: string,
  cwd: string,
  savedCwd?: string,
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
      (await confirmedSignedOut(request, codexHome, cwd, savedCwd))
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

function workspaceLoginError() {
  return new Error(
    "CODEX_API_KEY could override a workspace login. Unset it to use the saved account or pass apiKey explicitly to use an API key.",
  );
}

function isObject(value: JsonValue | undefined): value is Record<string, JsonValue | undefined> {
  return value != null && typeof value === "object" && !Array.isArray(value);
}

// getAuthStatus describes the server default, which can differ from the
// provider App Server restores on thread/resume.
export function configuredProvider(
  { config }: ConfigReadResponse,
  provider = config.model_provider,
) {
  const providers = config.model_providers;
  if (!provider || provider === "openai") return;
  const entry = isObject(providers) ? providers[provider] : undefined;
  const settings = isObject(entry) ? entry : undefined;
  // config/read returns overrides, while Bedrock also uses AWS without an explicit aws table.
  if (provider === "amazon-bedrock" || provider === "amazon-bedrock-runtime") {
    return { ...settings, aws: settings?.aws ?? {} };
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
  return isObject(headers) && Object.values(headers).includes("CODEX_API_KEY");
}

function mcpNeedsEnvironmentKey({ config: { mcp_servers: servers }, layers }: ConfigReadResponse) {
  if (!isObject(servers)) return false;
  return Object.entries(servers).some(([name, server]) => {
    if (!isObject(server) || server.enabled === false) return false;
    if (server.bearer_token_env_var === "CODEX_API_KEY" || usesKeyHeader(server.env_http_headers))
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
          ? entry.name === "CODEX_API_KEY" && entry.source !== "remote"
          : entry === "CODEX_API_KEY",
      )
    );
  });
}

async function awsUsesCredentialProcess(
  profile: JsonValue | undefined,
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
  const home = get(process.platform === "win32" ? "USERPROFILE" : "HOME");
  const name = profile ?? get("AWS_PROFILE") ?? "default";
  for (const [variable, file] of [
    ["AWS_CONFIG_FILE", "config"],
    ["AWS_SHARED_CREDENTIALS_FILE", "credentials"],
  ] as const) {
    const source = get(variable) ?? (home && path.join(home, ".aws", file));
    if (!source) continue;
    const location = path.isAbsolute(source) ? source : `${cwd}${path.sep}${source}`;
    try {
      if (!(await stat(location)).isFile()) continue;
      const target = file === "config" ? `profile ${name}` : name;
      let section;
      let found = false;
      let defaultProcess = false;
      for (const line of (await readFile(location, "utf8")).split("\n")) {
        if (line.trimStart().startsWith("[")) {
          section = /^\s*\[([^\]]*)\]\s*(?:[#;].*)?$/
            .exec(line)?.[1]
            ?.trim()
            .replace(/^profile\s+/, "profile ");
          found ||= section === target;
        } else if (/^\s*credential_process\s*=\s*\S/i.test(line)) {
          if (section === target) return true;
          if (section === "default") defaultProcess = true;
        }
      }
      // In the config file [profile default] shadows [default], in either order.
      if (!found && name === "default" && defaultProcess) return true;
    } catch {
      // A missing or unreadable profile is not a reason to expose the key.
    }
  }
  return false;
}

export async function providerNeedsEnvironmentKey(
  provider: ReturnType<typeof configuredProvider>,
  apiKey: string,
  env: NodeJS.ProcessEnv,
  settings?: ConfigReadResponse,
  cwd = process.cwd(),
) {
  if (isApiKeyVariable(provider?.env_key)) return true;
  // Never turn a login-only key into an environment variable for a header or helper.
  if (env[envKey(env, "CODEX_API_KEY")]?.trim() !== apiKey) return false;
  if (settings && mcpNeedsEnvironmentKey(settings)) return true;
  if (!provider) return false;
  const { aws, gateway_oauth: gateway } = provider;
  if (
    hasCommand(provider.auth) ||
    (isObject(provider.env_http_headers) &&
      Object.values(provider.env_http_headers).some(isApiKeyVariable))
  )
    return true;
  if (isObject(gateway) && hasCommand(gateway.credential_export)) return true;
  return (
    isObject(aws) &&
    (hasCommand(aws.credential_export) || awsUsesCredentialProcess(aws.profile, env, cwd))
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
