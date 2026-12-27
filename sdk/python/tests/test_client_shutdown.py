import asyncio
import sys
import threading
from concurrent.futures import ThreadPoolExecutor

import pytest

from openai_codex import (
    AgentDefinition,
    AsyncCodex,
    AsyncThread,
    AsyncTurnHandle,
    CodexConfig,
    TransportClosedError,
)

# Each process accepts one handshake and answers requests until shutdown.
_SERVER = """
import json
import sys

initialized = False
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        if initialized:
            reply = {"error": {"code": -32600, "message": "Already initialized"}}
        else:
            reply = {"result": {"userAgent": "codex-cli/1.2.3"}}
            initialized = True
    elif request["method"] == "turn/start":
        reply = {"result": {"turn": {"id": "turn", "status": "inProgress", "items": []}}}
    else:
        reply = {"result": {"data": []}}
    print(json.dumps({"id": request["id"], **reply}), flush=True)
"""
_CONFIG = CodexConfig(launch_args_override=(sys.executable, "-c", _SERVER))


@pytest.mark.parametrize("pause", ["before", "after"])
def test_cancelled_close_finishes_before_reentry(monkeypatch, pause: str) -> None:
    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        codex = AsyncCodex(_CONFIG)
        client = codex._client._sync
        close = client.close
        paused = asyncio.Event()
        resume = threading.Event()

        def pause_close() -> None:
            if pause == "after":
                close()
            loop.call_soon_threadsafe(paused.set)
            assert resume.wait(timeout=5)
            if pause == "before":
                close()

        await codex.__aenter__()
        child = client._proc
        metadata = codex.metadata
        try:
            with monkeypatch.context() as patch:
                patch.setattr(client, "close", pause_close)
                closing = asyncio.create_task(codex.close())
                try:
                    await asyncio.wait_for(paused.wait(), timeout=5)
                    closing.cancel()
                    loop.call_soon(closing.cancel)
                    retry = asyncio.create_task(codex.__aenter__())
                    done, _ = await asyncio.wait({closing, retry}, timeout=0.05)
                    assert not done, "the close worker still owns the session"
                    with pytest.raises(RuntimeError, match="not initialized"):
                        _ = codex.metadata
                finally:
                    resume.set()
                with pytest.raises(asyncio.CancelledError):
                    await closing
            assert child is not None and child.poll() is not None
            await asyncio.wait_for(retry, timeout=5)
            assert codex.metadata is not metadata
            assert (await codex.models()).data == []
        finally:
            await codex.close()

    asyncio.run(scenario())


def test_repeated_close_waits_for_a_late_child_after_cancellation(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("openai_codex.client.agent_cache_dir", lambda cwd, env: tmp_path)

    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        codex = AsyncCodex(CodexConfig(agents={"qa": AgentDefinition(description="Test")}))
        client = codex._client._sync
        launch = client._launch_local
        started = loop.create_future()
        resume = threading.Event()

        def pause_launch(_config, env):
            # Use the fixture process after startup has written its role files.
            child, capabilities = launch(_CONFIG, env)
            loop.call_soon_threadsafe(started.set_result, child)
            assert resume.wait(timeout=5)
            return child, capabilities

        monkeypatch.setattr(client, "_launch_local", pause_launch)
        entering = asyncio.create_task(codex.__aenter__())
        try:
            child = await asyncio.wait_for(started, timeout=5)
            assert list(tmp_path.rglob("*.toml"))
            first = asyncio.create_task(codex.close())
            await asyncio.sleep(0)  # Submit shutdown before cancelling the caller.
            first.cancel()
            loop.call_soon(first.cancel)
            second = asyncio.create_task(codex.close())
            done, _ = await asyncio.wait({first, second}, timeout=0.05)
        finally:
            resume.set()
        with pytest.raises(asyncio.CancelledError):
            await first
        await second
        assert child.poll() is not None
        assert not list(tmp_path.iterdir())
        with pytest.raises(TransportClosedError):
            await entering
        assert not done, "startup still owned the child"

    asyncio.run(scenario())


def test_cancelled_close_with_no_free_default_workers() -> None:
    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        codex = AsyncCodex(_CONFIG)
        await codex.__aenter__()
        child = codex._client._sync._proc
        release = threading.Event()
        loop.run_in_executor(None, release.wait)
        try:
            queued = asyncio.create_task(codex.models())
            closing = asyncio.create_task(codex.close())
            loop.call_soon(closing.cancel)
            done, _ = await asyncio.wait({closing}, timeout=5)
            assert done, "shutdown waited for a free default worker"
            with pytest.raises(asyncio.CancelledError):
                await closing
            assert child is not None and child.poll() is not None
            with pytest.raises(RuntimeError, match="not initialized"):
                _ = codex.metadata
            async with codex:
                assert codex.metadata.userAgent == "codex-cli/1.2.3"
                release.set()
                with pytest.raises(TransportClosedError):
                    await queued
                assert (await codex.models()).data == []
        finally:
            release.set()
            await codex.close()

    asyncio.run(scenario())


def test_close_cancelled_before_the_event_loop_receives_the_result(monkeypatch) -> None:
    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        codex = AsyncCodex(_CONFIG)
        client = codex._client._sync
        close = client.close

        def close_and_cancel() -> None:
            close()
            loop.call_soon_threadsafe(closing.cancel)

        await codex.__aenter__()
        with monkeypatch.context() as patch:
            patch.setattr(client, "close", close_and_cancel)
            closing = asyncio.create_task(codex.close())
            with pytest.raises(asyncio.CancelledError):
                await closing
        async with codex:
            assert (await codex.models()).data == []

    asyncio.run(scenario())


def test_close_keeps_the_session_if_the_worker_cannot_start(monkeypatch) -> None:
    async def scenario() -> None:
        finished = asyncio.Event()
        loop = asyncio.get_running_loop()

        def reject(_executor, fn, *args):
            # An existing worker can pick up the job before a new thread fails to start.
            def queued_job() -> None:
                fn(*args)
                loop.call_soon_threadsafe(finished.set)

            threading.Thread(target=queued_job, daemon=True).start()
            raise RuntimeError("cannot start worker")

        async with AsyncCodex(_CONFIG) as codex:
            metadata = codex.metadata
            with monkeypatch.context() as patch:
                patch.setattr(ThreadPoolExecutor, "submit", reject)
                with pytest.raises(RuntimeError, match="cannot start worker"):
                    await codex.close()
            await asyncio.wait_for(finished.wait(), timeout=5)
            assert codex.metadata is metadata
            assert (await codex.models()).data == []

    asyncio.run(scenario())


@pytest.mark.parametrize("starting", [False, True])
def test_only_waiters_after_the_last_close_can_restart_the_child(starting: bool) -> None:
    async def scenario() -> None:
        codex = AsyncCodex(_CONFIG)
        if starting:
            entering = asyncio.create_task(codex.__aenter__())
        else:
            await codex.__aenter__()
        try:
            # Queue both closes and their waiters before the first worker can report back.
            first = asyncio.create_task(codex.close())
            earlier = asyncio.create_task(codex.models())
            second = asyncio.create_task(codex.close())
            later = asyncio.create_task(codex.models())
            await first
            await second
            if starting:
                with pytest.raises(TransportClosedError):
                    await entering
            with pytest.raises(TransportClosedError):
                await earlier
            assert (await later).data == []
        finally:
            await codex.close()

    asyncio.run(scenario())


def test_close_before_a_startup_waiter_resumes_does_not_restart_the_child() -> None:
    async def scenario() -> None:
        codex = AsyncCodex(_CONFIG)

        async def open_and_close() -> None:
            async with codex:
                _complete_turn(codex)

        handle = AsyncTurnHandle(codex, "thread", "turn")
        first = asyncio.create_task(open_and_close())
        waiting = asyncio.create_task(codex.models())
        reading = asyncio.create_task(handle.run())
        try:
            await first
            with pytest.raises(TransportClosedError):
                await waiting
            assert (await asyncio.wait_for(reading, timeout=5)).id == "turn"
            with pytest.raises(RuntimeError, match="not initialized"):
                _ = codex.metadata
        finally:
            await codex.close()

    asyncio.run(scenario())


def _complete_turn(codex: AsyncCodex) -> None:
    client = codex._client._sync
    turn = {"id": "turn", "status": "completed", "items": []}
    event = client._coerce_notification("turn/completed", {"threadId": "thread", "turn": turn})
    client._router.route_notification(event)


def test_handle_waiting_for_startup_does_not_retry_a_failed_launch(tmp_path) -> None:
    async def scenario() -> None:
        config = CodexConfig(launch_args_override=(str(tmp_path / "missing"),))
        codex = AsyncCodex(config)
        handle = AsyncTurnHandle(codex, "thread", "turn")
        starting = asyncio.create_task(codex.__aenter__())
        launch, read = await asyncio.gather(starting, handle.run(), return_exceptions=True)
        await codex.close()
        assert isinstance(launch, FileNotFoundError)
        assert isinstance(read, TransportClosedError)

    asyncio.run(asyncio.wait_for(scenario(), timeout=5))


@pytest.mark.parametrize("close_again", [False, True])
def test_second_close_invalidates_a_handle_created_during_shutdown(close_again: bool) -> None:
    async def scenario() -> None:
        codex = AsyncCodex(_CONFIG)
        await codex.__aenter__()
        first = asyncio.create_task(codex.close())
        await asyncio.sleep(0)  # Detach the session before its worker can report back.
        pending = AsyncTurnHandle(codex, "thread", "turn")
        if close_again:
            await codex.close()
        await first

        async with codex:
            fresh = AsyncTurnHandle(codex, "thread", "turn")
            _complete_turn(codex)
            assert (await fresh.run()).id == "turn"
            if close_again:
                with pytest.raises(TransportClosedError):
                    await pending.run()
            else:
                assert (await pending.run()).id == "turn"

    asyncio.run(asyncio.wait_for(scenario(), timeout=5))


@pytest.mark.parametrize("buffered", [False, True])
def test_run_does_not_restart_the_client_to_read_an_old_turn(monkeypatch, buffered: bool) -> None:
    async def scenario() -> None:
        async with AsyncCodex(_CONFIG) as codex:
            start = codex._client._start_turn

            async def close_before_delivery(*args, **kwargs):
                registered = await start(*args, **kwargs)
                if buffered:
                    _complete_turn(codex)
                await codex.close()
                return registered

            monkeypatch.setattr(codex._client, "_start_turn", close_before_delivery)
            run = AsyncThread(codex, "thread").run("hello")
            if buffered:
                assert (await run).id == "turn"
            else:
                with pytest.raises(TransportClosedError):
                    await run
            with pytest.raises(RuntimeError, match="not initialized"):
                _ = codex.metadata

    asyncio.run(scenario())


@pytest.mark.parametrize("buffered", [False, True])
def test_direct_handle_keeps_its_original_subscription_on_close(buffered: bool) -> None:
    async def scenario() -> None:
        async with AsyncCodex(_CONFIG) as codex:
            handle = AsyncTurnHandle(codex, "thread", "turn")
            if buffered:
                _complete_turn(codex)
        if buffered:
            assert (await handle.run()).id == "turn"
        else:
            with pytest.raises(TransportClosedError):
                await handle.run()
        with pytest.raises(RuntimeError, match="not initialized"):
            _ = codex.metadata

    asyncio.run(scenario())
