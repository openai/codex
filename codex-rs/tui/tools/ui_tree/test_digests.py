"""Run with the same Pillow and BLAKE3 dependencies as the preview tool."""

from html import unescape
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from zipfile import ZipFile


TOOL = Path(__file__).resolve().with_name("ui_tree_previews.py")
sys.path.insert(0, str(TOOL.parent))


class DigestTest(unittest.TestCase):
    def test_flag_preview_preserves_both_letters_in_order(self):
        import ui_tree_previews as previews

        font = previews.load_font(previews.FONT_PATH, previews.FONT_SHA256)
        font.update(
            previews.load_font(previews.UPPER_FONT_PATH, previews.UPPER_FONT_SHA256)
        )

        def pixels(text, width):
            cells = [
                dict(width=width, text=label, fg="reset", bg="reset", modifiers=[])
                for label in ([text, ""] if width == 2 else text)
            ]
            return previews.terminal_image(
                dict(width=2, height=1, actual=cells), font
            ).tobytes()

        self.assertEqual(pixels("🇲🇽", 2), pixels("MX", 1))
        self.assertNotEqual(pixels("🇦🇺", 2), pixels("🇺🇦", 2))

    def test_fixture_navigation_follows_report_order(self):
        from ui_tree_review import write_report

        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "report.html"
            for problems, target in [(["stale"], "one-short"), ([], "default")]:
                fixtures = [
                    dict(id="sample--one-short", review=dict(problems=problems)),
                    dict(id="sample--default", review=dict(problems=[])),
                ]
                write_report(output, fixtures, "revision", "test")
                self.assertIn(
                    f'<a href="#sample--{target}">sample</a>', output.read_text()
                )

    def test_local_bazel_report_fails_on_stale_digest_and_missing_captures(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            captures = root / "codex-rs/tui/tui-unit-tests/test.outputs/ui-tree-review"
            captures.mkdir(parents=True)
            cell = dict(
                width=1,
                text="A",
                cell="A",
                fg="reset",
                bg="reset",
                modifiers=["UNDERLINED", "CROSSED_OUT"],
            )
            (captures / "expected.json").write_text(json.dumps(["sample--default"]))
            path = captures / "fixture.json"
            path.write_text(
                json.dumps(
                    dict(
                        id="sample--default",
                        width=1,
                        height=1,
                        input="A",
                        actual=[cell],
                        expected=[cell],
                        difference=None,
                        digest="0" * 64,
                    )
                )
            )
            report = root / "review.html"
            command = [
                sys.executable,
                TOOL.with_name("ui_tree_review.py"),
                "--bazel-testlogs",
                root,
                report,
            ]
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            html = report.read_text()
            for text in [
                "1 changed",
                "Stale preview digest",
                "0" * 64,
                "data:image/png;base64,",
                "underline line-through",
            ]:
                self.assertIn(text, html, result.stderr)
            path.unlink()
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("no terminal captures", result.stderr)
            self.assertIn("Missing capture: sample--default", report.read_text())
            self.assertNotIn("data:image/png;base64,", report.read_text())

    def test_incomplete_runs_keep_diagnostics_but_cannot_publish_a_manifest(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            output = root / "output"
            logs = root / "codex-rs/tui/tui-unit-tests/test.outputs"
            logs.mkdir(parents=True)
            cell = dict(
                width=1, text="A", cell="A", fg="reset", bg="reset", modifiers=[]
            )
            key = "sample--default"
            other = "other--default"
            case = dict(
                id=key,
                width=1,
                height=1,
                input="A",
                actual=[cell],
                expected=[cell],
                difference=None,
                digest="0" * 64,
            )

            def run(files):
                with ZipFile(logs / "outputs.zip", "w") as archive:
                    for name, value in files.items():
                        archive.writestr(
                            f"ui-tree-review/{name}.json", json.dumps(value)
                        )
                return subprocess.run(
                    [
                        sys.executable,
                        TOOL,
                        "--bazel-testlogs",
                        root,
                        "--revision",
                        "test",
                        output,
                    ],
                    capture_output=True,
                    text=True,
                )

            # Regeneration does not compare the old digest, but requires every image.
            complete = {"expected": [key], "sample": case}
            manifest = output / "captures.json"
            result = run(complete)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(manifest.is_file())
            failures = [
                ({"sample": case}, "Missing valid expected.json"),
                (dict(complete, expected=[key, other]), f"Missing capture: {other}"),
                (dict(complete, expected=[other]), f"Unexpected capture: {key}"),
                (dict(complete, duplicate=case), f"Duplicate capture: {key}"),
                (dict(complete, expected=[key, key]), "Invalid expected.json"),
                (
                    dict(
                        complete,
                        expected=[key, other],
                        other=dict(id=other, failure="bad span"),
                    ),
                    "bad span",
                ),
            ]
            for files, diagnostic in failures:
                with self.subTest(diagnostic=diagnostic):
                    result = run(files)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse(manifest.exists())
                    partial = json.loads((output / "incomplete.json").read_bytes())
                    self.assertIn(diagnostic, json.dumps(partial))
                    html = (output / "index.html").read_text()
                    self.assertIn("Incomplete terminal captures", html)
                    self.assertIn(diagnostic, html)
                    self.assertIn("data:image/png;base64,", html)

    def test_equivalent_blank_cells_do_not_hide_later_link_changes(self):
        from ui_tree_previews import cell_change

        # Reconstructing a snapshot can write an explicit space where the
        # renderer left a default blank. Both cells expose the same symbol.
        blank = dict(text=" ", cell='Cell { symbol: Some(" ") }')
        empty = dict(text=" ", cell="Cell { symbol: None }")
        labels = ("Base", "head")
        self.assertIsNone(cell_change([blank], [empty], 1, labels))
        link = dict(text="A", href="/old")
        self.assertEqual(
            cell_change([blank, link], [empty, dict(link, href="/new")], 2, labels),
            'Cell (1, 0) href. Base "/old", head "/new"',
        )

    def test_link_changes_survive_regeneration_and_reach_both_reports(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / "codex-rs/tui/tui-unit-tests"
            base = target / "test.outputs"
            head = target / "shard_3_of_8/test.outputs"
            key = "link--default"
            old = dict(
                width=1,
                text="A",
                cell="A",
                fg="reset",
                bg="reset",
                modifiers=[],
                href="/old",
            )
            new = dict(old, href="/new")
            case = dict(
                id=key,
                width=1,
                height=1,
                input="A",
                expected=[old],
                actual=[old],
                difference=None,
                digest="0" * 64,
            )
            output = root / "review"
            before = root / "before.json"

            def capture(directory, args, status):
                data = directory / "ui-tree-review"
                data.mkdir(parents=True, exist_ok=True)
                (data / "expected.json").write_text(json.dumps([key]))
                (data / "link.json").write_text(json.dumps(case))
                result = subprocess.run(
                    [
                        sys.executable,
                        TOOL,
                        "--verify",
                        "--revision",
                        "test",
                        *args,
                        output,
                    ],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, status, result.stderr)
                return json.loads((output / "captures.json").read_bytes())["cases"][key]

            args = ["--bazel-outputs", base, "--save-cells", before]
            digest = capture(base, args, 1)["digest"]
            self.assertFalse(before.exists())
            case["digest"] = digest
            capture(base, args, 0)
            base.rename(root / "saved-base")
            args = ["--bazel-testlogs", root, "--before", before]
            case.update(actual=[new], difference=0)
            failed = capture(head, args, 1)
            self.assertIn('href. Expected "/old", actual "/new"', failed["problems"][0])
            self.assertIn(
                failed["problems"][0], unescape((output / "index.html").read_text())
            )
            case.update(expected=[new], difference=None)
            accepted = capture(head, args, 0)
            self.assertEqual(accepted["digest"], digest)
            self.assertEqual(accepted["problems"], [])
            self.assertIn('href. Base "/old", head "/new"', accepted["change"])
            self.assertIn(
                accepted["change"], unescape((output / "index.html").read_text())
            )

    def test_invisible_selectors_and_joiners_do_not_paint_diagnostic_glyphs(self):
        import ui_tree_previews as previews

        font = {"A": bytes([128] * 16), "�": bytes([255] * 16)}

        def pixels(text):
            cell = dict(width=1, text=text, fg="reset", bg="reset", modifiers=[])
            return previews.terminal_image(
                dict(width=1, height=1, actual=[cell]), font
            ).tobytes()

        self.assertEqual(pixels("A"), pixels("A\ufe0f\u200d\U000e0100"))
        self.assertNotEqual(pixels("A"), pixels("A?"))

    def test_stale_digest_fails_but_still_produces_a_reviewable_capture(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            output = root / "output"
            cell = dict(
                width=1, text="A", cell="A", fg="reset", bg="reset", modifiers=[]
            )
            case = dict(
                id="sample--default",
                width=1,
                height=1,
                input="A",
                actual=[cell],
                expected=[cell],
                difference=None,
            )

            (root / "expected.json").write_text(json.dumps([case["id"]]))

            def verify(digest, expected_status):
                (root / "case.json").write_text(json.dumps(dict(case, digest=digest)))
                result = subprocess.run(
                    [
                        sys.executable,
                        TOOL,
                        "--captures",
                        root,
                        "--verify",
                        "--revision",
                        "test",
                        output,
                    ],
                    env=dict(os.environ, PYTHONSAFEPATH="1"),
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode, expected_status, result.stderr)
                path = output / "captures.json"
                self.assertTrue(path.is_file(), result.stderr)
                manifest = json.loads(path.read_bytes())
                self.assertEqual(manifest["digests_match"], expected_status == 0)
                self.assertTrue((output / "sample--default.png").is_file())
                return manifest["cases"][case["id"]]["digest"]

            digest = verify("0" * 64, 1)
            verify(digest, 0)
            verify(("1" if digest[0] == "0" else "0") + digest[1:], 1)


if __name__ == "__main__":
    unittest.main()
