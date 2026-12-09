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

The rasterizer uses an unmodified copy of the [GNU Unifont 16.0.04 bitmap][source].
The [font directory][font] includes the upstream README and SIL Open Font
License 1.1 with its copyright notice.

[fixtures]: ../../tests/fixtures/ui_tree
[font]: ../../tools/ui_tree/vendor/unifont
[source]: https://unifoundry.com/pub/unifont/unifont-16.0.04/font-builds/unifont-16.0.04.hex.gz
