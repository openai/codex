import { execFileSync } from "node:child_process";
import { copyFile, mkdtemp, writeFile } from "node:fs/promises";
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

describe("Codex.threadTags", () => {
  it("keeps tags local to a client and looks them up by saved ID across thread handles", () => {
    const client = new Codex({ codexPathOverride: "unused" });
    const other = new Codex({ codexPathOverride: "unused" });
    const id = "123e4567-e89b-12d3-a456-426614174000";
    const secondId = "123e4567-e89b-12d3-a456-426614174001";
    const tags = ["review", "bug", "review"];
    client.threadTags.set(id, tags);
    client.threadTags.set(secondId, ["bug"]);
    tags.push("new");
    const resumed = client.resumeThread(id);
    expect(client.threadTags.get(resumed.id!)).toEqual(["review", "bug"]);
    client.threadTags.get(id).pop();
    expect(client.threadTags.find("bug")).toEqual([id, secondId]);
    expect(client.threadTags.find("Bug")).toEqual([]);
    expect(other.threadTags.get(id)).toEqual([]);

    client.threadTags.set(id.toUpperCase(), ["done"]);
    expect(client.threadTags.find("bug")).toEqual([secondId]);
    client.threadTags.set(id, []);
    expect(client.threadTags.get(id)).toEqual([]);
    expect(() => client.threadTags.set("name", ["bug"])).toThrow("UUID");
  });
});

it("runs the standalone JavaScript example without accepting piped confirmation", async () => {
  const id = "123e4567-e89b-12d3-a456-426614174000";
  const cwd = process.env.CODEX_HOME!;
  // Isolate the sample from TypeScript helpers and any previous build of the SDK.
  await copyFile("samples/thread_tags.mjs", path.join(cwd, "thread_tags.mjs"));
  await writeFile(
    path.join(cwd, "package.json"),
    JSON.stringify({ name: "@openai/codex-sdk", exports: "./stub.mjs" }),
  );
  await writeFile(
    path.join(cwd, "stub.mjs"),
    `export class Codex {
      threadTags = { set(id) { this.id = id; }, find() { return [this.id]; } };
      deleteThread() { throw new Error("Unexpected deletion"); }
    }`,
  );

  const output = execFileSync(process.execPath, ["thread_tags.mjs", id], {
    cwd,
    encoding: "utf8",
    input: id + "\n",
    timeout: 5_000,
  });
  expect(output).toContain(id);
});

describe("Codex.deleteThread", () => {
  const id = "123e4567-e89b-12d3-a456-426614174000";

  it("requires explicit confirmation and a UUID before starting a process", async () => {
    const client = new Codex({ codexPathOverride: "unused" });
    const spy = appServerSpy();
    try {
      for (const options of [
        undefined,
        {},
        { confirm: false },
        { confirm: "true" },
        Object.create({ confirm: true }),
      ]) {
        await expect(client.deleteThread(id, options as { confirm: true })).rejects.toThrow(
          "explicit confirmation",
        );
      }
      for (const invalidId of ["", "name", "--last", ` ${id}`, `${id}\n`, [id]]) {
        await expect(client.deleteThread(invalidId as string, { confirm: true })).rejects.toThrow(
          "UUID",
        );
      }
      expect(spy.args).toHaveLength(0);
    } finally {
      spy.restore();
    }
  });

  it("keeps tags and sends no deletion when App Server falls back to defaults", async () => {
    const home = process.env.CODEX_HOME!;
    await writeFile(path.join(home, "config.toml"), "model = 123\n");
    const { client, cleanup } = createTestClient({
      inheritEnv: false,
      env: { CODEX_HOME: home, HOME: home, USERPROFILE: home, PATH: process.env.PATH ?? "" },
    });
    client.threadTags.set(id, ["keep"]);
    const spy = appServerSpy();
    try {
      await expect(client.deleteThread(id, { confirm: true })).rejects.toThrow(
        /^Codex delete failed$/,
      );
      expect(spy.params("thread/delete")).toEqual([]);
      expect(client.threadTags.get(id)).toEqual(["keep"]);
    } finally {
      spy.restore();
      cleanup();
    }
  });

  it("redacts sensitive arguments when Node rejects them before launch", async () => {
    const client = new Codex({
      codexPathOverride: "unused",
      env: { CODEX_HOME: process.env.CODEX_HOME! },
      configOverrides: ["custom=sensitive\0invalid"],
    });

    await expect(client.deleteThread(id, { confirm: true })).rejects.toThrow(
      /^Codex delete failed \(ERR_INVALID_ARG_VALUE\)$/,
    );
  });

  it("deletes only the confirmed saved thread and clears its tags only on success", async () => {
    const home = await mkdtemp(path.join(process.env.CODEX_HOME!, "delete-"));
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [
        sse(responseStarted(), assistantMessage("First"), responseCompleted()),
        sse(responseStarted(), assistantMessage("Second"), responseCompleted()),
      ],
    });
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      apiKey: "test-key",
      inheritEnv: false,
      env: {
        CODEX_HOME: home,
        CODEX_SQLITE_HOME: home,
        HOME: home,
        USERPROFILE: home,
        PATH: process.env.PATH ?? "",
      },
    });
    try {
      const first = client.startThread();
      const second = client.startThread();
      await first.run("One");
      await second.run("Two");
      client.threadTags.set(first.id!, ["private"]);
      client.threadTags.set(second.id!, ["private"]);

      await client.archiveThread(first.id!);
      expect(client.threadTags.get(first.id!)).toEqual(["private"]);
      await client.unarchiveThread(first.id!);
      expect(client.threadTags.find("private")).toEqual([first.id, second.id]);

      const spy = appServerSpy();
      try {
        await client.deleteThread(first.id!, { confirm: true });
        expect(spy.params("thread/delete")).toEqual([{ threadId: first.id }]);
        expect(spy.params("account/login/start")).toEqual([{ type: "apiKey", apiKey: "test-key" }]);
        expect(spy.params("thread/start")).toEqual([]);
        expect(spy.params("thread/resume")).toEqual([]);
        expect(spy.params("turn/start")).toEqual([]);
      } finally {
        spy.restore();
      }
      expect(client.threadTags.find("private")).toEqual([second.id]);

      client.threadTags.set(first.id!, ["stale"]);
      await expect(client.deleteThread(first.id!, { confirm: true })).rejects.toThrow(
        /^Codex delete failed$/,
      );
      expect(client.threadTags.get(first.id!)).toEqual(["stale"]);
      await client.deleteThread(second.id!, { confirm: true });
      expect(requests).toHaveLength(2);
    } finally {
      cleanup();
      await close();
    }
  }, 30_000);
});
