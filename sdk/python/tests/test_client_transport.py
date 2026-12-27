import asyncio
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from contextvars import ContextVar
from functools import partial
from pathlib import Path
from types import SimpleNamespace

import pytest

from openai_codex import CodexConfig, CodexError, TransportClosedError
from openai_codex.async_client import AsyncCodexClient
from openai_codex.client import CodexClient
from openai_codex.generated.v2_all import (
    IdleThreadStatus,
    NotLoadedThreadStatus,
    ThreadReadResponse,
    ThreadResumeParams,
    ThreadResumeResponse,
)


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
    "operation", ["turn", "turn-reply", "unarchive", "goal", "context-lock", "context", "login"]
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
            if method == "thread/resume":
                restart()
                return {}
            if method == "thread/goal/clear":
                restart()
                return {"cleared": True}
            if method == "account/login/start":
                restart()
                return {"type": "chatgpt", "loginId": "old", "authUrl": "https://example.invalid"}
            return request(method, params, **kwargs)

        status = IdleThreadStatus(type="idle")
        if operation == "unarchive":
            status = NotLoadedThreadStatus(type="notLoaded")
        thread = SimpleNamespace(
            status=SimpleNamespace(root=status), ephemeral=False, path="session"
        )
        for response in (ThreadReadResponse, ThreadResumeResponse):
            monkeypatch.setattr(
                response, "model_validate", lambda _: SimpleNamespace(thread=thread)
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
            elif operation == "unarchive":
                params = ThreadResumeParams(thread_id="thread")
                client._start_turn("thread", "hello", None, for_handle=True, resume_params=params)
            elif operation == "goal":
                client.start_goal_operation("thread", "objective")
            elif operation in ("context-lock", "context"):
                client.thread_add_context("thread", "observation")
            else:
                client.account_login_start({"type": "chatgpt"})
        assert not received.exists()


@pytest.mark.parametrize(
    ("active_goal", "options", "error"),
    [
        (False, {"serviceTierForTurn": "default"}, "serviceTierForTurn"),
        (True, {}, "active goal operation"),
    ],
)
def test_rejected_turn_does_not_resume_a_thread(monkeypatch, active_goal, options, error) -> None:
    client = CodexClient()
    client._runtime_version = "0.149.0"
    if active_goal:
        client.register_goal_operation("thread")
    monkeypatch.setattr(client, "_request_raw", lambda *a, **kw: pytest.fail("unexpected request"))
    with pytest.raises(CodexError, match=error):
        client._start_turn(
            "thread",
            "hello",
            options,
            for_handle=True,
            resume_params=ThreadResumeParams(thread_id="thread"),
        )


@pytest.mark.parametrize("blocked", ["thread/read", "thread/resume"])
@pytest.mark.parametrize("finish", ["reply", "close"])
def test_cancelling_an_implicit_resume_allows_close_and_reuse(monkeypatch, blocked, finish) -> None:
    server = "import sys; sys.stdin.read()"
    client = AsyncCodexClient(CodexConfig(launch_args_override=(sys.executable, "-c", server)))
    status = SimpleNamespace(root=NotLoadedThreadStatus(type="notLoaded"))
    thread = SimpleNamespace(status=status)
    for response in (ThreadReadResponse, ThreadResumeResponse):
        monkeypatch.setattr(response, "model_validate", lambda _: SimpleNamespace(thread=thread))

    async def cancel() -> None:
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        sent = loop.create_future()
        trace = ContextVar("trace", default="")
        trace.set("restore")
        requests = []
        write = CodexClient._write_message

        def send(session, message, router):
            write(session, message, router)
            method = message["method"]
            requests.append((method, trace.get()))
            if method == blocked:
                loop.call_soon_threadsafe(sent.set_result, message["id"])
            else:
                result = {"turn": {"id": "next", "status": "inProgress", "items": []}}
                router.route_response({"id": message["id"], "result": result})

        monkeypatch.setattr(CodexClient, "_write_message", send)
        await client.start()
        child = client._sync._proc
        router = client._sync._router
        params = ThreadResumeParams(thread_id="thread")
        task = asyncio.create_task(
            client._start_turn("thread", "hello", None, for_handle=True, resume_params=params)
        )
        try:
            request_id = await asyncio.wait_for(sent, 5)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            # A stalled restore must leave the only default worker available.
            assert await asyncio.wait_for(asyncio.to_thread(trace.get), 5) == "restore"
            if finish == "close":
                await asyncio.wait_for(client.close(), 5)
                assert child is not None and child.poll() is not None
                await client.start()
            else:
                router.route_response({"id": request_id, "result": {}})

            trace.set("retry")
            await asyncio.wait_for(client.turn_start("thread", "next"), 5)
            expected = [("thread/read", "restore")]
            if blocked == "thread/resume":
                expected.append(("thread/resume", "restore"))
            assert requests == [*expected, ("turn/start", "retry")]
            assert not router._response_waiters
        finally:
            await client.close()

    asyncio.run(cancel())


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


@pytest.mark.skipif(sys.platform == "win32", reason="The launcher uses POSIX shell traps.")
@pytest.mark.parametrize("asynchronous", [False, True])
def test_close_allows_launcher_cleanup_on_stdin_eof(tmp_path: Path, asynchronous: bool) -> None:
    # A supervisor can wait for its foreground process to receive EOF before handling TERM.
    launcher = tmp_path / "codex"
    launcher.write_text("""#!/bin/sh
trap '' TERM
trap 'echo closed > cleanup' EXIT
echo '{"method":"fixture/ready","params":{}}'
while read -r line; do :; done
""")
    launcher.chmod(0o700)
    config = CodexConfig(codex_bin=str(launcher), cwd=str(tmp_path))

    async def run_async() -> None:
        async with AsyncCodexClient(config) as client:
            assert (await client.next_notification()).method == "fixture/ready"

    if asynchronous:
        asyncio.run(run_async())
    else:
        with CodexClient(config) as client:
            assert client.next_notification().method == "fixture/ready"

    assert (tmp_path / "cleanup").is_file()


@pytest.mark.skipif(sys.platform == "win32", reason="The child waits for POSIX SIGTERM.")
def test_close_sends_eof_when_a_blocked_write_finishes() -> None:
    # Fill the pipe before shutdown. On TERM the child drains it and waits for EOF.
    server = """
import signal
import sys
stop = {signal.SIGTERM}
signal.pthread_sigmask(signal.SIG_BLOCK, stop)
sys.stdin.buffer.read(1)
print('{"method":"fixture/reading","params":{}}', flush=True)
signal.sigwait(stop)
sys.stdin.buffer.read()
"""
    client = CodexClient(CodexConfig(launch_args_override=(sys.executable, "-c", server)))
    with ThreadPoolExecutor(max_workers=2) as executor, client:
        child = client._proc
        assert child is not None
        writer = executor.submit(client.notify, "fixture/large", {"text": "x" * 2_000_000})
        try:
            assert client.next_notification().method == "fixture/reading"
            executor.submit(client.close).result(timeout=10)
            writer.result(timeout=5)
            assert child.returncode == 0
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()


@pytest.mark.skipif(sys.platform == "win32", reason="The test uses POSIX pipe inheritance.")
def test_close_returns_when_a_descendant_keeps_the_input_pipe(tmp_path: Path) -> None:
    release = tmp_path / "release"
    descendant = """
import sys, time
from pathlib import Path
stop = Path(sys.argv[1])
limit = time.monotonic() + 15
while not stop.exists() and time.monotonic() < limit:
    time.sleep(0.01)
"""
    server = """
import subprocess, sys, time
subprocess.Popen([sys.executable, "-c", *sys.argv[1:]], stdin=sys.stdin,
                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
sys.stdin.buffer.read(1)
print('{"method":"fixture/reading","params":{}}', flush=True)
time.sleep(30)
"""
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", server, descendant, str(release))
    )
    with ThreadPoolExecutor(max_workers=2) as executor, CodexClient(config) as client:
        child = client._proc
        assert child is not None
        writer = executor.submit(client.notify, "fixture/large", {"text": "x" * 2_000_000})
        try:
            ready = executor.submit(client.next_notification).result(timeout=5)
            assert ready.method == "fixture/reading"
            executor.submit(client.close).result(timeout=5)
            assert child.poll() is not None
            assert not writer.done()
        finally:
            release.touch()
        with pytest.raises(TransportClosedError):
            writer.result(timeout=5)


def test_failed_reader_start_reaps_a_child_with_a_blocked_writer(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    server = """
import sys, time
sys.stdin.buffer.read(1)
print('reading', flush=True)
time.sleep(30)
"""
    client = CodexClient(CodexConfig(launch_args_override=(sys.executable, "-c", server)))
    published = threading.Barrier(2, timeout=5)

    def fail_reader_start() -> None:
        assert client._proc is not None and client._proc.stdout is not None
        published.wait()
        assert client._proc.stdout.readline() == "reading\n"
        raise RuntimeError("reader failed to start")

    monkeypatch.setattr(client, "_start_reader_thread", fail_reader_start)
    with ThreadPoolExecutor(max_workers=2) as executor:
        startup = executor.submit(client.start)
        published.wait()
        child = client._proc
        assert child is not None
        try:
            writer = executor.submit(client.notify, "fixture/large", {"text": "x" * 2_000_000})
            with pytest.raises(RuntimeError, match="reader failed to start"):
                startup.result(timeout=5)
            assert child.poll() is not None
            with pytest.raises(TransportClosedError):
                writer.result(timeout=5)
        finally:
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
            if write_after_close:
                # A new session can send while the old writer is still unwinding.
                echo = "import sys; print(sys.stdin.readline(), end='', flush=True)"
                client.config.launch_args_override = (sys.executable, "-c", echo)
                client.start()
                executor.submit(client.notify, "fixture/restarted", None).result(timeout=5)
                assert client.next_notification().method == "fixture/restarted"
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
