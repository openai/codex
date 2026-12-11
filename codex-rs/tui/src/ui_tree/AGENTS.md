For object-shaped UI tree types, pair `#[serde(remote = "Self")]` with
`impl_object_serde!` in `decode.rs`. Always decode through the `Deserialize` trait.
Only the guard may call the inherent `Type::deserialize`, which accepts positional arrays.

## Rendering contract

- For shared UI Tree behavior, use the upstream declarations for documented semantics and pinned React renders for observable behavior the declarations leave open.
- An intentional terminal difference needs a fixture and a short rationale. Terminal allocation uses whole cells. Preserve the current allocation and overflow policies until a behavior change has been reviewed explicitly.
- Bound repeated intrinsic measurements within each layout pass. Check that shared and fresh passes agree across increasing and decreasing height limits. A measurement that reaches its cap is only a lower bound. Exercise nested clamps and spacer rows with a depth sweep.
- Retain viewport-relative geometry. Validate run and marker bounds before clipping. Changing the origin, theme or hyperlink policy must match fresh paint without another layout. Repeated measure and paint at stable, different heights must reuse both results.
- Regeneration may replace recorded expectations. Run all applicable independent rendering invariants before writing any fixtures. A failed invariant must leave every fixture unchanged.
- Paint stays inside the supplied viewport, including when the viewport starts at a nonzero origin. Clipping and replacement preserve whole graphemes. Glyphs, whitespace, colors, modifiers, and hyperlink coverage are observable output.
- A complete layout whose content does not stretch with height paints the same occupied cells when given additional height. Measure-then-paint and resize-away-and-back must agree with fresh paint at the same final bounds.
- Keep text-local `maxLines` behavior and outer viewport overflow independently testable. Exercise their interaction with sibling allocation and styling when changing either path.
- Apply React parity to every fixture automatically. Keep terminal snapshot regeneration independent of browser references, exceptions and executed assertions. Test that a plausible broken rendering fails the comparison even after terminal regeneration. Give alignment cases an independent reference edge. Add negative tests for new comparison logic.
- Extend the bounded tree generator when adding layout behavior. Reduce failures to a named fixture and verify the regression test by reintroducing the bug after the fix.
- For every renderer bug, check whether the general verification suite catches it with its dedicated regression fixture excluded. Run the broken renderer, the fix, and the deliberately reintroduced bug. If the general checks miss it, strengthen the generator, invariant or comparison rule wherever practical. Report which independent check failed and any remaining blind spot.
- Add a small wire fixture and a full-cell expectation for a rendering fix. Test optimizations against the corresponding fresh or unoptimized behavior when changing how the renderer reuses measurements or layouts. Consumer-specific behavior belongs in that consumer’s tests.

The visual fixtures live in `../../tests/fixtures/ui_tree/`. The [fixture guide](README.md) explains the format and regeneration workflow. Each case keeps the input, named variants, expected cells, and visual digests together. Run
`just test -p codex-tui --lib ui_tree::visual_fixture_tests`.
