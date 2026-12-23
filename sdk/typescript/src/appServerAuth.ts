import type { LoginAccountResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/LoginAccountResponse";
import type { CodexOptions } from "./codexOptions";
import { envKey } from "./env";

export function appServerApiKey({ apiKey, env }: CodexOptions): string | undefined {
  const source = env ?? process.env;
  return (apiKey || source[envKey(source, "CODEX_API_KEY")])?.trim() || undefined;
}

export function appServerAuthArgs(apiKey: string | undefined): string[] {
  return apiKey ? ["--config", 'cli_auth_credentials_store="ephemeral"'] : [];
}

export async function authenticateAppServer(
  apiKey: string,
  request: (method: string, params: unknown) => Promise<unknown>,
  { config }: { config: Record<string, unknown> },
): Promise<void> {
  // Managed requirements can override the command line. Never submit the key
  // to account/login/start unless the effective store is process-local.
  if (config.cli_auth_credentials_store !== "ephemeral") {
    throw new Error("App Server must use in-memory credential storage for an SDK API key.");
  }

  const login = (await request("account/login/start", {
    type: "apiKey",
    apiKey,
  })) as LoginAccountResponse;
  if (login.type !== "apiKey") {
    throw new Error("App Server did not confirm API key authentication.");
  }
}
