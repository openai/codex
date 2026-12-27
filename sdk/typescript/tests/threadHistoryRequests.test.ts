import * as child_process from "node:child_process";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";

import { describe, expect, it } from "@jest/globals";

import { Codex } from "../src";

jest.mock("node:child_process", () => ({ spawn: jest.fn() }));

const spawnMock = jest.mocked(child_process.spawn);

describe("saved thread requests", () => {
  function mockHistory(visibleId: string, items: unknown[] = [], version = "0.179.0") {
    const child = Object.assign(new EventEmitter(), {
      stdin: new PassThrough(),
      stdout: new PassThrough(),
      stderr: new PassThrough(),
      kill: jest.fn(),
    });
    spawnMock.mockReturnValueOnce(child as unknown as child_process.ChildProcess);
    const methods: string[] = [];
    const results: Record<string, unknown> = {
      initialize: { userAgent: `codex_sdk_ts/${version}` },
      "config/read": { config: { forced_chatgpt_workspace_id: null } },
      "account/read": { account: { type: "chatgpt" }, requiresOpenaiAuth: true },
      "configRequirements/read": { requirements: { allowedLoginMethods: ["chatgpt"] } },
      "thread/list": { data: [{ id: visibleId }], nextCursor: null },
      "thread/turns/list": {
        data: [{ id: "turn", status: "completed", itemsView: "full", items }],
        nextCursor: null,
      },
    };
    const paramsByMethod: Record<string, unknown> = {};
    child.stdin.on("data", (chunk) => {
      const { id, method, params } = JSON.parse(chunk.toString());
      methods.push(method);
      if (method === "initialized") return;
      paramsByMethod[method] = params;
      child.stdout.write(JSON.stringify({ method: "configWarning", params: {} }) + "\n");
      const response = Buffer.from(JSON.stringify({ id, result: results[method] }) + "\n");
      const split = response.indexOf("\u2028") + 1;
      child.stdout.write(response.subarray(0, split));
      child.stdout.write(response.subarray(split));
    });
    child.stdin.on("end", () => child.emit("close", 0));
    return { methods, paramsByMethod, results };
  }

  it("allows a provider without authentication under unrelated managed requirements", async () => {
    const { results } = mockHistory("saved");
    results["account/read"] = { account: null, requiresOpenaiAuth: false };
    results["configRequirements/read"] = {
      requirements: { allowedLoginMethods: ["api", "chatgpt"], allowLoginShell: false },
    };
    const client = new Codex({ codexPathOverride: "codex", env: {} });
    await expect(client.listThreads()).resolves.toMatchObject({ data: [{ id: "saved" }] });
  });

  it.each([
    { requiresOpenaiAuth: true, allowedLoginMethods: ["api", "chatgpt"], allowLocal: true },
    { requiresOpenaiAuth: false, allowedLoginMethods: [], allowLocal: true },
    { requiresOpenaiAuth: false, allowedLoginMethods: ["api"], allowLocal: true },
    { requiresOpenaiAuth: false, allowedLoginMethods: ["api", "chatgpt"], allowLocal: false },
  ])("enforces local history restrictions %j", async ({ requiresOpenaiAuth, ...requirements }) => {
    const { methods, results } = mockHistory("saved");
    results["account/read"] = { account: null, requiresOpenaiAuth };
    results["configRequirements/read"] = { requirements };
    const client = new Codex({ codexPathOverride: "codex", env: {} });
    await expect(client.listThreads()).rejects.toThrow("login or policy");
    expect(methods).not.toContain("thread/list");
  });

  it("checks the saved workspace before using an inherited key to rename a thread", async () => {
    const client = new Codex({ codexPathOverride: "codex", env: { CODEX_API_KEY: "fixture" } });
    const { methods, results } = mockHistory("saved");
    results.getAuthStatus = { authMethod: "chatgpt", requiresOpenaiAuth: true };
    await expect(client.renameThread("saved", "new title")).rejects.toThrow("workspace login");
    expect(methods).toEqual(["initialize", "initialized", "config/read", "getAuthStatus"]);
  });

  it("keeps the saved account when a custom provider owns the inherited key", async () => {
    const client = new Codex({ codexPathOverride: "codex", env: { CODEX_API_KEY: "fixture" } });
    const { methods, results, paramsByMethod } = mockHistory("saved");
    results["config/read"] = {
      config: {
        model_provider: "custom",
        model_providers: { custom: { env_key: "CODEX_API_KEY" } },
      },
    };
    await expect(client.listThreads({ cwd: "/filter" })).resolves.toMatchObject({
      data: [{ id: "saved" }],
    });
    expect(paramsByMethod["config/read"]).toMatchObject({ cwd: process.cwd() });
    expect(methods).not.toContain("account/login/start");
  });

  it("does not submit an API key if the effective store is persistent", async () => {
    const { methods, results } = mockHistory("saved");
    results["config/read"] = { config: { cli_auth_credentials_store: "file" } };
    results["configRequirements/read"] = { requirements: null };
    const client = new Codex({ codexPathOverride: "codex", apiKey: "fixture", env: {} });
    await expect(client.listThreads()).rejects.toThrow("in-memory credential storage");
    expect(methods).not.toContain("account/login/start");
    expect(methods).not.toContain("thread/list");
  });

  it.each([null, { type: "amazonBedrock", usesCodexManagedCredentials: false }, { type: "gcp" }])(
    "honors a confirmed API key for a provider without OpenAI auth (%j)",
    async (account) => {
      const { methods, results } = mockHistory("saved");
      results["config/read"] = { config: { cli_auth_credentials_store: "ephemeral" } };
      results["configRequirements/read"] = { requirements: { allowedLoginMethods: ["api"] } };
      results["account/login/start"] = { type: "apiKey" };
      results["account/read"] = { account, requiresOpenaiAuth: false };
      const client = new Codex({ codexPathOverride: "codex", apiKey: "fixture", env: {} });
      await expect(client.listThreads()).resolves.toMatchObject({ data: [{ id: "saved" }] });
      expect(methods).toContain("account/login/start");
    },
  );

  describe.each([
    { type: "amazonBedrock", usesCodexManagedCredentials: false },
    { type: "amazonBedrock", usesCodexManagedCredentials: true },
    { type: "gcp" },
  ])("provider account %j without an SDK key", (account) => {
    const client = new Codex({ codexPathOverride: "codex", env: {} });

    function mockPolicy(login: "api" | "chatgpt") {
      const { methods, results } = mockHistory("saved");
      results["configRequirements/read"] = { requirements: { allowedLoginMethods: [login] } };
      results["account/read"] = { account, requiresOpenaiAuth: false };
      results["thread/read"] = { thread: { id: "saved" } };
      results["thread/name/set"] = {};
      return methods;
    }

    it.each([
      { method: "thread/list", run: () => client.listThreads() },
      { method: "thread/read", run: () => client.readThread("saved") },
      { method: "thread/turns/list", run: () => client.listThreadTurns("saved") },
      { method: "thread/name/set", run: () => client.renameThread("saved", "new title") },
    ])("checks the API login policy for $method", async ({ method, run }) => {
      const allowed = mockPolicy("api");
      await run();
      expect(allowed).toContain(method);
      expect(allowed).not.toContain("account/login/start");

      const denied = mockPolicy("chatgpt");
      await expect(run()).rejects.toThrow("login or policy");
      expect(denied.filter((name) => name.startsWith("thread/"))).toEqual([]);
    });
  });

  it("rejects a different login after the server confirms an API key", async () => {
    const { methods, results } = mockHistory("saved");
    results["config/read"] = { config: { cli_auth_credentials_store: "ephemeral" } };
    results["configRequirements/read"] = { requirements: null };
    results["account/login/start"] = { type: "apiKey" };
    const client = new Codex({ codexPathOverride: "codex", apiKey: "fixture", env: {} });
    await expect(client.listThreads()).rejects.toThrow("login or policy");
    expect(methods).toContain("account/login/start");
    expect(methods).not.toContain("thread/list");
  });

  it("does not trust development builds that ignore account filters", async () => {
    const { methods } = mockHistory("saved", [], "0.0.0");
    const client = new Codex({ codexPathOverride: "codex", env: {} });
    await expect(client.readThread("saved")).rejects.toThrow("Cannot verify account filtering");
    expect(methods).not.toContain("thread/read");
  });

  it("checks account visibility before sending a saved thread rename", async () => {
    const { methods, paramsByMethod } = mockHistory("other");
    const client = new Codex({ codexPathOverride: "codex", env: { CODEX_HOME: "isolated" } });
    await expect(client.renameThread("requested", "new title")).rejects.toThrow("not found");
    expect(methods).not.toContain("thread/name/set");
    expect(paramsByMethod["thread/list"]).toMatchObject({
      currentAccountOnly: true,
      includedThreadIds: ["requested"],
    });
    expect(spawnMock).toHaveBeenCalledWith(
      "codex",
      expect.arrayContaining(["app-server", "--listen", "stdio://", "--strict-config"]),
      expect.objectContaining({
        env: { CODEX_HOME: "isolated", CODEX_INTERNAL_ORIGINATOR_OVERRIDE: "codex_sdk_ts" },
      }),
    );
  });

  it("rejects unpaired surrogates before sending a search or rename", async () => {
    const client = new Codex({ codexPathOverride: "codex", env: {} });
    const search = mockHistory("saved");
    await expect(client.listThreads({ searchTerm: "\ud800" })).rejects.toThrow("Invalid Unicode");
    expect(search.methods).not.toContain("thread/list");

    const rename = mockHistory("saved");
    await expect(client.renameThread("saved", "title\udc00")).rejects.toThrow("Invalid Unicode");
    expect(rename.methods).not.toContain("thread/name/set");
  });

  it("preserves Unicode separators inside messages split across UTF-8 chunks", async () => {
    const text = "first\u2028second\u2029third";
    mockHistory("saved", [{ type: "agentMessage", id: "a", text }]);
    const client = new Codex({ codexPathOverride: "codex", env: {} });
    const page = await client.listThreadTurns("saved");
    expect(page.data[0]?.messages).toEqual([{ id: "a", role: "assistant", text }]);
  });

  it("returns visible text only and preserves the requested thread and turn page", async () => {
    const agent = { id: "a", type: "agentMessage", text: "hidden" };
    const { paramsByMethod } = mockHistory("saved", [
      { type: "userMessage", id: "image", content: [{ type: "image" }] },
      { type: "userMessage", id: "u", content: [{ type: "text", text: "question" }] },
      { type: "reasoning", text: "private" },
      { ...agent, moderation: { moderated: true } },
      { ...agent, moderation: { display: { mode: "hide" } } },
      { ...agent, moderation: { display: { mode: "block" } } },
      { ...agent, text: "answer", moderation: { display: { mode: "show" } } },
    ]);
    const client = new Codex({ codexPathOverride: "codex", env: {} });
    const options = { cursor: "opaque", sortDirection: "asc" as const, threadId: "other" };
    const page = await client.listThreadTurns("saved", options);
    expect(paramsByMethod["thread/turns/list"]).toEqual({
      threadId: "saved",
      itemsView: "full",
      sortDirection: "asc",
      cursor: "opaque",
    });
    expect(page.data[0]?.messages).toEqual([
      { id: "u", role: "user", text: "question" },
      { id: "a", role: "assistant", text: "answer" },
    ]);
  });
});
