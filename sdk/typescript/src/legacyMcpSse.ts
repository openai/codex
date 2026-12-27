import { fileURLToPath } from "node:url";

/** Configure one legacy HTTP+SSE MCP server under `config.mcp_servers`. */
export function legacyMcpSse(options: {
  /** HTTPS URL without credentials, query, or fragment. Loopback IPs also allow HTTP. */
  url: string;
  /** Name of a variable in the Codex CLI environment, never the token itself. */
  bearerTokenEnvVar?: string;
}) {
  let url: URL;
  try {
    url = new URL(options.url);
  } catch {
    throw new Error("Invalid MCP SSE URL");
  }
  const loopback = url.hostname === "127.0.0.1" || url.hostname === "[::1]";
  if (
    (url.protocol !== "https:" && !(loopback && url.protocol === "http:")) ||
    url.username ||
    url.password ||
    url.search ||
    url.hash
  ) {
    throw new Error(
      "Expected a credential-free HTTPS or loopback MCP SSE URL without query or fragment",
    );
  }
  const name = options.bearerTokenEnvVar;
  if (name !== undefined && !/^[A-Za-z_][A-Za-z0-9_]*$/.test(name)) {
    throw new Error("Invalid MCP SSE bearer token environment variable name");
  }
  const relay = fileURLToPath(new URL("../dist/legacyMcpSseRelay.js", import.meta.url));
  return {
    command: process.execPath,
    args: [relay, url.href, ...(name ? [name] : [])],
    env_vars: name ? [name] : [],
  };
}
