import { promises as fs } from "node:fs";
import os from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, it, jest } from "@jest/globals";

import { readLocalFile } from "../src/index";

describe("readLocalFile", () => {
  let directory: string;
  let root: string;
  const open = fs.open;

  beforeEach(async () => {
    directory = await fs.mkdtemp(path.join(os.tmpdir(), "codex-local-file-"));
    root = path.join(directory, "workspace");
    await fs.mkdir(root);
  });

  afterEach(async () => {
    jest.restoreAllMocks();
    await fs.rm(directory, { recursive: true, force: true });
  });

  it("counts bytes before decoding UTF-8 and rejects oversize files without opening", async () => {
    await fs.mkdir(path.join(root, "output"));
    await fs.writeFile(path.join(root, "output", "result"), "🚀");
    const openSpy = jest.spyOn(fs, "open");
    await expect(readLocalFile("output/result", { root, maxBytes: 3 })).rejects.toThrow("maxBytes");
    expect(openSpy).not.toHaveBeenCalled();
    const text: string = await readLocalFile("output/result", {
      root,
      maxBytes: 4,
      encoding: "utf8",
    });
    expect(text).toBe("🚀");
  });

  it("returns exact binary data by default and rejects malformed UTF-8 on request", async () => {
    const bytes = Uint8Array.of(0, 255, 128);
    await fs.writeFile(path.join(root, "binary"), bytes);
    const result: Uint8Array = await readLocalFile("binary", { root, maxBytes: 3 });
    expect(result).toEqual(bytes);
    await expect(
      readLocalFile("binary", { root, maxBytes: 3, encoding: "utf8" }),
    ).rejects.toThrow();
  });

  it("allows only an empty file at a zero-byte limit", async () => {
    await fs.writeFile(path.join(root, "result"), "");
    await expect(readLocalFile("result", { root, maxBytes: 0 })).resolves.toEqual(new Uint8Array());
    await fs.writeFile(path.join(root, "result"), "a");
    await expect(readLocalFile("result", { root, maxBytes: 0 })).rejects.toThrow("maxBytes");
  });

  it.each([-1, 1.5, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1])(
    "rejects maxBytes %s",
    async (maxBytes) => {
      await expect(readLocalFile("result", { root, maxBytes })).rejects.toThrow("maxBytes");
    },
  );

  it("requires an absolute root and a regular file", async () => {
    await expect(readLocalFile("result", { root: ".", maxBytes: 4 })).rejects.toThrow("absolute");
    if (process.platform === "win32") {
      await expect(readLocalFile("result", { root: "\\workspace", maxBytes: 4 })).rejects.toThrow(
        "absolute",
      );
    }
    await expect(readLocalFile(".", { root, maxBytes: 4 })).rejects.toThrow("regular file");
    await expect(readLocalFile("missing", { root, maxBytes: 4 })).rejects.toMatchObject({
      code: "ENOENT",
    });
  });

  it.each([
    "",
    "../outside",
    "a/../../outside",
    "..\\outside",
    "/outside",
    "C:outside",
    "C:\\outside",
    "\\\\host\\share",
    "file:stream",
  ])("rejects %j before opening", async (name) => {
    const openSpy = jest.spyOn(fs, "open");
    await expect(readLocalFile(name, { root, maxBytes: 4 })).rejects.toThrow("relative file path");
    expect(openSpy).not.toHaveBeenCalled();
  });

  it("denies directory links even to a sibling with the same path prefix", async () => {
    const sibling = root + "-other";
    await fs.mkdir(sibling);
    await fs.writeFile(path.join(sibling, "result"), "data");
    const link = path.join(root, "link");
    await fs.symlink(sibling, link, "junction");
    const realpath = jest.spyOn(fs, "realpath");
    for (const name of ["link/result", "link/missing", "link", "link/"]) {
      await expect(readLocalFile(name, { root, maxBytes: 4 })).rejects.toThrow("symbolic");
      expect(realpath.mock.calls).toEqual([[root]]);
      realpath.mockClear();
    }
    await expect(readLocalFile("result", { root: link + path.sep, maxBytes: 4 })).rejects.toThrow(
      "directory",
    );
  });

  it("rejects a root replaced with a link during resolution", async () => {
    const sibling = root + "-other";
    await fs.mkdir(sibling);
    await fs.writeFile(path.join(sibling, "result"), "oops");
    const realpath = fs.realpath;
    jest.spyOn(fs, "realpath").mockImplementationOnce(async (...args) => {
      await fs.rename(root, path.join(directory, "old"));
      await fs.symlink(sibling, root, "junction");
      return realpath(...args);
    });
    await expect(readLocalFile("result", { root, maxBytes: 4 })).rejects.toThrow("directory");
  });

  it("rejects a parent directory swapped for a link between inspection and open", async () => {
    const folder = path.join(root, "folder");
    const other = path.join(directory, "other");
    await fs.mkdir(folder);
    await fs.mkdir(other);
    await fs.writeFile(path.join(folder, "result"), "data");
    await fs.writeFile(path.join(other, "result"), "oops");
    jest.spyOn(fs, "open").mockImplementationOnce(async (...args) => {
      await fs.rename(folder, path.join(root, "old"));
      await fs.symlink(other, folder, "junction");
      return open(...args);
    });
    await expect(readLocalFile("folder/result", { root, maxBytes: 4 })).rejects.toThrow("symbolic");
  });

  it("denies hard links into the workspace", async () => {
    const outside = path.join(directory, "outside");
    await fs.writeFile(outside, "data");
    await fs.link(outside, path.join(root, "link"));
    await expect(readLocalFile("link", { root, maxBytes: 4 })).rejects.toThrow("single hard link");
  });

  it("preserves host permission errors from open", async () => {
    await fs.writeFile(path.join(root, "result"), "data");
    const denied = Object.assign(new Error("permission denied"), { code: "EACCES" });
    jest.spyOn(fs, "open").mockRejectedValueOnce(denied);
    await expect(readLocalFile("result", { root, maxBytes: 4 })).rejects.toBe(denied);
  });

  it("closes a substituted file without reading from it even if the path is restored", async () => {
    await fs.writeFile(path.join(root, "result"), "data");
    const other = path.join(directory, "outside");
    await fs.writeFile(other, "oops");
    const substitute = await open(other);
    const read = jest.spyOn(substitute, "read");
    jest.spyOn(fs, "open").mockResolvedValueOnce(substitute);
    await expect(readLocalFile("result", { root, maxBytes: 4 })).rejects.toThrow("changed");
    expect(read).not.toHaveBeenCalled();
    expect(substitute.fd).toBe(-1);
  });

  it("bounds the actual read and rejects a file that grows during the read", async () => {
    const target = path.join(root, "result");
    await fs.writeFile(target, "data");
    const file = await open(target);
    jest.spyOn(fs, "open").mockResolvedValueOnce(file);
    const read = file.read.bind(file);
    const spy = jest.spyOn(file, "read").mockImplementationOnce(async (...args) => {
      await fs.appendFile(target, "extra");
      return read(...args);
    });
    await expect(readLocalFile("result", { root, maxBytes: 4 })).rejects.toThrow("changed");
    expect(spy).toHaveBeenCalledWith(new Uint8Array(Buffer.from("data")), 0, 4);
    expect(file.fd).toBe(-1);
  });
});
