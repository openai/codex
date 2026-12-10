// Derive the rendering contract from any TypeScript reference that exports Element.
const path = require("node:path");

// npm exec puts the pinned compiler's bin directory on PATH.
const ts = require(
  require.resolve("typescript", {
    paths: process.env.PATH.split(path.delimiter),
  }),
);

function features(file) {
  const program = ts.createProgram([file], {
    strict: true,
    exactOptionalPropertyTypes: true,
    target: ts.ScriptTarget.ES2022,
    types: [],
  });
  const source = program.getSourceFile(file);
  if (!source) throw new Error(`Cannot read ${file}`);
  const errors = ts.getPreEmitDiagnostics(program, source);
  if (errors.length) {
    throw new Error(
      ts.formatDiagnostics(
        errors,
        ts.createCompilerHost(program.getCompilerOptions()),
      ),
    );
  }
  const checker = program.getTypeChecker();
  const element = checker
    .getExportsOfModule(checker.getSymbolAtLocation(source))
    .find((symbol) => symbol.name === "Element");
  if (!element) throw new Error(`Missing Element export in ${file}`);
  const members = (type) => (type.isUnion() ? type.types : [type]);
  const typeOf = (symbol) =>
    checker.getNonNullableType(
      checker.getTypeOfSymbolAtLocation(symbol, source),
    );
  const elements = new Set();
  const properties = new Set();
  const values = new Set();
  for (const node of members(checker.getDeclaredTypeOfSymbol(element))) {
    if (node.flags & ts.TypeFlags.String) continue; // Literal text has no tag.
    const tag = node.getProperty("type");
    if (!tag || !typeOf(tag).isStringLiteral()) {
      throw new Error(
        `Expected a literal element tag in ${checker.typeToString(node)}`,
      );
    }
    const name = typeOf(tag).value;
    elements.add(name);
    const props = node.getProperty("props");
    if (!props) continue;
    // A key can be legal in only one alternative (e.g. a horizontal box).
    // The declarations still govern which combinations are valid.
    for (const variant of members(typeOf(props))) {
      for (const prop of variant.getProperties()) {
        const type = typeOf(prop);
        if (type.flags & ts.TypeFlags.Never) continue;
        const key = `${name}.${prop.name}`;
        properties.add(key);
        for (const value of members(type)) {
          if (value.isStringLiteral()) values.add(`${key}.${value.value}`);
        }
      }
    }
  }
  return { elements, properties, values };
}

// Preserve existing first versions. The renderer determines the version for additions.
function generate(file, baseline, version) {
  if (
    !Number.isSafeInteger(version) ||
    version < 1 ||
    version < baseline.version
  ) {
    throw new Error(
      "UI_EXTENSIONS_VERSION must be positive and cannot decrease",
    );
  }
  const result = { version };
  for (const [group, keys] of Object.entries(features(file))) {
    const old = baseline[group];
    for (const [key, since] of Object.entries(old)) {
      if (!keys.has(key))
        throw new Error(`Removed published ${group} entry: ${key}`);
      if (
        !Number.isSafeInteger(since) ||
        since < 1 ||
        since > baseline.version
      ) {
        throw new Error(`Invalid first version for ${key}`);
      }
    }
    result[group] = Object.fromEntries(
      [...keys]
        .sort()
        .map((key) => [key, Object.hasOwn(old, key) ? old[key] : version]),
    );
  }
  return result;
}

module.exports = { generate };
