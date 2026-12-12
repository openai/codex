"""Exercise Cargo V8 selection in the package builder."""

import os
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codex_package.v8 import cargo_v8_env

GNU = "x86_64-unknown-linux-gnu"
PAIR = {
    "RUSTY_V8_ARCHIVE": "/path with spaces/v8.a",
    "RUSTY_V8_SRC_BINDING_PATH": "/path with spaces/binding.rs",
}
PAIR_WITH_DIGEST = {**PAIR, "RUSTY_V8_ARCHIVE_SHA256": "f" * 64}


class V8PackageTest(unittest.TestCase):
    def test_native_and_explicit_inputs_bypass_bazel(self):
        for override in ({"V8_FROM_SOURCE": "1"}, PAIR, PAIR_WITH_DIGEST):
            with (
                self.subTest(override=override),
                patch.dict(os.environ, override, clear=True),
            ):
                self.assertEqual(cargo_v8_env(GNU), {})

    def test_partial_override_or_skipped_archive_fails_before_build(self):
        for key in (
            "RUSTY_V8_ARCHIVE",
            "RUSTY_V8_SRC_BINDING_PATH",
            "RUSTY_V8_SKIP_DOWNLOAD",
        ):
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, key):
                with patch.dict(os.environ, {key: "1"}, clear=True):
                    cargo_v8_env(GNU)


if __name__ == "__main__":
    unittest.main()
