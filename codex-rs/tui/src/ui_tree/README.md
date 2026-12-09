# UI Tree renderer review

Each [fixture][fixtures] is a Markdown file discovered by the Rust test runner.
The filename identifies the fixture. Start with a fenced JSON `# Input`, then
add one or more `# Render(width,height)` sections. The fenced text
under each Render heading is the expected terminal output, including blank
lines. Leading spaces and blank lines between rows matter. You can omit
trailing spaces and blank rows at the bottom. Styled spans still include
their exact whitespace.

Use `# Render(width,height) name` to name another variant in the same
file. An optional fenced JSON `## Input` below a render overrides the shared
input for that variant. An optional fenced JSON `## Styles` lists styled spans
using `at: [column, row]` and the exact `text` at that position. The text
determines the span width. Optional style properties are `fg`, `bg`, `modifiers`, and `href`.

Run from the repository root:

```sh
just test -p codex-tui --lib ui_tree::visual_fixture_tests
```

[fixtures]: ../../tests/fixtures/ui_tree
