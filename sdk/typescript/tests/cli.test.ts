import * as child_process from "node:child_process";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { describe, expect, it } from "@jest/globals";

import { appServerApiKey, providerNeedsEnvironmentKey } from "../src/appServerAuth";
import { CodexCli, prependPathDirs, resolveNativePackage } from "../src/cli";
import type { CodexConfigObject } from "../src/codexOptions";

jest.mock("node:child_process", () => ({ spawn: jest.fn() }));

const spawnMock = jest.mocked(child_process.spawn);
describe("CodexCli", () => {
  const configOverrideCases: {
    name: string;
    config?: CodexConfigObject;
    configOverrides?: string[];
    expectedOverrides: string[];
  }[] = [
    {
      name: "ordinary and dotted structured keys without changing their meaning",
      config: {
        model_providers: { "mock.name": "Mock provider" },
        "features.shell_snapshot": false,
        features: { plugins: false },
        sandbox_workspace_write: { network_access: true },
      },
      expectedOverrides: [
        'model_providers.mock.name="Mock provider"',
        "features.shell_snapshot=false",
        "features.plugins=false",
        "sandbox_workspace_write.network_access=true",
      ],
    },
    {
      name: "escaped DEL characters in TOML strings and inline table keys",
      config: {
        notify: ["node", "a\u007fb\u007fc.mjs"],
        developer_instructions: "first\u007f\nsecond\\u007f",
        entries: [{ "key\u007f": "value\u007f" }],
      },
      configOverrides: ["raw=a\u007fb"],
      expectedOverrides: [
        'notify=["node", "a\\u007fb\\u007fc.mjs"]',
        'developer_instructions="first\\u007f\\nsecond\\\\u007f"',
        'entries=[{"key\\u007f" = "value\\u007f"}]',
        "raw=a\u007fb",
      ],
    },
    {
      name: "raw inline filesystem permissions without altering literal map keys",
      configOverrides: [
        'permissions.worker.filesystem={glob_scan_max_depth=4,":root"="read",":workspace_roots"="read","/repo/.env"="deny","/repo/**/*.pem"="deny","/repo/with spaces/.env"="deny","C:\\\\repo\\\\secret.env"="deny"}',
      ],
      expectedOverrides: [
        'permissions.worker.filesystem={glob_scan_max_depth=4,":root"="read",":workspace_roots"="read","/repo/.env"="deny","/repo/**/*.pem"="deny","/repo/with spaces/.env"="deny","C:\\\\repo\\\\secret.env"="deny"}',
      ],
    },
    {
      name: "raw profile names containing periods and spaces",
      configOverrides: [
        'permissions={"scan.profile with spaces"={filesystem={":root"="read","/repo/.env"="deny"}}}',
      ],
      expectedOverrides: [
        'permissions={"scan.profile with spaces"={filesystem={":root"="read","/repo/.env"="deny"}}}',
      ],
    },
    {
      name: "structured overrides before ordered raw overrides and duplicates",
      config: { approval_policy: "never", features: { plugins: false } },
      configOverrides: ['approval_policy="on-failure"', 'approval_policy="on-request"'],
      expectedOverrides: [
        'approval_policy="never"',
        "features.plugins=false",
        'approval_policy="on-failure"',
        'approval_policy="on-request"',
      ],
    },
    {
      name: "an empty raw override list without changing structured configuration",
      config: { retry_budget: 3 },
      configOverrides: [],
      expectedOverrides: ["retry_budget=3"],
    },
  ];

  it.each(configOverrideCases)(
    "passes $name to the Codex CLI",
    async ({ config, configOverrides, expectedOverrides }) => {
      spawnMock.mockClear();
      const cli = new CodexCli({ codexPathOverride: "codex", config, configOverrides });
      cli.startAppServer(cli.prepareAppServer(process.cwd(), {}));
      expect(spawnMock.mock.calls[0]?.[1]).toEqual([
        "app-server",
        "--listen",
        "stdio://",
        ...expectedOverrides.flatMap((override) => ["--config", override]),
      ]);
    },
  );

  it("keeps each client's key and endpoint together when options change in place", () => {
    const options = {
      codexPathOverride: "codex",
      apiKey: "first-key",
      config: { openai_base_url: "https://first.test", features: { plugins: false } },
      configOverrides: ['sandbox_mode="read-only"'],
      env: { CODEX_HOME: "first-home" },
    };
    const first = new CodexCli(options);
    options.apiKey = "second-key";
    options.config.openai_base_url = "https://second.test";
    options.config.features.plugins = true;
    options.configOverrides[0] = 'sandbox_mode="workspace-write"';
    options.env.CODEX_HOME = "second-home";
    const second = new CodexCli(options);

    expect(appServerApiKey(first.options)).toBe("first-key");
    expect(first.prepareAppServer(process.cwd(), {})).toMatchObject({
      overrides: [
        'openai_base_url="https://first.test"',
        "features.plugins=false",
        'sandbox_mode="read-only"',
      ],
      env: { CODEX_HOME: "first-home" },
    });
    expect(appServerApiKey(second.options)).toBe("second-key");
    expect(second.prepareAppServer(process.cwd(), {})).toMatchObject({
      overrides: [
        'openai_base_url="https://second.test"',
        "features.plugins=true",
        'sandbox_mode="workspace-write"',
      ],
      env: { CODEX_HOME: "second-home" },
    });
  });

  it("copies an explicit process.env but reads the inherited environment at launch", () => {
    const options = { codexPathOverride: "codex" };
    const home = process.env.CODEX_HOME;
    const explicit = new CodexCli({ ...options, env: process.env as Record<string, string> });
    const inherited = new CodexCli(options);

    process.env.CODEX_HOME = "new-home";
    expect(explicit.prepareAppServer(process.cwd(), {}).env.CODEX_HOME).toBe(home);
    expect(inherited.prepareAppServer(process.cwd(), {}).env.CODEX_HOME).toBe("new-home");
  });

  it("keeps raw overrides ordered and explicit login keys out of argv and the environment", () => {
    spawnMock.mockClear();
    const cli = new CodexCli({
      codexPathOverride: "./bin/codex",
      env: { CODEX_HOME: "/tmp/codex-home", CUSTOM_ENV: "custom", CODEX_API_KEY: "ambient" },
      config: { approval_policy: "never" },
      configOverrides: [
        'approval_policy="on-failure"',
        'openai_base_url="https://raw.example.test"',
      ],
      baseUrl: "https://managed.example.test",
    });
    cli.startAppServer(
      cli.prepareAppServer("/work", { approval_policy: "on-request" }),
      "test-key",
    );
    const [file, args, options] = spawnMock.mock.calls[0]!;
    expect(file).toBe(path.resolve("bin/codex"));
    expect(args).toEqual([
      "app-server",
      "--listen",
      "stdio://",
      "--config",
      'approval_policy="never"',
      "--config",
      'approval_policy="on-failure"',
      "--config",
      'openai_base_url="https://raw.example.test"',
      "--config",
      'openai_base_url="https://managed.example.test"',
      "--config",
      'approval_policy="on-request"',
      "--config",
      'cli_auth_credentials_store="ephemeral"',
    ]);
    expect(options).toMatchObject({ cwd: "/work" });
    expect(options?.env).toEqual({
      CODEX_HOME: path.resolve("/tmp/codex-home"),
      CUSTOM_ENV: "custom",
      CODEX_INTERNAL_ORIGINATOR_OVERRIDE: "codex_sdk_ts",
    });
  });

  it("keeps relative credentials and executable paths anchored to the caller", () => {
    spawnMock.mockClear();
    const env = { CODEX_HOME: "./.runtime", PATH: `./bin${path.delimiter}.` };
    const cli = new CodexCli({ codexPathOverride: "./bin/codex", env });
    cli.startAppServer(cli.prepareAppServer(path.resolve("project"), {}));
    expect(spawnMock.mock.calls[0]?.[2]?.env).toMatchObject({
      CODEX_HOME: path.resolve(".runtime"),
      PATH: [path.resolve("bin"), process.cwd()].join(path.delimiter),
    });
    expect(env.CODEX_HOME).toBe("./.runtime");
  });

  it("keeps helper paths and SSL_CERT_FILE relative only when the server starts in the caller", () => {
    const env = {
      NODE_OPTIONS: "--trace-warnings --require=./instrument.cjs",
      PATH: "./bin",
      SSL_CERT_FILE: "cert.pem",
      CODEX_CA_CERTIFICATE: "ca.pem",
    };
    const cli = new CodexCli({ codexPathOverride: "./wrapper", env });
    const project = path.resolve("project");
    expect(cli.prepareAppServer(project, {}, process.cwd()).env).toMatchObject({
      ...env,
      CODEX_CA_CERTIFICATE: path.resolve("ca.pem"),
    });
    expect(cli.prepareAppServer(project, {}).env).toMatchObject({
      SSL_CERT_FILE: path.resolve("cert.pem"),
      CODEX_CA_CERTIFICATE: path.resolve("ca.pem"),
      PATH: path.resolve("bin"),
      NODE_OPTIONS: "--trace-warnings --require=" + JSON.stringify(path.resolve("instrument.cjs")),
    });
  });

  if (process.platform !== "win32") {
    it("never introduces a search directory from a colon in the caller path", () => {
      const project = path.resolve("project");
      const env = { PATH: ".:/bin" };
      const cli = new CodexCli({ codexPathOverride: "codex", env });
      const cwd = process.cwd();
      const caller = path.join(process.env.CODEX_HOME!, "work:relative:other");
      mkdirSync(caller);
      process.chdir(caller);
      try {
        expect(cli.prepareAppServer(project, {}, process.cwd()).env.PATH).toBe(env.PATH);
        expect(() => cli.prepareAppServer(project, {})).toThrow("absolute PATH");
      } finally {
        process.chdir(cwd);
      }
    });
  }

  it("keeps rooted Windows paths on the caller's drive when the project is on another", async () => {
    spawnMock.mockClear();
    const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
    const { resolve, isAbsolute, parse: parseWindows } = path.win32;
    const parse = jest.spyOn(path, "parse").mockImplementation(parseWindows);
    const absolute = jest.spyOn(path, "isAbsolute").mockImplementation(isAbsolute);
    const caller = jest
      .spyOn(path, "resolve")
      .mockImplementation((...parts) => resolve("C:\\caller", ...parts));
    const delimiter = jest.replaceProperty(path, "delimiter", ";");
    Object.defineProperty(process, "platform", { value: "win32" });
    try {
      const env = {
        CODEX_SQLITE_HOME: "D:state",
        CODEX_HOME: "/account",
        HOME: "/home",
        USERPROFILE: "\\user",
        Path: "/bin",
      };
      const cli = new CodexCli({ codexPathOverride: "./codex.exe", env });
      cli.startAppServer(cli.prepareAppServer("D:\\project", {}));
      const launch = cli.prepareAppServer("D:\\project", {}, "C:\\caller");
      const lookup = await cli.worktreeLookup(launch, undefined);
      expect(lookup.env.CODEX_SQLITE_HOME).toBe("D:\\caller\\state");
    } finally {
      Object.defineProperty(process, "platform", platform);
      delimiter.restore();
      caller.mockRestore();
      absolute.mockRestore();
      parse.mockRestore();
    }
    expect(spawnMock.mock.calls[0]?.[2]?.env).toMatchObject({
      CODEX_HOME: "C:\\account",
      HOME: "C:\\home",
      USERPROFILE: "C:\\user",
      Path: "C:\\bin",
    });
  });

  it.each([
    ['"', "Program Files"],
    ["'", "Program Files"],
    ['"', "Tools" + path.delimiter + "SDK"],
    ["", "Team's tools'"],
  ])("selects the first Windows PATH entry with quotes %s and name %s", (quote, name) => {
    spawnMock.mockClear();
    const home = process.env.CODEX_HOME!;
    const project = path.join(home, "project");
    const trusted = path.join(home, name);
    const later = path.join(home, "later");
    mkdirSync(project);
    mkdirSync(trusted, { recursive: true });
    mkdirSync(later);
    writeFileSync(path.join(project, "codex.exe"), "decoy");
    writeFileSync(path.join(trusted, "codex.exe"), "trusted");
    writeFileSync(path.join(later, "codex.exe"), "later");
    const searchPath = quote + trusted + quote + path.delimiter + later;
    const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
    const host = jest.replaceProperty(process, "env", { Path: searchPath, HOST_ONLY: "private" });
    Object.defineProperty(process, "platform", { value: "win32" });
    try {
      const cli = new CodexCli({ codexPathOverride: "codex", env: { Path: searchPath } });
      cli.startAppServer(cli.prepareAppServer(project, {}));
      expect(spawnMock.mock.calls[0]?.[0]).toBe(path.join(trusted, "codex.exe"));
      expect(spawnMock.mock.calls[0]?.[2]?.cwd).toBe(project);

      const isolated = new CodexCli({ codexPathOverride: "codex", env: { CODEX_HOME: home } });
      isolated.startAppServer(isolated.prepareAppServer(project, {}));
      expect(spawnMock.mock.calls[1]?.[0]).toBe(path.join(trusted, "codex.exe"));
      expect(spawnMock.mock.calls[1]?.[2]?.env).toEqual({
        CODEX_HOME: home,
        CODEX_INTERNAL_ORIGINATOR_OVERRIDE: "codex_sdk_ts",
      });

      const missing = new CodexCli({
        codexPathOverride: "codex",
        env: { PATH: path.join(home, "missing") },
      });
      expect(() => missing.startAppServer(missing.prepareAppServer(project, {}))).toThrow(/codex/);
      expect(spawnMock).toHaveBeenCalledTimes(2);
    } finally {
      Object.defineProperty(process, "platform", platform);
      host.restore();
    }
  });

  it.each(["linux", "win32"])("resolves environment names as Node does on %s", async (platform) => {
    spawnMock.mockClear();
    const env = {
      Codex_Home: "./.runtime",
      Home: "./home",
      UserProfile: "./profile",
      Codex_Internal_Originator_Override: "custom",
      Codex_Api_Key: "from-env",
      PaTh: "./bin",
    };
    const original = Object.getOwnPropertyDescriptor(process, "platform")!;
    Object.defineProperty(process, "platform", { value: platform });
    try {
      const cli = new CodexCli({ codexPathOverride: "./bin/codex", env });
      expect(await providerNeedsEnvironmentKey({ env_key: "codex_api_key" }, "login", {})).toBe(
        platform === "win32",
      );
      const header = { env_http_headers: { "api-key": "codex_api_key" } };
      expect(await providerNeedsEnvironmentKey(header, "from-env", env)).toBe(platform === "win32");
      const key = appServerApiKey(cli.options);
      expect(key).toBe(platform === "win32" ? "from-env" : undefined);
      cli.startAppServer(cli.prepareAppServer(path.resolve("project"), {}));
      expect(spawnMock.mock.calls[0]?.[2]?.env).toEqual(
        platform === "win32"
          ? {
              ...env,
              Codex_Home: path.resolve(".runtime"),
              Home: path.resolve("home"),
              UserProfile: path.resolve("profile"),
              PaTh: path.resolve("bin"),
            }
          : { ...env, CODEX_INTERNAL_ORIGINATOR_OVERRIDE: "codex_sdk_ts" },
      );
      const inherited = { ...env, CODEX_API_KEY: "shadowed" };
      const explicit = new CodexCli({ codexPathOverride: "./bin/codex", env: inherited });
      explicit.startAppServer(explicit.prepareAppServer(process.cwd(), {}), "explicit");
      const childEnv = spawnMock.mock.calls[1]?.[2]?.env;
      expect(childEnv?.CODEX_API_KEY).toBeUndefined();
      expect(childEnv?.Codex_Api_Key).toBe(platform === "win32" ? undefined : "from-env");
      expect(inherited.CODEX_API_KEY).toBe("shadowed");
      expect(env.Codex_Home).toBe("./.runtime");
    } finally {
      Object.defineProperty(process, "platform", original);
    }
  });

  it("resolves the package-layout binary and PATH directory", async () => {
    const vendorRoot = mkdtempSync(path.join(tmpdir(), "codex-sdk-vendor-"));
    const packageRoot = path.join(vendorRoot, "x86_64-unknown-linux-musl");
    const binDir = path.join(packageRoot, "bin");
    const pathDir = path.join(packageRoot, "codex-path");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(pathDir, { recursive: true });
    writeFileSync(path.join(packageRoot, "codex-package.json"), "{}");
    writeFileSync(path.join(binDir, "codex"), "");

    expect(resolveNativePackage(vendorRoot, "x86_64-unknown-linux-musl", "codex")).toEqual({
      executablePath: path.join(binDir, "codex"),
      pathDirs: [pathDir],
    });
  });

  it("falls back to the legacy binary layout", async () => {
    const vendorRoot = mkdtempSync(path.join(tmpdir(), "codex-sdk-vendor-"));
    const packageRoot = path.join(vendorRoot, "x86_64-unknown-linux-musl");
    const binDir = path.join(packageRoot, "codex");
    const pathDir = path.join(packageRoot, "path");
    mkdirSync(binDir, { recursive: true });
    mkdirSync(pathDir, { recursive: true });
    writeFileSync(path.join(binDir, "codex"), "");

    expect(resolveNativePackage(vendorRoot, "x86_64-unknown-linux-musl", "codex")).toEqual({
      executablePath: path.join(binDir, "codex"),
      pathDirs: [pathDir],
    });
  });

  it("prepends package PATH entries without duplicating them", async () => {
    const pathDir = path.join(tmpdir(), "codex-path");
    const env = { PATH: `/usr/bin${path.delimiter}${pathDir}` };

    prependPathDirs(env, [pathDir]);

    expect(env).toEqual({ PATH: `${pathDir}${path.delimiter}/usr/bin` });
  });

  it("preserves the Windows Path key when prepending package PATH entries", async () => {
    const pathDir = path.join(tmpdir(), "codex-path");
    const env = { Path: `C\\Windows${path.delimiter}${pathDir}` };

    prependPathDirs(env, [pathDir], "win32");

    expect(env).toEqual({ Path: `${pathDir}${path.delimiter}C\\Windows` });
  });

  it("uses the lexicographically first Windows PATH spelling when duplicates exist", () => {
    const env = { Path: "ignored", PATH: "trusted" };
    prependPathDirs(env, ["native"], "win32");
    expect(env).toEqual({ PATH: `native${path.delimiter}trusted` });
  });
});
