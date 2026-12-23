import { once } from "node:events";
import { copyFileSync, mkdirSync, realpathSync, symlinkSync, writeFileSync } from "node:fs";
import path from "node:path";

import { expect, it } from "@jest/globals";

import { CodexCli } from "../src/cli";

it("launches the first executable on PATH even when the project has its own copy", async () => {
  const home = process.env.CODEX_HOME!;
  const project = path.join(home, "project");
  const trusted = path.join(home, "Program Files");
  const later = path.join(home, "later");
  const windows = process.platform === "win32";
  const name = windows ? "codex.exe" : "codex";
  for (const dir of [project, later]) {
    mkdirSync(dir);
    writeFileSync(path.join(dir, name), "decoy", { mode: 0o755 });
  }

  // Node treats the first argument, app-server, as a script in the child's working directory.
  mkdirSync(trusted);
  const executable = path.join(trusted, name);
  if (windows) copyFileSync(process.execPath, executable);
  else symlinkSync(process.execPath, executable);
  writeFileSync(path.join(project, "app-server"), "process.stdout.write(process.execPath)");

  const cli = new CodexCli({
    codexPathOverride: "codex",
    env: { PATH: windows ? `"${trusted}";${later}` : `${trusted}:${later}` },
  });
  const child = cli.startAppServer(project, {});
  let output = "";
  child.stdout.setEncoding("utf8").on("data", (data) => (output += data));
  const [status] = await once(child, "close");
  expect(status).toBe(0);
  expect(realpathSync(output)).toBe(realpathSync(executable));
});
