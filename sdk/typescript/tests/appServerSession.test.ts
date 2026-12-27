import { expect, it } from "@jest/globals";

import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

function toolCall(name: string, args: Record<string, unknown>) {
  return sse(
    responseStarted(name),
    {
      type: "response.output_item.done",
      item: { type: "function_call", call_id: name, name, arguments: JSON.stringify(args) },
    },
    responseCompleted(name),
  );
}

const itWithBash = process.platform === "win32" ? it.skip : it;

itWithBash.each([
  "run",
  "break at turn.completed",
  "resumeThread",
  "resume by title",
  "a rejected archive",
])(
  "keeps a command available to write_stdin after %s",
  async (mode) => {
    let sessionId: number;
    function* responses() {
      yield toolCall("exec_command", {
        cmd: `bash -c 'read -r -t 15 line && printf "received:%s\\n" "$line"'`,
        tty: true,
        yield_time_ms: 250,
      });
      yield sse(
        responseStarted("waiting"),
        assistantMessage("Waiting"),
        responseCompleted("waiting"),
      );
      yield toolCall("write_stdin", {
        session_id: sessionId,
        chars: "hello\n",
        yield_time_ms: 2000,
      });
      yield sse(responseStarted("done"), assistantMessage("Done"), responseCompleted("done"));
    }
    const proxy = await startResponsesTestProxy({ responseBodies: responses() });
    const home = process.env.CODEX_HOME!;
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      inheritEnv: false,
      env: { CODEX_HOME: home, HOME: home, PATH: process.env.PATH ?? "" },
    });
    const options = {
      model: "fixture",
      sandboxMode: "read-only",
      workingDirectory: home,
      skipGitRepoCheck: true,
    } as const;
    const thread = client.startThread({
      ...options,
      threadSource: mode === "resumeThread" ? "automated_review" : undefined,
    });
    let next = thread;

    function toolOutput(callId: string) {
      const result = proxy.requests
        .at(-1)!
        .json.input.find(
          (item) => "call_id" in item && item.call_id === callId && "output" in item,
        );
      if (!result || !("output" in result) || typeof result.output !== "string") {
        throw new Error(`Missing output for ${callId}`);
      }
      return result.output;
    }

    try {
      const signal = AbortSignal.timeout(15000);
      if (mode === "break at turn.completed") {
        const { events } = await thread.runStreamed("Start the command", { signal });
        for await (const event of events) if (event.type === "turn.completed") break;
      } else {
        await thread.run("Start the command", { signal });
      }
      const started = toolOutput("exec_command");
      const session = started.match(/Process running with session ID (\d+)/);
      if (!session) throw new Error(`Expected a running command, got: ${started}`);
      sessionId = Number(session[1]);

      if (mode === "a rejected archive") {
        await expect(client.archiveThread(thread.id!.toUpperCase())).rejects.toThrow("close()");
      }
      if (mode === "resumeThread") next = client.resumeThread(thread.id!, options);
      if (mode === "resume by title") next = client.resumeThread("Start the command", options);
      await next.run("Send hello", { signal });
      // A terminal can echo the input. Only the running command can produce this reply.
      expect(toolOutput("write_stdin")).toContain("received:hello");
    } finally {
      await next.close();
      if (next !== thread) await thread.close();
      cleanup();
      await proxy.close();
    }
  },
  20000,
);

itWithBash(
  "lets another client resume after a command returns all its output",
  async () => {
    const proxy = await startResponsesTestProxy({
      responseBodies: [
        toolCall("exec_command", { cmd: "printf finished" }),
        sse(responseStarted("first"), assistantMessage("First"), responseCompleted("first")),
        sse(responseStarted("second"), assistantMessage("Second"), responseCompleted("second")),
      ],
    });
    const home = process.env.CODEX_HOME!;
    const options = {
      workingDirectory: home,
      skipGitRepoCheck: true,
      sandboxMode: "read-only",
    } as const;
    const settings = {
      baseUrl: proxy.url,
      inheritEnv: false,
      env: { CODEX_HOME: home, HOME: home, PATH: process.env.PATH ?? "" },
    };
    const first = createTestClient(settings);
    const second = createTestClient(settings);
    const thread = first.client.startThread(options);
    try {
      const signal = AbortSignal.timeout(15000);
      const { items } = await thread.run("Run a command", { signal });
      expect(items).toContainEqual(
        expect.objectContaining({ type: "command_execution", exit_code: 0 }),
      );
      const resumed = second.client.resumeThread(thread.id!, options);
      expect((await resumed.run("Continue", { signal })).finalResponse).toBe("Second");
    } finally {
      await thread.close();
      first.cleanup();
      second.cleanup();
      await proxy.close();
    }
  },
  20000,
);
