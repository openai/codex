import * as child_process from "node:child_process";
import { createInterface } from "node:readline";

import type { ThreadResponse } from "../src/appServerConnection";
import { CodexCli } from "../src/cli";

jest.mock("node:child_process", () => {
  const actual = jest.requireActual<typeof import("node:child_process")>("node:child_process");
  return { ...actual, spawn: jest.fn(actual.spawn) };
});

const actualChildProcess =
  jest.requireActual<typeof import("node:child_process")>("node:child_process");
const spawnMock = child_process.spawn as jest.MockedFunction<typeof actualChildProcess.spawn>;

/** Observe the real CLI process and its JSONL requests without simulating its responses. */
export function appServerSpy(atSpawn?: () => void) {
  const previousImplementation = spawnMock.getMockImplementation() ?? actualChildProcess.spawn;
  const children: child_process.ChildProcess[] = [];
  const args: string[][] = [];
  const hasApiKey: boolean[] = [];
  const cwd: (string | URL | undefined)[] = [];
  const inputs: { read: () => string; restore: () => void }[] = [];

  spawnMock.mockImplementation(((...spawnArgs: Parameters<typeof child_process.spawn>) => {
    const commandArgs = spawnArgs[1];
    args.push(Array.isArray(commandArgs) ? [...commandArgs] : []);
    const options = spawnArgs[2] as child_process.SpawnOptions | undefined;
    cwd.push(options?.cwd);
    hasApiKey.push(Boolean(options?.env?.CODEX_API_KEY));
    atSpawn?.();
    const child = previousImplementation(...spawnArgs);
    children.push(child);
    if (child.stdin) {
      const writes = jest.spyOn(child.stdin, "write");
      inputs.push({
        read: () => writes.mock.calls.map(([chunk]) => chunk).join(""),
        restore: () => writes.mockRestore(),
      });
    }
    return child;
  }) as typeof actualChildProcess.spawn);

  return {
    args,
    hasApiKey,
    cwd,
    children,
    params(
      method:
        | "remoteControl/disable"
        | "thread/start"
        | "thread/resume"
        | "thread/list"
        | "thread/archive"
        | "thread/unarchive"
        | "thread/delete"
        | "turn/start"
        | "turn/steer"
        | "account/login/start",
    ) {
      const requests = inputs.flatMap((input) => input.read().trim().split("\n"));
      return requests
        .map((line) => JSON.parse(line) as { method?: string; params: Record<string, unknown> })
        .filter((request) => request.method === method)
        .map((request) => request.params);
    },
    restore() {
      for (const input of inputs) input.restore();
      spawnMock.mockClear();
      spawnMock.mockImplementation(previousImplementation);
    },
  };
}

// Observe the settings and grants the server actually returned.
export function observeThreadSettings() {
  const replies: ThreadResponse[] = [];
  const start = CodexCli.prototype.startAppServer;
  const spy = jest.spyOn(CodexCli.prototype, "startAppServer").mockImplementation(function (
    this: CodexCli,
    ...args
  ) {
    const child = start.call(this, ...args);
    createInterface({ input: child.stdout }).on("line", (line) => {
      const reply = JSON.parse(line);
      if (reply.id === "thread/start" || reply.id === "thread/resume") {
        replies.push(reply.result);
      }
    });
    return child;
  });
  return { replies, restore: spy.mockRestore };
}
