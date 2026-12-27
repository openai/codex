import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "@jest/globals";

import { appServerSpy } from "./appServerSpy";
import { Codex } from "../src/codex";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

describe("saved threads", () => {
  it("restores the same thread and its conversation history", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [
        sse(responseStarted(), assistantMessage("The release is named Iris."), responseCompleted()),
        sse(responseStarted(), assistantMessage("Iris"), responseCompleted()),
      ],
    });
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      config: { analytics: { enabled: false } },
    });

    const spy = appServerSpy();
    try {
      const thread = client.startThread();
      await thread.run("Name the release.");
      const id = thread.id!;
      await client.archiveThread(id);
      await client.unarchiveThread(id);
      expect(spy.params("thread/archive")).toEqual([{ threadId: id }]);
      expect(spy.params("thread/unarchive")).toEqual([{ threadId: id }]);
      expect(spy.params("thread/list")).toEqual([]);
      expect(spy.params("thread/resume")).toEqual([]);
      expect(spy.params("turn/start")).toHaveLength(1);

      const restored = client.resumeThread(id);
      const turn = await restored.run("What was the name?").finally(() => restored.close());
      expect(restored.id).toBe(id);
      expect(turn.finalResponse).toBe("Iris");
      expect(requests).toHaveLength(2);
      expect(requests[1]?.json.input).toContainEqual(
        expect.objectContaining({
          role: "assistant",
          content: [expect.objectContaining({ text: "The release is named Iris." })],
        }),
      );
    } finally {
      cleanup();
      spy.restore();
      await close();
    }
  }, 60_000);

  it("rejects archiving a resumed Code Mode thread until its handle is closed", async () => {
    const { url, close } = await startResponsesTestProxy({
      responseBodies: [
        sse(responseStarted(), assistantMessage("First"), responseCompleted()),
        sse(responseStarted(), assistantMessage("Second"), responseCompleted()),
      ],
    });
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      config: { features: { code_mode_only: true } },
    });
    const thread = client.startThread({ model: "fixture" });
    try {
      await thread.run("Start");
      await thread.run("Continue");
      const id = thread.id!;
      await expect(client.archiveThread(id)).rejects.toThrow("close()");
      await thread.close();
      await client.archiveThread(id);
      await client.unarchiveThread(id);
    } finally {
      await thread.close();
      cleanup();
      await close();
    }
  }, 15_000);

  it("rejects names and options before invoking the CLI", async () => {
    const { client, cleanup } = createTestClient();
    const { args, restore } = appServerSpy();
    try {
      await expect(client.archiveThread("weekly review")).rejects.toThrow(TypeError);
      await expect(client.unarchiveThread("--help")).rejects.toThrow(TypeError);
      await expect(client.archiveThread("")).rejects.toThrow(TypeError);
      expect(args).toEqual([]);
    } finally {
      cleanup();
      restore();
    }
  });

  it.each([undefined, "local-test-key"])(
    "rejects fallback settings before login or changing archive state (apiKey: %s)",
    async (apiKey) => {
      const home = fs.realpathSync(process.env.CODEX_HOME!);
      const project = path.join(home, "project");
      fs.mkdirSync(path.join(project, ".codex"), { recursive: true });
      fs.mkdirSync(path.join(project, ".git"));
      fs.writeFileSync(path.join(project, ".git", "HEAD"), "ref: refs/heads/main\n");
      fs.writeFileSync(
        path.join(home, "config.toml"),
        `[projects.${JSON.stringify(project)}]\ntrust_level = "trusted"\n`,
      );
      fs.writeFileSync(
        path.join(project, ".codex", "config.toml"),
        'experimental_bearer_token = "private" trailing',
      );
      const { client, cleanup } = createTestClient({ apiKey });
      const spy = appServerSpy();
      const original = process.cwd();
      try {
        process.chdir(project);
        const id = "00000000-0000-0000-0000-000000000000";
        const error = new Error("Invalid configuration. Check config.toml and CLI overrides.");
        await expect(client.archiveThread(id)).rejects.toThrow(error);
        await expect(client.unarchiveThread(id)).rejects.toThrow(error);
        expect(spy.params("account/login/start")).toEqual([]);
        expect(spy.params("thread/archive")).toEqual([]);
        expect(spy.params("thread/unarchive")).toEqual([]);
      } finally {
        process.chdir(original);
        cleanup();
        spy.restore();
      }
    },
  );

  it("keeps sensitive configuration out of launch errors", async () => {
    const { client, cleanup } = createTestClient({
      configOverrides: ["secret=private\0value"],
    });
    try {
      await expect(client.archiveThread("00000000-0000-0000-0000-000000000000")).rejects.toThrow(
        /^Failed to start App Server \(ERR_INVALID_ARG_VALUE\)$/,
      );
    } finally {
      cleanup();
    }
  });

  it("does not expose configuration in asynchronous spawn errors", async () => {
    const client = new Codex({
      codexPathOverride: path.join(process.env.CODEX_HOME!, "missing"),
      configOverrides: ["secret=private"],
    });
    const result = client.unarchiveThread("00000000-0000-0000-0000-000000000000");
    await expect(result).rejects.toThrow("Failed to start App Server (ENOENT)");
    await expect(result).rejects.not.toHaveProperty("spawnargs");
  });

  it("does not use an environment key to replace the saved login for a local operation", async () => {
    const { client, cleanup } = createTestClient({ env: { CODEX_API_KEY: "ambient-key" } });
    const spy = appServerSpy();
    try {
      await expect(client.archiveThread("00000000-0000-0000-0000-000000000000")).rejects.toThrow(
        "thread/archive",
      );
      expect(spy.params("account/login/start")).toEqual([]);
      expect(spy.params("thread/archive")).toHaveLength(1);
    } finally {
      cleanup();
      spy.restore();
    }
  });

  it("uses the configured App Server and propagates missing thread failures", async () => {
    const id = "00000000-0000-0000-0000-000000000000";
    const { client, cleanup } = createTestClient({
      apiKey: "local-test-key",
      env: { CODEX_API_KEY: "ambient-key" },
      configOverrides: ['model="example"'],
    });
    const { args, params, children, hasApiKey, restore } = appServerSpy();
    try {
      await expect(client.archiveThread(id)).rejects.toThrow("thread/archive");
      await expect(client.unarchiveThread(id)).rejects.toThrow("thread/unarchive");
      const command = [
        "app-server",
        "--listen",
        "stdio://",
        "--config",
        "features.plugins=false",
        "--config",
        'model="example"',
        "--config",
        'cli_auth_credentials_store="ephemeral"',
      ];
      expect(args).toEqual([command, command]);
      expect(hasApiKey).toEqual([false, false]);
      expect(params("account/login/start")).toEqual([
        { type: "apiKey", apiKey: "local-test-key" },
        { type: "apiKey", apiKey: "local-test-key" },
      ]);
      expect(children.every((child) => child.exitCode !== null || child.signalCode !== null)).toBe(
        true,
      );
    } finally {
      cleanup();
      restore();
    }
  }, 15_000);
});
