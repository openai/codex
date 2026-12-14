import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("staple_macos_app.sh")
DISCONNECT = (
    'Error Domain=NSURLErrorDomain Code=-1005 "The network connection was lost." '
    "UserInfo={_NSURLErrorRelatedURLSessionTaskErrorKey=(\n"
    '    "LocalDataTask <example>.<1>"\n'
    "), NSErrorFailingURLStringKey=https://api.apple-cloudkit.com/database/1/"
    "com.apple.gk.ticket-delivery/production/public/records/lookup, _kCFStreamErrorDomainKey=4}"
)


class StaplerTest(unittest.TestCase):
    def run_stapler(self, action, failures, message=DISCONNECT, status=68):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            xcrun = root / "xcrun"
            xcrun.write_text(
                "#!/bin/bash\n"
                '[[ $# == 3 && $1 == stapler && $3 == "Test App.app" ]] || exit 99\n'
                'echo "$2" >> calls\n'
                'if [[ $2 == "$ACTION" && $(grep -cx "$2" calls) -le $FAILURES ]]; then\n'
                '  echo "$MESSAGE" >&2\n'
                '  exit "$STATUS"\n'
                "fi\n"
            )
            sleep = root / "sleep"
            sleep.write_text("#!/bin/bash\nexit 0\n")
            xcrun.chmod(0o755)
            sleep.chmod(0o755)
            result = subprocess.run(
                ["bash", str(SCRIPT), "Test App.app"],
                cwd=root,
                env={
                    "PATH": f"{root}:{os.defpath}",
                    "ACTION": action,
                    "FAILURES": str(failures),
                    "MESSAGE": message,
                    "STATUS": str(status),
                },
                capture_output=True,
                timeout=5,
                check=False,
            )
            return result.returncode, (root / "calls").read_text().splitlines()

    def test_retries_only_the_failed_operation(self):
        self.assertEqual(self.run_stapler("staple", 0), (0, ["staple", "validate"]))
        self.assertEqual(
            self.run_stapler("staple", 1), (0, ["staple", "staple", "validate"])
        )
        self.assertEqual(
            self.run_stapler("validate", 2), (0, ["staple"] + ["validate"] * 3)
        )

    def test_retries_numeric_cloudkit_api_versions(self):
        for version in ("2", "12"):
            with self.subTest(version=version):
                message = DISCONNECT.replace("/1/", f"/{version}/")
                self.assertEqual(
                    self.run_stapler("validate", 1, message),
                    (0, ["staple", "validate", "validate"]),
                )

    def test_exhaustion_and_other_failures_stop_verification(self):
        self.assertEqual(self.run_stapler("staple", 3), (68, ["staple"] * 3))
        for message, status in [
            ("Invalid ticket", 68),
            (DISCONNECT.replace("-1005", "-1200"), 68),
            (DISCONNECT.replace("apple-cloudkit.com", "example.invalid"), 68),
            (DISCONNECT.replace("https://", "http://"), 68),
            (DISCONNECT.replace("https://", "https://example.invalid/https://"), 68),
            (
                DISCONNECT.replace(
                    "https://", "https://example.invalid/?url=x,https://"
                ),
                68,
            ),
            (
                DISCONNECT.replace(
                    "https://", "https://example.invalid/?NSErrorFailingURLKey=https://"
                ),
                68,
            ),
            (DISCONNECT.replace("api.apple", "api-apple"), 68),
            (DISCONNECT.replace("/1/", "//"), 68),
            (DISCONNECT.replace("/1/", "/2beta/"), 68),
            (DISCONNECT.replace("/1/", "/1.2/"), 68),
            (DISCONNECT.replace("com.apple.gk", "com-apple-gk"), 68),
            (DISCONNECT.replace("production", "development"), 68),
            (DISCONNECT.replace("lookup", "lookup/other"), 68),
            (DISCONNECT.replace("lookup", "lookups"), 68),
            (DISCONNECT, 65),
        ]:
            with self.subTest(message=message, status=status):
                self.assertEqual(
                    self.run_stapler("validate", 1, message, status),
                    (status, ["staple", "validate"]),
                )
