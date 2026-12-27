import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { appServerSpy } from "./appServerSpy";
import { describe, expect, it } from "@jest/globals";
import type { Thread } from "../src/thread";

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
      responseBodies: ["start", "resume"].map((id) =>
        sse(responseStarted(id), assistantMessage("Hi!"), responseCompleted(id)),
      ),
    });
    const { client, cleanup } = createMockClient(url);
    const previous = process.cwd();
    const spy = appServerSpy();
    try {
      process.chdir(caller);
      const thread = client.startThread({ workingDirectory });
      await thread.run("start");
      await client.resumeThread(thread.id!).run("resume");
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
      process.chdir(previous);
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
      await originalThread.run("first input");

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
      const pending = thread.run("structured", { outputSchema });
      outputSchema.properties.answer.type = "number";
      await pending;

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

  it("forwards images to App Server", async () => {
    const { url, close } = await startResponsesTestProxy({
      statusCode: 200,
      responseBodies: [
        sse(
          responseStarted("response_1"),
          assistantMessage("Images applied", "item_1"),
          responseCompleted("response_1"),
        ),
      ],
    });

    const { params, restore } = appServerSpy();
    const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "codex-images-"));
    const imagesDirectoryEntries: [string, string] = [
      path.join(tempDir, "first.png"),
      path.join(tempDir, "second.jpg"),
    ];
    imagesDirectoryEntries.forEach((image, index) => {
      fs.writeFileSync(image, `image-${index}`);
    });
    const { client, cleanup } = createMockClient(url);

    try {
      const thread = client.startThread();
      await thread.run([
        { type: "text", text: "describe the images" },
        { type: "local_image", path: imagesDirectoryEntries[0] },
        { type: "local_image", path: imagesDirectoryEntries[1] },
      ]);

      expect(params("turn/start")[0]?.input).toMatchObject([
        { type: "localImage", path: imagesDirectoryEntries[0] },
        { type: "localImage", path: imagesDirectoryEntries[1] },
        { type: "text", text: "describe the images" },
      ]);
    } finally {
      cleanup();
      fs.rmSync(tempDir, { recursive: true, force: true });
      restore();
      await close();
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
