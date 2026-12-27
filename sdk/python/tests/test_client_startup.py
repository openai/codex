import asyncio
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from openai_codex import AsyncCodex, Codex, CodexConfig, TransportClosedError
from openai_codex.client import CodexClient
from openai_codex.models import InitializeResponse


@pytest.mark.parametrize(
    ("api_type", "interrupted"), [(Codex, False), (AsyncCodex, False), (Codex, True)]
)
def test_codex_init_failure_closes_client(monkeypatch, api_type, interrupted) -> None:
    client = None
    child = None
    interrupt = KeyboardInterrupt("startup interrupted")

    def fake_initialize(self) -> InitializeResponse:
        nonlocal client, child
        client = self
        child = self._proc
        if interrupted:
            raise interrupt
        return InitializeResponse.model_validate({})

    monkeypatch.setattr(CodexClient, "initialize", fake_initialize)
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()")
    )
    try:
        expected = KeyboardInterrupt if interrupted else RuntimeError
        message = "startup interrupted" if interrupted else "missing required metadata"
        with pytest.raises(expected, match=message) as caught:
            if api_type is AsyncCodex:
                asyncio.run(AsyncCodex(config).models())
            else:
                Codex(config)
        if interrupted:
            assert caught.value is interrupt
        assert child is not None and child.poll() is not None
    finally:
        if client is not None:
            client.close()


@pytest.mark.parametrize("interrupt", ["cancel", "close"])
def test_async_codex_interrupted_initialize_closes_child(tmp_path: Path, interrupt: str) -> None:
    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        ready = tmp_path / "ready"
        # A descendant inherits stdout, so stopping the child need not produce EOF.
        holder = """
import pathlib
import sys
import time

ready = pathlib.Path(sys.argv[1])
ready.touch()
deadline = time.monotonic() + 10
while ready.exists() and time.monotonic() < deadline:
    time.sleep(0.01)
"""
        command = """
import subprocess
import sys

sys.stdin.readline()
subprocess.Popen(
    [sys.executable, "-c", *sys.argv[1:]],
    stdin=subprocess.DEVNULL,
    stdout=sys.stdout,
    stderr=subprocess.DEVNULL,
)
sys.stdin.read()
"""
        config = CodexConfig(
            launch_args_override=(sys.executable, "-c", command, holder, str(ready))
        )
        codex = AsyncCodex(config)
        client = codex._client._sync
        entering = asyncio.create_task(codex.__aenter__())
        release = threading.Event()
        try:
            deadline = loop.time() + 5
            while not ready.exists() and not entering.done() and loop.time() < deadline:
                await asyncio.sleep(0.01)
            assert ready.exists(), "child did not receive initialize"
            child = client._proc
            loop.run_in_executor(None, release.wait)
            if interrupt == "cancel":
                entering.cancel()
            else:
                await asyncio.wait_for(codex.close(), timeout=5)
            done, _ = await asyncio.wait({entering}, timeout=5)
            assert done, "startup cleanup waited for stdout EOF or a free default worker"
            with pytest.raises(
                asyncio.CancelledError if interrupt == "cancel" else TransportClosedError
            ):
                await entering
            assert child is not None and child.poll() is not None
        finally:
            ready.unlink(missing_ok=True)
            release.set()
            client.close()

    asyncio.run(scenario())


@pytest.mark.parametrize("pause", ["start", "initialize"])
@pytest.mark.parametrize("interrupt", ["cancel", "close"])
def test_async_codex_waits_for_interrupted_startup_before_retry(
    monkeypatch, pause: str, interrupt: str
) -> None:
    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        codex = AsyncCodex()
        paused = asyncio.Event()
        resume = threading.Event()
        finished = threading.Event()
        running = False

        def fake_start(self) -> None:
            nonlocal running
            if pause == "start":
                loop.call_soon_threadsafe(paused.set)
                assert resume.wait(timeout=5)
                finished.set()
            assert not running
            running = True

        def fake_initialize(self) -> InitializeResponse:
            if pause == "initialize":
                loop.call_soon_threadsafe(paused.set)
                assert resume.wait(timeout=5)
                finished.set()
            return InitializeResponse.model_validate({"userAgent": "codex-cli/1.2.3"})

        def fake_close(self) -> None:
            nonlocal running
            running = False

        # Reentry after an explicit close creates a fresh session.
        monkeypatch.setattr(CodexClient, "start", fake_start)
        monkeypatch.setattr(CodexClient, "initialize", fake_initialize)
        monkeypatch.setattr(CodexClient, "close", fake_close)

        entering = asyncio.create_task(codex.__aenter__())
        try:
            await asyncio.wait_for(paused.wait(), timeout=5)
            if interrupt == "cancel":
                entering.cancel()
                await asyncio.sleep(0)  # Let cleanup begin before the second cancellation.
                entering.cancel()
                pending = {entering}
            else:
                waiting = asyncio.create_task(codex.__aenter__())
                closing = asyncio.create_task(codex.close())
                pending = {entering, waiting, closing}
            done, _ = await asyncio.wait(pending, timeout=0.05, return_when=asyncio.FIRST_COMPLETED)
            assert not done, "the cancelled worker still owns the connection"
        finally:
            resume.set()
        if interrupt == "close":
            await closing
            with pytest.raises(TransportClosedError):
                await waiting
        with pytest.raises(
            asyncio.CancelledError if interrupt == "cancel" else TransportClosedError
        ):
            await entering
        assert finished.is_set()
        assert not running
        async with codex:
            assert codex.metadata.userAgent == "codex-cli/1.2.3"

    asyncio.run(scenario())
