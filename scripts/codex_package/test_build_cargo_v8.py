"""Check the native inputs shared by Cargo CI and package builds."""

import hashlib
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(os.environ["CODEX_REPO_ROOT"]) / "codex-rs/scripts"))

import build_cargo_v8


class CargoV8Test(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "bazel-out").mkdir()
        self.binding = self.root / "bazel-out/binding.rs"
        self.binding.write_text("binding")
        env = patch.dict(os.environ, {"CODEX_V8_GIT_BASH": "bash"}, clear=True)
        env.start()
        self.addCleanup(env.stop)

    def test_build_and_query_use_the_same_platform_and_inputs(self):
        for target in [*build_cargo_v8.UNIX_PLATFORMS, *build_cargo_v8.WINDOWS_TARGETS]:
            windows = target.endswith("-msvc")
            name = "rusty_v8.lib" if windows else "librusty_v8.a"
            archive = self.root / "bazel-out" / name
            archive.write_bytes(b"archive")
            files = f"INFO: done\nbazel-out/binding.rs\nbazel-out/{name}\n"
            with (
                self.subTest(target=target),
                patch("subprocess.run") as build,
                patch(
                    "subprocess.check_output", side_effect=[files, str(self.root)]
                ) as query,
            ):
                env = build_cargo_v8.cargo_env(target)
                self.assertEqual(
                    env,
                    {
                        "RUSTY_V8_ARCHIVE": str(archive),
                        "RUSTY_V8_SRC_BINDING_PATH": str(self.binding),
                        "RUSTY_V8_ARCHIVE_SHA256": hashlib.sha256(
                            b"archive"
                        ).hexdigest(),
                    },
                )
                args = build.call_args.args[0]
                query_args = query.call_args_list[0].args[0]
                platform = next(arg for arg in args if arg.startswith("--platforms="))
                self.assertIn(platform, query_args)
                labels = args[args.index("--", args.index("build")) + 1 :]
                self.assertEqual(query_args[-1], f"set({' '.join(labels)})")
                if windows:
                    self.assertIn("--windows-msvc-host-platform", args)
                    self.assertTrue(platform.endswith(target))
                    self.assertIn("native_windows_archive_for_target", labels[0])
                    self.assertIn("native_windows_binding_for_target", labels[1])
                else:
                    self.assertIn(
                        "sandbox_release_pair_" + target.replace("-", "_"), labels[0]
                    )

    def test_digest_changes_when_archive_is_replaced_at_the_same_path(self):
        archive = self.root / "libv8.a"
        with patch.object(
            build_cargo_v8, "build_outputs", return_value={archive, self.binding}
        ):
            target = "x86_64-unknown-linux-gnu"
            with self.assertRaisesRegex(RuntimeError, "Expected one native archive"):
                build_cargo_v8.cargo_env(target)
            archive.write_bytes(b"first")
            first = build_cargo_v8.cargo_env(target)["RUSTY_V8_ARCHIVE_SHA256"]
            archive.write_bytes(b"second")
            second = build_cargo_v8.cargo_env(target)["RUSTY_V8_ARCHIVE_SHA256"]
            self.assertNotEqual(first, second)


if __name__ == "__main__":
    unittest.main()
