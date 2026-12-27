import { type BigIntStats, constants, promises as fs } from "node:fs";
import path from "node:path";

export type ReadLocalFileOptions = {
  /** Absolute path of the app-controlled workspace to allow for this read. */
  root: string;
  /** Reject larger files instead of returning partial content. */
  maxBytes: number;
  /** Omit for raw bytes. UTF-8 decoding rejects malformed input. */
  encoding?: "utf8";
};

/**
 * Read a regular file relative to a trusted local workspace, using the host
 * process's permissions. This does not apply a thread's sandbox policy.
 */
export function readLocalFile(
  relativePath: string,
  options: ReadLocalFileOptions & { encoding: "utf8" },
): Promise<string>;
export function readLocalFile(
  relativePath: string,
  options: ReadLocalFileOptions & { encoding?: undefined },
): Promise<Uint8Array>;
export function readLocalFile(
  relativePath: string,
  options: ReadLocalFileOptions,
): Promise<Uint8Array | string>;
export async function readLocalFile(
  relativePath: string,
  { root, maxBytes, encoding }: ReadLocalFileOptions,
): Promise<Uint8Array | string> {
  if (!Number.isSafeInteger(maxBytes) || maxBytes < 0) {
    throw new RangeError("maxBytes must be a non-negative safe integer");
  }
  if (encoding !== undefined && encoding !== "utf8") {
    throw new TypeError("Only utf8 decoding is supported");
  }
  // A Windows root like `\workspace` still depends on the current drive.
  if (
    !path.isAbsolute(root) ||
    (process.platform === "win32" && path.parse(root).root.length === 1)
  ) {
    throw new Error("root must be an absolute path");
  }
  if (
    !relativePath ||
    path.win32.isAbsolute(relativePath) ||
    relativePath.includes(":") ||
    relativePath.split(/[\\/]/).includes("..")
  ) {
    throw new Error("Expected a relative file path without parent references");
  }

  const absoluteRoot = path.resolve(root);
  const directory = await fs.lstat(absoluteRoot, { bigint: true });
  if (!directory.isDirectory()) {
    throw new Error("root must be a directory and cannot be a symbolic link");
  }
  const resolvedRoot = await fs.realpath(absoluteRoot);
  const filePath = path.resolve(resolvedRoot, relativePath);
  const before = await inspectFile(resolvedRoot, directory, filePath);
  if (before.size > maxBytes) {
    throw new RangeError("File exceeds maxBytes");
  }

  // Let open enforce host permissions. Where supported, don't follow a
  // replacement symlink or wait for a writer if a FIFO replaces the file.
  const file = await fs.open(
    filePath,
    constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK,
  );
  try {
    const opened = await file.stat({ bigint: true });
    const after = await inspectFile(resolvedRoot, directory, filePath);
    if (
      !opened.isFile() ||
      opened.nlink !== 1n ||
      !sameFile(opened, before) ||
      !sameFile(opened, after) ||
      opened.size !== before.size
    ) {
      throw new Error("File changed while opening");
    }

    // Keep the read itself bounded even if the file grows after stat.
    const bytes = new Uint8Array(Number(opened.size));
    let offset = 0;
    while (offset < bytes.length) {
      const { bytesRead } = await file.read(bytes, offset, bytes.length - offset);
      if (bytesRead === 0) {
        throw new Error("File changed while reading");
      }
      offset += bytesRead;
    }
    const end = await file.stat({ bigint: true });
    if (end.size !== opened.size || end.mtimeNs !== opened.mtimeNs) {
      throw new Error("File changed while reading");
    }
    return encoding === "utf8" ? new TextDecoder("utf-8", { fatal: true }).decode(bytes) : bytes;
  } finally {
    await file.close();
  }
}

function sameFile(a: BigIntStats, b: BigIntStats): boolean {
  return a.dev === b.dev && a.ino === b.ino;
}

async function inspectFile(root: string, directory: BigIntStats, filePath: string) {
  let current = root;
  let info = await fs.lstat(current, { bigint: true });
  if (!sameFile(directory, info)) {
    throw new Error("Workspace directory changed");
  }

  // Check each component without following links. Resolving the whole path
  // first could reveal whether a target outside the workspace exists.
  for (const component of path.relative(root, filePath).split(path.sep)) {
    current = path.join(current, component);
    info = await fs.lstat(current, { bigint: true });
    if (info.isSymbolicLink()) {
      throw new Error("File path must not contain symbolic links");
    }
  }
  if ((await fs.realpath(filePath)) !== filePath) {
    throw new Error("File path must not contain aliases");
  }
  if (!info.isFile() || info.nlink !== 1n) {
    throw new Error("Expected a regular file with a single hard link");
  }
  return info;
}
