# GNU Unifont for UI Tree previews

The terminal rasterizer uses the original GNU Unifont 16.0.04 and Unifont Upper
16.0.04 HEX bitmaps. The browser reference uses the same release's OpenType
faces, repackaged as WOFF2 with FontTools using `fontTools.ttLib.woff2.compress`.
The WOFF2 files retain the upstream glyph outlines, coverage, and font names.

The main face includes Japanese and Chinese glyphs. The supplementary face
includes many individual emoji and other supplementary-plane characters.
The terminal bitmap preview draws code points, so it approximates sequences
such as flags or emoji joined with a zero-width joiner.

Redistributed under the included [SIL Open Font License 1.1](OFL-1.1.txt).
See the [upstream README](README) for the release notes and copyright notices.

[Upstream HEX and OpenType font builds](https://unifoundry.com/pub/unifont/unifont-16.0.04/font-builds/)
