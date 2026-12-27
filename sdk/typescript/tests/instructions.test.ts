import fs from "node:fs";
import path from "node:path";

import { describe, expect, it } from "@jest/globals";
import type { Thread } from "../src/thread";
import { appServerSpy } from "./appServerSpy";
import {
  responseCompleted,
  sse,
  startResponsesTestProxy,
  type RecordedRequest,
} from "./responsesProxy";
import { createMockClient, createTestClient } from "./testCodex";

function instructions({ json }: RecordedRequest): string[] {
  return json.input
    .filter((item) => item.role === "developer")
    .flatMap((item) => item.content?.map((part) => part.text) ?? []);
}

describe("thread instructions", () => {
  it("adds developer guidance without replacing the default instructions or the prompt", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [sse(responseCompleted("first")), sse(responseCompleted("second"))],
    });
    const { client, cleanup } = createMockClient(url);
    const { args, params, restore } = appServerSpy();
    const guidance =
      'Quote "paths" like C:\\src. Escape DEL (\u007f).\nUse \u{1F539} bullets.' +
      "a".repeat(40_000);
    try {
      await client.startThread().run("first");
      await client.startThread({ developerInstructions: guidance }).run("second");

      const defaults = instructions(requests[0]!);
      const guided = instructions(requests[1]!);
      expect(defaults.includes(guidance)).toBe(false);
      expect(guided).toContain(defaults[0]);
      expect(guided.includes(guidance)).toBe(true);
      expect(args.flat().join(" ")).not.toContain("Escape DEL");
      expect(params("thread/start")[1]!.developerInstructions === guidance).toBe(true);
      expect(params("thread/start")[1]).not.toHaveProperty("baseInstructions");
      expect(params("turn/start")[1]).not.toHaveProperty("developerInstructions");
      expect(requests[1]!.json.input.at(-1)).toMatchObject({
        role: "user",
        content: [{ type: "input_text", text: "second" }],
      });
    } finally {
      restore();
      cleanup();
      await close();
    }
  }, 30_000);

  it("keeps both overrides ahead of client configuration across turns on only this thread", async () => {
    const file = path.join(process.env.CODEX_HOME!, "client.md");
    fs.writeFileSync(file, "Client base");
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: ["first", "second", "sibling", "resume"].map((id) =>
        sse(responseCompleted(id)),
      ),
    });
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      config: { developer_instructions: "Client guidance", model_instructions_file: file },
      configOverrides: [
        'developer_instructions="Raw guidance"',
        `model_instructions_file=${JSON.stringify(file)}`,
      ],
    });
    const { args, params, restore } = appServerSpy();
    const startup = { developerInstructions: "Thread guidance", baseInstructions: "Thread base" };
    const options = { ...startup, skipGitRepoCheck: true };
    const threads: Thread[] = [];
    try {
      const thread = client.startThread(options);
      threads.push(thread);
      const { events } = await thread.runStreamed("first");
      for await (const _ of events) {
        // Drain the stream before starting the next turn.
      }
      options.baseInstructions = "Changed after startup";
      await thread.run("second");
      const sibling = client.startThread();
      threads.push(sibling);
      await sibling.run("sibling");
      const resumed = client.resumeThread(sibling.id!, options);
      threads.push(resumed);
      await resumed.run("resume");

      for (const request of requests.slice(0, 2)) {
        const text = instructions(request);
        expect(text.filter((part) => part === "Thread base" || part === "Thread guidance")).toEqual(
          ["Thread base", "Thread guidance"],
        );
        expect(text).not.toContain("Client base");
        expect(text).not.toContain("Raw guidance");
      }
      for (const request of requests.slice(2)) {
        expect(instructions(request)).toEqual(
          expect.arrayContaining(["Client base", "Raw guidance"]),
        );
      }
      for (const [initial, other] of [params("thread/start"), params("thread/resume")]) {
        expect(initial).toMatchObject(startup);
        expect(other).not.toHaveProperty("developerInstructions");
        expect(other).not.toHaveProperty("baseInstructions");
      }
      expect(args.flat().join(" ")).not.toMatch(/Thread (guidance|base)/);
      expect(JSON.stringify(params("turn/start"))).not.toMatch(/Thread (guidance|base)/);
      expect(fs.readFileSync(file, "utf8")).toBe("Client base");
    } finally {
      await Promise.all(threads.map((thread) => thread.close()));
      restore();
      cleanup();
      await close();
    }
  }, 30_000);

  it("requires and uses the isolated job's own instructions even with thread defaults", async () => {
    const { url, close, requests } = await startResponsesTestProxy({
      responseBodies: [sse(responseCompleted("isolated"))],
    });
    const { client, cleanup } = createTestClient({
      baseUrl: url,
      config: { developer_instructions: "Client guidance" },
    });
    const defaults = {
      model: "fixture",
      baseInstructions: "Thread base",
      developerInstructions: "Thread guidance",
    };
    const job = { baseInstructions: "Job base", developerInstructions: "Job guidance" };
    try {
      for (const key of ["baseInstructions", "developerInstructions"]) {
        expect(() =>
          client.startThread({ ...defaults, isolatedDynamicTools: { ...job, [key]: " " } }),
        ).toThrow(key);
      }
      const thread = client.startThread({ ...defaults, isolatedDynamicTools: job });
      await thread.run("Hello", {
        tools: [
          {
            name: "lookup",
            description: "Look up a value.",
            inputSchema: { type: "object", properties: {}, additionalProperties: false },
            execute: () => "42",
          },
        ],
        signal: AbortSignal.timeout(15_000),
      });
      expect(instructions(requests[0]!)).toEqual([job.baseInstructions, job.developerInstructions]);
    } finally {
      cleanup();
      await close();
    }
  }, 30_000);

  it.each(["developerInstructions", "baseInstructions"])(
    "rejects blank or malformed %s before spawning",
    (option) => {
      const { client } = createTestClient();
      for (const text of ["", " \n", "\t\u0085\u2003\n"]) {
        expect(() => client.startThread({ [option]: text })).toThrow(
          `${option} must be a non-empty string`,
        );
      }
      for (const text of ["abc\uD800\nxyz", "abc\uDFFF\nxyz"]) {
        expect(() => client.startThread({ [option]: text })).toThrow(
          `${option} must be well-formed Unicode`,
        );
      }
    },
  );
});
