import { lstat } from "node:fs/promises";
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
  if (!provider || provider === "openai" || !isObject(providers)) return;
  const entry = providers[provider];
  if (isObject(entry)) return entry;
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
