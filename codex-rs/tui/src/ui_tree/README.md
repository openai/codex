# UI Tree renderer review

Each [fixture][fixtures] is a Markdown file discovered by the Rust test runner.
The filename identifies the fixture. Start with a fenced JSON `# Input`, then
add one or more `# Render(width,height) @ <blake3>` sections. The fenced text
under each Render heading is the expected terminal output, including blank
lines. Leading spaces and blank lines between rows matter. You can omit
trailing spaces and blank rows at the bottom. Styled spans still include
their exact whitespace.

Use `# Render(width,height) name @ <blake3>` to name another variant in the same
file. An optional fenced JSON `## Input` below a render overrides the shared
input for that variant. An optional fenced JSON `## Styles` lists styled spans
using `at: [column, row]` and the exact `text` at that position. The text
determines the span width. Optional style properties are `fg`, `bg`,
`modifiers`, and `href`. The digest covers the generated preview's dimensions
and decoded RGB pixels. For a new variant, start with a digest of 64 zeroes
and an empty text fence, then run the regeneration command below.

Run the fixtures and generate a local HTML report from the repository root:

```sh
python3 codex-rs/tui/tools/ui_tree/ui_tree_review.py /tmp/ui-tree-review.html
```

The report uses `uv` with the same pinned rasterizer as regeneration.
It embeds the PNGs, lists changed variants first and exits unsuccessfully
on a cell or digest mismatch. A failed test run still reports the other
variants. Use `--bazel-testlogs bazel-testlogs` to inspect existing captures.
Rust lists the variants discovered in this run in `expected.json` alongside
the captures. Missing, duplicate or unexpected captures make the report
incomplete and fail verification. This inventory is generated locally and
does not restrict adding or removing fixtures.

CI reuses captures from the GNU Linux Bazel tests of the candidate merge
revision. The same required job verifies its snapshots and
digests. For the optional before images, CI reconstructs the checked-in
base cells and verifies their pixel digests. A missing or broken base
preview leaves the candidate checks in force. No base build is required.

The HTML report and PR comment share per-variant failures and the first
changed cell property. For example, a changed link destination remains
visible after regeneration even when its pixels match the base. An
incomplete run records its errors in `incomplete.json` and cannot supply a
verified `captures.json`. Keep failures distinct from intentional changes.

The publisher runs on the default branch and treats artifacts as untrusted
data. It checks the live PR revisions, tested merge parents and run attempt
before updating one comment. A clean run retires earlier warnings.

After changing the input, viewport, or renderer, regenerate the expected text,
styles, and digest from the actual terminal cells. Review the generated diff
and rerun the tests normally to check the new expectations:

```sh
UI_TREE_REGENERATE=1 just test -p codex-tui --lib ui_tree::visual_fixture_tests::render_fixtures
```

Only `UI_TREE_REGENERATE=1` accepts new expectations. Leave the variable unset
or set it to `0` for comparison. Other values fail before rendering. Regeneration
still checks glyph widths, viewport translation and containment before writing.

The Rust test extracts text and style runs in both modes. In regeneration
mode it uses `uv` to run the preview rasterizer for the pixel digests, then
writes the Markdown fixtures. Both modes use a fixed dark truecolor palette
so that theme-dependent styles are reproducible in a terminal and in CI.
In both modes each variant also checks measure-then-render, resize away
and back, and rendering at a nonzero viewport origin.

### Automatic React comparisons

Every Markdown variant participates. Rust resolves the input and viewport,
paints the terminal and exports the actual cells. A normal Cargo fixture run
uses Python 3 (standard library only) to compare those cells offline. GNU Linux
Bazel CI runs the same verifier on the collected captures. The browser runs
only during a deliberate reference refresh.

`web-parity.json` pins the browser profile, viewport, tree, measured glyphs
and preview identity for each variant. Terminal regeneration cannot rewrite
it or the two files in `fixture-layout/`. The assertion inventory records
the rules executed per case and path. The exception baseline pins both
sides of each known difference and any limits on the available evidence.
New, changed and resolved differences, lost or gained checks, mismatched
inputs and missing captures all require review.

The verifier compares visible text in screen order, line membership and
starts, comparable cell positions, whitespace, emphasis and link destinations.
Terminal cells do not identify which child painted them. Root checks protect
the final screen, including indented continuations. Independent verification
of child rectangles and ownership requires renderer tracing. Uncertain
clipping and non-cell glyph advances are reported as limits.

The rasterizer uses the [GNU Unifont 16.0.04 bitmaps][source].
The [font directory][font] includes the upstream README and SIL Open Font
License 1.1 with its copyright notice.

[fixtures]: ../../tests/fixtures/ui_tree
[font]: ../../tools/ui_tree/vendor/unifont
[source]: https://unifoundry.com/pub/unifont/unifont-16.0.04/font-builds/unifont-16.0.04.hex.gz

### Row allocation evidence

The test build records each row child's start and width during final placement.
The same layout paints the captured cells. The verifier matches children by
authored path and compares the start relative to the parent content box and
the width against Chromium. A fractional browser coordinate permits either
adjacent cell. An integral coordinate must match exactly.

An allocation does not establish which child painted a glyph. The separate
ownership limitation still applies. When preparation drops or combines
children, the trace skips ambiguous paths. Removing a previously measured
slot loses its two assertions and fails verification.
