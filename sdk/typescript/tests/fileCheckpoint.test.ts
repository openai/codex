import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { afterEach, beforeEach, expect, it, jest } from "@jest/globals";

import { runWithFileCheckpoint, type FileChangeItem, type RunResult } from "../src/index";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createMockClient } from "./testCodex";

let workingDirectory: string;
const file = (name: string) => path.join(workingDirectory, name);
const bytes = (text: string) => new TextEncoder().encode(text);

beforeEach(() => {
  workingDirectory = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "checkpoint-")));
});

afterEach(() => fs.rmSync(workingDirectory, { recursive: true, force: true }));

function turn(...changes: FileChangeItem["changes"]): RunResult {
  return {
    items: [{ type: "file_change", id: "patch", status: "completed", changes }],
    finalResponse: "done",
    usage: null,
  };
}

it("previews and restores net edits to selected files from a local Codex turn", async () => {
  fs.writeFileSync(file("draft"), "unsaved\n");
  fs.writeFileSync(file("obsolete"), "keep\n");
  fs.writeFileSync(file("replace"), "old\n");
  const patch = `*** Begin Patch
*** Update File: draft
@@
-unsaved
+edited
*** Delete File: obsolete
*** Add File: new
+hello
*** Add File: replace
+new
*** Add File: other
+leave
*** End Patch`;
  const { url, close } = await startResponsesTestProxy({
    responseBodies: [
      sse(
        responseStarted(),
        {
          type: "response.output_item.done",
          item: { type: "custom_tool_call", name: "apply_patch", call_id: "patch", input: patch },
        },
        responseCompleted(),
      ),
      sse(responseStarted(), assistantMessage("done"), responseCompleted()),
    ],
  });
  const { client, cleanup } = createMockClient(url);
  try {
    // Only the fixed patch above runs in this disposable directory.
    const thread = client.startThread({
      workingDirectory,
      sandboxMode: "danger-full-access",
      skipGitRepoCheck: true,
    });
    const paths = ["draft", "obsolete", "new", "replace"];
    const result = await runWithFileCheckpoint({ workingDirectory, paths }, () =>
      thread.run("Apply the patch").finally(() => thread.close()),
    );
    expect(result.turn.finalResponse).toBe("done");
    const preview = result.checkpoint.preview();
    expect(preview).toHaveLength(paths.length);
    expect(preview).toEqual(
      expect.arrayContaining([
        { path: "draft", conflict: false, before: bytes("unsaved\n"), after: bytes("edited\n") },
        { path: "obsolete", conflict: false, before: bytes("keep\n"), after: null },
        { path: "replace", conflict: false, before: bytes("old\n"), after: bytes("new\n") },
        { path: "new", conflict: false, before: null, after: bytes("hello\n") },
      ]),
    );
    expect(fs.readFileSync(file("draft"), "utf8")).toBe("edited\n");
    expect(result.checkpoint.restore()).toEqual({
      restored: expect.arrayContaining(paths),
      conflicts: [],
    });
    expect(fs.readFileSync(file("draft"), "utf8")).toBe("unsaved\n");
    expect(fs.readFileSync(file("obsolete"), "utf8")).toBe("keep\n");
    expect(fs.readFileSync(file("replace"), "utf8")).toBe("old\n");
    expect(fs.existsSync(file("new"))).toBe(false);
    expect(fs.readFileSync(file("other"), "utf8")).toBe("leave\n");
    expect(result.checkpoint.preview()).toEqual([]);
  } finally {
    cleanup();
    await close();
  }
}, 30000);

it("rechecks after preview, keeping user edits and restoring independent files once", async () => {
  const paths = ["changed", "deleted", "created", "safe"];
  for (const name of ["changed", "deleted", "safe"]) fs.writeFileSync(file(name), "draft");
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.writeFileSync(file("changed"), "edited");
    fs.unlinkSync(file("deleted"));
    fs.writeFileSync(file("created"), "new");
    fs.writeFileSync(file("safe"), "edited");
    return turn(
      { kind: "update", path: "changed" },
      { kind: "delete", path: "deleted" },
      { kind: "add", path: "created" },
      { kind: "update", path: "safe" },
    );
  });
  for (const change of checkpoint.preview()) {
    if (!change.conflict) change.before?.fill(0);
  }
  fs.writeFileSync(file("changed"), "mine");
  fs.writeFileSync(file("deleted"), "replacement");
  fs.unlinkSync(file("created"));
  const conflicts = ["changed", "deleted", "created"];
  expect(checkpoint.restore()).toEqual({ restored: ["safe"], conflicts });
  expect(fs.readFileSync(file("changed"), "utf8")).toBe("mine");
  expect(fs.readFileSync(file("deleted"), "utf8")).toBe("replacement");
  expect(fs.existsSync(file("created"))).toBe(false);
  expect(fs.readFileSync(file("safe"), "utf8")).toBe("draft");
  expect(checkpoint.preview()).toEqual(conflicts.map((path) => ({ path, conflict: true })));
  expect(checkpoint.restore()).toEqual({ restored: [], conflicts });
});

it("ignores failed patches, remote files, unreported files and net no-ops", async () => {
  const paths = ["failed", "remote", "shell", "same"];
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    for (const name of paths.slice(0, 3)) fs.writeFileSync(file(name), "leave");
    const result = turn(
      { kind: "add", path: "remote", path_uri: "env://other/remote" },
      { kind: "add", path: "same" },
      { kind: "delete", path: "same" },
      { kind: "add", path: "../outside" },
    );
    result.items.push({
      type: "file_change",
      id: "failed",
      status: "failed",
      changes: [{ kind: "add", path: "failed" }],
    });
    return result;
  });
  expect(checkpoint.restore()).toEqual({ restored: [], conflicts: [] });
  expect(fs.readdirSync(workingDirectory).sort()).toEqual(["failed", "remote", "shell"]);
});

it("rejects invalid selections before starting a turn", async () => {
  const run = jest.fn(async () => turn());
  fs.writeFileSync(file("original"), "draft");
  fs.linkSync(file("original"), file("linked"));
  fs.mkdirSync(file("dir"));
  for (const name of [
    "../outside",
    "/absolute",
    "C:/drive",
    "..\\outside",
    "linked",
    "dir/doc",
    "dir\\doc",
  ]) {
    await expect(runWithFileCheckpoint({ workingDirectory, paths: [name] }, run)).rejects.toThrow();
  }
  expect(run).not.toHaveBeenCalled();
});

it("refuses a redirected parent before and after the turn", async () => {
  fs.mkdirSync(file("dir"));
  fs.mkdirSync(file("other"));
  fs.writeFileSync(file("other/doc"), "edited");
  const options = { workingDirectory: file("dir"), paths: ["doc"] };
  const { checkpoint } = await runWithFileCheckpoint(options, async () => {
    fs.writeFileSync(file("dir/doc"), "edited");
    return turn({ kind: "add", path: "doc" });
  });
  fs.renameSync(file("dir"), file("original"));
  fs.symlinkSync(file("other"), file("dir"), "junction");
  expect(checkpoint.restore()).toEqual({ restored: [], conflicts: ["doc"] });
  expect(fs.readFileSync(file("other/doc"), "utf8")).toBe("edited");
  await expect(runWithFileCheckpoint(options, async () => turn())).rejects.toThrow();
});

it("keeps the destination of a move followed by an update, even without move metadata", async () => {
  fs.writeFileSync(file("source"), "draft");
  const paths = ["source", "target"];
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.renameSync(file("source"), file("target"));
    fs.writeFileSync(file("target"), "edited draft");
    return turn({ kind: "update", path: "source" }, { kind: "update", path: "target" });
  });
  expect(checkpoint.restore()).toEqual({ restored: [], conflicts: ["source", "target"] });
  expect(fs.existsSync(file("source"))).toBe(false);
  expect(fs.readFileSync(file("target"), "utf8")).toBe("edited draft");
});

it("keeps the destination when a legacy move source becomes a directory", async () => {
  const paths = ["source", "target"];
  fs.writeFileSync(file("source"), "only draft");
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.writeFileSync(file("target"), "added");
    fs.renameSync(file("source"), file("target"));
    fs.mkdirSync(file("source"));
    fs.writeFileSync(file("source/child"), "new");
    return turn(
      { kind: "add", path: "target" },
      { kind: "update", path: "source" },
      { kind: "add", path: "source/child" },
    );
  });
  expect(checkpoint.restore()).toEqual({ restored: [], conflicts: paths });
  expect(fs.readFileSync(file("target"), "utf8")).toBe("only draft");
  expect(fs.readFileSync(file("source/child"), "utf8")).toBe("new");
});

it("does not recreate deleted files in a replacement directory", async () => {
  fs.mkdirSync(file("dir"));
  fs.writeFileSync(file("dir/doc"), "draft");
  const paths = ["doc"];
  const { checkpoint } = await runWithFileCheckpoint(
    { workingDirectory: file("dir"), paths },
    async () => {
      fs.unlinkSync(file("dir/doc"));
      return turn({ kind: "delete", path: "doc" });
    },
  );
  fs.renameSync(file("dir"), file("original"));
  fs.mkdirSync(file("dir"));
  expect(checkpoint.restore()).toEqual({ restored: [], conflicts: paths });
  expect(fs.existsSync(file("dir/doc"))).toBe(false);
});

it("refuses a hard link created after a patch even if the bytes still match", async () => {
  const paths = ["draft"];
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.writeFileSync(file("draft"), "edited");
    return turn({ kind: "add", path: "draft" });
  });
  fs.linkSync(file("draft"), file("alias"));
  expect(checkpoint.restore()).toEqual({ restored: [], conflicts: paths });
  expect(fs.readFileSync(file("draft"), "utf8")).toBe("edited");
});

it("keeps a recreated move source when the CLI omits the destination", async () => {
  fs.writeFileSync(file("source"), "draft");
  const paths = ["source"];
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.renameSync(file("source"), file("target"));
    fs.writeFileSync(file("source"), "replacement");
    return turn({ kind: "update", path: "source" }, { kind: "add", path: "source" });
  });
  expect(checkpoint.restore()).toEqual({ restored: [], conflicts: paths });
  expect(fs.readFileSync(file("source"), "utf8")).toBe("replacement");
});

it("matches alternative spellings only on a case-insensitive filesystem", async () => {
  const paths = ["notes", "new", "É"];
  fs.writeFileSync(file("notes"), "draft");
  fs.writeFileSync(file("É"), "keep");
  const ascii = fs.existsSync(file("Notes"));
  const aliases = [ascii, ascii, fs.existsSync(file("é"))];
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.writeFileSync(file("notes"), "edited");
    fs.writeFileSync(file("new"), "added");
    fs.unlinkSync(file("É"));
    return turn(
      { kind: "update", path: "Notes" },
      { kind: "add", path: "New" },
      { kind: "delete", path: "é" },
    );
  });
  expect(checkpoint.restore()).toEqual({
    restored: paths.filter((_, index) => aliases[index]),
    conflicts: [],
  });
  expect(fs.readFileSync(file("notes"), "utf8")).toBe(aliases[0] ? "draft" : "edited");
});

it("matches composed and decomposed names only when they alias the selected file", async () => {
  const paths = ["café.md", "re\u0301sume\u0301.md", "café-résumé.md"] as const;
  const alternate = ["cafe\u0301.md", "résumé.md", "cafe\u0301-résumé.md"] as const;
  fs.writeFileSync(file(paths[0]), "draft");
  fs.writeFileSync(file(paths[2]), "initial");
  const aliases = fs.existsSync(file(alternate[0]));
  if (!aliases) fs.writeFileSync(file(alternate[0]), "other");
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.unlinkSync(file(paths[0]));
    fs.writeFileSync(file(paths[1]), "new");
    fs.writeFileSync(file(paths[2]), "edit");
    return turn(
      { kind: "delete", path: alternate[0] },
      { kind: "add", path: alternate[1] },
      { kind: "update", path: alternate[2], path_uri: "env://local/edit" },
    );
  });
  expect(checkpoint.restore()).toEqual({ restored: aliases ? paths : [], conflicts: [] });
  expect(fs.readFileSync(file(alternate[0]), "utf8")).toBe(aliases ? "draft" : "other");
  expect(fs.existsSync(file(paths[1]))).toBe(!aliases);
  expect(fs.readFileSync(file(paths[2]), "utf8")).toBe(aliases ? "initial" : "edit");
});

it("checks surviving alias identities before reading potentially unsafe files", async () => {
  const paths = ["K.md", "notes.md"];
  fs.writeFileSync(file("K.md"), "draft");
  const same = fs.existsSync(file("K.md"));
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.writeFileSync(file("K.md"), "edited");
    fs.writeFileSync(file("Notes.md"), "");
    fs.truncateSync(file("Notes.md"), 8 * 1024 * 1024 + 1);
    return turn(
      { kind: "update", path: "K.md", path_uri: "env://local/K.md" },
      { kind: "add", path: "Notes.md" },
    );
  });
  const conflicts = fs.existsSync(file("notes.md")) ? ["notes.md"] : [];
  expect(checkpoint.restore()).toEqual({ restored: same ? ["K.md"] : [], conflicts });
  expect(fs.readFileSync(file("K.md"), "utf8")).toBe("draft");
  expect(fs.readFileSync(file("K.md"), "utf8")).toBe(same ? "draft" : "edited");
  expect(fs.statSync(file("Notes.md")).size).toBe(8 * 1024 * 1024 + 1);
});

it("uses filesystem identity for case variants and records each file only once", async () => {
  const paths = ["notes", "Notes", "new", "New", "σ.md"];
  fs.writeFileSync(file("notes"), "draft");
  const same = fs.existsSync(file("Notes"));
  if (!same) fs.writeFileSync(file("Notes"), "other");
  fs.writeFileSync(file("σ.md"), "initial");
  const sigma = fs.existsSync(file("ς.md"));
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    for (const name of ["notes", "Notes", "new", "New", "ς.md"]) fs.writeFileSync(file(name), name);
    return turn(
      { kind: "update", path: "notes" },
      { kind: "update", path: "Notes" },
      { kind: "add", path: "New" },
      { kind: same ? "update" : "add", path: "new" },
      { kind: "update", path: "ς.md", path_uri: "env://local/ς.md" },
    );
  });
  const restored = same ? ["notes", "new"] : ["notes", "Notes", "new", "New"];
  if (sigma) restored.push("σ.md");
  expect(checkpoint.preview().map((change) => change.path)).toEqual(restored);
  expect(checkpoint.restore()).toEqual({ restored, conflicts: [] });
  expect(checkpoint.preview()).toEqual([]);
  expect(fs.readFileSync(file("Notes"), "utf8")).toBe(same ? "draft" : "other");
  expect(fs.readFileSync(file("ς.md"), "utf8")).toBe(sigma ? "initial" : "ς.md");
});

it("ignores transient aliases and verifies the identity of a differently cased workspace", async () => {
  const workspace = file("Project");
  const alternate = file("PROJECT");
  fs.mkdirSync(workspace);
  const same = fs.existsSync(alternate);
  if (!same) fs.mkdirSync(alternate);
  const draft = path.join(workspace, "draft");
  const otherDraft = path.join(alternate, "draft");
  fs.writeFileSync(draft, "initial");
  const paths = ["draft", "notes", "tmp", "edited", "safe"];
  const { checkpoint } = await runWithFileCheckpoint(
    { workingDirectory: workspace, paths },
    async () => {
      fs.writeFileSync(draft, "edited");
      fs.writeFileSync(otherDraft, "different spelling");
      fs.writeFileSync(path.join(workspace, "Notes"), "temporary");
      fs.unlinkSync(path.join(workspace, same ? "notes" : "Notes"));
      fs.writeFileSync(path.join(workspace, "tmp"), "temporary");
      fs.unlinkSync(path.join(workspace, same ? "Tmp" : "tmp"));
      fs.writeFileSync(path.join(workspace, "safe"), "new");
      return turn(
        { kind: "add", path: "Notes" },
        { kind: "delete", path: "notes" },
        { kind: "add", path: "tmp" },
        { kind: "delete", path: "Tmp" },
        { kind: "add", path: "edited" },
        { kind: "update", path: "edited" },
        { kind: "delete", path: "edited" },
        { kind: "update", path: otherDraft, path_uri: "env://local/PROJECT/draft" },
        { kind: "add", path: "safe" },
      );
    },
  );
  expect(checkpoint.restore()).toEqual({
    restored: same ? ["draft", "safe"] : ["safe"],
    conflicts: [],
  });
  expect(fs.readFileSync(draft, "utf8")).toBe(same ? "initial" : "edited");
  expect(fs.readFileSync(otherDraft, "utf8")).toBe(same ? "initial" : "different spelling");
});

it("matches transient edits and deletions using case evidence from the same directory", async () => {
  const paths = ["notes", "Notes", "ßnotes.md"];
  fs.writeFileSync(file("ßnotes.md"), "draft");
  // Simulate a filesystem where ß and SS are distinct but n and N alias.
  const lstat = fs.lstatSync;
  const probe = jest
    .spyOn(fs, "lstatSync")
    .mockImplementation((name, options) =>
      lstat(name === file("ßNotes.md") ? file("ßnotes.md") : name, options),
    );
  try {
    const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
      fs.unlinkSync(file("ßnotes.md"));
      return turn(
        { kind: "add", path: "Notes" },
        { kind: "update", path: "notes" },
        { kind: "delete", path: "notes" },
        { kind: "delete", path: "ßNotes.md" },
      );
    });
    expect(checkpoint.restore()).toEqual({ restored: ["ßnotes.md"], conflicts: [] });
    expect(fs.readFileSync(file("ßnotes.md"), "utf8")).toBe("draft");
  } finally {
    probe.mockRestore();
  }
});

it("recreates a deletion with its original spelling when selected through an alias", async () => {
  const original = file("Notes.md");
  const alias = file("notes.md");
  fs.writeFileSync(original, "draft");
  const lstat = fs.lstatSync;
  const open = fs.openSync;
  const probe = jest
    .spyOn(fs, "lstatSync")
    .mockImplementation((name, options) => lstat(name === alias ? original : name, options));
  const read = jest
    .spyOn(fs, "openSync")
    .mockImplementation((name, flags, mode) =>
      open(name === alias && flags !== "wx" ? original : name, flags, mode),
    );
  try {
    const paths = ["notes.md"];
    const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
      fs.unlinkSync(original);
      return turn({ kind: "delete", path: "notes.md" });
    });
    expect(checkpoint.restore()).toEqual({ restored: paths, conflicts: [] });
    expect(fs.readdirSync(workingDirectory)).toEqual(["Notes.md"]);
    expect(fs.readFileSync(original, "utf8")).toBe("draft");
  } finally {
    read.mockRestore();
    probe.mockRestore();
  }
});

it("treats delete and add under a different spelling as a rename", async () => {
  const original = file("Notes.md");
  const alias = file("notes.md");
  fs.writeFileSync(original, "draft");
  const lstat = fs.lstatSync;
  const open = fs.openSync;
  let current = original;
  const probe = jest
    .spyOn(fs, "lstatSync")
    .mockImplementation((name, options) =>
      lstat(name === alias || name === original ? current : name, options),
    );
  const read = jest
    .spyOn(fs, "openSync")
    .mockImplementation((name, flags, mode) =>
      open(name === original ? current : name, flags, mode),
    );
  try {
    const paths = ["Notes.md"];
    const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
      fs.unlinkSync(original);
      fs.writeFileSync(alias, "replacement");
      current = alias;
      return turn({ kind: "delete", path: "Notes.md" }, { kind: "add", path: "notes.md" });
    });
    expect(checkpoint.preview()).toEqual([{ path: "Notes.md", conflict: true }]);
    expect(checkpoint.restore()).toEqual({ restored: [], conflicts: paths });
    expect(fs.readdirSync(workingDirectory)).toEqual(["notes.md"]);
    expect(fs.readFileSync(alias, "utf8")).toBe("replacement");
  } finally {
    read.mockRestore();
    probe.mockRestore();
  }
});

it("checks a file swapped between lstat and open before reading its bytes", async () => {
  const paths = ["draft"];
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.writeFileSync(file("draft"), "new");
    return turn({ kind: "add", path: "draft" });
  });
  const open = fs.openSync;
  const spy = jest.spyOn(fs, "openSync").mockImplementationOnce((target, flags, mode) => {
    fs.renameSync(file("draft"), file("moved"));
    fs.writeFileSync(file("draft"), "new");
    return open(target, flags, mode);
  });
  try {
    expect(checkpoint.restore()).toEqual({ restored: [], conflicts: paths });
    expect(fs.readFileSync(file("draft"), "utf8")).toBe("new");
  } finally {
    spy.mockRestore();
  }
});

it("refuses a user edit that appeared before opening the file for writing", async () => {
  const paths = ["draft"];
  fs.writeFileSync(file("draft"), "draft");
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.writeFileSync(file("draft"), "edited");
    return turn({ kind: "update", path: "draft" });
  });
  const open = fs.openSync;
  const spy = jest.spyOn(fs, "openSync").mockImplementation((target, flags, mode) => {
    if (typeof flags === "number" && flags & fs.constants.O_RDWR) {
      fs.writeFileSync(file("draft"), "mine");
    }
    return open(target, flags, mode);
  });
  try {
    expect(checkpoint.restore()).toEqual({ restored: [], conflicts: paths });
    expect(fs.readFileSync(file("draft"), "utf8")).toBe("mine");
  } finally {
    spy.mockRestore();
  }
});

it.each(["completed", "failed"] as const)(
  "protects an unselected draft moved by a %s patch",
  async (status) => {
    fs.writeFileSync(file("source"), "draft");
    const paths = ["target"];
    const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
      fs.writeFileSync(file("target"), "added");
      fs.renameSync(file("source"), file("target"));
      const result = turn({ kind: "add", path: "target" });
      result.items.push({
        type: "file_change",
        id: "move",
        status,
        changes: [{ kind: "update", path: "source" }],
      });
      return result;
    });
    expect(checkpoint.restore()).toEqual({ restored: [], conflicts: paths });
    expect(fs.readFileSync(file("target"), "utf8")).toBe("draft");
  },
);

it("keeps only the owner's permissions on a replacement file", async () => {
  if (process.platform === "win32") return;
  const paths = ["script"];
  fs.writeFileSync(file("script"), "draft");
  fs.chmodSync(file("script"), 0o750);
  const { checkpoint } = await runWithFileCheckpoint({ workingDirectory, paths }, async () => {
    fs.unlinkSync(file("script"));
    return turn({ kind: "delete", path: "script" });
  });
  expect(checkpoint.restore()).toEqual({ restored: paths, conflicts: [] });
  expect(fs.statSync(file("script")).mode & 0o777).toBe(0o700);
});

it("can retry after rolling back an interrupted write through a workspace alias", async () => {
  fs.mkdirSync(file("real/project"), { recursive: true });
  fs.symlinkSync(file("real"), file("alias"), "junction");
  const workspace = file("alias/project");
  const draft = path.join(workspace, "draft");
  fs.writeFileSync(draft, "initial draft");
  const { checkpoint } = await runWithFileCheckpoint(
    { workingDirectory: workspace, paths: ["draft"] },
    async () => {
      fs.writeFileSync(draft, "edit");
      return turn({ kind: "update", path: draft });
    },
  );
  const spy = jest.spyOn(fs, "ftruncateSync").mockImplementationOnce(() => {
    expect(fs.readdirSync(workspace)).toEqual(["draft"]);
    throw new Error("write failed");
  });
  try {
    expect(() => checkpoint.restore()).toThrow("write failed");
    expect(fs.readFileSync(draft, "utf8")).toBe("edit");
    expect(checkpoint.preview()).toEqual([
      { path: "draft", conflict: false, before: bytes("initial draft"), after: bytes("edit") },
    ]);
    expect(checkpoint.restore()).toEqual({ restored: ["draft"], conflicts: [] });
    expect(fs.readFileSync(draft, "utf8")).toBe("initial draft");
  } finally {
    spy.mockRestore();
  }
});
