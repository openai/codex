import { describe, expect, it } from "@jest/globals";

import { runAppServerTurn } from "../src/appServer";
import { appServerOptions } from "../src/appServerOptions";
import { Codex } from "../src/index";

jest.mock("../src/appServer", () => ({ runAppServerTurn: jest.fn() }));

// Use the SDK's real input conversion and pause after the first event.
function recordingClient() {
  const inputs: unknown[] = [];
  jest
    .mocked(runAppServerTurn)
    .mockImplementation(async function* (cli, _session, _id, thread, input, turn) {
      turn.signal?.throwIfAborted();
      const { turnParams } = await appServerOptions(input, thread, turn, cli.options.env);
      inputs.push(turnParams().input);
      yield { type: "turn.started" };
      turn.signal?.throwIfAborted();
    });
  const client = new Codex({ codexPathOverride: "unused", env: {} });
  return { client, inputs };
}

function text(value: string) {
  return { type: "text", text: value, text_elements: [] };
}

describe("Thread.queueContext", () => {
  it("keeps queued text out of JSON and supports proxied threads", async () => {
    const { client, inputs } = recordingClient();
    const thread = client.startThread({ skipGitRepoCheck: true });
    const proxy = new Proxy(thread, {});
    await proxy.run("first");
    thread.queueContext("pending");
    expect(JSON.stringify(thread)).not.toContain("pending");
    await proxy.run("second");

    expect(inputs).toEqual([[text("first")], [text("pending\n\nsecond")]]);
  });

  it("claims context at first read, before async setup, even if the stream ends early", async () => {
    const { client, inputs } = recordingClient();
    const thread = client.startThread({ skipGitRepoCheck: true });
    const { events } = await thread.runStreamed(
      [
        { type: "text", text: "first" },
        { type: "local_image", path: "diagram.png" },
        { type: "text", text: "question" },
      ],
      { outputSchema: { type: "object" } },
    );
    thread.queueContext("A");
    const first = events.next();
    thread.queueContext("B");
    const second = thread.run("second");
    thread.queueContext("C");
    await Promise.all([first, second]);
    await events.return(undefined);
    await thread.run("third");

    expect(inputs).toEqual([
      [{ type: "localImage", path: "diagram.png" }, text("A\n\nfirst\n\nquestion")],
      [text("B\n\nsecond")],
      [text("C\n\nthird")],
    ]);
  });

  it("keeps pending text on the original instance through unread and pre-aborted turns", async () => {
    const { client, inputs } = recordingClient();
    const thread = client.resumeThread("same-id", { skipGitRepoCheck: true });
    thread.queueContext("pending");
    const { events } = await thread.runStreamed("unused");
    await events.return(undefined);
    const controller = new AbortController();
    controller.abort();
    await expect(thread.run("cancelled", { signal: controller.signal })).rejects.toThrow();
    await expect(
      thread.run("cancelled before setup", {
        signal: controller.signal,
        get outputSchema(): unknown {
          throw new Error("unexpected setup");
        },
      }),
    ).rejects.toMatchObject({ name: "AbortError" });
    await client.resumeThread("same-id", { skipGitRepoCheck: true }).run("other handle");
    await thread.run("next");

    expect(inputs).toEqual([[text("other handle")], [text("pending\n\nnext")]]);
  });

  it.each([false, true])(
    "uses the original signal when the MCP handler getter fails (pre-aborted: %s)",
    async (aborted) => {
      const { client, inputs } = recordingClient();
      const thread = client.startThread({ skipGitRepoCheck: true });
      thread.queueContext("private");
      const live = new AbortController().signal;
      const options = {
        toolConfirmation: { confirm: () => false },
        signal: aborted ? AbortSignal.abort() : live,
        get onMcpElicitation(): never {
          throw new Error("Handler unavailable");
        },
      };
      const { events } = await thread.runStreamed("invalid", options);
      options.signal = aborted ? live : AbortSignal.abort();
      if (aborted) await expect(events.next()).rejects.toMatchObject({ name: "AbortError" });
      else await expect(events.next()).rejects.toThrow("Handler unavailable");
      await thread.run("next");
      expect(inputs).toEqual([[text(aborted ? "private\n\nnext" : "next")]]);
    },
  );

  it.each(["run", "runStreamed"])(
    "claims queued text before reading %s setup options",
    async (method) => {
      const { client, inputs } = recordingClient();
      const thread = client.startThread({ skipGitRepoCheck: true });
      const options = {
        get outputSchema(): unknown {
          throw new Error("setup failed");
        },
      };
      thread.queueContext("private");
      if (method === "run") {
        await expect(thread.run("invalid", options)).rejects.toThrow("setup failed");
      } else {
        const { events } = await thread.runStreamed("invalid", options);
        await expect(events.next()).rejects.toThrow("setup failed");
      }
      await thread.run("next");
      expect(inputs).toEqual([[text("next")]]);
    },
  );

  it("does not send queued text on a later turn if reading the tool catalog fails", async () => {
    const { client, inputs } = recordingClient();
    const thread = client.startThread({ skipGitRepoCheck: true });
    thread.queueContext("first turn only");
    const options = {
      get tools(): never {
        throw new Error("Tool catalog unavailable");
      },
    };
    await expect(thread.run("first", options)).rejects.toThrow("Tool catalog unavailable");
    await thread.run("second");
    expect(inputs).toEqual([[text("second")]]);
  });

  it("claims queued text on the first read even if confirmation setup fails", async () => {
    const { client, inputs } = recordingClient();
    const thread = client.startThread({ skipGitRepoCheck: true });
    const options = {
      toolConfirmation: { confirm: () => false },
      get tools(): never {
        throw new Error("Tool catalog unavailable");
      },
    };
    thread.queueContext("pending");
    const unread = await thread.runStreamed("unused", options);
    await unread.events.return(undefined);
    await thread.run("first");
    thread.queueContext("private");
    const { events } = await thread.runStreamed("invalid", options);
    await expect(events.next()).rejects.toThrow("Tool catalog unavailable");
    await thread.run("next");
    expect(inputs).toEqual([[text("pending\n\nfirst")], [text("next")]]);
  });

  it.each(["run", "runStreamed"])(
    "does not retry a failed signal getter or replay queued text in %s",
    async (method) => {
      const { client, inputs } = recordingClient();
      const thread = client.startThread({ skipGitRepoCheck: true });
      thread.queueContext("private");
      let reads = 0;
      const options = {
        toolConfirmation: { confirm: () => false },
        get signal(): AbortSignal {
          if (++reads === 1) throw new Error("Signal unavailable");
          return AbortSignal.abort();
        },
      };
      if (method === "run") {
        await expect(thread.run("invalid", options)).rejects.toThrow("Signal unavailable");
      } else {
        const { events } = await thread.runStreamed("invalid", options);
        await expect(events.next()).rejects.toThrow("Signal unavailable");
      }
      expect(reads).toBe(1);
      await thread.run("next");
      expect(inputs).toEqual([[text("next")]]);
    },
  );

  it("does not replay text after setup failure or cancellation during a turn", async () => {
    const { client, inputs } = recordingClient();
    const thread = client.startThread({ skipGitRepoCheck: true });
    const tool = { name: "lookup", description: "Lookup", inputSchema: {}, execute: () => "ok" };
    thread.queueContext("before tool validation");
    await expect(thread.run("invalid tools", { tools: [tool, tool] })).rejects.toThrow(
      "Duplicate tool",
    );
    await thread.run("after invalid tools");
    thread.queueContext("discarded");
    await expect(thread.run("invalid", { outputSchema: [] })).rejects.toThrow("outputSchema");
    thread.queueContext("sent");
    const controller = new AbortController();
    const { events } = await thread.runStreamed("first", { signal: controller.signal });
    await events.next();
    controller.abort();
    await expect(events.next()).rejects.toThrow();
    await thread.run("second");

    expect(inputs).toEqual([
      [text("after invalid tools")],
      [text("sent\n\nfirst")],
      [text("second")],
    ]);
  });
});
