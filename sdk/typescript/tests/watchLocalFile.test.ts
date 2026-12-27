import { EventEmitter, getEventListeners } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, it, jest } from "@jest/globals";

import { watchLocalFile, type LocalFileEvent } from "../src/index";

describe("watchLocalFile", () => {
  let directory: string;
  let target: string;
  let subscription: ReturnType<typeof watchLocalFile> | undefined;

  beforeEach(() => {
    directory = fs.mkdtempSync(path.join(os.tmpdir(), "codex-watch-"));
    target = path.join(directory, "notes.txt");
  });

  afterEach(() => {
    subscription?.close();
    subscription = undefined;
    jest.restoreAllMocks();
    fs.rmSync(directory, { recursive: true, force: true });
  });

  it("follows an atomic save by name and reports the absolute path", async () => {
    fs.writeFileSync(target, "first");
    const replacement = path.join(directory, "new.txt");
    const changed = new Promise<LocalFileEvent>((resolve, reject) => {
      subscription = watchLocalFile(path.relative(process.cwd(), target), {
        onChange: resolve,
        onError: reject,
      });
    });
    fs.writeFileSync(replacement, "second");
    fs.renameSync(replacement, target);
    await expect(changed).resolves.toEqual({
      path: target,
      type: expect.stringMatching(/^(change|rename)$/),
    });
  });

  it.each(["close", "abort", "error"])("stops delivery and cleans up on %s", (reason) => {
    const watch = jest.spyOn(fs, "watch");
    const controller = new AbortController();
    const { signal } = controller;
    if (typeof EventEmitter.addAbortListener === "function" && reason === "abort") {
      signal.addEventListener("abort", (event) => event.stopImmediatePropagation(), { once: true });
    }
    const onChange = jest.fn();
    const onError = jest.fn();
    subscription = watchLocalFile(target, { onChange, onError, signal });
    const watcher = watch.mock.results[0]!.value as fs.FSWatcher;
    const close = jest.spyOn(watcher, "close");
    const error = new Error("Watch failed");
    watcher.emit("change", "change", null);
    watcher.emit("change", "change", Buffer.from("notes.txt.bak"));
    watcher.emit("change", "change", Buffer.from("notes.txt"));
    if (reason === "abort") {
      controller.abort();
    } else if (reason === "error") {
      watcher.emit("error", error);
    } else {
      subscription.close();
    }

    expect(close).toHaveBeenCalledTimes(1);
    watcher.emit("change", "rename", Buffer.from("notes.txt"));
    expect(onChange.mock.calls).toEqual([[{ path: target, type: "change" }]]);
    expect(onError.mock.calls).toEqual(reason === "error" ? [[error]] : []);
    expect(getEventListeners(signal, "abort")).toEqual([]);
    subscription.close();
    expect(close).toHaveBeenCalledTimes(1);
  });

  it("throws before opening a watch for aborted signals or missing filenames", () => {
    const watch = jest.spyOn(fs, "watch");
    const options = { onChange: jest.fn(), onError: jest.fn() };
    const reason = new Error("Cancelled");
    expect(() => watchLocalFile(target, { ...options, signal: AbortSignal.abort(reason) })).toThrow(
      reason,
    );
    for (const invalid of ["", ".", "..", "bad\0name", directory + path.sep]) {
      expect(() => watchLocalFile(invalid, options)).toThrow(TypeError);
    }
    expect(watch).not.toHaveBeenCalled();
    expect(() => watchLocalFile(path.join(directory, "missing", "file"), options)).toThrow();
    fs.writeFileSync(target, "");
    expect(() => watchLocalFile(path.join(target, "file"), options)).toThrow();
  });
});
