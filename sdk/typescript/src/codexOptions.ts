export type CodexConfigValue = string | number | boolean | CodexConfigValue[] | CodexConfigObject;

export type CodexConfigObject = { [key: string]: CodexConfigValue };

/** A Node ChildProcess with piped stdio, as returned by spawn() with its default stdio. */
export type CodexProcess = {
  readonly stdin: { write(data: string): boolean; end(): void };
  readonly stdout: { pause(): void; resume(): void };
  readonly stderr: { setEncoding(encoding: "utf8"): void };
  once(event: "error", listener: (error: Error) => void): void;
  once(event: "close", listener: (code: number | null, signal: string | null) => void): void;
  kill(signal: "SIGKILL"): boolean;
};

/** Synchronously start a fresh Codex child. The SDK owns its stdio and shutdown. */
export type CodexLauncher = (options: {
  /** Pass directly without a shell, including for "debug models" and "mcp get" lookups. */
  args: readonly string[];
  /** Absolute working directory for the child. */
  cwd: string;
  /** Forward unchanged. The SDK reads apiKey or CODEX_API_KEY before calling the launcher. */
  env: Record<string, string>;
}) => CodexProcess;

export type CodexOptions = {
  codexPathOverride?: string;
  /** Start each Codex process yourself. Replaces bundled CLI lookup and cannot be combined with codexPathOverride. */
  launcher?: CodexLauncher;
  baseUrl?: string;
  apiKey?: string;
  /**
   * Let read-only function tools overlap and run every other function tool
   * exclusively across this client's threads. Omit to allow all calls to overlap.
   */
  toolConcurrency?: "read-write";
  /**
   * Additional `--config key=value` overrides to pass to the Codex CLI.
   *
   * Provide a JSON object and the SDK will flatten it into dotted paths and
   * serialize values as TOML literals so they are compatible with the CLI's
   * `--config` parsing.
   */
  config?: CodexConfigObject;
  /**
   * Raw `--config key=value` overrides to pass unchanged to the Codex CLI after
   * structured configuration and before SDK-managed or thread-specific overrides.
   */
  configOverrides?: string[];
  /**
   * Environment variables passed to the Codex CLI process. When provided, the SDK
   * will not inherit variables from `process.env`.
   */
  env?: Record<string, string>;
};
