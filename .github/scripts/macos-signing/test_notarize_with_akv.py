import base64
import contextlib
import hashlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import call, patch

SIGNING_DIRECTORY = Path(__file__).resolve().parent
sys.path.insert(0, str(SIGNING_DIRECTORY))
import notarize_with_akv as notary  # noqa: E402

CONFIGURATION = notary.NotarizationConfiguration(
    "01234567-89ab-cdef-0123-456789abcdef",
    "APPLEKEY01",
    "notary-vault",
    "example-signing-key",
    "0123456789abcdef" * 2,
)
ENVIRONMENT = {
    "AZURE_KEYVAULT_NAME": CONFIGURATION.vault_name,
    "APPLE_NOTARIZATION_AKV_KEY_NAME": CONFIGURATION.vault_key_name,
}
CREDENTIALS = {
    "awsAccessKeyId": "temporary-access-key",
    "awsSecretAccessKey": "temporary-secret-key",
    "awsSessionToken": "temporary-session-token",
    "bucket": "apple-notary-bucket",
    "object": "uploads/release artifact.dmg",
}


def response(payload):
    result = io.BytesIO(
        json.dumps(payload).encode() if isinstance(payload, dict) else payload
    )
    result.status = 200
    return result


def http_error(code, retry_after=""):
    return notary.urllib.error.HTTPError(
        "", code, "secret", {"Retry-After": retry_after}, response(b"secret")
    )


def azure_response(payload):
    return subprocess.CompletedProcess([], 0, stdout=json.dumps(payload), stderr="")


class NotarizationTest(unittest.TestCase):
    def test_validates_the_apple_key_tags_and_pins_its_version(self) -> None:
        metadata = {
            "id": CONFIGURATION.versioned_key_id,
            "apple_key_id": "APPLEKEY01",
            "apple_issuer_id": CONFIGURATION.issuer_id,
        }
        with (
            patch.dict(os.environ, ENVIRONMENT, clear=True),
            patch.object(
                notary.subprocess,
                "run",
                return_value=azure_response(metadata),
            ) as show,
        ):
            self.assertEqual(
                notary.NotarizationConfiguration.from_environment(),
                CONFIGURATION,
            )
            show.return_value = azure_response({**metadata, "apple_key_id": None})
            with self.assertRaisesRegex(notary.NotarizationError, "apple-key-id tag"):
                notary.NotarizationConfiguration.from_environment()
            for issuer_id in (None, "", "   "):
                with self.subTest(issuer_id=issuer_id):
                    show.return_value = azure_response(
                        {**metadata, "apple_issuer_id": issuer_id}
                    )
                    with self.assertRaisesRegex(
                        notary.NotarizationError, "apple-issuer-id tag"
                    ):
                        notary.NotarizationConfiguration.from_environment()
            show.return_value = azure_response(
                {**metadata, "apple_issuer_id": "invalid-issuer"}
            )
            with self.assertRaisesRegex(notary.NotarizationError, "valid UUID"):
                notary.NotarizationConfiguration.from_environment()
        self.assertIn(
            '{id:key.kid,apple_key_id:tags."apple-key-id",'
            'apple_issuer_id:tags."apple-issuer-id"}',
            show.call_args.args[0],
        )

        invalid_environment = {
            **ENVIRONMENT,
            "APPLE_NOTARIZATION_AKV_KEY_NAME": "../bad",
        }
        with (
            patch.dict(os.environ, invalid_environment, clear=True),
            self.assertRaisesRegex(notary.NotarizationError, "key name"),
        ):
            notary.NotarizationConfiguration.from_environment()

    def test_signs_the_notary_scoped_digest_with_the_pinned_key(self) -> None:
        signature = bytes(range(64))
        payload = {
            "kid": CONFIGURATION.versioned_key_id,
            "value": notary.base64url_encode(signature),
        }
        with patch.object(
            notary.subprocess, "run", return_value=azure_response(payload)
        ) as sign:
            token = notary.create_apple_jwt(CONFIGURATION, issued_at=1_780_000_000)
        header, claims, encoded_signature = token.split(".")
        self.assertEqual(
            json.loads(notary.base64url_decode(header))["kid"], "APPLEKEY01"
        )
        self.assertEqual(
            json.loads(notary.base64url_decode(claims))["iss"], CONFIGURATION.issuer_id
        )
        self.assertEqual(
            json.loads(notary.base64url_decode(claims))["scope"],
            ["/notary/v2"],
        )
        self.assertEqual(notary.base64url_decode(encoded_signature), signature)
        command = sign.call_args.args[0]
        body = json.loads(command[command.index("--body") + 1])
        self.assertEqual(body["alg"], "ES256")
        self.assertEqual(
            notary.base64url_decode(body["value"]),
            hashlib.sha256(f"{header}.{claims}".encode()).digest(),
        )

    def test_rejects_wrong_key_versions_and_invalid_signatures(self) -> None:
        cases = (
            (
                CONFIGURATION.versioned_key_id + "wrong",
                bytes(64),
                "unexpected key version",
            ),
            (CONFIGURATION.versioned_key_id, b"short", "64 JOSE"),
        )
        for key_id, signature, message in cases:
            payload = {"kid": key_id, "value": notary.base64url_encode(signature)}
            with (
                self.subTest(message=message),
                patch.object(
                    notary.subprocess,
                    "run",
                    return_value=azure_response(payload),
                ),
                self.assertRaisesRegex(notary.NotarizationError, message),
            ):
                notary.create_apple_jwt(CONFIGURATION, issued_at=1)

    def test_signer_service_refreshes_tokens_without_azure(self):
        environment = {
            "APPLE_NOTARIZATION_BACKEND": "signer-service",
            "APPLE_NOTARIZATION_ISSUER_ID": CONFIGURATION.issuer_id,
            "APPLE_NOTARIZATION_KEY_ID": CONFIGURATION.apple_key_id,
            "APPLE_NOTARIZATION_SIGNER_ENDPOINT": "https://signer.example.com",
            "APPLE_NOTARIZATION_SIGNER_PURPOSE": "test-notarization",
            "APPLE_NOTARIZATION_SIGNER_KEY_ID": "expected-key",
            "APPLE_NOTARIZATION_SIGNER_PROTO": "/tmp/notarization_signer.proto",
            "ACTIONS_ID_TOKEN_REQUEST_URL": "https://pipelines.actions.githubusercontent.com/token",
            "ACTIONS_ID_TOKEN_REQUEST_TOKEN": "request-secret",
        }
        with (
            tempfile.NamedTemporaryFile() as artifact,
            patch.dict(os.environ, environment, clear=True),
            patch.object(
                sys, "argv", ["notarize_with_akv.py", "--file", artifact.name]
            ),
            patch.object(notary.time, "time", side_effect=[1, 900, 900]),
            patch.object(
                notary,
                "json_request",
                side_effect=[
                    {"data": {"id": "submission-1", "attributes": CREDENTIALS}},
                    {"data": {"attributes": {"status": "Accepted"}}},
                ],
            ) as request,
            patch.object(notary, "upload_to_apple_s3"),
            patch.object(
                notary.urllib.request,
                "urlopen",
                side_effect=[
                    response({"value": "first-oidc"}),
                    response({"value": "fresh-oidc"}),
                ],
            ),
            patch.object(
                notary.subprocess,
                "run",
                return_value=azure_response(
                    {
                        "keyId": "expected-key",
                        "algorithm": "SIGNING_ALGORITHM_ECDSA_P256_SHA256",
                        "signature": base64.b64encode(bytes(64)).decode(),
                    }
                ),
            ) as sign,
        ):
            self.assertEqual(notary.main(), 0)
        self.assertEqual(
            [
                json.loads(notary.base64url_decode(entry.args[1].split(".")[1]))["iat"]
                for entry in request.call_args_list
            ],
            [1, 900],
        )
        self.assertEqual(
            [entry.args[0][0] for entry in sign.call_args_list], ["grpcurl", "grpcurl"]
        )
        self.assertEqual(
            [
                entry.kwargs["env"]["NOTARIZATION_OIDC_TOKEN"]
                for entry in sign.call_args_list
            ],
            ["first-oidc", "fresh-oidc"],
        )

    def test_uploads_polls_and_retains_sanitized_apple_diagnostics(self) -> None:
        signature = azure_response(
            {
                "kid": CONFIGURATION.versioned_key_id,
                "value": notary.base64url_encode(bytes(64)),
            }
        )
        responses = [
            response({"data": {"id": "submission-1", "attributes": CREDENTIALS}}),
            response(b""),
            response({"data": {"attributes": {"status": "In Progress"}}}),
            http_error(429, "45"),
            response({"data": {"attributes": {"status": "Accepted"}}}),
            OSError("secret"),
            response(
                {
                    "data": {
                        "attributes": {
                            "developerLogUrl": "https://logs.example.com/log"
                        }
                    }
                }
            ),
            response(b'{"status":"Accepted"}'),
        ]
        with tempfile.TemporaryDirectory() as directory:
            artifact, log = (
                Path(directory) / "codex.zip",
                Path(directory) / "notary-log.json",
            )
            artifact.write_bytes(b"signed release binary")
            output = io.StringIO()
            with (
                patch.object(notary.subprocess, "run", return_value=signature),
                patch.object(
                    notary.urllib.request, "urlopen", side_effect=responses
                ) as requests,
                patch.object(notary.time, "sleep") as sleep,
                patch.object(notary.random, "uniform", return_value=5),
                contextlib.redirect_stdout(output),
                contextlib.redirect_stderr(output),
            ):
                submission = notary.notarize(
                    artifact, CONFIGURATION, max_wait_seconds=600, report_log=log
                )
            self.assertEqual(submission, "submission-1")
            self.assertEqual(json.loads(log.read_text()), {"status": "Accepted"})
            self.assertEqual(sleep.call_args_list, [call(10), call(50), call(10)])
            self.assertEqual(output.getvalue().count("Apple Notary API POST"), 1)
            self.assertIn("http_status=200", output.getvalue())
            self.assertIn("HTTP 429", output.getvalue())
            self.assertIn("log lookup after Accepted", output.getvalue())
            self.assertEqual(
                requests.call_args_list[-1].args, ("https://logs.example.com/log",)
            )
            upload = requests.call_args_list[1].args[0]
            self.assertEqual(upload.get_method(), "PUT")
            self.assertNotIn("temporary-secret-key", upload.get_header("Authorization"))
            self.assertNotIn("secret", output.getvalue())

    def test_submission_failure_logs_timing_without_retrying_or_exposing_secrets(self):
        for error, status in [(http_error(500), "500"), (OSError("secret"), "unknown")]:
            with (
                self.subTest(status=status),
                patch.object(notary, "create_apple_jwt", return_value="secret-token"),
                patch.object(
                    notary.urllib.request, "urlopen", side_effect=error
                ) as send,
                patch.object(notary.time, "monotonic", side_effect=[1.0, 1.25]),
                contextlib.redirect_stdout(io.StringIO()) as output,
                self.assertRaises(notary.NotarizationError),
            ):
                notary.notarize(
                    Path(__file__), None, max_wait_seconds=600, report_log=None
                )
            send.assert_called_once()
            self.assertEqual(send.call_args.args[0].get_method(), "POST")
            self.assertRegex(
                output.getvalue(),
                rf"^Apple Notary API POST started_at=\S+\+00:00 duration_ms=250 http_status={status}$",
            )
            self.assertNotIn("secret", output.getvalue())

    def test_poll_retries_stop_at_limit_deadline_or_permanent_error(self):
        cases = [(503, 600, [5, 30, 60]), (503, 5, []), (401, 600, [])]
        for code, wait, delays in cases:
            responses = [
                response({"data": {"id": "submission-1", "attributes": CREDENTIALS}}),
                response(b""),
                *(http_error(code) for _ in range(len(delays) + 1)),
            ]
            with (
                self.subTest(code=code, wait=wait),
                patch.object(notary, "create_apple_jwt", return_value="token"),
                patch.object(notary.urllib.request, "urlopen", side_effect=responses),
                patch.object(notary.random, "uniform", return_value=0),
                patch.object(notary.time, "sleep") as sleep,
            ):
                message = f"status poll: .*HTTP {code}"
                with self.assertRaisesRegex(notary.NotarizationError, message):
                    notary.notarize(
                        Path(__file__), None, max_wait_seconds=wait, report_log=None
                    )
                self.assertEqual(
                    sleep.call_args_list, [call(delay) for delay in delays]
                )

    def test_retry_after_legacy_http_date_is_utc(self):
        self.addCleanup(notary.time.tzset)
        with (
            patch.dict(os.environ, {"TZ": "PST8"}),
            patch.object(notary.time, "time", return_value=0),
        ):
            notary.time.tzset()
            self.assertEqual(notary.retry_after_seconds("Thu Jan  1 00:00:30 1970"), 30)

    def test_retry_interrupts_a_stalled_read_and_restores_the_timer(self):
        def stalled(*_args, **_kwargs):
            notary.time.sleep(2)
            self.fail("retry was not interrupted")

        previous = notary.signal.getsignal(notary.signal.SIGALRM)
        with (
            patch.object(notary, "json_request", stalled),
            self.assertRaisesRegex(notary.NotarizationError, "retry deadline"),
        ):
            notary.retry_json_get("url", "token", notary.time.monotonic() + 0.1)
        self.assertEqual(notary.signal.getsignal(notary.signal.SIGALRM), previous)
        self.assertEqual(notary.signal.getitimer(notary.signal.ITIMER_REAL), (0, 0))

    def test_retry_refresh_and_get_share_the_remaining_budget(self):
        # Backoff crosses the refresh threshold. Signing spends two of the
        # remaining five seconds, leaving only three for the Apple GET.
        now = 0
        threshold = notary.JWT_LIFETIME_SECONDS - 60

        def advance(seconds):
            nonlocal now
            now += seconds

        def sign(*_args, timeout=None, **_kwargs):
            if now:
                self.assertEqual(timeout, 5)
                advance(2)
            else:
                self.assertIsNone(timeout)
            return azure_response(
                {
                    "kid": CONFIGURATION.versioned_key_id,
                    "value": notary.base64url_encode(bytes(64)),
                }
            )

        with (
            patch.object(notary.time, "monotonic", lambda: now),
            patch.object(
                notary.time, "time", side_effect=[0, threshold - 1, threshold]
            ),
            patch.object(notary.time, "sleep", advance),
            patch.object(notary.random, "uniform", return_value=0),
            patch.object(notary.subprocess, "run", sign),
            patch.object(notary, "upload_to_apple_s3"),
            patch.object(
                notary,
                "json_request",
                side_effect=[
                    {"data": {"id": "submission-1", "attributes": CREDENTIALS}},
                    notary.TransientNotaryError("HTTP 503"),
                    {"data": {"attributes": {"status": "Accepted"}}},
                ],
            ) as request,
        ):
            notary.notarize(
                Path(__file__), CONFIGURATION, max_wait_seconds=10, report_log=None
            )
        self.assertEqual(request.call_args.kwargs["timeout"], 3)
        self.assertNotEqual(
            request.call_args_list[1].args[1], request.call_args.args[1]
        )

    def test_late_success_is_rejected_on_retry_but_allowed_on_final_poll(self):
        def poll(*, retry):
            now = 0

            def advance(seconds):
                nonlocal now
                now += seconds

            def request(_url, _token, *, body=None, timeout=60):
                if body is not None:
                    return {"data": {"id": "submission-1", "attributes": CREDENTIALS}}
                if now == 0:
                    if retry:
                        raise notary.TransientNotaryError("HTTP 503")
                    return {"data": {"attributes": {"status": "In Progress"}}}
                self.assertEqual(timeout, 5 if retry else 60)
                # Four seconds for headers and four for the body. Neither socket
                # operation times out, but together they exceed the retry budget.
                advance(8)
                return {"data": {"attributes": {"status": "Accepted"}}}

            with (
                patch.object(notary, "create_apple_jwt", return_value="token"),
                patch.object(notary, "upload_to_apple_s3"),
                patch.object(notary, "json_request", request),
                patch.object(notary.random, "uniform", return_value=0),
                patch.object(notary.time, "monotonic", lambda: now),
                patch.object(notary.time, "sleep", advance),
            ):
                return notary.notarize(
                    Path(__file__), None, max_wait_seconds=10, report_log=None
                )

        self.assertEqual(poll(retry=False), "submission-1")
        with self.assertRaisesRegex(
            notary.NotarizationError, "status poll: retry deadline"
        ):
            poll(retry=True)


class NotarizationWrapperTest(unittest.TestCase):
    def test_binary_and_dmg_wrappers_preserve_notarization_contracts(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root, tools = Path(directory), Path(directory) / "tools"
            tools.mkdir()
            call_log = root / "calls.txt"
            environment = {
                **os.environ,
                **ENVIRONMENT,
                "PATH": f"{tools}:{os.environ['PATH']}",
                "RUNNER_TEMP": str(root),
                "CALL_LOG": str(call_log),
            }
            for name in ("az", "python3", "rcodesign"):
                body = (
                    "exit 0"
                    if name == "az"
                    else f'printf "{name} %s\\n" "$*" >> "$CALL_LOG"'
                )
                executable = tools / name
                executable.write_text(
                    f"#!/usr/bin/env bash\nset -euo pipefail\n{body}\n"
                )
                executable.chmod(0o755)
            for kind, backend in (
                ("binary", "akv"),
                ("dmg", "akv"),
                ("binary", "signer-service"),
            ):
                selected_environment = dict(environment)
                if backend == "signer-service":
                    selected_environment["APPLE_NOTARIZATION_BACKEND"] = backend
                    for name in ENVIRONMENT:
                        selected_environment.pop(name, None)
                with self.subTest(kind=kind, backend=backend):
                    artifact = root / ("codex.dmg" if kind == "dmg" else "codex")
                    artifact.write_bytes(b"signed release artifact")
                    subprocess.run(
                        [
                            str(
                                SIGNING_DIRECTORY / f"notarize_macos_{kind}_with_akv.sh"
                            ),
                            f"--{kind}",
                            str(artifact),
                            "--report-dir",
                            str(root / "report"),
                        ],
                        env=selected_environment,
                        check=True,
                        capture_output=True,
                        text=True,
                    )
                    calls = call_log.read_text().splitlines()
                    self.assertIn("notarize_with_akv.py --file", calls[0])
                    if kind == "dmg":
                        self.assertEqual(calls[1], f"rcodesign staple {artifact}")
                    else:
                        self.assertEqual(len(calls), 1)
                    self.assertEqual(list(root.rglob("*.p8")), [])
                    call_log.unlink()


if __name__ == "__main__":
    unittest.main()
