import {
  ChildProcess,
  type ChildProcessWithoutNullStreams,
  execFile,
  spawn,
} from "node:child_process";
import { once } from "node:events";
import { lstatSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

import { appServerAuthArgs, isApiKeyVariable } from "./appServerAuth";
import type { IdleServers } from "./appServerConnection";
import type {
  CodexConfigObject,
  CodexConfigValue,
  CodexLauncher,
  CodexOptions,
  CodexProcess,
} from "./codexOptions";
import { envKey } from "./env";
import { ToolCallQueue, type TurnTools } from "./functionTools";

const INTERNAL_ORIGINATOR_ENV = "CODEX_INTERNAL_ORIGINATOR_OVERRIDE";
const TYPESCRIPT_SDK_ORIGINATOR = "codex_sdk_ts";
const CODEX_NPM_NAME = "@openai/codex";

const nodePreload =
  /((?:^|\s)(?:--(?:require|import|(?:experimental-)?loader)(?:=|\s+)|-r\s+))(?:"([^"]+)"|(\S+))/g;

const PLATFORM_PACKAGE_BY_TARGET: Record<string, string> = {
  "x86_64-unknown-linux-musl": "@openai/codex-linux-x64",
  "aarch64-unknown-linux-musl": "@openai/codex-linux-arm64",
  "x86_64-apple-darwin": "@openai/codex-darwin-x64",
  "aarch64-apple-darwin": "@openai/codex-darwin-arm64",
  "x86_64-pc-windows-msvc": "@openai/codex-win32-x64",
  "aarch64-pc-windows-msvc": "@openai/codex-win32-arm64",
};

const moduleRequire = createRequire(import.meta.url);

type CodexPathResolution = {
  executablePath: string;
  pathDirs: string[];
};

/** Resolve the native binary once, then prepare each stdio server with the current settings. */
export class CodexCli {
  readonly idleServers: IdleServers = new Map();
  readonly closingWriters = new Map<string, Promise<void>>();
  // Resume replies omit tool schemas. Remember the original definitions, never callbacks.
  readonly toolDefinitions = new Map<string, TurnTools["definitions"]>();
  private readonly command: string | CodexLauncher;
  private readonly pathDirs: string[] = [];
  readonly options: CodexOptions;
  readonly toolCallQueue?: ToolCallQueue;

  constructor(options: CodexOptions) {
    const {
      baseUrl,
      apiKey,
      config,
      configOverrides,
      env,
      requiredPreToolUseHook,
      toolConcurrency,
    } = options;
    this.options = {
      baseUrl,
      apiKey,
      config: structuredClone(config),
      configOverrides: configOverrides?.slice(),
      env: env && { ...env },
      requiredPreToolUseHook: structuredClone(requiredPreToolUseHook),
    };
    if (toolConcurrency !== undefined) {
      if (toolConcurrency !== "read-write") {
        throw new TypeError('Expected toolConcurrency to be "read-write"');
      }
      // A callback can outlive its turn, including after cancellation.
      this.toolCallQueue = new ToolCallQueue();
    }
    const executable = options.codexPathOverride;
    if (options.launcher !== undefined) {
      if (executable !== undefined) {
        throw new Error("Cannot combine launcher with codexPathOverride");
      }
      if (typeof options.launcher !== "function")
        throw new TypeError("launcher must be a function");
      this.command = options.launcher;
    } else if (executable) {
      this.command =
        executable.includes("/") || executable.includes(path.sep)
          ? resolveCallerPath(executable)
          : executable;
    } else {
      const resolved = findCodexPath();
      this.command = resolved.executablePath;
      this.pathDirs = resolved.pathDirs;
    }
  }

  // The account check and the subsequent key login must use the same home,
  // executable and config even if the caller changes process.env meanwhile.
  prepareAppServer(cwd: string, config: CodexConfigObject, serverCwd?: string) {
    const callerCwd = serverCwd ?? process.cwd();
    serverCwd ??= cwd;
    const { config: defaults, configOverrides, baseUrl } = this.options;
    const overrides = [
      ...serializeConfigOverrides(defaults ?? {}),
      ...(configOverrides ?? []),
      ...(baseUrl ? [`openai_base_url=${toTomlValue(baseUrl, "openai_base_url")}`] : []),
      ...serializeConfigOverrides(config),
    ];
    const env: Record<string, string> = {};
    const source = this.options.env ?? process.env;
    // A change in key order must not invalidate a running command's launch settings.
    for (const key of Object.keys(source).sort()) {
      const value = source[key];
      if (value !== undefined) env[key] = value;
    }
    env[envKey(env, INTERNAL_ORIGINATOR_ENV)] ||= TYPESCRIPT_SDK_ORIGINATOR;
    // Starting in a project must not redirect credentials or executable lookup into it.
    if (cwd !== callerCwd) {
      for (const name of ["CODEX_HOME", "HOME", "USERPROFILE", "CODEX_CA_CERTIFICATE"]) {
        const key = envKey(env, name);
        const value = env[key];
        if (value) env[key] = resolveCallerPath(value, callerCwd);
      }
    }
    const executable = this.resolveExecutable(env, callerCwd, serverCwd);
    if (this.pathDirs.length) prependPathDirs(env, this.pathDirs);
    return { executable, overrides, cwd: serverCwd, env };
  }

  private resolveExecutable(env: Record<string, string>, callerCwd: string, serverCwd: string) {
    let executable = this.command;
    // When the server starts in the caller, leave relative paths for credential
    // helpers to resolve in their configured auth.cwd.
    if (serverCwd !== callerCwd) {
      const cert = envKey(env, "SSL_CERT_FILE");
      if (env[cert]) env[cert] = resolveCallerPath(env[cert], callerCwd);
      // Node preloads run before a caller-supplied CLI wrapper can change directory.
      const node = envKey(env, "NODE_OPTIONS");
      if (env[node]) {
        env[node] = env[node].replace(nodePreload, (original, flag, quoted, file) => {
          const relative = quoted ?? file;
          if (!/^\.\.?[\\/]/.test(relative)) return original;
          const resolved = /--(?:import|(?:experimental-)?loader)/.test(flag)
            ? new URL(relative, pathToFileURL(callerCwd + path.sep)).href
            : resolveCallerPath(relative, callerCwd);
          return flag + JSON.stringify(resolved);
        });
      }
      const key = envKey(env, "PATH");
      const dirs = env[key] === undefined ? undefined : resolveSearchPath(env[key], callerCwd);
      // POSIX PATH cannot quote a colon without adding search entries.
      if (dirs && process.platform !== "win32" && dirs.some((dir) => dir.includes(":"))) {
        throw new Error(
          "Cannot resolve relative PATH entries from a directory containing ':'. Use an absolute PATH.",
        );
      }
      if (dirs) {
        env[key] = dirs
          .map((dir) => (dir.includes(path.delimiter) ? `"${dir}"` : dir))
          .join(path.delimiter);
      }
      // On Windows libuv searches the child's cwd before PATH, even for absolute PATH entries.
      if (
        process.platform === "win32" &&
        typeof executable === "string" &&
        !path.isAbsolute(executable)
      ) {
        // Node uses the host PATH for lookup if a custom environment omits it.
        const search =
          dirs ?? resolveSearchPath(process.env[envKey(process.env, "PATH")] ?? "", callerCwd);
        executable = resolveWindowsOverride(executable, search);
      }
    }
    return executable;
  }

  // This server only reads configuration. Never run a wrapper in the checkout
  // or let the lookup inherit the environment key.
  async worktreeLookup(
    launch: ReturnType<CodexCli["prepareAppServer"]>,
    flags: Record<string, unknown> | undefined,
    signal?: AbortSignal,
  ) {
    const cwd = path.parse(launch.cwd).root;
    if (lstatSync(path.join(cwd, ".codex"), { throwIfNoEntry: false })) {
      throw new Error(
        "Cannot isolate worktree settings from a .codex directory at the filesystem root.",
      );
    }
    const env = { ...launch.env };
    for (const name of Object.keys(env)) {
      if (isApiKeyVariable(name)) delete env[name];
    }
    const executable = this.resolveExecutable(env, launch.cwd, cwd);
    await resolveNodePackages(env, launch.cwd, signal);
    const sqlite = envKey(env, "CODEX_SQLITE_HOME");
    const dir = env[sqlite]?.trim();
    // Rust expands ~ using the caller's home and ignores a blank value.
    if (dir && dir !== "~" && !dir.startsWith("~/") && !dir.startsWith("~" + path.sep)) {
      const drive = path.parse(dir).root;
      // Rust resolves D:state using the caller's directory on drive D.
      env[sqlite] =
        drive && !path.isAbsolute(dir)
          ? path.win32.join(
              drive + "\\",
              dir === drive ? "" : launch.cwd.slice(cwd.length),
              dir.slice(drive.length),
            )
          : path.resolve(launch.cwd, dir);
    }
    const overrides = [...launch.overrides];
    // Use the CLI's own resolution of paths that App Server opens at startup.
    for (const key of [
      "model_instructions_file",
      "model_catalog_json",
      "experimental_compact_prompt_file",
      "sqlite_home",
      "log_dir",
    ]) {
      const file = flags?.[key];
      if (typeof file === "string" && path.isAbsolute(file))
        overrides.push(`${key}=${quoteTomlString(file)}`);
    }
    return { executable, overrides, cwd, env };
  }

  private appServerCommand(
    { executable, overrides, cwd, env }: ReturnType<CodexCli["prepareAppServer"]>,
    apiKey?: string,
    keySource: "login" | "environment" = "login",
  ) {
    if (apiKey) {
      // A login key belongs on stdin. Shell commands and their snapshots can
      // see the server environment, including a shadowed key on Windows.
      env = { ...env };
      for (const name of Object.keys(env)) {
        if (isApiKeyVariable(name)) {
          delete env[name];
        }
      }
      if (keySource === "environment") env.CODEX_API_KEY = apiKey;
    }
    const args = [
      ...overrides.flatMap((override) => ["--config", override]),
      ...appServerAuthArgs(apiKey),
    ];
    return { executable, args, options: { cwd, env, windowsHide: true } };
  }

  startAppServer(
    launch: ReturnType<CodexCli["prepareAppServer"]> & { strictConfig?: boolean },
    apiKey?: string,
    keySource?: "login" | "environment",
    checkEnv?: (env: Record<string, string>) => void,
    pluginArgs: string[] = [],
  ) {
    const { executable, args, options } = this.appServerCommand(launch, apiKey, keySource);
    if (launch.strictConfig) args.unshift("--strict-config");
    checkEnv?.(options.env);
    const argv = ["app-server", "--listen", "stdio://", ...args, ...pluginArgs];
    if (typeof executable === "string") return spawn(executable, argv, options);
    return launchChild(executable, argv, options);
  }

  mcpServerLookup(
    launch: ReturnType<CodexCli["prepareAppServer"]>,
    apiKey: string,
    directory: string,
    signal?: AbortSignal,
  ) {
    return async (name: string, plugins: CodexConfigObject, enablePlugins: boolean) => {
      if (signal?.aborted) return;
      const { executable, args, options } = this.appServerCommand(launch, apiKey);
      // mcp get ignores --cd. Carry over the target project's activation flags
      // without resolving executables or loading Node preloads in that directory.
      if (directory !== launch.cwd) {
        // Ignore caller project layers only for this lookup. A same-name server
        // there would hide the plugin and its managed policy.
        const projects = { [launch.cwd]: { trust_level: "untrusted" } };
        args.push(
          "--config",
          "project_root_markers=[]",
          "--config",
          `projects=${toTomlValue(projects, "projects")}`,
        );
        if (enablePlugins) args.push("--config", "features.plugins=true");
        args.push("--config", `plugins=${toTomlValue(plugins, "plugins")}`);
      }
      // Unlike mcp list, get does not probe any HTTP servers for authentication.
      const stdout = await readCliOutput(
        executable,
        [...args, "mcp", "get", "--json", "--", name],
        { ...options, signal, timeout: 1500 },
      );
      return JSON.parse(stdout);
    };
  }
}

type LaunchOptions = { cwd: string; env: Record<string, string> };

function launchChild(launcher: CodexLauncher, args: string[], { cwd, env }: LaunchOptions) {
  // Keep the account check and any subsequent login on the same environment snapshot.
  const child = launcher({ args, cwd, env: { ...env } });
  assertPipedChild(child);
  return child;
}

// Keep Node types out of the SDK's public declarations, but require a real child for stdio and shutdown.
function assertPipedChild(child: CodexProcess): asserts child is ChildProcessWithoutNullStreams {
  if (!(child instanceof ChildProcess))
    throw new TypeError("launcher must return a Node ChildProcess");
  // A previous process will never emit another close event.
  if (child.exitCode !== null || child.signalCode !== null) {
    throw new TypeError("launcher must return a fresh child process");
  }
  if (!child.stdin || !child.stdout || !child.stderr) {
    // A failed spawn may still emit an error after the invalid return is rejected.
    child.once("error", () => {});
    child.kill("SIGKILL");
    throw new TypeError("launcher must pipe stdin, stdout and stderr");
  }
}

// Catalog and plugin checks must use the same trusted CLI as App Server.
export async function readCliOutput(
  executable: string | CodexLauncher,
  args: string[],
  options: LaunchOptions & { signal?: AbortSignal; timeout: number; maxBuffer?: number },
) {
  if (typeof executable === "string") {
    const task = promisify(execFile)(executable, args, {
      ...options,
      windowsHide: true,
      killSignal: "SIGKILL",
    });
    task.child.stdin?.end();
    return (await task).stdout;
  }

  // execFile cannot use a caller-supplied child. Bound the wait even if a wrapper
  // exits while its descendants still hold stdout or stderr open.
  const { signal, timeout, maxBuffer = 1024 * 1024 } = options;
  signal?.throwIfAborted();
  const child = launchChild(executable, args, options);
  const controller = new AbortController();
  const stop = () => controller.abort();
  const timer = setTimeout(stop, timeout).unref();
  signal?.addEventListener("abort", stop, { once: true });
  try {
    child.on("error", stop);
    child.stdin.on("error", stop).end();
    child.stderr.on("error", stop).resume();
    let stdout = "";
    let bytes = 0;
    child.stdout
      .on("error", stop)
      .setEncoding("utf8")
      .on("data", (chunk: string) => {
        bytes += Buffer.byteLength(chunk);
        if (bytes > maxBuffer) stop();
        else stdout += chunk;
      });
    if (signal?.aborted) stop();
    const [code] = await once(child, "close", { signal: controller.signal });
    if (code !== 0) throw new Error("Codex CLI lookup failed");
    return stdout;
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener("abort", stop);
    child.stdin.destroy();
    child.stdout.destroy();
    child.stderr.destroy();
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
  }
}

async function resolveNodePackages(env: Record<string, string>, cwd: string, signal?: AbortSignal) {
  const key = envKey(env, "NODE_OPTIONS");
  const options = env[key];
  if (!options) return;

  const packages = [];
  for (const match of options.matchAll(nodePreload)) {
    const flag = match[1]!;
    const name = match[2] ?? match[3]!;
    if (!path.isAbsolute(name) && !/^[a-z][\w+.-]*:/i.test(name)) {
      packages.push({
        start: match.index! + flag.length,
        end: match.index! + match[0].length,
        name,
        require: /--require|-r/.test(flag),
      });
    }
  }
  if (!packages.length) return;

  // Only pass flags that affect resolution. The resolver must never execute
  // the preloads or inherit credentials.
  const flags = [];
  const toggles =
    /(?:^|\s)(--(?:no-)?(?:addons|global-search-paths|(?:experimental-)?require-module|preserve-symlinks))(?=\s|$)/g;
  for (const [, flag] of options.matchAll(toggles)) {
    if (flag && process.allowedNodeEnvironmentFlags.has(flag)) flags.push(flag);
  }
  for (const [, quoted, value] of options.matchAll(
    /(?:^|\s)(?:--conditions(?:=|\s+)|-C\s+)(?:"([^"]+)"|(\S+))/g,
  )) {
    flags.push(`--conditions=${quoted ?? value}`);
  }

  // Keep Node's distinct import and require conditions. On early Node 18
  // import.meta.resolve is asynchronous and needs the experimental flag.
  const resolver = `
    import { createRequire } from "node:module";
    const require = createRequire(import.meta.url);
    const paths = await Promise.all(JSON.parse(process.argv[1]).map(async pkg => {
      try {
        return pkg.require ? require.resolve(pkg.name) : await import.meta.resolve(pkg.name);
      } catch {
        // Native binaries can ignore Node flags. A custom loader may resolve this name.
        return null;
      }
    }));
    process.stdout.write(JSON.stringify(paths));
  `;
  const resolverEnv: NodeJS.ProcessEnv = {};
  for (const name of ["HOME", "USERPROFILE", "NODE_PATH"]) {
    resolverEnv[name] = env[envKey(env, name)];
  }
  const { stdout } = await promisify(execFile)(
    process.execPath,
    [
      ...flags,
      "--experimental-import-meta-resolve",
      "--input-type=module",
      "--eval",
      resolver,
      "--",
      JSON.stringify(packages),
    ],
    { cwd, env: resolverEnv, signal, windowsHide: true },
  );
  const paths: (string | null)[] = JSON.parse(stdout);
  let updated = options;
  for (const { start, end } of packages.reverse()) {
    const resolved = paths.pop();
    if (resolved) updated = updated.slice(0, start) + JSON.stringify(resolved) + updated.slice(end);
  }
  env[key] = updated;
}

function resolveCallerPath(dir: string, cwd = process.cwd()): string {
  // Windows considers \home absolute, but its drive changes with the working directory.
  if (process.platform === "win32") return path.resolve(cwd, dir);
  if (path.isAbsolute(dir)) return dir;
  // POSIX follows symlinks before evaluating .., whereas path.resolve collapses them.
  if (dir.split("/").includes("..")) return `${cwd}/${dir}`;
  return path.resolve(cwd, dir);
}

function resolveSearchPath(searchPath: string, callerCwd: string): string[] {
  if (process.platform !== "win32") {
    return searchPath.split(path.delimiter).map((dir) => resolveCallerPath(dir, callerCwd));
  }

  // Like libuv, skip separators inside quoted Windows paths. Strip the quotes
  // before resolving a relative entry against the caller's directory.
  const dirs: string[] = [];
  let start = 0;
  while (start < searchPath.length) {
    const quote = searchPath[start];
    const quoted = quote === '"' || quote === "'";
    let end = start;
    if (quoted) {
      end = searchPath.indexOf(quote, start + 1);
      if (end < 0) throw new Error("Unterminated quote in Windows PATH");
    }
    end = searchPath.indexOf(path.delimiter, end);
    if (end < 0) end = searchPath.length;
    const entry = searchPath.slice(start, end);
    const dir = quoted && entry.endsWith(quote) ? entry.slice(1, -1) : entry;
    if (dir) dirs.push(resolveCallerPath(dir, callerCwd));
    start = end + 1;
  }
  return dirs;
}

function resolveWindowsOverride(name: string, dirs: string[]): string {
  const names = [`${name}.com`, `${name}.exe`];
  if (path.extname(name)) names.unshift(name);
  for (const dir of dirs) {
    for (const file of names) {
      const candidate = path.resolve(dir, file);
      if (isFile(candidate)) return candidate;
    }
  }
  // Never let spawn repeat the search inside the project.
  throw new Error(`Unable to locate ${name} on PATH. Set codexPathOverride to an absolute path.`);
}

// Match the error emitted by spawn when a turn is cancelled after launch.
export function abortError(signal: AbortSignal): Error {
  return Object.assign(new Error("The operation was aborted", { cause: signal.reason }), {
    name: "AbortError",
    code: "ABORT_ERR",
  });
}

export function appServerOverrides(
  defaults: string[],
  launcherProjects: ReadonlySet<string>,
  checkProvider?: string,
) {
  if (!launcherProjects.size && !checkProvider) return defaults;
  const overrides = [...defaults];
  if (checkProvider) overrides.push(...serializeConfigOverrides({ model_provider: checkProvider }));
  // The CLI splits flag names on every dot and the first equals sign.
  // Use a literal TOML key when a path cannot be a dotted override.
  const literal: CodexConfigObject = {};
  for (const dir of launcherProjects) {
    const value = { trust_level: "untrusted" };
    if (/[.=]/.test(dir)) literal[dir] = value;
    else overrides.push(...serializeConfigOverrides({ projects: { [dir]: value } }));
  }
  const paths = Object.keys(literal);
  if (!paths.length) return overrides;

  // Repeating a table replaces it. Preserve the latest raw projects table
  // and the order of any later individual overrides.
  let index = overrides.length;
  while (index > 0 && !/^\s*projects\s*=/.test(overrides[index - 1]!)) index--;
  let raw = index ? overrides[index - 1]!.replace(/^\s*projects\s*=\s*/, "") : "{}";
  if (!raw.startsWith("{")) throw new Error("Expected a TOML table for the projects override.");
  for (const dir of paths) {
    const key = [quoteTomlString(dir), `'${dir}'`].find((key) => raw.includes(key));
    if (!key) continue;
    // An inline table cannot contain the same key twice. Replace only a
    // recognizable project trust entry, never another path's settings.
    const offset = raw.indexOf(key) + key.length;
    const rest = raw.slice(offset);
    // Both "path"={trust_level="trusted"} and "path".trust_level="trusted" are valid.
    const value = rest.match(/^\s*=\s*\{([^{}]*)\}/) ?? rest.match(/^\s*\.\s*([^,}\s][^,}]*)/);
    const field = value?.[1]?.trim();
    if (
      !value ||
      (field && !/^(["']?)trust_level\1\s*=\s*(["'])(?:un)?trusted\2\s*,?$/.test(field))
    ) {
      throw new Error(
        "Cannot isolate the working directory. Remove the launcher's project from configOverrides.",
      );
    }
    raw =
      raw.slice(0, offset) +
      "=" +
      toTomlValue(literal[dir]!, "projects") +
      raw.slice(offset + value[0].length);
    delete literal[dir];
  }
  const body = raw.slice(1).trimStart();
  const table = toTomlValue(literal, "projects");
  const separator = table === "{}" || body.startsWith("}") ? "" : ", ";
  overrides.splice(index, 0, `projects=${table.slice(0, -1)}${separator}${body}`);
  return overrides;
}

function serializeConfigOverrides(configOverrides: CodexConfigObject): string[] {
  const overrides: string[] = [];
  flattenConfigOverrides(configOverrides, "", overrides);
  return overrides;
}

function flattenConfigOverrides(
  value: CodexConfigValue,
  prefix: string,
  overrides: string[],
): void {
  if (!isPlainObject(value)) {
    if (prefix) {
      overrides.push(`${prefix}=${toTomlValue(value, prefix)}`);
      return;
    } else {
      throw new Error("Codex config overrides must be a plain object");
    }
  }

  const entries = Object.entries(value);
  if (!prefix && entries.length === 0) {
    return;
  }

  if (prefix && entries.length === 0) {
    overrides.push(`${prefix}={}`);
    return;
  }

  for (const [key, child] of entries) {
    if (!key) {
      throw new Error("Codex config override keys must be non-empty strings");
    }
    if (child === undefined) {
      continue;
    }
    const path = prefix ? `${prefix}.${key}` : key;
    if (isPlainObject(child)) {
      flattenConfigOverrides(child, path, overrides);
    } else {
      overrides.push(`${path}=${toTomlValue(child, path)}`);
    }
  }
}

function quoteTomlString(value: string): string {
  // TOML basic strings require escaping DEL even though JSON allows it literally.
  return JSON.stringify(value).replaceAll("\u007f", "\\u007f");
}

function toTomlValue(value: CodexConfigValue, path: string): string {
  if (typeof value === "string") {
    return quoteTomlString(value);
  } else if (typeof value === "number") {
    if (!Number.isFinite(value)) {
      throw new Error(`Codex config override at ${path} must be a finite number`);
    }
    return `${value}`;
  } else if (typeof value === "boolean") {
    return value ? "true" : "false";
  } else if (Array.isArray(value)) {
    const rendered = value.map((item, index) => toTomlValue(item, `${path}[${index}]`));
    return `[${rendered.join(", ")}]`;
  } else if (isPlainObject(value)) {
    const parts: string[] = [];
    for (const [key, child] of Object.entries(value)) {
      if (!key) {
        throw new Error("Codex config override keys must be non-empty strings");
      }
      if (child === undefined) {
        continue;
      }
      parts.push(`${formatTomlKey(key)} = ${toTomlValue(child, `${path}.${key}`)}`);
    }
    return `{${parts.join(", ")}}`;
  } else if (value === null) {
    throw new Error(`Codex config override at ${path} cannot be null`);
  } else {
    const typeName = typeof value;
    throw new Error(`Unsupported Codex config override value at ${path}: ${typeName}`);
  }
}

const TOML_BARE_KEY = /^[A-Za-z0-9_-]+$/;
function formatTomlKey(key: string): string {
  return TOML_BARE_KEY.test(key) ? key : quoteTomlString(key);
}

function isPlainObject(value: unknown): value is CodexConfigObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function findCodexPath(): CodexPathResolution {
  const { platform, arch } = process;

  let targetTriple = null;
  switch (platform) {
    case "linux":
    case "android":
      switch (arch) {
        case "x64":
          targetTriple = "x86_64-unknown-linux-musl";
          break;
        case "arm64":
          targetTriple = "aarch64-unknown-linux-musl";
          break;
        default:
          break;
      }
      break;
    case "darwin":
      switch (arch) {
        case "x64":
          targetTriple = "x86_64-apple-darwin";
          break;
        case "arm64":
          targetTriple = "aarch64-apple-darwin";
          break;
        default:
          break;
      }
      break;
    case "win32":
      switch (arch) {
        case "x64":
          targetTriple = "x86_64-pc-windows-msvc";
          break;
        case "arm64":
          targetTriple = "aarch64-pc-windows-msvc";
          break;
        default:
          break;
      }
      break;
    default:
      break;
  }

  if (!targetTriple) {
    throw new Error(`Unsupported platform: ${platform} (${arch})`);
  }

  const platformPackage = PLATFORM_PACKAGE_BY_TARGET[targetTriple];
  if (!platformPackage) {
    throw new Error(`Unsupported target triple: ${targetTriple}`);
  }

  let vendorRoot: string;
  try {
    const codexPackageJsonPath = moduleRequire.resolve(`${CODEX_NPM_NAME}/package.json`);
    const codexRequire = createRequire(codexPackageJsonPath);
    const platformPackageJsonPath = codexRequire.resolve(`${platformPackage}/package.json`);
    vendorRoot = path.join(path.dirname(platformPackageJsonPath), "vendor");
  } catch {
    throw new Error(
      `Unable to locate Codex CLI binaries. Ensure ${CODEX_NPM_NAME} is installed with optional dependencies.`,
    );
  }

  const codexBinaryName = process.platform === "win32" ? "codex.exe" : "codex";
  const nativePackage = resolveNativePackage(vendorRoot, targetTriple, codexBinaryName);
  if (!nativePackage) {
    throw new Error(
      `Unable to locate Codex CLI binaries for ${targetTriple}. Ensure ${CODEX_NPM_NAME} is installed with optional dependencies.`,
    );
  }

  return nativePackage;
}

export function resolveNativePackage(
  vendorRoot: string,
  targetTriple: string,
  codexBinaryName: string,
): CodexPathResolution | null {
  const packageRoot = path.join(vendorRoot, targetTriple);
  const packageBinaryPath = path.join(packageRoot, "bin", codexBinaryName);
  if (isFile(packageBinaryPath) && isFile(path.join(packageRoot, "codex-package.json"))) {
    return {
      executablePath: packageBinaryPath,
      pathDirs: existingDirs(path.join(packageRoot, "codex-path")),
    };
  }

  const legacyBinaryPath = path.join(packageRoot, "codex", codexBinaryName);
  if (isFile(legacyBinaryPath)) {
    return {
      executablePath: legacyBinaryPath,
      pathDirs: existingDirs(path.join(packageRoot, "path")),
    };
  }

  return null;
}

function existingDirs(...dirs: string[]): string[] {
  return dirs.filter(isDirectory);
}

export function prependPathDirs(
  env: Record<string, string>,
  pathDirs: string[],
  platform: NodeJS.Platform = process.platform,
): void {
  const pathKey = envKey(env, "PATH", platform);
  if (platform === "win32") {
    for (const key of Object.keys(env)) {
      if (key.toLowerCase() === "path" && key !== pathKey) {
        delete env[key];
      }
    }
  }

  const existingEntries = (env[pathKey] ?? "")
    .split(path.delimiter)
    .filter((entry) => entry.length > 0 && !pathDirs.includes(entry));
  env[pathKey] = [...pathDirs, ...existingEntries].join(path.delimiter);
}

function isFile(filePath: string): boolean {
  try {
    return statSync(filePath).isFile();
  } catch {
    return false;
  }
}

function isDirectory(filePath: string): boolean {
  try {
    return statSync(filePath).isDirectory();
  } catch {
    return false;
  }
}
