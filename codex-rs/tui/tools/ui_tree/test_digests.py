"""Run with the same Pillow and BLAKE3 dependencies as the preview tool."""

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
                    html = (output / "index.html").read_text()
                    self.assertIn("Incomplete terminal captures", html)
                    self.assertIn(diagnostic, html)
                    self.assertIn("data:image/png;base64,", html)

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
