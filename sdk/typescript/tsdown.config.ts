import { defineConfig } from "tsdown";

export default defineConfig({
  entry: ["src/index.ts"],
  format: ["esm"],
  dts: { generator: "tsgo", typecheck: true, sourcemap: false },
  fixedExtension: false,
  sourcemap: true,
  clean: true,
  minify: false,
  target: "node18",
  shims: false,
});
