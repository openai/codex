import fs from "node:fs";
import path from "node:path";

import type { FileUpdateChange } from "./items";
import type { RunResult } from "./thread";

/** A net change in a selected file. Null means the file was absent. */
export type FileCheckpointChange =
  | { path: string; conflict: true }
  | { path: string; conflict: false; before: Uint8Array | null; after: Uint8Array | null };

export type FileCheckpoint = {
  /** Inspect remaining changes without writing. Byte arrays are independent copies. */
  preview(): FileCheckpointChange[];
  /** Recheck each file and restore only those that still match the completed turn. */
  restore(): { restored: string[]; conflicts: string[] };
};

type Snapshot = {
  spelling: string;
  bytes: Buffer;
  mode: number;
  version: string;
} | null;

type NameSemantics = { ignoresCase: boolean; normalizes: boolean };

// Learn from selected, single-link files in this directory. Temporary files
// and deletions may have no surviving identity to query after the turn.
function observeName(file: string, stat: fs.BigIntStats, names: NameSemantics) {
  const name = path.basename(file);
  function isAlias(alternate: string) {
    if (alternate === name) return false;
    try {
      const alias = fs.lstatSync(path.join(path.dirname(file), alternate), {
        bigint: true,
        throwIfNoEntry: false,
      });
      return alias?.dev === stat.dev && alias.ino === stat.ino;
    } catch {
      // A normalized spelling may exceed the filesystem's name length limit.
      return false;
    }
  }

  if (!names.ignoresCase) {
    // Prefer an ASCII probe. Skip expansions such as ß -> SS.
    const flip = (c: string) => {
      const alternate = c === c.toLowerCase() ? c.toUpperCase() : c.toLowerCase();
      return sameIgnoringCase(c, alternate) ? alternate : c;
    };
    names.ignoresCase =
      isAlias(name.replace(/[A-Za-z]/, flip)) || isAlias(name.replace(/\p{Cased}/gu, flip));
  }
  names.normalizes ||= isAlias(name.normalize("NFD")) || isAlias(name.normalize("NFC"));
}

// Use Unicode simple case folding so a single letter cannot expand into two.
function sameIgnoringCase(a: string, b: string) {
  return new RegExp("^" + a.replace(/[.*+?^${}()|[\]\\]/g, "\\$&") + "$", "iu").test(b);
}

function version(stat: fs.BigIntStats): string {
  return `${stat.dev}:${stat.ino}:${stat.ctimeNs}`;
}

function directoryId(directory: string): string {
  const stat = fs.lstatSync(directory, { bigint: true });
  if (!stat.isDirectory()) {
    throw new Error("Checkpoint paths must be inside existing, non-symlink directories");
  }
  return `${stat.dev}:${stat.ino}:${stat.birthtimeNs}`;
}

function isDirectChild(name: string) {
  return !(
    !name ||
    name === "." ||
    name === ".." ||
    /[\\/:]/.test(name) ||
    (process.platform === "win32" && /[. ]$|^(con|prn|aux|nul|com[1-9]|lpt[1-9])(\.|$)/i.test(name))
  );
}

// Node does not expose portable directory-relative filesystem operations.
// No directory component below the app-controlled root may be agent-writable.
function track(
  root: string,
  name: string,
  checkRoot: () => void,
  names: NameSemantics,
  initialListing: Listing,
) {
  if (!isDirectChild(name)) {
    throw new Error(`Expected a file name directly under the workspace: ${name}`);
  }
  const file = path.join(root, name);

  function read(listing: Listing, initial = false): Snapshot {
    checkRoot();
    const stat = fs.lstatSync(file, { bigint: true, throwIfNoEntry: false });
    if (!stat) return null;
    if (!stat.isFile() || stat.nlink !== 1n || stat.size > 8n * 1024n * 1024n) {
      throw new Error(`Expected a regular file with one link and at most 8 MiB: ${name}`);
    }
    if (process.geteuid && stat.uid !== BigInt(process.geteuid())) {
      throw new Error(`Expected a file owned by the current user: ${name}`);
    }
    // O_NOFOLLOW is unavailable on Windows. Always check the opened file's
    // identity before reading, including when the final component changed.
    const { O_RDONLY, O_NOFOLLOW, O_NONBLOCK } = fs.constants;
    const fd = fs.openSync(file, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
    try {
      const opened = fs.fstatSync(fd, { bigint: true });
      if (version(opened) !== version(stat)) {
        throw new Error("Checkpoint file changed during open");
      }
      if (initial) observeName(file, stat, names);
      return {
        spelling: listing(name, stat),
        bytes: fs.readFileSync(fd),
        mode: Number(stat.mode & 0o777n),
        version: version(stat),
      };
    } finally {
      fs.closeSync(fd);
    }
  }

  // Reject unsafe selections up front. After the turn a missing parent, symlink,
  // oversized file or other read failure must leave this path alone.
  const before = read(initialListing, true);
  let ambiguous = false;
  function inspect(listing: Listing): Snapshot | undefined {
    if (ambiguous) return undefined;
    try {
      return read(listing);
    } catch {
      return undefined;
    }
  }
  function matchesMissing(candidate: string) {
    const equivalent = (a: string, b: string) =>
      a === b || (names.ignoresCase && sameIgnoringCase(a, b));
    if (equivalent(name, candidate)) return true;
    if (!equivalent(name.normalize("NFD"), candidate.normalize("NFD"))) return false;
    // Some names have no alternate NFC/NFD spelling to probe before deletion.
    // Surface a conflict rather than guessing whether this was the same file.
    if (!names.normalizes && (!before || name.normalize("NFD") !== name.normalize("NFC"))) {
      return false;
    }
    if (!names.normalizes) ambiguous = true;
    return true;
  }
  return {
    file,
    name,
    before,
    inspect,
    matchesMissing,
    last: undefined as FileUpdateChange | undefined,
  };
}

type Entry = ReturnType<typeof track>;

// Resolve actual spellings once per operation, including after a turn.
// Opening the selected path alone would miss case-only replacements.
function directoryListing(root: string) {
  let listing: Set<string> | undefined;
  return (name: string, stat: fs.BigIntStats) => {
    listing ??= new Set(fs.readdirSync(root));
    if (listing.has(name)) return name;
    for (const candidate of listing) {
      if (
        !isDirectChild(candidate) ||
        !sameIgnoringCase(candidate.normalize("NFD"), name.normalize("NFD"))
      ) {
        continue;
      }
      const alias = fs.lstatSync(path.join(root, candidate), { bigint: true });
      if (version(alias) === version(stat)) return candidate;
    }
    throw new Error(`Cannot verify checkpoint filename: ${name}`);
  };
}

type Listing = ReturnType<typeof directoryListing>;

function indexFiles(root: string, selected: Entry[], checkRoot: () => void, names: NameSemantics) {
  // Compare metadata only. Never follow links or open a name from an event.
  // Even an unsafe addition (e.g. an oversized file) needs a conflict.
  function identify(name: string, selectedFile = false) {
    try {
      checkRoot();
      const file = path.join(root, name);
      const stat = fs.lstatSync(file, { bigint: true, throwIfNoEntry: false });
      if (selectedFile && stat?.isFile() && stat.nlink === 1n) observeName(file, stat, names);
      return stat && version(stat);
    } catch {
      return undefined;
    }
  }

  const byName = new Map<string, Entry>();
  const previous = new Map<string, Entry>();
  const current = new Map<string, Entry>();
  const missing: Entry[] = [];
  for (const entry of selected) {
    const { name, before } = entry;
    const id = identify(name, !before);
    // Keep the first selected spelling, including for newly created files.
    const first = (before ? previous.get(before.version) : id && current.get(id)) || entry;
    // Transient selections have no identity. Let all their spellings resolve
    // to the same first match after the directory probes have completed.
    if (before || id) byName.set(name, first);
    if (before) previous.set(before.version, first);
    if (id) current.set(id, first);
    else missing.push(first);
  }

  return (name: string) => {
    if (!isDirectChild(name)) return undefined;
    const exact = byName.get(name);
    if (exact) return exact;
    const id = identify(name);
    return id ? current.get(id) : missing.find((entry) => entry.matchesMissing(name));
  };
}

function sameContents(a: Snapshot, b: Snapshot): boolean {
  return a && b
    ? a.spelling === b.spelling && a.mode === b.mode && a.bytes.equals(b.bytes)
    : a === b;
}

function replaceBytes(fd: number, bytes: Buffer) {
  let offset = 0;
  while (offset < bytes.length) {
    const written = fs.writeSync(fd, bytes, offset, bytes.length - offset, offset);
    if (!written) throw new Error("Incomplete checkpoint write");
    offset += written;
  }
  fs.ftruncateSync(fd, bytes.length);
}

// Never put original bytes in a temporary file under a different access policy.
function restoreFile(file: string, before: Snapshot, after: Snapshot) {
  if (!before) {
    fs.unlinkSync(file);
    return true;
  }

  const { O_RDWR, O_NOFOLLOW, O_NONBLOCK } = fs.constants;
  let fd: number;
  try {
    fd = fs.openSync(file, after ? O_RDWR | O_NOFOLLOW | O_NONBLOCK : "wx", 0o600);
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code && ["EEXIST", "ENOENT", "ELOOP", "EISDIR", "EACCES", "EPERM"].includes(code)) {
      return false;
    }
    throw error;
  }
  try {
    const opened = fs.fstatSync(fd, { bigint: true });
    if (!opened.isFile() || opened.nlink !== 1n) return false;
    if (
      after &&
      (version(opened) !== after.version ||
        opened.size !== BigInt(after.bytes.length) ||
        !fs.readFileSync(fd).equals(after.bytes))
    ) {
      return false;
    }

    try {
      fs.fchmodSync(fd, before.mode & 0o700);
      replaceBytes(fd, before.bytes);
    } catch (error) {
      try {
        if (after) {
          replaceBytes(fd, after.bytes);
          fs.fchmodSync(fd, after.mode);
          // Our rollback changed ctime. Keep this checkpoint retryable while
          // continuing to reject replacements and subsequent user edits.
          after.version = version(fs.fstatSync(fd, { bigint: true }));
        } else {
          const current = fs.lstatSync(file, { bigint: true });
          if (current.dev === opened.dev && current.ino === opened.ino) fs.unlinkSync(file);
        }
      } catch (rollback) {
        throw new AggregateError([error, rollback], "Checkpoint restore and rollback failed");
      }
      throw error;
    }
    return true;
  } finally {
    fs.closeSync(fd);
  }
}

/**
 * Snapshot direct children of a fixed app-owned directory around one local
 * thread.run(). The app must prevent replacement of that directory or its
 * ancestors and exclude other writers during the turn and each operation.
 * Stop all tools before restoring. Writes are in place and non-atomic.
 */
export async function runWithFileCheckpoint(
  options: { workingDirectory: string; paths: readonly string[] },
  run: () => Promise<RunResult>,
): Promise<{ turn: RunResult; checkpoint: FileCheckpoint }> {
  const workspace = path.resolve(options.workingDirectory);
  const id = directoryId(workspace);
  const root = fs.realpathSync.native(workspace);
  function checkRoot() {
    if (directoryId(workspace) !== id || fs.realpathSync.native(workspace) !== root) {
      throw new Error("Checkpoint workspace moved");
    }
  }
  function isWorkspace(parent: string) {
    if (parent === root || parent === workspace) return true;
    // An event can use a different case or normalization for the workspace.
    // Verify the directory itself before matching any selected file.
    if (
      ![root, workspace].some((p) => sameIgnoringCase(p.normalize("NFD"), parent.normalize("NFD")))
    ) {
      return false;
    }
    try {
      return directoryId(parent) === id;
    } catch {
      return false;
    }
  }
  const names = { ignoresCase: false, normalizes: false };
  const initialListing = directoryListing(root);
  const selected = Array.from(new Set(options.paths), (name) =>
    track(root, name, checkRoot, names, initialListing),
  );

  const turn = await run();
  const finalListing = directoryListing(root);
  const lookup = indexFiles(root, selected, checkRoot, names);
  // Older CLIs may report only an update to a now missing move source.
  // Avoid restoring just one side if a later edit also names its destination.
  let unsafeToRestore = false;
  for (const item of turn.items) {
    if (item.type !== "file_change") continue;
    // A failed patch can leave an earlier write or move applied.
    if (item.status !== "completed") {
      unsafeToRestore = true;
      continue;
    }
    for (const change of item.changes) {
      // Event paths only select entries. Never open a path supplied by an event.
      if (change.path_uri && !change.path_uri.startsWith("env://local/")) continue;
      if (change.move_path_uri) unsafeToRestore = true;
      const candidate = path.resolve(root, change.path);
      const parent = path.dirname(candidate);
      const entry = isWorkspace(parent) ? lookup(path.basename(candidate)) : undefined;
      if (!entry) {
        // A legacy update could move an unselected draft over a selected
        // target. We cannot inspect the source or infer the destination.
        if (change.kind === "update" && !change.path_uri) unsafeToRestore = true;
        continue;
      }
      // An add and delete can use different spellings. No identity survives
      // to link them, but an absent file at both ends has nothing to restore.
      if (
        change.kind === "delete" &&
        !entry.before &&
        !entry.last &&
        entry.inspect(finalListing) === null
      ) {
        continue;
      }
      // Add File may overwrite a draft. After an update it could instead
      // recreate a move source whose destination the CLI did not report.
      const present = entry.last ? entry.last.kind !== "delete" : entry.before !== null;
      if (change.kind === "add" ? entry.last?.kind === "update" : !present) unsafeToRestore = true;
      entry.last = change;
    }
  }

  const pending = new Map<
    string,
    { preview(listing: Listing): FileCheckpointChange; restore(listing: Listing): boolean }
  >();
  for (const { name, file, before, inspect, last } of selected) {
    if (!last) continue;
    const result = inspect(finalListing);
    // A different directory entry is a rename, even if both names still
    // resolve to the same bytes. Never claim to undo a rename in place.
    const after = before && result && before.spelling !== result.spelling ? undefined : result;
    // Likewise when only the add matched. A missing update can still be a move.
    if (last.kind === "add" && !before && after === null) continue;
    // A legacy move source may now be a directory or link. The destination
    // could hold the only surviving draft, even if it was a reported add.
    if (after === undefined && last.kind === "update" && !last.path_uri) unsafeToRestore = true;
    if (after !== undefined && (last.kind === "delete") !== (after === null))
      unsafeToRestore = true;
    if (after !== undefined && sameContents(before, after)) continue;

    function matches(saved: Snapshot, listing: Listing): boolean {
      if (unsafeToRestore) return false;
      const current = inspect(listing);
      return (
        current !== undefined && current?.version === saved?.version && sameContents(current, saved)
      );
    }

    pending.set(name, {
      preview(listing) {
        if (after === undefined || !matches(after, listing)) return { path: name, conflict: true };
        return {
          path: name,
          conflict: false,
          before: before ? Uint8Array.from(before.bytes) : null,
          after: after ? Uint8Array.from(after.bytes) : null,
        };
      },
      restore(listing) {
        if (after === undefined || !matches(after, listing)) return false;
        const target = before && !after ? path.join(root, before.spelling) : file;
        return restoreFile(target, before, after);
      },
    });
  }

  const checkpoint: FileCheckpoint = {
    preview() {
      const listing = directoryListing(root);
      return Array.from(pending.values(), (entry) => entry.preview(listing));
    },
    restore() {
      const listing = directoryListing(root);
      const restored: string[] = [];
      const conflicts: string[] = [];
      for (const [name, entry] of pending) {
        if (entry.restore(listing)) {
          pending.delete(name);
          restored.push(name);
        } else {
          conflicts.push(name);
        }
      }
      return { restored, conflicts };
    },
  };
  return { turn, checkpoint };
}
