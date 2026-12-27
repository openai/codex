import { EventEmitter } from "node:events";
import { watch } from "node:fs";
import path from "node:path";

/** A best-effort notification for a single path on the SDK host. */
export type LocalFileEvent = {
  /** Absolute path resolved when the watch started. */
  path: string;
  /** Native fs.watch hint. A rename can also indicate creation, replacement or deletion. */
  type: "change" | "rename";
};

export type LocalFileWatchOptions = {
  onChange: (event: LocalFileEvent) => void;
  /** Called after the watch stops on a filesystem error. Setup errors throw synchronously. */
  onError: (error: Error) => void;
  /** Aborting closes the watch. An already aborted signal throws before setup. */
  signal?: AbortSignal;
};

/**
 * Watch one exact filename in an existing local directory, even across file
 * replacements. Relative paths use the Node process's working directory.
 */
export function watchLocalFile(
  filePath: string,
  { onChange, onError, signal }: LocalFileWatchOptions,
): { close(): void } {
  signal?.throwIfAborted();
  const name = path.basename(filePath);
  if (
    !name ||
    filePath.includes("\0") ||
    name === "." ||
    name === ".." ||
    filePath.endsWith(path.sep) ||
    filePath.endsWith("/")
  ) {
    throw new TypeError("Expected a file path with a filename");
  }
  const absolutePath = path.resolve(filePath);
  const filename = Buffer.from(name);
  let closed = false;
  let abortListener: Disposable | undefined;

  // Watch the parent so replacing the file doesn't leave us watching an old inode.
  // The trailing separator requires the parent to be a directory.
  const parent = path.join(path.dirname(absolutePath), path.sep);
  const watcher = watch(parent, { encoding: "buffer" }, (type, changed) => {
    if (signal?.aborted) {
      close();
    } else if (!closed && changed?.equals(filename)) {
      onChange({ type, path: absolutePath });
    }
  });

  function close() {
    if (!closed) {
      closed = true;
      if (abortListener) {
        abortListener[Symbol.dispose]();
      } else {
        signal?.removeEventListener("abort", close);
      }
      watcher.close();
    }
  }

  watcher.on("error", (error) => {
    if (!closed) {
      close();
      onError(error);
    }
  });
  if (signal) {
    // Resist stopImmediatePropagation() from other users of a shared signal.
    // Node versions before 18.18 and 20.5 only support ordinary abort listeners.
    if (typeof EventEmitter.addAbortListener === "function") {
      abortListener = EventEmitter.addAbortListener(signal, close);
    } else {
      signal.addEventListener("abort", close, { once: true });
    }
  }
  return { close };
}
