import { mkdir, realpath, symlink, writeFile } from "node:fs/promises";
import path from "node:path";
import { expect, it, jest } from "@jest/globals";
import type { Thread, UserInputHandler } from "../src";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

const question = {
  id: "color",
  header: "Palette",
  question: "Which color?",
  options: [
    { label: "Red", description: "A warm color" },
    { label: "Blue", description: "A cool color" },
  ],
};
const ask = sse(
  responseStarted("ask"),
  {
    type: "response.output_item.done",
    item: {
      type: "function_call",
      name: "request_user_input",
      call_id: "palette",
      arguments: JSON.stringify({ questions: [question] }),
    },
  },
  responseCompleted("ask"),
);
const done = sse(responseStarted("done"), assistantMessage("Done"), responseCompleted("done"));

it("returns a selection and a write-in to the model, opting in separately on resume", async () => {
  const proxy = await startResponsesTestProxy({
    responseBodies: [ask, done, ask, done, ask, done],
  });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const threads: Thread[] = [];
  function latestOutput() {
    const outputs = proxy.requests
      .at(-1)!
      .json.input.filter((item) => "type" in item && item.type === "function_call_output");
    const output = outputs.at(-1);
    expect(output).toMatchObject({ call_id: "palette", output: expect.any(String) });
    if (!output || !("output" in output) || typeof output.output !== "string") {
      throw new Error("Expected tool output");
    }
    return output.output;
  }
  try {
    const signal = AbortSignal.timeout(20000);
    const thread = client.startThread({ model: "fixture" });
    threads.push(thread);
    const select = jest.fn<UserInputHandler>(({ questions }) => {
      const color = questions[0]!;
      return { [color.id]: color.options![1]!.label };
    });
    const first = await thread.run("Pick a color", { onUserInput: select, signal });
    expect(first.finalResponse).toBe("Done");
    expect(select.mock.calls[0]![0]).toMatchObject({
      threadId: thread.id,
      turnId: expect.any(String),
      itemId: "palette",
      isBlocking: false,
      questions: [{ ...question, isOther: true, isSecret: false }],
    });
    expect(JSON.parse(latestOutput())).toEqual({ answers: { color: { answers: ["Blue"] } } });

    const resumed = client.resumeThread(thread.id!);
    threads.push(resumed);
    const writeIn = jest.fn<UserInputHandler>(async () => ({ color: "Forest green" }));
    const { events } = await resumed.runStreamed("Choose again", { onUserInput: writeIn, signal });
    const received = [];
    for await (const event of events) received.push(event.type);
    expect(received.at(-1)).toBe("turn.completed");
    expect(JSON.parse(latestOutput())).toEqual({
      answers: { color: { answers: ["Forest green"] } },
    });

    // A retained Code Mode server keeps the previous turn's feature setting.
    await resumed.close();
    await resumed.run("Continue without questions", { signal });
    expect(latestOutput()).toContain("unavailable in Default mode");
    expect(select).toHaveBeenCalledTimes(1);
    expect(writeIn).toHaveBeenCalledTimes(1);
  } finally {
    await Promise.all(threads.map((thread) => thread.close()));
    cleanup();
    await proxy.close();
  }
}, 25000);

it("respects a trusted project's disable on start and resume from another directory", async () => {
  const home = await realpath(process.env.CODEX_HOME!);
  const workingDirectory = path.join(home, "project");
  await mkdir(path.join(workingDirectory, ".git"), { recursive: true });
  await writeFile(path.join(workingDirectory, ".git", "HEAD"), "ref: refs/heads/main\n");
  await mkdir(path.join(workingDirectory, ".codex"));
  await writeFile(
    path.join(workingDirectory, ".codex", "config.toml"),
    "[features]\ndefault_mode_request_user_input=false\n",
  );
  await writeFile(
    path.join(home, "config.toml"),
    `[projects.${JSON.stringify(workingDirectory)}]\ntrust_level="trusted"\n`,
  );
  const proxy = await startResponsesTestProxy({ responseBodies: [ask, done, ask, done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const threads: Thread[] = [];
  try {
    const onUserInput = jest.fn<UserInputHandler>(() => ({ color: "Blue" }));
    const options = { onUserInput, signal: AbortSignal.timeout(20000) };
    const thread = client.startThread({ workingDirectory, model: "fixture" });
    threads.push(thread);
    await thread.run("Pick a color", options);
    const resumed = client.resumeThread(thread.id!);
    threads.push(resumed);
    await resumed.run("Choose again", options);
    expect(onUserInput).not.toHaveBeenCalled();
    expect(proxy.requests[1]!.body).toContain("unavailable in Default mode");
    expect(proxy.requests).toHaveLength(4);
  } finally {
    await Promise.all(threads.map((thread) => thread.close()));
    cleanup();
    await proxy.close();
  }
}, 25000);

it("checks the saved link's project before enabling questions on resume", async () => {
  const home = await realpath(process.env.CODEX_HOME!);
  const project = path.join(home, "trusted");
  const target = path.join(home, "target");
  const link = path.join(project, "nested", "link");
  await mkdir(path.dirname(link), { recursive: true });
  await mkdir(path.join(project, ".git"));
  await writeFile(path.join(project, ".git", "HEAD"), "ref: refs/heads/main\n");
  await mkdir(target);
  await symlink(target, link, "junction");
  await writeFile(
    path.join(home, "config.toml"),
    `[projects.${JSON.stringify(project)}]\ntrust_level="trusted"\n`,
  );
  const proxy = await startResponsesTestProxy({ responseBodies: [done, ask, done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const options = { skipGitRepoCheck: true, workingDirectory: link, model: "fixture" };
  const thread = client.startThread(options);
  const threads = [thread];
  try {
    const signal = AbortSignal.timeout(20000);
    await thread.run("Start", { signal });
    await mkdir(path.join(project, ".codex"));
    await writeFile(
      path.join(project, ".codex", "config.toml"),
      "[features]\ndefault_mode_request_user_input=false\n",
    );
    const onUserInput = jest.fn(() => ({ color: "Blue" }));
    const implicit = client.resumeThread(thread.id!, { skipGitRepoCheck: true });
    threads.push(implicit);
    await expect(implicit.run("Pick a color", { signal, onUserInput })).rejects.toThrow(
      /workingDirectory/,
    );
    expect(proxy.requests).toHaveLength(1);
    const explicit = client.resumeThread(thread.id!, options);
    threads.push(explicit);
    await explicit.run("Pick a color", { signal, onUserInput });
    expect(onUserInput).not.toHaveBeenCalled();
    expect(proxy.requests.at(-1)!.body).toContain("unavailable in Default mode");
  } finally {
    await Promise.all(threads.map((thread) => thread.close()));
    cleanup();
    await proxy.close();
  }
}, 25000);

it("interrupts a pending question without returning a late answer", async () => {
  const proxy = await startResponsesTestProxy({ responseBodies: [ask, done] });
  const { client, cleanup } = createTestClient({ baseUrl: proxy.url });
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), 10000);
  try {
    let pending: AbortSignal | undefined;
    const turn = client.startThread({ model: "fixture" }).run("Pick a color", {
      signal: controller.signal,
      onUserInput(_, signal) {
        pending = signal;
        return new Promise((resolve) => {
          signal.addEventListener("abort", () => resolve({ color: "Blue" }), { once: true });
          controller.abort();
        });
      },
    });
    await expect(turn).rejects.toMatchObject({ name: "AbortError" });
    expect(pending?.aborted).toBe(true);
    expect(proxy.requests).toHaveLength(1);
  } finally {
    clearTimeout(timeout);
    cleanup();
    await proxy.close();
  }
}, 15000);
