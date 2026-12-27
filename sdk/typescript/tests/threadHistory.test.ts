import { spawn } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import path from "node:path";

import { describe, expect, it } from "@jest/globals";
import { Codex } from "../src";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

describe("saved threads", () => {
  it("keeps sensitive configuration out of history launch errors", async () => {
    const { client } = createTestClient({ configOverrides: ["secret=private\0value"] });
    await expect(client.listThreads()).rejects.toThrow(
      /^Failed to start App Server \(ERR_INVALID_ARG_VALUE\)$/,
    );
  });

  it("lets a custom launcher finish cleanup after a failed history request", async () => {
    let exitCode: number | null | undefined;
    const client = new Codex({
      launcher({ args, cwd, env }) {
        expect(args).toContain("--strict-config");
        // Simulate a wrapper that needs time to clean up after stdin closes.
        const wrapper = `
          process.stdin.resume();
          process.stdin.once("end", () => setTimeout(() => {}, 500));
          console.log("invalid response");
        `;
        const child = spawn(process.execPath, ["-e", wrapper], { cwd, env });
        child.once("close", (code) => (exitCode = code));
        return child;
      },
    });
    await expect(client.listThreads()).rejects.toThrow("closed before answering initialize");
    expect(exitCode).toBe(0);
  });

  it("pages through saved threads and messages, then renames without another turn", async () => {
    const proxy = await startResponsesTestProxy({
      responseBodies: ["one", "two", "three"].map((answer) =>
        sse(responseStarted(answer), assistantMessage(answer, answer), responseCompleted(answer)),
      ),
    });
    const options = { baseUrl: proxy.url, env: { CODEX_API_KEY: "" } };
    const { client } = createTestClient(options);
    const thread = client.startThread();
    const other = client.startThread();
    try {
      await thread.run("first");
      await thread.run("second");
      await other.run("third");

      const browser = createTestClient(options).client;
      const first = await browser.listThreads({ limit: 1 });
      expect(first.data).toHaveLength(1);
      expect(first.nextCursor).toEqual(expect.any(String));
      const next = await browser.listThreads({ cursor: first.nextCursor!, limit: 1 });
      expect([...first.data, ...next.data].map((entry) => entry.id).sort()).toEqual(
        [thread.id, other.id].sort(),
      );

      const id = thread.id!;
      const metadata = await browser.readThread(id);
      expect(metadata).toEqual({
        id,
        name: null,
        preview: "first",
        cwd: expect.any(String),
        modelProvider: "mock",
        createdAt: expect.any(Number),
        updatedAt: expect.any(Number),
      });
      const newest = await browser.listThreadTurns(id, { limit: 1 });
      expect(newest).toEqual({
        data: [
          {
            id: expect.any(String),
            status: "completed",
            messages: [
              { id: expect.any(String), role: "user", text: "second" },
              { id: expect.any(String), role: "assistant", text: "two" },
            ],
          },
        ],
        nextCursor: expect.any(String),
      });
      const older = await browser.listThreadTurns(id, { cursor: newest.nextCursor! });
      expect(older).toEqual({
        data: [
          {
            id: expect.any(String),
            status: "completed",
            messages: [
              { id: expect.any(String), role: "user", text: "first" },
              { id: expect.any(String), role: "assistant", text: "one" },
            ],
          },
        ],
        nextCursor: null,
      });

      await browser.renameThread(id, "SDK history");
      expect((await client.readThread(id)).name).toBe("SDK history");
      const matches = await client.listThreads({ cwd: metadata.cwd, searchTerm: "history" });
      expect(matches.data.map((entry) => entry.id)).toEqual([id]);
      const byPreview = await client.listThreads({ searchTerm: "first" });
      expect(byPreview.data.map((entry) => entry.id)).toEqual([id]);
      expect(proxy.requests).toHaveLength(3);
    } finally {
      await Promise.all([thread.close(), other.close()]);
      await proxy.close();
    }
  }, 60_000);

  it("rejects absent threads, invalid titles and unsatisfied login policy", async () => {
    const options = { baseUrl: "http://127.0.0.1:1", env: { CODEX_API_KEY: "" } };
    const { client } = createTestClient(options);
    const id = "01934821-373c-7000-8000-000000000001";
    await expect(client.readThread(id)).rejects.toThrow("not found");
    await expect(client.renameThread(id, "   ")).rejects.toThrow("empty");
    const restricted = createTestClient({
      ...options,
      configOverrides: ['forced_login_method="chatgpt"'],
    }).client;
    await expect(restricted.listThreads()).rejects.toThrow("login or policy");
  }, 30_000);

  it.each(["constructor", "environment"])(
    "uses an ephemeral %s API key without replacing a saved login",
    async (source) => {
      const authPath = path.join(process.env.CODEX_HOME!, "auth.json");
      const savedLogin = JSON.stringify({ OPENAI_API_KEY: "saved-key" });
      await writeFile(authPath, savedLogin);
      const { client } = createTestClient({
        baseUrl: "http://127.0.0.1:1",
        config: { model_provider: "openai", features: { api_key_model_discovery: false } },
        apiKey: source === "constructor" ? "fixture" : undefined,
        env: { CODEX_API_KEY: source === "environment" ? "fixture" : "" },
      });
      await expect(client.listThreads()).resolves.toEqual({ data: [], nextCursor: null });
      expect(await readFile(authPath, "utf8")).toBe(savedLogin);
    },
  );
});
