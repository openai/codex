import asyncio
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from functools import partial
from pathlib import Path
from types import SimpleNamespace

import pytest

from openai_codex import CodexConfig, TransportClosedError
from openai_codex.async_client import AsyncCodexClient
from openai_codex.client import CodexClient
from openai_codex.generated.v2_all import IdleThreadStatus, ThreadReadResponse


def test_transport_failure_reaches_pending_and_future_requests() -> None:
    router = CodexClient()._router
    pending = router.create_response_waiter("first", lambda value: value)
    error = TransportClosedError("stdout closed")
    router.fail_all(error)

    assert pending.exception(timeout=0) is error
    with pytest.raises(TransportClosedError, match="stdout closed"):
        router.create_response_waiter("next", lambda value: value)
    with pytest.raises(TransportClosedError, match="stdout closed"), router.pending_turn("thread"):
        pytest.fail("Cannot begin a turn after EOF")


def test_no_writes_to_a_child_that_closed_stdout() -> None:
    server = "import os, sys; os.close(1); sys.stdin.read()"
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server))
    with CodexClient(config) as client:
        with pytest.raises(TransportClosedError):
            client.next_notification()
        with pytest.raises(TransportClosedError):
            client.notify("initialized", None)


@pytest.mark.parametrize("login", [False, True], ids=["global", "login"])
def test_notification_readers_drain_buffered_messages_then_observe_eof(login: bool) -> None:
    client = CodexClient()
    if login:
        ready = client._coerce_notification(
            "account/login/completed", {"loginId": "attempt", "success": True}
        )
        read = partial(client.next_login_notification, "attempt")
    else:
        ready = client._coerce_notification("fixture/ready", {})
        read = client.next_notification
    client._router.route_notification(ready)
    if login:
        client.register_login_notifications("attempt")
    client._router.fail_all(TransportClosedError("stdout closed"))

    assert read() == ready
    errors: list[str] = []

    def read_after_eof() -> None:
        for _ in range(2):
            try:
                read()
            except TransportClosedError as exc:
                errors.append(str(exc))

    reader = threading.Thread(target=read_after_eof, daemon=True)
    reader.start()
    reader.join(timeout=5)
    assert not reader.is_alive()
    assert errors == ["stdout closed", "stdout closed"]


def test_late_turn_registration_fails_after_eof() -> None:
    client = CodexClient()
    client._router.fail_all(TransportClosedError("stdout closed"))

    with pytest.raises(TransportClosedError, match="stdout closed"):
        client.register_turn_notifications("late")


def test_restart_delivers_only_the_new_process_notifications() -> None:
    server = """
import sys
print('{"method":"fixture/ready","params":{}}', flush=True)
sys.stdin.read()
"""
    client = CodexClient(CodexConfig(launch_args_override=(sys.executable, "-c", server)))
    for _ in range(2):
        with client:
            assert client.next_notification().method == "fixture/ready"


def test_retry_after_interrupted_launch_uses_open_queues(monkeypatch: pytest.MonkeyPatch) -> None:
    server = """
import sys
print('{"method":"fixture/ready","params":{}}', flush=True)
sys.stdin.read()
"""
    client = CodexClient(CodexConfig(launch_args_override=(sys.executable, "-c", server)))

    child = None

    def interrupt() -> None:
        nonlocal child
        child = client._proc
        raise KeyboardInterrupt

    with monkeypatch.context() as patch:
        patch.setattr(client, "_start_stderr_drain_thread", interrupt)
        with pytest.raises(KeyboardInterrupt):
            client.start()
    assert child and child.stdout and child.stderr
    assert child.poll() is not None
    assert child.stdout.closed and child.stderr.closed
    client.close()
    with client:
        assert client.next_notification().method == "fixture/ready"


@pytest.mark.parametrize("asynchronous", [False, True])
def test_restart_during_backoff_stops_retries(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, asynchronous: bool
) -> None:
    attempts = tmp_path / "requests"
    server = """
import json
import sys
for line in sys.stdin:
    with open(sys.argv[1], "a") as log:
        print(json.loads(line)["method"], file=log)
    error = {"code": -32000, "message": "busy", "data": {"codex_error_info": "server_overloaded"}}
    print(json.dumps({"id": json.loads(line)["id"], "error": error}), flush=True)
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server, str(attempts)))
    async_client = AsyncCodexClient(config)
    client = async_client._sync

    def restart(_low: float, _high: float) -> float:
        client.close()
        client.start()
        return 0

    monkeypatch.setattr("random.uniform", restart)
    with client, pytest.raises(TransportClosedError):
        if asynchronous:
            asyncio.run(
                async_client.request_with_retry_on_overload(
                    "thread/read", {}, response_model=ThreadReadResponse
                )
            )
        else:
            client.request_with_retry_on_overload(
                "thread/read", {}, response_model=ThreadReadResponse
            )
    assert attempts.read_text().splitlines() == ["thread/read"]


@pytest.mark.parametrize(
    "operation", ["turn", "turn-reply", "goal", "context-lock", "context", "login"]
)
def test_restart_does_not_transfer_an_in_flight_operation_to_the_new_process(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, operation: str
) -> None:
    received = tmp_path / "received"
    server = """
import sys
from pathlib import Path
if sys.stdin.readline():
    Path(sys.argv[1]).touch()
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server, str(received)))
    with CodexClient(config) as client:

        def restart(_version: str | None = None) -> None:
            client.close()
            client.start()

        request = client._request_raw
        start_lock = client._thread_start_lock

        @contextmanager
        def restart_after_lock(thread_id):
            with start_lock(thread_id) as router:
                restart()
                yield router

        def respond(method, params, **kwargs):
            if operation == "turn-reply" and method == "turn/start":
                restart()
                return {"turn": {"id": "old", "status": "inProgress", "items": []}}
            if method == "thread/read":
                if operation == "context":
                    restart()
                return {}
            if method == "thread/goal/clear":
                restart()
                return {"cleared": True}
            if method == "account/login/start":
                restart()
                return {"type": "chatgpt", "loginId": "old", "authUrl": "https://example.invalid"}
            return request(method, params, **kwargs)

        idle = SimpleNamespace(root=IdleThreadStatus(type="idle"))
        thread = SimpleNamespace(status=idle, ephemeral=False, path="session")
        monkeypatch.setattr(
            ThreadReadResponse, "model_validate", lambda _: SimpleNamespace(thread=thread)
        )
        monkeypatch.setattr(client, "_request_raw", respond)
        monkeypatch.setattr("openai_codex.client.require_runtime_version", restart)
        if operation == "context-lock":
            monkeypatch.setattr(client, "_thread_start_lock", restart_after_lock)
        with pytest.raises(TransportClosedError):
            if operation == "turn":
                client.turn_start("thread", "hello", {"serviceTierForTurn": "fast"})
            elif operation == "turn-reply":
                client.turn_start("thread", "hello")
            elif operation == "goal":
                client.start_goal_operation("thread", "objective")
            elif operation in ("context-lock", "context"):
                client.thread_add_context("thread", "observation")
            else:
                client.account_login_start({"type": "chatgpt"})
        assert not received.exists()


def test_concurrent_starts_do_not_leave_an_extra_child(monkeypatch: pytest.MonkeyPatch) -> None:
    client = CodexClient(
        CodexConfig(launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()"))
    )
    launching = threading.Event()
    starting_again = threading.Event()
    children: list[subprocess.Popen[str]] = []
    popen = subprocess.Popen

    def launch(*args, **kwargs):
        launching.set()
        assert starting_again.wait(timeout=5)
        child = popen(*args, **kwargs)
        children.append(child)
        return child

    def start_again() -> None:
        starting_again.set()
        client.start()

    monkeypatch.setattr(subprocess, "Popen", launch)
    try:
        with ThreadPoolExecutor(max_workers=2) as executor:
            first = executor.submit(client.start)
            assert launching.wait(timeout=5)
            second = executor.submit(start_again)
            first.result()
            second.result()
        client.close()
        assert len(children) == 1
        assert children[0].returncode is not None
    finally:
        for child in children:
            if child.poll() is None:
                child.kill()
                child.wait()


@pytest.mark.parametrize("write_after_close", [False, True])
def test_close_reaps_child_and_closes_pipes_during_a_blocked_write(
    monkeypatch: pytest.MonkeyPatch, write_after_close: bool
) -> None:
    server = """
import signal
import threading
signal.signal(signal.SIGTERM, signal.SIG_IGN)
print('{"method":"fixture/ready","params":{}}', flush=True)
threading.Event().wait()
"""
    client = CodexClient(CodexConfig(launch_args_override=(sys.executable, "-c", server)))
    with ThreadPoolExecutor(max_workers=2) as executor, client:
        assert client.next_notification().method == "fixture/ready"
        child = client._proc
        assert child is not None and child.stdin and child.stdout and child.stderr
        writing = threading.Event()
        closed = threading.Event()
        write = child.stdin.write

        def write_to_pipe(data: str) -> int:
            writing.set()
            if write_after_close:
                assert closed.wait(timeout=10)
            return write(data)

        monkeypatch.setattr(child.stdin, "write", write_to_pipe)
        writer = executor.submit(client.notify, "fixture/large", {"text": "x" * 2_000_000})
        try:
            assert writing.wait(timeout=5)
            executor.submit(client.close).result(timeout=10)
            closed.set()
            with pytest.raises(TransportClosedError):
                writer.result(timeout=5)
            assert child.returncode is not None
            assert child.stdin.closed and child.stdout.closed and child.stderr.closed
        finally:
            closed.set()
            if child.poll() is None:
                child.kill()
                child.wait()
