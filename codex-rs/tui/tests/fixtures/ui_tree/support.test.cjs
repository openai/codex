const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { generate } = require("./support.cjs");
const {
  declarations,
  manifest,
  bundledManifest,
  readBase,
} = require("./write-references.cjs");

function checkManifest(file, current, base) {
  if (base.version === 0) assert.equal(current.version, 1);
  if (base.version === current.version) {
    assert.deepEqual(
      current,
      base,
      "Bump UI_EXTENSIONS_VERSION for new capabilities",
    );
  }
  assert.deepEqual(
    current,
    generate(file, base, current.version),
    "Preserve first versions and run just write-ui-extensions-versioning",
  );
}

test("the UI extensions manifest matches Element and the bundled copy", () => {
  assert.equal(
    fs.readFileSync(bundledManifest, "utf8"),
    fs.readFileSync(manifest, "utf8"),
    "Run just write-ui-extensions-versioning",
  );
  const current = JSON.parse(fs.readFileSync(manifest, "utf8"));
  const ref = process.env.UI_EXTENSIONS_BASE;
  checkManifest(declarations, current, ref ? readBase(ref) : current);
});

test("new features get the next version and published entries keep their first version", (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ui-extensions-test-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const file = path.join(dir, "ui-extensions.d.ts");
  fs.writeFileSync(
    file,
    `
    type Style = "plain" | "bold" | \`#\${string}\`;
    type Props = { style?: Style | null } & (
      | { direction: "row", wrap?: boolean }
      | { direction: "col", wrap?: never }
    );
    export type Element = string | { type: "meter" } | ({ type: "box" } & {
      props?: Props & { forbidden?: never }
    });
  `,
  );
  const baseline = {
    version: 2,
    elements: { box: 1 },
    properties: { "box.style": 1, "box.direction": 2 },
    values: { "box.style.plain": 1, "box.direction.row": 2 },
  };
  const next = generate(file, baseline, 3);
  assert.deepEqual(next, {
    version: 3,
    elements: { box: 1, meter: 3 },
    properties: { "box.direction": 2, "box.style": 1, "box.wrap": 3 },
    values: {
      "box.direction.col": 3,
      "box.direction.row": 2,
      "box.style.bold": 3,
      "box.style.plain": 1,
    },
  });
  checkManifest(file, next, baseline);
  checkManifest(file, next, next);
  checkManifest(file, { ...next, version: 4 }, next);
  assert.throws(() => generate(file, next, 2), /cannot decrease/);

  // Another PR already claimed version 3. Even one extra value needs a bump.
  const target = structuredClone(next);
  delete target.values["box.style.bold"];
  assert.throws(
    () => checkManifest(file, next, target),
    /Bump UI_EXTENSIONS_VERSION/,
  );
  const bumped = generate(file, target, 4);
  assert.equal(bumped.values["box.style.bold"], 4);
  checkManifest(file, bumped, target);
  bumped.elements.box = 4;
  assert.throws(
    () => checkManifest(file, bumped, target),
    /Preserve first versions/,
  );

  baseline.values["box.style.removed"] = 2;
  assert.throws(
    () => generate(file, baseline, 3),
    /Removed published values entry: box.style.removed/,
  );
});
