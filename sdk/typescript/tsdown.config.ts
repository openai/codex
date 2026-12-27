import { defineConfig } from "tsdown";

export default defineConfig({
  entry: ["src/index.ts", "src/preToolUseRunner.ts", "src/legacyMcpSseRelay.ts"],
  format: ["esm"],
  dts: { generator: "tsgo", typecheck: true, sourcemap: false },
  // Reject imports of development dependencies in the JS and declaration bundles.
  deps: { onlyImport: [] },
  fixedExtension: false,
  sourcemap: true,
  clean: true,
  minify: false,
  target: "node18",
  shims: false,
});
