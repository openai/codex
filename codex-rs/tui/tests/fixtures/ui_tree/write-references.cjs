// Publish the renderer manifest and package it with the current provider references.
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { generate } = require("./support.cjs");

const root = path.resolve(__dirname, "../../../..");
const manifest = path.join(
  root,
  "tui/src/ui_tree/ui-extensions-versioning.json",
);
const references = path.join(
  root,
  "skills/src/assets/samples/create-statusline/references",
);
const declarations = path.join(references, "statusline.d.ts");
const bundledManifest = path.join(references, path.basename(manifest));

// Fail on unavailable history, but allow the PR introducing the v1 manifest.
function readBase(ref) {
  const cwd = path.dirname(manifest);
  const git = (...args) => execFileSync("git", args, { cwd, encoding: "utf8" });
  const name = path.basename(manifest);
  if (!git("ls-tree", ref, "--", name).trim()) {
    return { version: 0, elements: {}, properties: {}, values: {} };
  }
  return JSON.parse(git("show", `${ref}:./${name}`));
}

function writeReferences() {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "ui-extensions-"));
  try {
    const file = path.join(temp, "ui-extensions.d.ts");
    execFileSync(
      "just",
      ["test", "-p", "codex-tui", "--lib", "ui_extensions_reference"],
      {
        cwd: root,
        env: { ...process.env, UPDATE_UI_EXTENSIONS_REFERENCES: temp },
        stdio: "inherit",
      },
    );
    const version = Number(fs.readFileSync(path.join(temp, "version"), "utf8"));
    const ref = process.env.UI_EXTENSIONS_BASE;
    const current = ref
      ? readBase(ref)
      : JSON.parse(fs.readFileSync(manifest, "utf8"));
    const support =
      JSON.stringify(generate(file, current, version), null, 2) + "\n";
    // Keep the bundled copy identical. Avoid rebuilding the skills crate on a no-op.
    for (const [destination, content] of [
      [
        declarations,
        fs.readFileSync(path.join(temp, "statusline.d.ts"), "utf8"),
      ],
      [manifest, support],
      [bundledManifest, support],
    ]) {
      if (
        !fs.existsSync(destination) ||
        fs.readFileSync(destination, "utf8") !== content
      ) {
        fs.writeFileSync(destination, content);
      }
    }
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
}

if (require.main === module) writeReferences();
module.exports = { declarations, manifest, bundledManifest, readBase };
