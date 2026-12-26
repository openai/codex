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
  const output = await runCli(cli, project);
  expect(realpathSync(output)).toBe(realpathSync(executable));
});

const itWithSymlinks = process.platform === "win32" ? it.skip : it;

itWithSymlinks("keeps a relative executable when the caller changes directories", async () => {
  const caller = realpathSync(process.env.CODEX_HOME!);
  const project = path.join(caller, "project");
  mkdirSync(project);
  symlinkSync(process.execPath, path.join(caller, "codex"));
  writeFileSync(path.join(project, "codex"), "#!/bin/sh\necho decoy", { mode: 0o755 });
  writeFileSync(path.join(project, "app-server"), "process.stdout.write(process.cwd())");

  const previous = process.cwd();
  try {
    process.chdir(caller);
    const cli = new CodexCli({ codexPathOverride: "./codex" });
    process.chdir(project);
    expect(await runCli(cli, project)).toBe(project);
  } finally {
    process.chdir(previous);
  }
});

itWithSymlinks.each(["absolute", "relative", "PATH"])(
  "follows symlinks before .. in %s executable paths and relative homes",
  async (mode) => {
    const home = realpathSync(process.env.CODEX_HOME!);
    const project = path.join(home, "project");
    const trusted = path.join(home, "trusted");
    mkdirSync(project);
    mkdirSync(path.join(trusted, "child"), { recursive: true });
    symlinkSync("trusted/child", path.join(home, "link"));
    writeFileSync(path.join(home, "codex"), "#!/bin/sh\necho decoy", { mode: 0o755 });
    writeFileSync(
      path.join(trusted, "codex"),
      '#!/bin/sh\ncd -P "$CODEX_HOME" && pwd -P\ncd -P "$HOME" && pwd -P',
      { mode: 0o755 },
    );
    const relative = path.relative(process.cwd(), home) + "/link/..";
    const file = mode === "absolute" ? home + "/link/../codex" : relative + "/codex";
    const cli = new CodexCli({
      codexPathOverride: mode === "PATH" ? "codex" : file,
      env: { CODEX_HOME: relative, HOME: relative, PATH: relative },
    });
    expect(await runCli(cli, project)).toBe(`${trusted}\n${trusted}\n`);
  },
);

async function runCli(cli: CodexCli, project: string) {
  const child = cli.startAppServer(cli.prepareAppServer(project, {}));
  let output = "";
  child.stdout.setEncoding("utf8").on("data", (data) => (output += data));
  const [status] = await once(child, "close");
  expect(status).toBe(0);
  return output;
}
