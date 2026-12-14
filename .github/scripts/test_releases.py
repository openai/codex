import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import textwrap
import unittest
from unittest.mock import patch

from npm_alpha_tag import npm_alpha_tag
import publish_r2_release as r2
from releases import is_valid_release_version, should_make_latest, should_update_version


class VersionComparisonTest(unittest.TestCase):
    def test_validation_accepts_alpha_hotfix(self) -> None:
        self.assertTrue(is_valid_release_version("0.123.0-alpha.5.2"))

    def test_validation_rejects_extra_component(self) -> None:
        self.assertFalse(is_valid_release_version("0.123.0-alpha.5.2.3"))

    def test_next_alpha_after_public_release(self) -> None:
        self.assertTrue(should_update_version("0.124.0-alpha.1", "0.123.0"))

    def test_public_release_after_next_alpha(self) -> None:
        self.assertFalse(should_update_version("0.123.0", "0.124.0-alpha.1"))

    def test_hotfix_for_an_older_release_line(self) -> None:
        self.assertFalse(should_update_version("0.100.0-alpha.1.2", "0.123.0-alpha.5"))

    def test_hotfix_for_an_older_alpha(self) -> None:
        self.assertFalse(should_update_version("0.123.0-alpha.2.3", "0.123.0-alpha.10"))

    def test_hotfix_for_the_current_alpha(self) -> None:
        self.assertTrue(should_update_version("0.123.0-alpha.5.2", "0.123.0-alpha.5"))

    def test_hotfix_numbers_compare_numerically(self) -> None:
        self.assertTrue(
            should_update_version("0.123.0-alpha.5.10", "0.123.0-alpha.5.2")
        )

    def test_numbered_alpha_after_bare_alpha(self) -> None:
        self.assertTrue(should_update_version("0.123.0-alpha.1", "0.123.0-alpha"))

    def test_beta_after_alpha(self) -> None:
        self.assertTrue(should_update_version("0.123.0-beta", "0.123.0-alpha.10"))

    def test_public_release_after_beta(self) -> None:
        self.assertTrue(should_update_version("0.123.0", "0.123.0-beta.2"))

    def test_equal_version(self) -> None:
        self.assertFalse(should_update_version("0.123.0-alpha.5", "0.123.0-alpha.5"))

    def test_missing_current_version(self) -> None:
        self.assertTrue(should_update_version("0.123.0-alpha.5", ""))

    def test_invalid_current_version(self) -> None:
        self.assertTrue(should_update_version("0.123.0-alpha.5", "0.123"))

    def test_invalid_release_version(self) -> None:
        self.assertRaises(ValueError, should_update_version, "0.123", "")


class NpmAlphaTagTest(unittest.TestCase):
    def write_package(self, tarball: Path, package: str) -> None:
        content = json.dumps({"name": package}).encode()
        with tarfile.open(tarball, "w:gz") as archive:
            info = tarfile.TarInfo("package/package.json")
            info.size = len(content)
            archive.addfile(info, io.BytesIO(content))

    def test_published_tags_across_packages_and_platforms(self) -> None:
        # Each package/tag reads its own registry value, even after a partially
        # published release. Also exercise a missing pointer and dotted hotfix.
        cases = [
            (
                "@openai/codex-sdk",
                "latest",
                "0.100.0",
                "0.99.9",
                "release-0.99.9-latest",
            ),
            (
                "@openai/codex",
                "linux-x64",
                "0.99.9-linux-x64",
                "0.100.0",
                "linux-x64",
            ),
            ("@openai/codex-responses-api-proxy", "latest", None, "0.100.0", "latest"),
            (
                "@openai/codex",
                "alpha",
                "0.158.0-alpha.10",
                "0.157.0-alpha.11.1",
                "release-0.157.0-alpha.11.1-alpha",
            ),
            (
                "@openai/codex",
                "alpha-linux-x64",
                "0.158.0-alpha.10-linux-x64",
                "0.157.0-alpha.11.1",
                "release-0.157.0-alpha.11.1-alpha-linux-x64",
            ),
            (
                "@openai/codex",
                "alpha-win32-arm64",
                "0.158.0-alpha.9-win32-arm64",
                "0.158.0-alpha.10",
                "alpha-win32-arm64",
            ),
            (
                "@openai/codex-sdk",
                "alpha",
                "0.158.0-alpha.10",
                "0.158.0-alpha.10.1",
                "alpha",
            ),
            (
                "@openai/codex-responses-api-proxy",
                "alpha",
                "0.159.0-alpha.1",
                "0.158.0-alpha.10.1",
                "release-0.158.0-alpha.10.1-alpha",
            ),
            ("@openai/codex-sdk", "alpha", None, "0.158.0-alpha.10", "alpha"),
            (
                "@openai/codex",
                "alpha-linux-x64",
                "broken-linux-x64",
                "0.158.0-alpha.10",
                "alpha-linux-x64",
            ),
        ]
        with tempfile.TemporaryDirectory() as tmpdir:
            tarball = Path(tmpdir) / "package.tgz"
            for package, tag, current, version, expected in cases:
                with self.subTest(package=package, tag=tag, version=version):
                    self.write_package(tarball, package)
                    tags = {tag: current} if current is not None else {}
                    result = subprocess.CompletedProcess([], 0, json.dumps(tags))
                    with patch(
                        "npm_alpha_tag.subprocess.run", return_value=result
                    ) as run:
                        self.assertEqual(npm_alpha_tag(tarball, version, tag), expected)
                    run.assert_called_once_with(
                        [
                            "npm",
                            "view",
                            package,
                            "dist-tags",
                            "--json",
                            "--prefer-online",
                        ],
                        check=True,
                        capture_output=True,
                        text=True,
                    )

    def test_stable_tags_reject_malformed_and_prerelease_versions(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tarball = Path(tmpdir) / "package.tgz"
            self.write_package(tarball, "@openai/codex")
            for tag, current in (
                ("latest", "broken"),
                ("linux-x64", "0.100.0-alpha.1-linux-x64"),
            ):
                with self.subTest(tag=tag, current=current):
                    result = subprocess.CompletedProcess(
                        [], 0, json.dumps({tag: current})
                    )
                    with patch("npm_alpha_tag.subprocess.run", return_value=result):
                        with self.assertRaises(ValueError):
                            npm_alpha_tag(tarball, "0.99.9", tag)

    def test_registry_failure_prevents_publish(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tarball = Path(tmpdir) / "package.tgz"
            self.write_package(tarball, "@openai/codex")
            with patch(
                "npm_alpha_tag.subprocess.run",
                side_effect=subprocess.CalledProcessError(1, "npm"),
            ):
                with self.assertRaises(subprocess.CalledProcessError):
                    npm_alpha_tag(tarball, "0.158.0-alpha.10", "alpha")


class DotSlashReleaseConfigTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        github_dir = Path(__file__).resolve().parent.parent
        cls.configs = {
            filename: json.loads((github_dir / filename).read_text())["outputs"]
            for filename in (
                "dotslash-config.json",
                "dotslash-argument-comment-lint-config.json",
                "dotslash-provisioned-config.json",
            )
        }
        # Names from the published rust-v0.167.0-alpha.2 release, which has no
        # Bazel assets: https://github.com/openai/codex/releases/tag/rust-v0.167.0-alpha.2
        cls.assets = set(
            (github_dir / "scripts/fixtures/codex-0.167.0-alpha.2-assets.txt")
            .read_text()
            .splitlines()
        )

    def missing_assets(self, assets):
        return sorted(
            (filename, output_name, platform)
            for filename, outputs in self.configs.items()
            for output_name, output in outputs.items()
            for platform, config in output["platforms"].items()
            if not any(re.match(config["regex"], asset) for asset in assets)
        )

    def test_cargo_release_covers_all_configured_outputs(self):
        self.assertEqual(
            {filename: set(outputs) for filename, outputs in self.configs.items()},
            {
                "dotslash-config.json": {
                    "codex",
                    "codex-app-server",
                    "codex-responses-api-proxy",
                    "bwrap",
                    "codex-command-runner",
                    "codex-windows-sandbox-setup",
                    "codex-windows-sandbox-service",
                },
                "dotslash-argument-comment-lint-config.json": {"argument-comment-lint"},
                "dotslash-provisioned-config.json": {"codex-provisioned"},
            },
        )
        self.assertFalse(any("-bazel" in asset for asset in self.assets))
        self.assertEqual(self.missing_assets(self.assets), [])

    def test_missing_cargo_asset_is_detected(self):
        missing_asset = "codex-package-aarch64-apple-darwin.tar.zst"
        self.assertIn(missing_asset, self.assets)
        self.assertEqual(
            self.missing_assets(self.assets - {missing_asset}),
            [("dotslash-config.json", "codex", "macos-aarch64")],
        )

    def test_missing_provisioned_cargo_asset_is_detected(self):
        for arch in ("aarch64", "x86_64"):
            with self.subTest(arch=arch):
                missing_asset = f"codex-provisioned-package-{arch}-apple-darwin.tar.gz"
                self.assertIn(missing_asset, self.assets)
                self.assertEqual(
                    self.missing_assets(self.assets - {missing_asset}),
                    [
                        (
                            "dotslash-provisioned-config.json",
                            "codex-provisioned",
                            f"macos-{arch}",
                        )
                    ],
                )


@unittest.skipUnless(os.name == "posix", "Exercises the macOS Bash release step")
class MacVoiceBuildTests(unittest.TestCase):
    def run_build(self, diagnostic, first=1, second=0, *, retry=False):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "log").write_text(diagnostic)
            (root / "bazel").write_text(
                '#!/bin/sh\necho "$*" >> "$TMPDIR/calls"\n'
                'cat "$TMPDIR/log" >&2\n'
                f'if [ -f "$TMPDIR/first" ]; then exit {second}; fi\n'
                f'touch "$TMPDIR/first"\nexit {first}\n'
            )
            (root / "sleep").write_text('#!/bin/sh\necho "$1" >> "$TMPDIR/delay"\n')
            for name in ("bazel", "sleep"):
                (root / name).chmod(0o755)
            result = subprocess.run(
                ["bash", ".github/scripts/build-macos-voice.sh"],
                cwd=Path(__file__).resolve().parents[2],
                env={"PATH": f"{tmp}:{os.environ['PATH']}", "TMPDIR": tmp},
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(
                result.returncode, second if retry else first, result.stderr
            )
            calls = (root / "calls").read_text().splitlines()
            self.assertEqual(len(calls), 2 if retry else 1)
            self.assertEqual(
                calls[0].split()[-2:],
                [
                    "//codex-rs/voice-host:codex-voice-host",
                    "//third_party/voice:native_runtime",
                ],
            )
            if retry:
                self.assertEqual(calls[0], calls[1])
                self.assertIn(int((root / "delay").read_text()), range(30, 61))
            else:
                self.assertFalse((root / "delay").exists())
            self.assertFalse(list(root.glob("macos-voice.*")))

    def fetch_error(self, reason, context=""):
        cause = (
            "java.io.IOException: Error downloading [https://github.com/org/dep/archive/v1.tar.gz] "
            f"to /tmp/dep/v1.tar.gz: {reason}"
        )
        return (
            "ERROR: /repo/http.bzl:203:45: An error occurred during the fetch of repository 'dep+':\n"
            f"Error in download_and_extract: {cause}\n"
            f"ERROR: no such package '@@dep+//': {cause}\n"
            f"ERROR: /consumer/BUILD:25:10: no such package '@@dep+//': {cause}{context}\n"
            "ERROR: /voice/BUILD.bazel:1:2: Analysis failed\n"
            "ERROR: Analysis of target '//third_party/voice:native_runtime' failed; "
            "build aborted: Analysis failed\n"
            "ERROR: Build did NOT complete successfully\n"
        )

    def test_one_retry_for_network_fetch_only(self):
        self.run_build(self.fetch_error("Unknown host: github.com"), retry=True)
        timeout = self.fetch_error("java.net.SocketTimeoutException: Read timed out")
        self.run_build(timeout, second=1, retry=True)
        for status in (0, 8, 130, 143):
            self.run_build(timeout, first=status)
        self.run_build(timeout + "ERROR: Compiling Rust failed\n")
        self.run_build(timeout.replace("Error in download_and_extract:", "WARNING:"))
        self.run_build(timeout.replace("https://github.com/", "https://example.org/"))
        for reason in ("Checksum mismatch", "GET returned 403 Forbidden"):
            self.run_build(self.fetch_error(reason))

    def test_explicit_dependency_context_only_on_missing_packages(self):
        reason = "Unknown host: github.com"
        context = " and referenced by '//third_party/voice:native_runtime'"
        self.run_build(self.fetch_error(reason, context), retry=True)
        self.run_build(self.fetch_error(reason, context + ": other failure"))
        self.run_build(self.fetch_error(reason + context))


class StablePublicationTests(unittest.TestCase):
    def test_github_release_upload_and_cleanup(self):
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("Release workflow requires Bash 4.4 or newer")
        version = subprocess.check_output(
            [bash, "-c", 'echo "${BASH_VERSINFO[0]} ${BASH_VERSINFO[1]}"'],
            text=True,
        )
        if tuple(map(int, version.split())) < (4, 4):
            self.skipTest("Release workflow requires Bash 4.4 or newer")

        script = Path(__file__).resolve().with_name("publish-github-release.sh")
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            gh = root / "gh"
            gh.write_text(
                textwrap.dedent("""\
                    #!/usr/bin/env bash
                    set -euo pipefail
                    case "$1 $2" in
                      'api graphql')
                        if compgen -G 'release-*' >/dev/null; then echo true; else echo false; fi ;;
                      'api --silent')
                        [[ "$3" == "repos/test/codex/git/ref/tags/$GITHUB_REF_NAME" ]]
                        [[ -f "${3##*/}.tag" ]] || exit 5 ;;
                      'api --method')
                        case "$3 $4" in
                          'POST repos/test/codex/releases')
                            printf '%s\\n' "$@" > "release-$CREATE_ID"
                            echo "$CREATE_ID" ;;
                          'DELETE repos/test/codex/releases/'*)
                            echo "DELETE $4" >> operations
                            rm -- "release-${4##*/}" ;;
                          *) exit 99 ;;
                        esac ;;
                      'release upload')
                        echo upload >> operations
                        [[ "$3" == "$GITHUB_REF_NAME" && -f "$4" ]]
                        if [[ "$FAIL_AT" == replace ]]; then
                          mv "release-$CREATE_ID" release-999
                          exit 7
                        fi
                        [[ "$FAIL_AT" != upload ]] || exit 7 ;;
                      'release edit')
                        echo edit >> operations
                        [[ "$FAIL_AT" != edit ]] || exit 8 ;;
                      *) exit 99 ;;
                    esac
                    """)
            )
            gh.chmod(0o755)
            alpha = "rust-v0.100.0-alpha.1"
            delete = "DELETE repos/test/codex/releases"
            # Repeated tags reuse the preceding release state for a retry.
            for tag, fail_at, create_id, status, surviving_id, operations in (
                (alpha, "upload", 101, 7, None, ["upload", f"{delete}/101"]),
                (alpha, "", 102, 0, 102, ["upload", "edit"]),
                (alpha, "upload", 103, 7, 102, ["upload"]),
                ("rust-v0.100.0-alpha.2", "edit", 104, 8, 104, ["upload", "edit"]),
                ("rust-v0.100.0", "upload", 105, 7, 105, ["upload"]),
                (
                    "rust-v0.100.0-alpha.3",
                    "replace",
                    106,
                    7,
                    999,
                    ["upload", f"{delete}/106"],
                ),
                ("rust-v0.100.0-alpha.4", "missing_tag", 107, 5, None, []),
            ):
                with self.subTest(tag=tag, fail_at=fail_at):
                    directory = root / tag
                    tag_file = directory / f"{tag}.tag"
                    if not directory.exists():
                        (directory / "dist").mkdir(parents=True)
                        (directory / "dist/package.tar.gz").write_bytes(b"package")
                        (directory / "notes.md").write_text("release notes\n")
                        if fail_at != "missing_tag":
                            tag_file.touch()
                    operation_log = directory / "operations"
                    operation_log.write_text("")
                    prerelease = "-alpha." in tag
                    result = subprocess.run(
                        [bash, str(script)],
                        cwd=directory,
                        env={
                            **os.environ,
                            "PATH": f"{root}{os.pathsep}{os.environ['PATH']}",
                            "GITHUB_REPOSITORY": "test/codex",
                            "GITHUB_REPOSITORY_OWNER": "test",
                            "GITHUB_REF_NAME": tag,
                            "RELEASE_NAME": tag.removeprefix("rust-v"),
                            "RELEASE_NOTES": "notes.md",
                            "MAKE_LATEST": str(not prerelease).lower(),
                            "PRERELEASE": str(prerelease).lower(),
                            "FAIL_AT": fail_at,
                            "CREATE_ID": str(create_id),
                        },
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(result.returncode, status, result.stderr)
                    self.assertEqual(tag_file.exists(), fail_at != "missing_tag")
                    self.assertEqual(operation_log.read_text().splitlines(), operations)
                    releases = list(directory.glob("release-*"))
                    self.assertEqual(
                        [p.name for p in releases],
                        [f"release-{surviving_id}"] if surviving_id else [],
                    )
                    if surviving_id:
                        fields = releases[0].read_text().splitlines()
                        self.assertIn(f"tag_name={tag}", fields)
                        self.assertIn(f"draft={str(not prerelease).lower()}", fields)
                        self.assertIn(f"prerelease={str(prerelease).lower()}", fields)

    def test_github_latest_orders_numerically_and_allows_equal_reruns(self):
        latest = {"tag_name": "rust-v0.100.0", "draft": False, "prerelease": False}
        self.assertFalse(should_make_latest("0.99.9", latest))
        self.assertTrue(should_make_latest("0.100.0", latest))
        self.assertTrue(should_make_latest("0.101.0", latest))

    def test_github_latest_rejects_unpublished_or_unreadable_metadata(self):
        for latest in (
            {},
            {"tag_name": "rust-vunknown", "draft": False, "prerelease": False},
            {"tag_name": "rust-v0.100.0", "draft": True, "prerelease": False},
            {"tag_name": "rust-v0.100.0", "draft": False, "prerelease": True},
        ):
            with self.subTest(latest=latest):
                with self.assertRaises(ValueError):
                    should_make_latest("0.99.9", latest)

    def test_r2_checks_its_channel_and_only_repairs_unreadable_prereleases(self):
        with patch.object(r2, "run_command") as command:
            command.return_value = '{"tag_name":"rust-v0.100.0"}'
            self.assertFalse(r2.should_update_channel("endpoint", "0.99.9", "latest"))
            self.assertTrue(r2.should_update_channel("endpoint", "0.100.0", "latest"))
            self.assertIn(
                "s3://releases/codex/channels/latest", command.call_args.args[0]
            )
            command.return_value = "invalid"
            with self.assertRaises(r2.PublishError):
                r2.should_update_channel("endpoint", "0.99.9", "latest")
            self.assertTrue(
                r2.should_update_channel("endpoint", "0.99.9-alpha.1", "prerelease")
            )


class R2DownloadTests(unittest.TestCase):
    def test_retries_only_missing_or_short_downloads(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            directory = Path(tmpdir)
            files = [directory / name for name in ("complete", "partial", "missing")]
            digest = hashlib.sha256(b"ok").hexdigest()
            assets = [r2.ReleaseAsset(path, 2, digest) for path in files]

            def download(args):
                if "--clobber" not in args:
                    files[0].write_bytes(b"ok")
                    files[1].write_bytes(b"o")
                    raise subprocess.CalledProcessError(
                        1, args, stderr="unexpected EOF\n"
                    )
                self.assertEqual(
                    args[-4:], ["--pattern", "partial", "--pattern", "missing"]
                )
                self.assertNotIn("complete", args)
                for path in files[1:]:
                    path.write_bytes(b"ok")

            with (
                patch.object(r2, "run_command", side_effect=download),
                patch.object(r2.time, "sleep") as sleep,
            ):
                r2.download_assets("rust-v0.1.0", directory, assets)
            sleep.assert_called_once()
            for asset in assets:
                r2.validate_asset(asset)

    def test_retries_are_bounded_and_require_a_reported_transient_error(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            directory = Path(tmpdir)
            asset = r2.ReleaseAsset(directory / "asset", 1, "0" * 64)
            reason = "read: connection reset by peer"
            reset = f"read tcp 192.0.2.1:45678->192.0.2.2:443: {reason}"
            ipv6_reset = f"read tcp [2001:db8::1]:45678->[2001:db8::2]:443: {reason}\n"
            get = 'Get "https://example.com/asset": '
            broken = "net/http: HTTP/1.x transport connection broken: "
            stream = "stream error: stream ID 87; PROTOCOL_ERROR; received from peer"
            status = "HTTP 503: Service unavailable (url)"
            for code, message, attempts in [
                (1, "HTTP 500 (url)", 3),
                (1, "HTTP 502: Server Error (url)", 3),
                (1, f"{status}\nretry later\n", 3),
                (1, f"{status}\nHTTP Error 503. The service is unavailable.", 3),
                (1, f"{status}\nHTTP Error 403. Forbidden", 1),
                (1, f"{status}\nHTTP/1.1 403 Forbidden", 1),
                (1, f"{status}\nHTTP/2 403", 1),
                (1, f"{status}\nHTTP/2 502", 3),
                (1, f"{status}\nHTTP 429 Too Many Requests", 1),
                (1, f"{status}\nHTTP 429. Too Many Requests", 1),
                (1, f"{status}\nHTTP Error 429.", 1),
                (1, f"{status}\nHTTP/2.0 429 Too Many Requests", 1),
                (1, "HTTP/1.1 503 Service Unavailable", 1),
                (1, "HTTP Error 503.", 1),
                (1, f"{status}\nHTTP 503 Service Unavailable", 3),
                (1, f"{status}\nHTTP 502 Bad Gateway", 3),
                (1, "HTTP 503: HTTP/2 429 Too Many Requests", 1),
                (1, f"{status}\nHTTP/1.1\t429 Too Many Requests", 1),
                (1, "HTTP 503: HTTP 200 OK is required; retry later", 3),
                (1, f"{status}\nExpected HTTP 200, got HTTP 429", 1),
                (1, f"{status}\nUpstream returned HTTP 403 (forbidden)", 1),
                (1, f"{status}\nHTTP 502, then HTTP Error 403.", 1),
                (1, f"{status}\nHTTP 502 (HTTP/2 429)", 1),
                (1, "HTTP 503: Upstream returned HTTP 502", 3),
                (1, f"{status}\nNotHTTP 403 and HTTP 4030", 3),
                (1, f"{status}\nHTTP 502\nHTTP 403", 1),
                (1, f"{status}\nHTTP 502\ncontext canceled", 1),
                (1, "HTTP 504: Gateway Timeout", 3),
                (1, "non-200 OK status code: 503 Service Unavailable", 3),
                (1, "unexpected EOF", 3),
                (1, reset, 3),
                (1, ipv6_reset, 3),
                (1, get + "EOF", 3),
                (1, get + "unexpected EOF", 3),
                (1, get + broken + "unexpected EOF", 3),
                (1, get + broken + reset, 3),
                (1, get + broken + "EOF", 1),
                (1, get + broken + reset + "\nHTTP 403", 1),
                (1, get + broken + "context canceled", 1),
                (1, get + reset, 3),
                (1, stream, 3),
                (1, get + "context canceled", 1),
                (1, 'Post "https://example.com/asset": EOF', 1),
                (1, f"{get}EOF\nHTTP 403: Forbidden", 1),
                (1, stream.replace("PROTOCOL_ERROR", "CANCEL"), 1),
                (1, f"{stream}\ncontext canceled", 1),
                (1, f"{status}\n{stream}", 1),
                (1, f"{status}\n{get}{reset}", 1),
                (1, f"{status}\n{get}context canceled", 1),
                (1, f"{status}\nEOF", 1),
                (1, "connection reset by peer", 1),
                (1, reset.replace("connection reset by peer", "i/o timeout"), 1),
                (1, f"HTTP 403: Forbidden\n{reset}", 1),
                (1, f"HTTP 503: Unavailable\n{reset}", 1),
                (1, f"{reset}\ncontext canceled", 1),
                (2, reset, 1),
                (1, "non-200 OK status code: 403 Forbidden", 1),
                (1, "non-200 OK status code: 501 Not Implemented", 1),
                (1, "error: non-200 OK status code: 503 Service Unavailable", 1),
                (1, "non-200 OK status code: 5030", 1),
                (1, "HTTP 403: Forbidden (url)\nUpstream returned HTTP 503", 1),
                (1, "HTTP 503: Unavailable\nHTTP 403: Forbidden", 1),
                (1, "HTTP 503: Unavailable\nnon-200 OK status code: 403 Forbidden", 1),
                (1, "non-200 OK status code: 503 Service Unavailable\nHTTP 403", 1),
                (1, "HTTP 503: Unavailable\ncontext canceled", 1),
                (1, "EOF", 1),
                (1, "unexpected EOF\nHTTP 403: Forbidden", 1),
                (1, "no assets match the file pattern", 1),
                (2, "HTTP 502: Server Error (url)", 1),
                (2, "unexpected EOF", 1),
            ]:
                error = subprocess.CalledProcessError(code, "gh", stderr=message)
                with (
                    self.subTest(code=code, message=message),
                    patch.object(r2, "run_command", side_effect=error) as download,
                    patch.object(r2.time, "sleep") as sleep,
                ):
                    with self.assertRaises(r2.PublishError):
                        r2.download_assets("rust-v0.1.0", directory, [asset])
                    self.assertEqual(download.call_count, attempts)
                    self.assertEqual(sleep.call_count, attempts - 1)

    def test_complete_download_can_end_with_unexpected_eof(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            directory = Path(tmpdir)
            digest = hashlib.sha256(b"ok").hexdigest()
            assets = [
                r2.ReleaseAsset(directory / name, 2, digest) for name in ("a", "b")
            ]

            def download(args):
                if command.call_count == 1:
                    assets[0].path.write_bytes(b"ok")
                elif command.call_count == 3:
                    assets[1].path.write_bytes(b"ok")
                raise subprocess.CalledProcessError(1, args, stderr="unexpected EOF")

            with (
                patch.object(r2, "run_command", side_effect=download) as command,
                patch.object(r2.time, "sleep") as sleep,
            ):
                r2.download_assets("rust-v0.1.0", directory, assets)
            self.assertEqual(command.call_count, 3)
            self.assertEqual(sleep.call_count, 2)

    def test_failed_download_with_a_bad_digest_is_terminal(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            directory = Path(tmpdir)
            asset = r2.ReleaseAsset(
                directory / "asset", 2, hashlib.sha256(b"ok").hexdigest()
            )
            asset.path.write_bytes(b"no")
            error = subprocess.CalledProcessError(1, "gh", stderr="unexpected EOF")
            with patch.object(r2, "run_command", side_effect=error) as download:
                with self.assertRaisesRegex(r2.PublishError, "GitHub asset mismatch"):
                    r2.download_assets("rust-v0.1.0", directory, [asset])
                download.assert_called_once()


if __name__ == "__main__":
    unittest.main()
