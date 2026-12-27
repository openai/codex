import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { appServerSpy, observeThreadSettings } from "./appServerSpy";
import { afterEach, describe, expect, it } from "@jest/globals";
import type { Thread } from "../src/thread";

import { getDisplayText, type UserInput } from "../src/index";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  responseFailed,
  startResponsesTestProxy,
  SseResponseBody,
} from "./responsesProxy";
import { createMockClient, createTestClient, isBubblewrapWarning } from "./testCodex";

describe("Codex", () => {
  // Restore the directory before Jest removes the temporary home, even if a test times out.
  const originalDirectory = process.cwd();
  afterEach(() => process.chdir(originalDirectory));

  it("refuses to start a turn when custom command rules failed to load", async () => {
    const rules = path.join(process.env.CODEX_HOME!, "rules");
    fs.mkdirSync(rules);
    fs.writeFileSync(path.join(rules, "broken.rules"), "prefix_rule(\n");
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [sse(responseStarted(), assistantMessage("Hi!"), responseCompleted())],
    });
    const { client, cleanup } = createMockClient(url);
    const spy = appServerSpy();
    try {
      await expect(client.startThread().run("Hello")).rejects.toThrow("Error loading rules");
      expect(spy.params("turn/start")).toHaveLength(0);
      expect(requests).toHaveLength(0);
    } finally {
      spy.restore();
      cleanup();
      await close();
    }
  });

  it.each([
    { scenario: "malformed TOML", config: 'model = "private caller setting" trailing' },
    { scenario: "an unsupported policy" },
    { scenario: "explicit target trust", override: "target" },
    { scenario: "explicit trust for both projects", override: "both" },
    { scenario: "explicit trust for a dotted launcher path", override: "dotted" },
    { scenario: "a dotted trust key", override: "dotted-key" },
    { scenario: "a quoted trust key", override: "quoted-key" },
    { scenario: "a target outside Git", layout: "outside" },
    { scenario: "a nested independent Git repository", layout: "nested" },
    { scenario: "a launcher marker above the Git root", layout: "marker" },
    { scenario: "a link from the launcher into another project", layout: "link" },
    { scenario: "an unregistered worktree pointer", layout: "unregistered" },
  ])("isolates the launcher's config with $scenario", async ({ config, override, layout }) => {
    const home = fs.realpathSync(process.env.CODEX_HOME!);
    const dotted = process.platform === "win32" ? "launcher's app.v1" : 'launch "app.v1"';
    const caller = path.join(home, override === "both" ? "launcher" : dotted);
    const nested = path.join(caller, "src");
    const project = path.join(layout === "nested" ? caller : home, "project");
    for (const dir of [caller, project]) {
      fs.mkdirSync(path.join(dir, ".codex"), { recursive: true });
      if (dir === project && layout === "outside") continue;
      if (dir === project && layout === "unregistered") {
        const pointer = path.join(caller, ".git", "worktrees", "unknown");
        fs.writeFileSync(path.join(dir, ".git"), `gitdir: ${pointer}\n`);
        continue;
      }
      fs.mkdirSync(path.join(dir, ".git"));
      fs.writeFileSync(path.join(dir, ".git", "HEAD"), "ref: refs/heads/main\n");
    }
    fs.mkdirSync(nested);
    if (layout === "marker") {
      fs.mkdirSync(path.join(nested, ".git"));
      fs.writeFileSync(path.join(nested, ".git", "HEAD"), "ref: refs/heads/main\n");
    }
    const workingDirectory = layout === "link" ? path.join(caller, "link") : project;
    if (layout === "link") fs.symlinkSync(project, workingDirectory, "junction");

    const trusted = override ? [caller] : [caller, project];
    const markers = layout === "marker" ? 'project_root_markers = [".codex"]\n' : "";
    const userConfig =
      markers +
      trusted.map((dir) => `[projects.${JSON.stringify(dir)}]\ntrust_level = "trusted"\n`).join("");
    fs.writeFileSync(path.join(home, "config.toml"), userConfig);
    fs.writeFileSync(
      path.join(caller, ".codex", "config.toml"),
      config ?? 'approval_policy = "untrusted"',
    );
    fs.writeFileSync(path.join(project, "prompt"), "Use the target instructions.");
    fs.writeFileSync(
      path.join(project, ".codex", "config.toml"),
      'model_instructions_file = "../prompt"\n',
    );

    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("Hi!"), responseCompleted())],
    });
    const entries = (override === "target" ? [project] : [caller, project])
      .map((dir) => {
        const key = JSON.stringify(dir);
        if (override === "dotted-key") return `${key}.trust_level="trusted"`;
        if (override === "quoted-key") return `${key}={"trust_level"="trusted"}`;
        return `${key}={trust_level="trusted"}`;
      })
      .join(",");
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      configOverrides: override ? [`projects={${entries}}`] : [],
    });
    try {
      process.chdir(nested);
      const result = await client
        .startThread({ workingDirectory, skipGitRepoCheck: layout === "outside" })
        .run("Hello");
      expect(result.items.filter((item) => !isBubblewrapWarning(item))).toEqual([
        { id: expect.any(String), type: "agent_message", text: "Hi!" },
      ]);
      expect(requests[0]?.body).toContain("Use the target instructions.");
      expect(fs.readFileSync(path.join(home, "config.toml"), "utf8")).toBe(userConfig);
    } finally {
      cleanup();
      await close();
    }
  });

  function linkedCheckout(layout?: string) {
    const home = fs.realpathSync(process.env.CODEX_HOME!);
    const main = path.join(home, "main");
    const caller = layout === "sibling" ? path.join(home, "caller") : main;
    const project = path.join(home, "project");
    fs.mkdirSync(path.join(main, ".git"), { recursive: true });
    fs.writeFileSync(path.join(main, ".git", "HEAD"), "ref: refs/heads/main\n");
    for (const dir of [caller, project]) {
      if (dir === main) continue;
      const registration = path.join(main, ".git", "worktrees", path.basename(dir));
      fs.mkdirSync(registration, { recursive: true });
      fs.mkdirSync(dir);
      const pointer = layout === "stale" ? path.join(home, "elsewhere") : registration;
      fs.writeFileSync(path.join(dir, ".git"), `gitdir: ${pointer}\n`);
      fs.writeFileSync(path.join(registration, "HEAD"), "ref: refs/heads/main\n");
      const registered = layout === "alias" ? path.join(home, "alias") : dir;
      if (registered !== dir) fs.symlinkSync(dir, registered, "junction");
      fs.writeFileSync(path.join(registration, "gitdir"), path.join(registered, ".git"));
      fs.writeFileSync(path.join(registration, "commondir"), "../..");
    }
    const user = path.join(home, "config.toml");
    for (const dir of layout === "explicit" ? [main, project] : [main]) {
      const level = layout === "override" ? "untrusted" : "trusted";
      fs.appendFileSync(user, `[projects.${JSON.stringify(dir)}]\ntrust_level = "${level}"\n`);
    }
    fs.mkdirSync(path.join(caller, ".codex"));
    const launcher = path.join(caller, ".codex", "config.toml");
    return { home, main, caller, project, user, launcher };
  }

  it.each([
    { scenario: "two linked worktrees", layout: "sibling" },
    { scenario: "a separately trusted worktree", layout: "explicit" },
    { scenario: "inherited worktree trust without a project file", layer: "none" },
    { scenario: "shared worktree trust", valid: true },
    { scenario: "inherited trust and an unsupported launcher policy" },
    { scenario: "inherited trust and invalid launcher TOML", broken: true, layer: "nested" },
    { scenario: "invalid launcher TOML and no worktree layer", broken: true, layer: "none" },
    { scenario: "invalid shared hooks", broken: true },
    { scenario: "a stale worktree registration", layout: "stale", broken: true, layer: "none" },
    {
      scenario: "a worktree registered through a symlinked parent",
      layout: "alias",
      layer: "none",
    },
    { scenario: "a raw worktree trust override", layout: "override" },
    { scenario: "a worktree and a relative instructions file", layout: "relative", valid: true },
  ])(
    "isolates the launcher's config with $scenario",
    async ({ layout, layer, valid, broken }) => {
      const { home, main, caller, project, user, launcher } = linkedCheckout(layout);
      const workingDirectory = layer === "nested" ? path.join(project, "nested") : project;
      const policy = valid ? "on-request" : "untrusted";
      fs.writeFileSync(
        launcher,
        broken ? 'model = "private caller setting" trailing' : `approval_policy = "${policy}"`,
      );
      if (layer !== "none") {
        fs.mkdirSync(path.join(workingDirectory, ".codex"), { recursive: true });
        fs.writeFileSync(
          path.join(workingDirectory, ".codex", "config.toml"),
          'approval_policy = "never"',
        );
      }
      const configOverrides = [];
      if (layout === "override")
        configOverrides.push(`projects={${JSON.stringify(main)}={trust_level="trusted"}}`);
      if (layout === "relative") {
        fs.writeFileSync(path.join(home, "shared.txt"), "Test shared instructions.");
        configOverrides.push('model_instructions_file="../shared.txt"');
      }
      const { url, close, requests } = await startResponsesTestProxy({
        responseBodies: ["start", "resume"].map((id) =>
          sse(responseStarted(id), assistantMessage("Hi!"), responseCompleted(id)),
        ),
      });
      const { client, cleanup } = createTestClient({ baseUrl: url, configOverrides });
      const original = fs.readFileSync(user, "utf8");
      const settings = observeThreadSettings();
      try {
        process.chdir(caller);
        const thread = client.startThread({ workingDirectory });
        const options = { signal: AbortSignal.timeout(15000) };
        const turn = thread.run("Hello", options);
        if (broken && !layer) {
          // Rust reads the matching main checkout file for shared hooks.
          await expect(turn).rejects.toThrow(
            new Error("Invalid configuration. Check config.toml and CLI overrides."),
          );
          expect(requests).toHaveLength(0);
          return;
        }
        const result = await turn;
        expect(result.finalResponse).toBe("Hi!");
        expect(JSON.stringify(result)).not.toContain("private caller setting");
        if (layout === "relative") expect(requests[0]?.body).toContain("Test shared instructions.");
        const expected = {
          approvalPolicy: layer === "none" ? "on-request" : "never",
          sandbox: { type: layout === "stale" ? "readOnly" : "workspaceWrite" },
        };
        expect(settings.replies[0]).toMatchObject(expected);
        if (layout === "override") {
          await thread.close();
          const resumed = client.resumeThread(thread.id!, { workingDirectory });
          try {
            expect((await resumed.run("Again", options)).finalResponse).toBe("Hi!");
            expect(settings.replies[1]).toMatchObject(expected);
          } finally {
            await resumed.close();
          }
        }
        expect(fs.readFileSync(user, "utf8")).toBe(original);
      } finally {
        settings.restore();
        cleanup();
        await close();
      }
    },
    20000,
  );

  const itOnUnix = process.platform === "win32" ? it.skip : it;
  itOnUnix.each(["config", "override", "environment"])(
    "keeps relative SQLite storage in the caller during a linked worktree lookup (%s)",
    async (source) => {
      const { caller, project, launcher } = linkedCheckout();
      fs.writeFileSync(launcher, 'approval_policy = "untrusted"');
      fs.mkdirSync(path.join(project, ".codex"));
      fs.writeFileSync(path.join(project, ".codex", "config.toml"), 'approval_policy = "never"');
      // At the filesystem root, dev/null is a file even for a privileged test runner.
      const state = "./dev/null/state";
      const { url, close } = await startResponsesTestProxy({
        responseBodies: [sse(responseStarted(), assistantMessage("Hi!"), responseCompleted())],
      });
      const { client, cleanup } = createTestClient({
        baseUrl: url,
        config: source === "config" ? { sqlite_home: state } : undefined,
        configOverrides:
          source === "override"
            ? ['sqlite_home="./dev/null/state"', 'log_dir="./dev/null/logs"']
            : undefined,
        env: source === "environment" ? { CODEX_SQLITE_HOME: state } : undefined,
      });
      const thread = client.startThread({ workingDirectory: project });
      try {
        process.chdir(caller);
        expect((await thread.run("Hello")).finalResponse).toBe("Hi!");
        expect(
          fs.readdirSync(path.join(caller, state)).some((file) => file.endsWith(".sqlite")),
        ).toBe(true);
        expect(fs.existsSync(path.join(project, "dev"))).toBe(false);
      } finally {
        await thread.close();
        cleanup();
        await close();
      }
    },
  );

  it.each(["configured", "empty", "alias"])(
    "respects a revoked worktree trust override in a writable subdirectory (%s)",
    async (layout) => {
      const { home, main, project, launcher, user } = linkedCheckout();
      fs.writeFileSync(launcher, 'approval_policy = "on-request"');
      const workingDirectory = path.join(project, "nested");
      fs.mkdirSync(workingDirectory);
      if (layout === "alias") {
        const alias = path.join(home, "alias");
        fs.symlinkSync(main, alias, "junction");
        const registration = path.join(alias, ".git", "worktrees", "project");
        fs.writeFileSync(path.join(project, ".git"), `gitdir: ${registration}\n`);
      }
      if (layout === "configured") {
        fs.mkdirSync(path.join(project, ".codex"));
        fs.writeFileSync(path.join(project, "prompt"), "Revoked instructions.");
        fs.writeFileSync(
          path.join(project, ".codex", "config.toml"),
          'model_instructions_file = "../prompt"',
        );
      }
      const original = fs.readFileSync(user, "utf8");
      const { url, close, requests } = await startResponsesTestProxy({
        responseBodies: [sse(responseStarted(), assistantMessage("Hi!"), responseCompleted())],
      });
      const { client, cleanup } = createTestClient({
        baseUrl: url,
        configOverrides: [`projects={${JSON.stringify(main)}={trust_level="untrusted"}}`],
      });
      const settings = observeThreadSettings();
      try {
        process.chdir(main);
        await client.startThread({ workingDirectory, sandboxMode: "workspace-write" }).run("Hello");
        expect(requests).toHaveLength(1);
        expect(requests[0]?.body).not.toContain("Revoked instructions.");
        expect(settings.replies[0]).toMatchObject({ approvalPolicy: "untrusted" });
        expect(fs.readFileSync(user, "utf8")).toBe(original);
      } finally {
        settings.restore();
        cleanup();
        await close();
      }
    },
  );

  it("checks the worktree credential store before using an inherited key", async () => {
    const { home, main, project, launcher } = linkedCheckout();
    fs.writeFileSync(launcher, 'approval_policy = "untrusted"');
    fs.mkdirSync(path.join(project, ".codex"));
    fs.writeFileSync(
      path.join(project, ".codex", "config.toml"),
      'cli_auth_credentials_store = "keyring"',
    );
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("Hi!"), responseCompleted())],
    });
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      inheritEnv: false,
      env: {
        HOME: home,
        CODEX_HOME: home,
        PATH: process.env.PATH ?? "",
        CODEX_API_KEY: "inherited-key",
      },
      config: { model_provider: "openai", features: { api_key_model_discovery: false } },
    });
    const spy = appServerSpy();
    try {
      process.chdir(main);
      await expect(client.startThread({ workingDirectory: project }).run("Hello")).rejects.toThrow(
        /CODEX_API_KEY.*apiKey/,
      );
      expect(spy.params("account/login/start")).toHaveLength(0);
      expect(requests).toHaveLength(0);
      expect(spy.cwd.filter((cwd, i) => spy.hasApiKey[i] && cwd !== main)).toEqual([]);
    } finally {
      spy.restore();
      cleanup();
      await close();
    }
  });

  it("checks the linked worktree store after switching to a provider with no login", async () => {
    const { home, main, project, user, launcher } = linkedCheckout();
    fs.writeFileSync(launcher, 'approval_policy = "untrusted"');
    fs.mkdirSync(path.join(project, ".codex"));
    const trusted = fs.readFileSync(user, "utf8");
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: ["start", "resume"].map((id) =>
        sse(responseStarted(id), assistantMessage("Hi!"), responseCompleted(id)),
      ),
    });
    const options = {
      baseUrl: url,
      inheritEnv: false,
      env: {
        HOME: home,
        CODEX_HOME: home,
        PATH: process.env.PATH ?? "",
        CODEX_API_KEY: "inherited-key",
      },
      config: {
        model_providers: { other: { name: "Other", base_url: url } },
        features: { api_key_model_discovery: false },
      },
    };
    try {
      process.chdir(main);
      const first = createTestClient({ ...options, apiKey: "first-key" }).client;
      const thread = first.startThread({ workingDirectory: project, model: "fixture" });
      await thread.run("First");
      await thread.close();

      fs.writeFileSync(user, 'model_provider = "other"\n' + trusted);
      fs.writeFileSync(
        path.join(project, ".codex", "config.toml"),
        'cli_auth_credentials_store = "keyring"',
      );
      const resumed = createTestClient(options).client.resumeThread(thread.id!, {
        workingDirectory: project,
      });
      try {
        await expect(resumed.run("Second")).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
        expect(requests.map((r) => r.headers.authorization)).toEqual(["Bearer first-key"]);
      } finally {
        await resumed.close();
      }
    } finally {
      await close();
    }
  });

  it("keeps shared rules and instructions when a custom marker spans two Git roots", async () => {
    const home = fs.realpathSync(process.env.CODEX_HOME!);
    const caller = path.join(home, "caller");
    const workingDirectory = path.join(caller, "project");
    for (const dir of [caller, workingDirectory]) {
      fs.mkdirSync(path.join(dir, ".git"), { recursive: true });
      fs.writeFileSync(path.join(dir, ".git", "HEAD"), "ref: refs/heads/main\n");
    }
    fs.writeFileSync(
      path.join(home, "config.toml"),
      `project_root_markers = [".codex"]\n[projects.${JSON.stringify(caller)}]\ntrust_level = "trusted"\n`,
    );
    const config = path.join(caller, ".codex");
    fs.mkdirSync(path.join(config, "rules"), { recursive: true });
    fs.writeFileSync(path.join(caller, "prompt"), "Use the shared instructions.");
    fs.writeFileSync(path.join(config, "config.toml"), 'model_instructions_file = "../prompt"\n');
    fs.writeFileSync(path.join(config, "rules", "broken.rules"), "prefix_rule(\n");
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("Hi!"), responseCompleted())],
    });
    const { client, cleanup } = createMockClient(url);
    try {
      process.chdir(caller);
      const options = { workingDirectory, sandboxMode: "read-only" } as const;
      await expect(client.startThread(options).run("Hello")).rejects.toThrow("Error loading rules");
      expect(requests).toHaveLength(0);
      fs.unlinkSync(path.join(config, "rules", "broken.rules"));
      await client.startThread(options).run("Hello");
      expect(requests[0]?.body).toContain("Use the shared instructions.");
    } finally {
      cleanup();
      await close();
    }
  });

  it("checks the active project's rules separately from the launcher's", async () => {
    const home = fs.realpathSync(process.env.CODEX_HOME!);
    const caller = path.join(home, "caller");
    const workingDirectory = path.join(home, "project");
    for (const dir of [caller, workingDirectory]) {
      fs.mkdirSync(path.join(dir, ".git"), { recursive: true });
      fs.writeFileSync(path.join(dir, ".git", "HEAD"), "ref: refs/heads/main\n");
      fs.mkdirSync(path.join(dir, ".codex", "rules"), { recursive: true });
      fs.appendFileSync(
        path.join(home, "config.toml"),
        `[projects.${JSON.stringify(dir)}]\ntrust_level = "trusted"\n`,
      );
    }
    const rule = (dir: string) => path.join(dir, ".codex", "rules", "test.rules");
    fs.writeFileSync(rule(caller), "prefix_rule(\n");
    fs.writeFileSync(rule(workingDirectory), 'prefix_rule(pattern=["ls"], decision="allow")\n');
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: ["start", "resume", "unexpected"].map((id) =>
        sse(responseStarted(id), assistantMessage("Hi!"), responseCompleted(id)),
      ),
    });
    const { client, cleanup } = createMockClient(url);
    const spy = appServerSpy();
    try {
      process.chdir(caller);
      const thread = client.startThread({ workingDirectory });
      await thread.run("start");
      const resumed = client.resumeThread(thread.id!);
      await resumed.run("resume");
      await resumed.close();
      // Without an explicit workingDirectory, startup must succeed before
      // App Server can determine the saved directory and its policies.
      const config = path.join(caller, ".codex", "config.toml");
      fs.writeFileSync(config, 'experimental_bearer_token = "private" trailing');
      await expect(client.resumeThread(thread.id!).run("resume")).rejects.toThrow(
        new Error("Invalid configuration. Check config.toml and CLI overrides."),
      );
      fs.unlinkSync(config);
      // App Server deduplicates the launcher's warning when the project inherits it.
      const nested = path.join(caller, "nested");
      fs.mkdirSync(nested);
      await expect(client.startThread({ workingDirectory: nested }).run("nested")).rejects.toThrow(
        "Error loading rules",
      );
      fs.writeFileSync(rule(workingDirectory), "prefix_rule(\n");
      await expect(client.startThread({ workingDirectory }).run("start")).rejects.toThrow(
        "Error loading rules",
      );
      process.chdir(workingDirectory);
      await expect(client.resumeThread(thread.id!).run("resume")).rejects.toThrow(
        "Error loading rules",
      );
      expect(spy.params("turn/start")).toHaveLength(2);
      expect(requests).toHaveLength(2);
    } finally {
      spy.restore();
      cleanup();
      await close();
    }
  }, 15000);

  it("returns thread events", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [sse(responseStarted(), assistantMessage("Hi!"), responseCompleted())],
    });
    const { client, cleanup } = createMockClient(url);

    try {
      // Keep project-local configuration warnings out of the expected event stream.
      const thread = client.startThread({
        workingDirectory: process.env.CODEX_HOME!,
        skipGitRepoCheck: true,
      });
      const result = await thread.run("Hello, world!");

      const expectedItems = [
        {
          id: expect.any(String),
          type: "agent_message",
          text: "Hi!",
        },
      ];
      expect(result.items.filter((item) => !isBubblewrapWarning(item))).toEqual(expectedItems);
      expect(result.usage).toEqual({
        cache_write_input_tokens: 0,
        cached_input_tokens: 12,
        input_tokens: 42,
        output_tokens: 5,
        reasoning_output_tokens: 0,
      });
      expect(thread.id).toEqual(expect.any(String));
    } finally {
      cleanup();
      await close();
    }
  });

  it("sends queued text once as part of the next user prompt", async () => {
    const { url, requests, close } = await startResponsesTestProxy({
      responseBodies: [
        sse(responseStarted(), assistantMessage("First answer"), responseCompleted()),
        sse(responseStarted(), assistantMessage("Second answer"), responseCompleted()),
      ],
    });
    const { client, cleanup } = createMockClient(url);

    const thread = client.startThread();
    try {
      thread.queueContext("We support Node 18.");
      const { events } = await thread.runStreamed("Any alternatives?");
      thread.queueContext("We use ESM.");
      await thread.run("How do I load this file?");
      for await (const _event of events) {
        // Read the deferred stream after the buffered turn.
      }

      expect(requests.map(({ json }) => json.input.at(-1))).toEqual([
        expect.objectContaining({
          role: "user",
          content: [
            {
              type: "input_text",
              text: "We support Node 18.\n\nWe use ESM.\n\nHow do I load this file?",
            },
          ],
        }),
        expect.objectContaining({
          role: "user",
          content: [{ type: "input_text", text: "Any alternatives?" }],
        }),
      ]);
    } finally {
      await thread.close();
      cleanup();
      await close();
    }
  });

  it("distinguishes missing usage from a reported zero on the first turn", async () => {
    const zero = { input_tokens: 0, output_tokens: 0, total_tokens: 0 };
    const { url, close } = await startResponsesTestProxy({
      responseBodies: [undefined, zero].map((usage) =>
        sse(responseStarted("r"), assistantMessage("Hi!"), {
          type: "response.completed",
          response: { id: "r", usage },
        }),
      ),
    });
    const { client, cleanup } = createMockClient(url);
    try {
      expect((await client.startThread().run("Missing")).usage).toBeNull();
      expect((await client.startThread().run("Zero")).usage).toEqual({
        input_tokens: 0,
        cached_input_tokens: 0,
        cache_write_input_tokens: 0,
        output_tokens: 0,
        reasoning_output_tokens: 0,
      });
    } finally {
      cleanup();
      await close();
    }
  });

  it("sends previous items when run is called twice", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("First response", "item_1"),
          responseCompleted("response_1"),
        ),
        sse(
          responseStarted("response_2"),
          assistantMessage("Second response", "item_2"),
          responseCompleted("response_2", {
            input_tokens: 57,
            input_tokens_details: { cached_tokens: 15 },
            output_tokens: 11,
            output_tokens_details: { reasoning_tokens: 3 },
            total_tokens: 68,
          }),
        ),
      ],
    });
    const { client, cleanup } = createMockClient(url);

    // Keep project-local configuration warnings out of the expected event stream.
    const thread = client.startThread({
      workingDirectory: process.env.CODEX_HOME!,
      skipGitRepoCheck: true,
    });
    try {
      await thread.run("first input");
      const second = await thread.run("second input");
      // Like codex exec, resume reports cumulative usage but only returns new items.
      expect(second.usage).toEqual({
        cache_write_input_tokens: 0,
        cached_input_tokens: 27,
        input_tokens: 99,
        output_tokens: 16,
        reasoning_output_tokens: 3,
      });
      expect(second.items.filter((item) => !isBubblewrapWarning(item))).toEqual([
        { type: "agent_message", id: expect.any(String), text: "Second response" },
      ]);

      // Check second request continues the same thread
      expect(requests.length).toBeGreaterThanOrEqual(2);
      const secondRequest = requests[1];
      expect(secondRequest).toBeDefined();
      const payload = secondRequest!.json;

      const assistantEntry = payload.input.find(
        (entry: { role: string }) => entry.role === "assistant",
      );
      expect(assistantEntry).toBeDefined();
      const assistantText = assistantEntry?.content?.find(
        (item: { type: string; text: string }) => item.type === "output_text",
      )?.text;
      expect(assistantText).toBe("First response");
    } finally {
      await thread.close();
      cleanup();
      await close();
    }
  });

  it("continues the thread when run is called twice with options", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("First response", "item_1"),
          responseCompleted("response_1"),
        ),
        sse(
          responseStarted("response_2"),
          assistantMessage("Second response", "item_2"),
          responseCompleted("response_2"),
        ),
      ],
    });
    const { client, cleanup } = createMockClient(url);

    const thread = client.startThread({ modelReasoningEffort: "high" });
    try {
      await thread.run("first input");
      await thread.run("second input");

      // Check second request continues the same thread
      expect(requests.length).toBeGreaterThanOrEqual(2);
      const secondRequest = requests[1];
      expect(secondRequest).toBeDefined();
      const payload = secondRequest!.json;

      expect(payload).toMatchObject({ reasoning: { effort: "high" } });
      expect(payload.input.at(-1)!.content![0]!.text).toBe("second input");
      const assistantEntry = payload.input.find(
        (entry: { role: string }) => entry.role === "assistant",
      );
      expect(assistantEntry).toBeDefined();
      const assistantText = assistantEntry?.content?.find(
        (item: { type: string; text: string }) => item.type === "output_text",
      )?.text;
      expect(assistantText).toBe("First response");
    } finally {
      await thread.close();
      cleanup();
      await close();
    }
  });

  it("resumes the exact thread title in the same directory and starts fresh on a miss", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: ["first", "partial", "exact", "elsewhere"].map((id) =>
        sse(responseStarted(id), assistantMessage(id), responseCompleted(id)),
      ),
    });
    const { client, cleanup } = createMockClient(url);
    const threads: Thread[] = [];
    try {
      const title = "--last sample";
      const original = client.startThread();
      threads.push(original);
      await original.run(title);
      const partial = client.resumeThread("--last");
      threads.push(partial);
      await partial.run("another prompt");
      expect(partial.id).not.toBe(original.id);
      const resumed = client.resumeThread(title);
      threads.push(resumed);
      await resumed.run("continue");
      expect(resumed.id).toBe(original.id);
      expect(requests[2]!.json.input).toContainEqual(
        expect.objectContaining({
          role: "assistant",
          content: [expect.objectContaining({ text: "first" })],
        }),
      );
      const elsewhere = client.resumeThread(title, {
        workingDirectory: process.env.CODEX_HOME!,
        skipGitRepoCheck: true,
      });
      threads.push(elsewhere);
      await elsewhere.run("new conversation");
      expect(elsewhere.id).not.toBe(original.id);
    } finally {
      await Promise.all(threads.map((thread) => thread.close()));
      cleanup();
      await close();
    }
  }, 20000);

  it("never substitutes a new conversation for a missing thread ID", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("unexpected"), responseCompleted())],
    });
    const { client, cleanup } = createMockClient(url);
    const spy = appServerSpy();
    try {
      const missing = client.resumeThread("01000000-0000-7000-8000-000000000000");
      // The credential check reads the saved provider before thread/resume.
      await expect(missing.run("continue")).rejects.toThrow("thread/read");
      expect(spy.params("thread/start")).toHaveLength(0);
      expect(spy.params("turn/start")).toHaveLength(0);
      expect(requests).toHaveLength(0);
    } finally {
      spy.restore();
      cleanup();
      await close();
    }
  });

  it("resumes thread by id", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("First response", "item_1"),
          responseCompleted("response_1"),
        ),
        sse(
          responseStarted("response_2"),
          assistantMessage("Second response", "item_2"),
          responseCompleted("response_2"),
        ),
      ],
    });
    const { client, cleanup } = createMockClient(url);

    const threads: Thread[] = [];
    try {
      const originalThread = client.startThread();
      threads.push(originalThread);
      const first = await originalThread.run("first input");
      const message = first.items.find((item) => item.type === "agent_message")!;
      expect(getDisplayText(message, (text) => text.toUpperCase())).toBe("FIRST RESPONSE");
      expect(message.text).toBe("First response");
      expect(first.finalResponse).toBe("First response");

      const resumedThread = client.resumeThread(originalThread.id!);
      threads.push(resumedThread);
      const result = await resumedThread.run("second input");

      expect(resumedThread.id).toBe(originalThread.id);
      expect(result.finalResponse).toBe("Second response");

      expect(requests.length).toBeGreaterThanOrEqual(2);
      const secondRequest = requests[1];
      expect(secondRequest).toBeDefined();
      const payload = secondRequest!.json;

      const assistantEntry = payload.input.find(
        (entry: { role: string }) => entry.role === "assistant",
      );
      expect(assistantEntry).toBeDefined();
      const assistantText = assistantEntry?.content?.find(
        (item: { type: string; text: string }) => item.type === "output_text",
      )?.text;
      expect(assistantText).toBe("First response");
    } finally {
      await Promise.all(threads.map((thread) => thread.close()));
      cleanup();
      await close();
    }
  });

  it("passes turn options to App Server", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Turn options applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { args, params, restore } = appServerSpy();
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread({
        model: "gpt-test-1",
        threadSource: "automated_review",
        sandboxMode: "workspace-write",
      });
      await thread.run("apply options");

      const payload = requests[0];
      expect(payload).toBeDefined();
      const json = payload!.json as { model?: string } | undefined;

      expect(json?.model).toBe("gpt-test-1");
      expect(args).toHaveLength(1);
      expect(args[0]?.slice(0, 3)).toEqual(["app-server", "--listen", "stdio://"]);
      expect(params("thread/start")).toMatchObject([
        { sandbox: "workspace-write", model: json?.model, threadSource: "automated_review" },
      ]);
      const metadata = JSON.parse(payload!.headers["x-codex-turn-metadata"] as string) as {
        thread_source?: string;
      };
      expect(metadata.thread_source).toBe("automated_review");
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("passes cyber access program selections only to the turns that specify them", async () => {
    const { url, close } = await startResponsesTestProxy({
      responseBodies: [
        sse(responseCompleted("response_1")),
        sse(responseCompleted("response_2")),
        sse(responseCompleted("response_3")),
        sse(responseCompleted("response_4")),
      ],
    });
    const { params, restore } = appServerSpy();
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread();
      await thread.run("select blue", { cyberAccessProgram: "daybreak_blue" });
      const threadId = thread.id;
      expect(threadId).toEqual(expect.any(String));

      const streamed = await thread.runStreamed("select red", {
        cyberAccessProgram: "daybreak_red",
      });
      for await (const _ of streamed.events) {
        // Consume the streamed turn before resuming the thread.
      }
      // Close any Code Mode session so each selection crosses a resume.
      await thread.close();
      await thread.run("select standard", { cyberAccessProgram: "standard" });
      await thread.close();
      await thread.run("use automatic selection");
      await thread.close();

      const turns = params("turn/start");
      expect(turns.map((turn) => turn.cyberAccessProgram)).toEqual([
        "daybreakBlue",
        "daybreakRed",
        "standard",
        undefined,
      ]);
      expect(turns.map((turn) => turn.threadId)).toEqual(Array(4).fill(threadId));
      expect(params("thread/resume").map((resume) => resume.threadId)).toEqual(
        Array(3).fill(threadId),
      );
    } finally {
      cleanup();
      restore();
      await close();
    }
  }, 15_000);

  it("applies modelReasoningEffort to the request", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Reasoning effort applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread({
        modelReasoningEffort: "high",
      });
      await thread.run("apply reasoning effort");

      expect(requests[0]?.json).toMatchObject({ reasoning: { effort: "high" } });
    } finally {
      cleanup();
      await close();
    }
  });

  it("passes networkAccessEnabled to App Server", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Network access enabled", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { args: spawnArgs, restore } = appServerSpy();
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread({
        networkAccessEnabled: true,
      });
      await thread.run("test network access");

      const commandArgs = spawnArgs[0];
      expect(commandArgs).toBeDefined();
      expectPair(commandArgs, ["--config", "sandbox_workspace_write.network_access=true"]);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("passes webSearchEnabled to App Server", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Web search enabled", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { args: spawnArgs, restore } = appServerSpy();
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread({
        webSearchEnabled: true,
      });
      await thread.run("test web search");

      const commandArgs = spawnArgs[0];
      expect(commandArgs).toBeDefined();
      expectPair(commandArgs, ["--config", 'web_search="live"']);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it.each(["cached", "indexed"] as const)("passes %s webSearchMode to App Server", async (mode) => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage(`Web search ${mode}`, "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { args: spawnArgs, restore } = appServerSpy();
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread({
        webSearchMode: mode,
      });
      await thread.run("test web search mode");

      const commandArgs = spawnArgs[0];
      expect(commandArgs).toBeDefined();
      expectPair(commandArgs, ["--config", `web_search="${mode}"`]);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("passes webSearchEnabled false to App Server", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Web search disabled", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { args: spawnArgs, restore } = appServerSpy();
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread({
        webSearchEnabled: false,
      });
      await thread.run("test web search disabled");

      const commandArgs = spawnArgs[0];
      expect(commandArgs).toBeDefined();
      expectPair(commandArgs, ["--config", 'web_search="disabled"']);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("passes approvalPolicy to App Server", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Approval policy set", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { args: spawnArgs, restore } = appServerSpy();
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread({
        approvalPolicy: "on-request",
      });
      await thread.run("test approval policy");

      const commandArgs = spawnArgs[0];
      expect(commandArgs).toBeDefined();
      expectPair(commandArgs, ["--config", 'approval_policy="on-request"']);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("passes CodexOptions config overrides as TOML --config flags", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Config overrides applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { args: spawnArgs, restore } = appServerSpy();
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      apiKey: "test",
      config: {
        approval_policy: "never",
        sandbox_workspace_write: { network_access: true },
        project_doc_max_bytes: 4096,
        shell_environment_policy: { exclude: ["VAR_A", "VAR_B"] },
      },
    });

    try {
      const thread = client.startThread();
      await thread.run("apply config overrides");

      const commandArgs = spawnArgs[0];
      expect(commandArgs).toBeDefined();
      expectPair(commandArgs, ["--config", 'approval_policy="never"']);
      expectPair(commandArgs, ["--config", "sandbox_workspace_write.network_access=true"]);
      expectPair(commandArgs, ["--config", "project_doc_max_bytes=4096"]);
      expectPair(commandArgs, ["--config", 'shell_environment_policy.exclude=["VAR_A", "VAR_B"]']);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("lets thread options override CodexOptions config overrides", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Thread overrides applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { args: spawnArgs, restore } = appServerSpy();
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      apiKey: "test",
      config: { approval_policy: "never" },
    });

    try {
      const thread = client.startThread({ approvalPolicy: "on-request" });
      await thread.run("override approval policy");

      const commandArgs = spawnArgs[0];
      const approvalPolicyOverrides = collectConfigValues(commandArgs, "approval_policy");
      expect(approvalPolicyOverrides).toEqual([
        'approval_policy="never"',
        'approval_policy="on-request"',
      ]);
      expect(approvalPolicyOverrides.at(-1)).toBe('approval_policy="on-request"');
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("passes raw permission maps unchanged while preserving override precedence", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Raw config overrides applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    // TODO(anp): Add the sandbox helper to the SDK workflow so this can use a deny-read override.
    const writablePath = path.join(os.tmpdir(), "codex-sdk-config.env");
    const permissionOverride = `permissions.sdk_test.filesystem={":root"="read",${JSON.stringify(writablePath)}="write"}`;
    const { args: spawnArgs, restore } = appServerSpy();
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      apiKey: "test",
      config: { approval_policy: "never", default_permissions: "sdk_test" },
      configOverrides: [permissionOverride, 'approval_policy="on-failure"'],
    });

    try {
      const thread = client.startThread({ approvalPolicy: "on-request" });
      await thread.run("apply raw config overrides");

      const commandArgs = spawnArgs[0];
      expectPair(commandArgs, ["--config", permissionOverride]);
      expectPair(commandArgs, ["--config", 'default_permissions="sdk_test"']);
      expect(collectConfigValues(commandArgs, "approval_policy")).toEqual([
        'approval_policy="never"',
        'approval_policy="on-failure"',
        'approval_policy="on-request"',
      ]);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("adds additionalDirectories to the thread workspace roots", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Additional directories applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { params, restore } = appServerSpy();
    const home = process.env.CODEX_HOME!;
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      config: { sandbox_workspace_write: { writable_roots: [] } },
      env: { HOME: home, USERPROFILE: home },
    });

    try {
      const thread = client.startThread({
        additionalDirectories: [
          "../backend",
          "/tmp/shared",
          "~",
          "~/shared",
          "~//shared",
          "~other",
        ],
      });
      await thread.run("test additional dirs");

      expect(params("turn/start")).toMatchObject([
        {
          runtimeWorkspaceRoots: [
            process.cwd(),
            path.resolve("../backend"),
            path.resolve("/tmp/shared"),
            home,
            path.join(home, "shared"),
            path.resolve("~other"),
          ],
        },
      ]);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it("sends the output schema as it was when the turn started", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Structured response", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { params, restore } = appServerSpy();

    const schema = {
      type: "object",
      properties: {
        answer: { type: "string" },
      },
      required: ["answer"],
      additionalProperties: false,
    };

    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread();
      const outputSchema = structuredClone(schema);
      const options = { outputSchema, parseOutput: undefined };
      const pending = thread.run("structured", options);
      outputSchema.properties.answer.type = "number";
      const result = await pending;
      expect(result.finalResponse).toBe("Structured response");
      expect(result).not.toHaveProperty("output");

      expect(requests.length).toBeGreaterThanOrEqual(1);
      const payload = requests[0];
      expect(payload).toBeDefined();
      const text = payload!.json.text;
      expect(text).toBeDefined();
      expect(text?.format).toEqual({
        name: "codex_output_schema",
        type: "json_schema",
        strict: true,
        schema,
      });

      expect(params("turn/start")[0]?.outputSchema).toEqual(schema);
    } finally {
      cleanup();
      restore();
      await close();
    }
  });

  it.each([
    {
      name: "validates the answer before a trailing blank",
      raw: '  {"answer":"yes"}\n',
      replacement: undefined,
      expected: { ok: true, value: "YES", repaired: false },
    },
    {
      name: "reports invalid JSON when no repair is supplied",
      raw: "{",
      replacement: undefined,
      expected: { ok: false, error: expect.any(SyntaxError) },
    },
    {
      name: "repairs the exact answer before a trailing blank after validation fails",
      raw: '  {"answer":false}\n',
      replacement: '{"answer":"no"}',
      expected: { ok: true, value: "NO", repaired: true },
    },
    {
      name: "reports both errors when the replacement fails validation",
      raw: "{",
      replacement: "{}",
      expected: {
        ok: false,
        error: expect.any(SyntaxError),
        repairError: new Error("Missing answer"),
      },
    },
    {
      name: "reports both errors when repair rejects",
      raw: "{}",
      replacement: new Error("Cannot repair"),
      expected: {
        ok: false,
        error: new Error("Missing answer"),
        repairError: new Error("Cannot repair"),
      },
    },
  ])("structured output $name", async ({ raw, replacement, expected }) => {
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [
        sse(
          responseStarted(),
          assistantMessage(raw, "answer"),
          assistantMessage(" \t\n", "blank"),
          responseCompleted(),
        ),
      ],
    });
    const { client, cleanup } = createMockClient(url);
    const { args, params, restore } = appServerSpy();
    const schema = {
      type: "object",
      properties: { answer: { type: "string" } },
      required: ["answer"],
      additionalProperties: false,
    };
    const repairs: { text: string; error: unknown }[] = [];

    try {
      const result = await client.startThread().run("structured", {
        outputSchema: schema,
        async parseOutput(value) {
          if (
            !value ||
            typeof value !== "object" ||
            !("answer" in value) ||
            typeof value.answer !== "string"
          ) {
            throw new Error("Missing answer");
          }
          return value.answer.toUpperCase();
        },
        repairOutput:
          replacement === undefined
            ? undefined
            : async (text, error) => {
                repairs.push({ text, error });
                if (replacement instanceof Error) {
                  throw replacement;
                }
                return replacement;
              },
      });

      expect(result.output).toEqual(expected);
      expect(result.finalResponse).toBe(raw);
      expect(result.items.filter((item) => item.type === "agent_message")).toEqual([
        { id: expect.any(String), type: "agent_message", text: raw },
        { id: expect.any(String), type: "agent_message", text: " \t\n" },
      ]);
      expect(result.usage?.input_tokens).toBe(42);
      expect(repairs).toEqual(
        replacement === undefined ? [] : [{ text: raw, error: expect.any(Error) }],
      );
      expect(args).toHaveLength(1);
      expect(params("turn/start")).toHaveLength(1);
      expect(requests).toHaveLength(1);
      expect(requests[0]?.json.text?.format?.schema).toEqual(schema);
    } finally {
      restore();
      cleanup();
      await close();
    }
  });

  it.each([
    { kind: "string", input: "😀 and " + "😀".slice(0, 1), expected: "😀 and \uFFFD" },
    { kind: "double BOM", input: "\uFEFF\uFEFF", expected: "\uFEFF" },
    {
      kind: "BOM-prefixed",
      input: "\uFEFF  hello\n\uFEFFthere  ",
      expected: "  hello\n\uFEFFthere  ",
    },
    {
      kind: "structured",
      input: [
        { type: "text" as const, text: "😀".slice(1) },
        { type: "text" as const, text: "😀" },
      ],
      expected: "\uFFFD\n\n😀",
    },
  ])("matches exec's UTF-8 decoding for a $kind prompt", async ({ input, expected }) => {
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("ok"), responseCompleted())],
    });
    const { client, cleanup } = createMockClient(url);
    try {
      const result = await client.startThread().run(input);
      expect(result.finalResponse).toBe("ok");
      expect(requests[0]?.json.input.at(-1)?.content?.[0]?.text).toBe(expected);
    } finally {
      cleanup();
      await close();
    }
  });

  it("combines structured text input segments", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Combined input applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread();
      await thread.run([
        { type: "text", text: "Describe file changes" },
        { type: "text", text: "Focus on impacted tests" },
      ]);

      const payload = requests[0];
      expect(payload).toBeDefined();
      const lastUser = payload!.json.input.at(-1);
      expect(lastUser?.content?.[0]?.text).toBe("Describe file changes\n\nFocus on impacted tests");
    } finally {
      cleanup();
      await close();
    }
  });
  const itWithSymlinks = process.platform === "win32" ? it.skip : it;
  itWithSymlinks(
    "keeps caller-relative image bytes and paths in another working directory",
    async () => {
      const home = fs.realpathSync(process.env.CODEX_HOME!);
      const project = path.join(home, "project");
      fs.mkdirSync(project);
      fs.mkdirSync(path.join(home, "photos", "child"), { recursive: true });
      fs.symlinkSync("photos/child", path.join(home, "link"));
      const png =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
      const image = path.join(home, "photos", "image.png");
      fs.writeFileSync(image, Buffer.from(png, "base64"));
      fs.writeFileSync(path.join(home, "image.png"), "decoy");
      const { url, close, requests } = await startResponsesTestProxy({
        responseBodies: [sse(responseStarted(), assistantMessage("ok"), responseCompleted())],
      });
      const { client, cleanup } = createMockClient(url);
      try {
        const thread = client.startThread({ workingDirectory: project, skipGitRepoCheck: true });
        const relative = path.relative(process.cwd(), home) + "/link/../image.png";
        await thread.run([
          { type: "local_image", path: relative },
          { type: "local_image", path: image },
          { type: "text", text: "Describe" },
        ]);
        const content = requests[0]?.json.input.at(-1)?.content;
        expect(content?.[1]?.type).toBe("input_image");
        expect(content?.[1]).toEqual(content?.[4]);
        expect(content?.[0]?.text).toContain(`path="${relative}"`);
        expect(content?.[0]?.text).not.toContain('path="/');
        expect(content?.[0]?.text).not.toContain(process.cwd());
      } finally {
        cleanup();
        await close();
      }
    },
  );

  it("preserves input order only on turns that request it", async () => {
    const home = process.env.CODEX_HOME!;
    const first = path.join(home, "first.png");
    const second = path.join(home, "second.png");
    const relative = path.relative(process.cwd(), first);
    const png = Buffer.from(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
      "base64",
    );
    fs.writeFileSync(first, png);
    fs.writeFileSync(second, png);
    const input: UserInput[] = [
      { type: "text", text: "\uFEFFCompare" },
      { type: "local_image", path: relative },
      { type: "text", text: "with" },
      { type: "text", text: "with" },
      { type: "local_image", path: second },
      { type: "local_image", path: first },
      { type: "text", text: "\uFEFF" + "😀".slice(0, 1) },
    ];
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: ["ordinary", "streamed", "default", "image"].map((id) =>
        sse(responseStarted(id), assistantMessage("ok", id), responseCompleted(id)),
      ),
    });
    const { params, restore } = appServerSpy();
    const { client, cleanup } = createMockClient(url);
    const thread = client.startThread({ workingDirectory: home, skipGitRepoCheck: true });
    try {
      await thread.run(input, { preserveInputOrder: true });
      const { events } = await thread.runStreamed(input, { preserveInputOrder: true });
      thread.queueContext("Review the UI.");
      thread.queueContext("Focus on layout.");
      const types = [];
      for await (const event of events) types.push(event.type);
      expect(types).toContain("turn.completed");
      await thread.run(input);
      await thread.run([{ type: "local_image", path: relative }], { preserveInputOrder: true });

      const orderedTail = [
        { type: "localImage", path: relative },
        { type: "text", text: "with", text_elements: [] },
        { type: "text", text: "with", text_elements: [] },
        { type: "localImage", path: second },
        { type: "localImage", path: first },
        { type: "text", text: "\uFEFF\uFFFD", text_elements: [] },
      ];
      expect(params("turn/start").map((turn) => turn.input)).toEqual([
        [{ type: "text", text: "Compare", text_elements: [] }, ...orderedTail],
        [
          { type: "text", text: "Review the UI.", text_elements: [] },
          { type: "text", text: "Focus on layout.", text_elements: [] },
          { type: "text", text: "\uFEFFCompare", text_elements: [] },
          ...orderedTail,
        ],
        [
          { type: "localImage", path: relative },
          { type: "localImage", path: second },
          { type: "localImage", path: first },
          { type: "text", text: "Compare\n\nwith\n\nwith\n\n\uFEFF\uFFFD", text_elements: [] },
        ],
        [{ type: "localImage", path: relative }],
      ]);
      const streamed = requests[1]?.json.input.at(-1);
      expect(streamed?.role).toBe("user");
      expect(streamed?.content?.slice(0, 3)).toEqual([
        { type: "input_text", text: "Review the UI." },
        { type: "input_text", text: "Focus on layout." },
        { type: "input_text", text: "\uFEFFCompare" },
      ]);
      const imageCounts = requests.map(
        (request) =>
          request.json.input.at(-1)?.content?.filter((part) => part.type === "input_image").length,
      );
      expect(imageCounts).toEqual([3, 3, 3, 1]);
    } finally {
      await thread.close();
      cleanup();
      restore();
      await close();
    }
  }, 20_000);

  it("rejects empty and blank ordered prompts before starting App Server", async () => {
    const { client, cleanup } = createTestClient();
    const { children, restore } = appServerSpy();
    try {
      const thread = client.startThread();
      await expect(thread.run([], { preserveInputOrder: true })).rejects.toThrow(
        "No prompt provided",
      );
      const { events } = await thread.runStreamed([{ type: "text", text: "\uFEFF \u0085\n" }], {
        preserveInputOrder: true,
      });
      await expect(events.next()).rejects.toThrow("No prompt provided");
      expect(children).toHaveLength(0);
    } finally {
      cleanup();
      restore();
    }
  });

  it("runs in provided working directory", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Working directory applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { cwd, params, restore } = appServerSpy();
    const workingDirectory = fs.mkdtempSync(path.join(os.tmpdir(), "codex-working-dir-"));
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      apiKey: "test",
    });

    try {
      const thread = client.startThread({
        workingDirectory,
        skipGitRepoCheck: true,
      });
      await thread.run("use custom working directory");

      expect(cwd).toEqual([process.cwd()]);
      expect(params("thread/start")[0]?.cwd).toBe(fs.realpathSync(workingDirectory));
    } finally {
      cleanup();
      fs.rmSync(workingDirectory, { recursive: true, force: true });
      restore();
      await close();
    }
  });

  it("throws if working directory is not git and no skipGitRepoCheck is provided", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Working directory applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });
    const workingDirectory = fs.mkdtempSync(path.join(os.tmpdir(), "codex-working-dir-"));
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      apiKey: "test",
    });

    try {
      const thread = client.startThread({
        workingDirectory,
      });
      await expect(thread.run("use custom working directory")).rejects.toThrow(
        /Not inside a trusted directory/,
      );
    } finally {
      cleanup();
      fs.rmSync(workingDirectory, { recursive: true, force: true });
      await close();
    }
  });

  it("sets the codex sdk originator header", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [sse(responseStarted(), assistantMessage("Hi!"), responseCompleted())],
    });
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread();
      await thread.run("Hello, originator!");

      expect(requests.length).toBeGreaterThan(0);
      const originatorHeader = requests[0]!.headers["originator"];
      if (Array.isArray(originatorHeader)) {
        expect(originatorHeader).toContain("codex_sdk_ts");
      } else {
        expect(originatorHeader).toBe("codex_sdk_ts");
      }
    } finally {
      cleanup();
      await close();
    }
  });
  it("waits for App Server to exit before reporting a failed turn", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: (function* (): Generator<SseResponseBody> {
        yield sse(responseStarted("response_1"));
        while (true) {
          yield sse(responseFailed("rate limit exceeded"));
        }
      })(),
    });
    const { client, cleanup } = createMockClient(url);
    const { children, restore } = appServerSpy();

    try {
      const thread = client.startThread();
      await expect(thread.run("fail")).rejects.toThrow("stream disconnected before completion:");
      expect(children).toHaveLength(1);
      expect(children[0]!.exitCode ?? children[0]!.signalCode).not.toBeNull();
    } finally {
      restore();
      cleanup();
      await close();
    }
  }, 10000); // TODO(pakrym): remove timeout
});

/**
 * Given a list of args to `codex` and a `key`, collects all `--config`
 * overrides for that key.
 */
function collectConfigValues(args: string[] | undefined, key: string): string[] {
  if (!args) {
    throw new Error("args is undefined");
  }

  const values: string[] = [];
  for (let i = 0; i < args.length; i += 1) {
    if (args[i] !== "--config") {
      continue;
    }

    const override = args[i + 1];
    if (override?.startsWith(`${key}=`)) {
      values.push(override);
    }
  }
  return values;
}

function expectPair(args: string[] | undefined, pair: [string, string]) {
  if (!args) {
    throw new Error("args is undefined");
  }
  const index = args.findIndex((arg, i) => arg === pair[0] && args[i + 1] === pair[1]);
  if (index === -1) {
    throw new Error(`Pair ${pair[0]} ${pair[1]} not found in args`);
  }
  expect(args[index + 1]).toBe(pair[1]);
}
