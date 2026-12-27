import asyncio
import gc
import json
import sys
import threading
import traceback
import weakref
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from pathlib import Path
from queue import Queue
from unittest.mock import Mock

import pytest

import openai_codex as sdk
import openai_codex.async_client as async_client
from openai_codex.client import CodexClient
from openai_codex.generated.v2_all import ThreadArchiveResponse, ThreadReadResponse


class MemoryTransport:
    """Complete the handshake and let the test drive subsequent server messages."""

    def __init__(self) -> None:
        self.incoming: Queue[str | bytes | None] = Queue()
        self.outgoing: Queue[dict] = Queue()
        self.handshake: list[dict] = []
        self.close_count = 0
        self.closed = threading.Event()

    def config(self) -> sdk.CodexConfig:
        return sdk.CodexConfig(transport_factory=lambda: self, experimental_api=False)

    def send(self, message: str) -> None:
        request = json.loads(message)
        if request.get("method") == "initialize":
            self.handshake.append(request)
            self.respond(id=request["id"], result={"userAgent": "codex/0.179.0"})
        elif request.get("method") == "initialized":
            self.handshake.append(request)
        else:
            self.outgoing.put(request)

    def recv(self) -> str | bytes | None:
        return self.incoming.get(timeout=5)

    def close(self) -> None:
        self.close_count += 1
        self.incoming.put(None)
        self.closed.set()

    def respond(self, **message) -> None:
        self.incoming.put(json.dumps(message))

    def next_message(self) -> dict:
        return self.outgoing.get(timeout=5)


@pytest.mark.parametrize("asynchronous", [False, True])
def test_high_level_custom_transport_releases_global_notifications(asynchronous) -> None:
    wires = [MemoryTransport() for _ in range(2 if asynchronous else 1)]
    config = sdk.CodexConfig(transport_factory=Mock(side_effect=wires))

    def check_release(client: CodexClient) -> None:
        event = client._coerce_notification(
            "thread/status/changed", {"threadId": "thread", "status": {"type": "idle"}}
        )
        status = weakref.ref(event.payload)
        client._router.route_notification(event)
        del event
        gc.collect()
        assert status() is None

    async def reopen() -> None:
        codex = sdk.AsyncCodex(config)
        for _ in wires:
            async with codex:
                check_release(codex._client._sync)

    if asynchronous:
        asyncio.run(reopen())
    else:
        with sdk.Codex(config) as codex:
            check_release(codex._client)
    assert all(wire.close_count == 1 for wire in wires)


def test_custom_transport_routes_interleaved_requests_and_early_turn_events() -> None:
    wire = MemoryTransport()
    with ThreadPoolExecutor(max_workers=2) as pool, sdk.Codex(wire.config()) as codex:
        initialize, initialized = wire.handshake
        assert initialize["params"]["capabilities"] == {"experimentalApi": False}
        assert initialized == {"method": "initialized"}
        assert codex.metadata.serverInfo.version == "0.179.0"

        handle = pool.submit(sdk.Thread(codex._client, "thread").turn, "hello")
        start = wire.next_message()
        models = pool.submit(codex.models)
        listing = wire.next_message()
        assert (start["method"], listing["method"]) == ("turn/start", "model/list")
        assert start["id"] != listing["id"]

        for item in ("commandExecution", "fileChange"):
            wire.respond(id=7, method=f"item/{item}/requestApproval", params={"threadId": "other"})
            assert wire.next_message() == {"id": 7, "result": {"decision": "decline"}}
        wire.respond(id=listing["id"], error={"code": -32602, "message": "bad filter"})
        with pytest.raises(sdk.InvalidParamsError, match="bad filter"):
            models.result(timeout=5)

        turn = {"id": "turn", "items": []}
        wire.respond(
            method="turn/completed",
            params={"threadId": "thread", "turn": {**turn, "status": "completed"}},
        )
        wire.respond(id=start["id"], result={"turn": {**turn, "status": "inProgress"}})
        assert handle.result(timeout=5).run().id == "turn"

        nested = pool.submit(codex.models)
        request = wire.next_message()
        data = json.loads("[" * 600 + "0" + "]" * 600)
        wire.respond(id=request["id"], error={"code": -32000, "data": data})
        with pytest.raises(sdk.CodexError):
            nested.result(timeout=5)

        retry = pool.submit(codex.models)
        request = wire.next_message()
        wire.respond(id=request["id"], result={"data": [], "nextCursor": "next"})
        assert retry.result(timeout=5).next_cursor == "next"
    assert wire.close_count == 1


def test_cancelled_async_request_is_not_replayed_or_mistaken_for_another_response() -> None:
    wire = MemoryTransport()

    async def scenario() -> None:
        async with sdk.AsyncCodex(wire.config()) as codex:
            archive = asyncio.create_task(codex.thread_archive("thread"))
            sent = await asyncio.to_thread(wire.next_message)
            assert sent["method"] == "thread/archive"
            archive.cancel()
            with pytest.raises(asyncio.CancelledError):
                await archive

            models = asyncio.create_task(codex.models())
            listing = await asyncio.to_thread(wire.next_message)
            assert listing["method"] == "model/list"
            wire.respond(id=sent["id"], result={})
            wire.respond(id=listing["id"], result={"data": [], "nextCursor": "next"})
            assert (await asyncio.wait_for(models, timeout=5)).next_cursor == "next"

    asyncio.run(scenario())
    assert wire.outgoing.empty()
    assert wire.close_count == 1


@pytest.mark.parametrize(
    "options", [{"launch_args_override": ("unused",)}, {"env": {"X": "secret"}}]
)
def test_transport_rejects_local_launch_settings_before_connecting(options) -> None:
    with pytest.raises(ValueError, match="transport_factory"):
        sdk.Codex(
            sdk.CodexConfig(transport_factory=lambda: pytest.fail("unexpected launch"), **options)
        )


@pytest.mark.parametrize(
    "frame",
    [None, "secret", '["secret"]', '{"id":[],"result":{}}', '{"id":1,"method":null,"result":{}}'],
)
def test_disconnect_fails_waiters_and_rejects_new_work(frame) -> None:
    wire = MemoryTransport()
    with ThreadPoolExecutor(max_workers=4) as pool, CodexClient(wire.config()) as client:
        client.initialize()
        original = pool.submit(client.thread_archive, "thread")
        assert wire.next_message()["method"] == "thread/archive"
        events = [pool.submit(client.next_notification) for _ in range(2)]
        turn = client._subscribe_turn_notifications("turn")
        wire.incoming.put(frame)
        for wait in [original, *events, pool.submit(turn.next)]:
            with pytest.raises(sdk.CodexError) as error:
                wait.result(timeout=5)
            assert "secret" not in "".join(traceback.format_exception(error.value))
        with pytest.raises(sdk.TransportClosedError):
            client.model_list()
        assert events[0].exception() is not events[1].exception()
        assert wire.outgoing.empty()
        turn.close()
    assert wire.close_count == 1


def test_malformed_overload_code_never_replays_a_request() -> None:
    wire = MemoryTransport()
    with ThreadPoolExecutor() as pool, CodexClient(wire.config()) as client:
        pending = pool.submit(
            client.request_with_retry_on_overload,
            "thread/archive",
            {"threadId": "thread"},
            response_model=ThreadArchiveResponse,
            initial_delay_s=0,
        )
        request = wire.next_message()
        wire.respond(
            id=request["id"],
            error={"code": -32001.5, "message": "Server overloaded; retry later."},
        )
        with pytest.raises(sdk.CodexError, match="Malformed JSON-RPC"):
            pending.result(timeout=5)
        assert wire.outgoing.empty()


def test_transport_errors_do_not_expose_credentials() -> None:
    def fail(*args):
        raise OSError("secret")

    config = sdk.CodexConfig(transport_factory=partial(fail, "secret"))
    assert "secret" not in repr(config)
    with pytest.raises(sdk.TransportClosedError) as exc:
        sdk.Codex(config)
    assert "secret" not in "".join(traceback.format_exception(exc.value))

    wire = MemoryTransport()
    with ThreadPoolExecutor() as pool, sdk.Codex(wire.config()) as codex:
        earlier = pool.submit(codex.models)
        wire.next_message()
        wire.send = fail
        with pytest.raises(sdk.TransportClosedError) as exc:
            codex.thread_archive("thread")
        assert "secret" not in "".join(traceback.format_exception(exc.value))
        with pytest.raises(sdk.TransportClosedError):
            earlier.result(timeout=5)
    assert wire.close_count == 1


def test_async_startup_uses_one_config_snapshot(monkeypatch) -> None:
    chosen = MemoryTransport()
    replacement = Mock(return_value=MemoryTransport())
    config = chosen.config()
    client = sdk.AsyncCodex(config)
    sync = client._client._sync
    start = sync.start

    def change_factory_before_worker_starts():
        config.transport_factory = replacement
        start()

    monkeypatch.setattr(sync, "start", change_factory_before_worker_starts)

    async def scenario():
        async with client:
            assert len(chosen.handshake) == 2

    asyncio.run(scenario())
    replacement.assert_not_called()
    assert chosen.close_count == 1


def test_cancel_async_initialize_closes_transport_with_only_worker_blocked() -> None:
    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        sent = asyncio.Event()
        wire = MemoryTransport()
        wire.send = lambda message: loop.call_soon_threadsafe(sent.set)
        codex = sdk.AsyncCodex(wire.config())
        request = asyncio.create_task(codex.models())
        await asyncio.wait_for(sent.wait(), timeout=5)
        request.cancel()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(request, timeout=5)
        assert wire.close_count == 1

    asyncio.run(scenario())


@pytest.mark.parametrize("cancel", [True, False])
def test_abandoned_factory_releases_waiters_and_late_connection(cancel, monkeypatch) -> None:
    release = threading.Event()
    late = MemoryTransport()
    late.respond(id=1, method="item/commandExecution/requestApproval", params={})
    late.recv = Mock(wraps=late.recv)

    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        entered = asyncio.Event()

        def open_late():
            loop.call_soon_threadsafe(entered.set)
            assert release.wait(timeout=15)
            return late

        live = MemoryTransport()
        connected = sdk.AsyncCodex(live.config())
        pending = asyncio.create_task(connected.models())
        await asyncio.to_thread(live.next_message)
        config = sdk.CodexConfig()
        codex = sdk.AsyncCodex(config)
        config.transport_factory = open_late
        request = asyncio.create_task(codex.models())
        await asyncio.wait_for(entered.wait(), timeout=5)
        for wait in (codex._client.wait_for_login_completed, codex._client.wait_for_turn_completed):
            with pytest.raises(sdk.TransportClosedError):
                await asyncio.wait_for(wait("id"), timeout=2)
        if cancel:
            request.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(request, timeout=5)
        else:
            waiting = asyncio.Event()

            async def archive():
                waiting.set()
                await codex.thread_archive("thread")

            queued = asyncio.create_task(archive())
            await waiting.wait()
            await codex.close()
            for task in (request, queued):
                with pytest.raises(sdk.TransportClosedError):
                    await asyncio.wait_for(task, timeout=5)

        # Even a saturated startup pool must not delay an existing client's close.
        await asyncio.wait_for(connected.close(), timeout=5)
        with pytest.raises(sdk.TransportClosedError):
            await pending

    with ThreadPoolExecutor(max_workers=1) as workers:
        monkeypatch.setattr(async_client, "_START_EXECUTOR", workers)
        try:
            asyncio.run(scenario())
        finally:
            release.set()
    assert late.close_count == 1
    late.recv.assert_not_called()
    assert late.outgoing.empty()
    assert not late.handshake


def test_close_unblocks_stalled_send_and_reports_shutdown_failure() -> None:
    wire = MemoryTransport()
    entered = threading.Event()
    released = threading.Event()

    def stall(message):
        entered.set()
        assert released.wait(timeout=5)
        raise OSError("secret")

    def close():
        released.set()
        wire.incoming.put(None)
        raise OSError("secret")

    with ThreadPoolExecutor() as pool:
        codex = sdk.Codex(wire.config())
        wire.send = stall
        wire.close = close
        pending = pool.submit(codex.models)
        assert entered.wait(timeout=5)
        with pytest.raises(sdk.TransportClosedError, match="close failed") as exc:
            codex.close()
        assert "secret" not in "".join(traceback.format_exception(exc.value))
        with pytest.raises(sdk.TransportClosedError):
            pending.result(timeout=5)
        codex.close()


def test_failed_handshake_releases_connection_before_retry() -> None:
    failed, healthy = MemoryTransport(), MemoryTransport()
    wires = iter([failed, healthy])

    def reject(message):
        failed.respond(id=json.loads(message)["id"], error={"code": -32602, "message": "invalid"})

    failed.send = reject

    async def scenario() -> None:
        codex = sdk.AsyncCodex(
            sdk.CodexConfig(transport_factory=lambda: next(wires), experimental_api=False)
        )
        with pytest.raises(sdk.InvalidParamsError):
            await codex.models()
        assert failed.close_count == 1
        async with codex:
            assert len(healthy.handshake) == 2

    asyncio.run(scenario())
    assert healthy.close_count == 1


def test_concurrent_async_starts_share_one_connection_and_close_all_waits() -> None:
    async def scenario() -> None:
        wire = MemoryTransport()
        factory = Mock(return_value=wire)
        client = async_client.AsyncCodexClient(sdk.CodexConfig(transport_factory=factory))
        await asyncio.gather(client.start(), client.start())
        await client.close()
        factory.assert_called_once_with()
        assert wire.close_count == 1
        for wait in (
            client.next_notification(),
            client.wait_for_login_completed("login"),
            client.wait_for_turn_completed("turn"),
        ):
            with pytest.raises(sdk.TransportClosedError):
                await asyncio.wait_for(wait, timeout=5)

    asyncio.run(scenario())


@pytest.mark.parametrize("device_code", [True, False])
def test_login_handle_does_not_reopen_or_follow_a_new_session(device_code) -> None:
    original, replacement = MemoryTransport(), MemoryTransport()
    factory = Mock(side_effect=[original, replacement])

    async def scenario() -> None:
        codex = sdk.AsyncCodex(sdk.CodexConfig(transport_factory=factory, experimental_api=False))
        login = codex.login_chatgpt_device_code if device_code else codex.login_chatgpt
        starting = asyncio.create_task(login())
        request = await asyncio.to_thread(original.next_message)
        result = (
            {"type": "chatgptDeviceCode", "verificationUrl": "https://example.org", "userCode": "1"}
            if device_code
            else {"type": "chatgpt", "authUrl": "https://example.org"}
        )
        original.respond(id=request["id"], result={**result, "loginId": "old"})
        handle = await starting
        await codex.close()

        async def reject_stale_login():
            for operation in (handle.wait, handle.cancel):
                with pytest.raises(sdk.TransportClosedError):
                    await asyncio.wait_for(operation(), timeout=2)

        await reject_stale_login()
        factory.assert_called_once_with()
        async with codex:
            await reject_stale_login()
        assert factory.call_count == 2

    asyncio.run(scenario())
    assert replacement.outgoing.empty()


def test_timed_out_login_wait_keeps_its_result_when_a_new_connection_reuses_the_id() -> None:
    original, replacement = MemoryTransport(), MemoryTransport()
    factory = Mock(side_effect=[original, replacement])

    async def scenario() -> None:
        codex = sdk.AsyncCodex(sdk.CodexConfig(transport_factory=factory, experimental_api=False))

        async def start(wire):
            starting = asyncio.create_task(codex.login_chatgpt())
            request = await asyncio.to_thread(wire.next_message)
            assert request["method"] == "account/login/start"
            wire.respond(
                id=request["id"],
                result={"type": "chatgpt", "loginId": "same", "authUrl": "https://example.invalid"},
            )
            return await starting

        async with codex:
            old = await start(original)
            waiter = asyncio.create_task(old.wait())
            await asyncio.sleep(0)  # Let the waiter subscribe before timing it out.
            with pytest.raises(asyncio.TimeoutError):
                await asyncio.wait_for(waiter, timeout=0)
            original.respond(
                method="account/login/completed", params={"loginId": "same", "success": True}
            )
            assert (await old.wait()).success

        async with codex:
            new = await start(replacement)
            with pytest.raises(sdk.TransportClosedError):
                await old.cancel()
            replacement.respond(
                method="account/login/completed", params={"loginId": "same", "success": False}
            )
            assert not (await new.wait()).success
            assert (await old.wait()).success

    asyncio.run(asyncio.wait_for(scenario(), timeout=5))
    assert original.outgoing.empty() and replacement.outgoing.empty()


def test_old_thread_and_turn_cannot_send_input_to_another_server() -> None:
    original, replacement = MemoryTransport(), MemoryTransport()
    factory = Mock(side_effect=[original, replacement])

    async def scenario() -> None:
        config = sdk.CodexConfig(experimental_api=False)
        codex = sdk.AsyncCodex(config)
        config.transport_factory = factory
        async with codex:
            thread = sdk.AsyncThread(codex, "thread")
            starting = asyncio.create_task(thread.turn("hello"))
            start = await asyncio.to_thread(original.next_message)
            turn = {"id": "turn", "items": [], "status": "inProgress"}
            original.respond(id=start["id"], result={"turn": turn})
            handle = await starting

        async def reject_stale_requests():
            for method in (
                thread.read,
                partial(thread.add_context, "private"),
                partial(thread.run, "private"),
                handle.interrupt,
                partial(handle.steer, "private"),
                partial(handle.set_model, "other-model"),
                handle.run,
            ):
                with pytest.raises(sdk.TransportClosedError):
                    await asyncio.wait_for(method(), timeout=2)

        await reject_stale_requests()
        factory.assert_called_once_with()
        async with codex:
            await reject_stale_requests()
        assert factory.call_count == 2

    asyncio.run(scenario())
    assert replacement.outgoing.empty()


@pytest.mark.parametrize("reply", [None, "idle", "notLoaded"])
def test_restore_cannot_resume_or_start_a_turn_on_a_replacement_server(monkeypatch, reply) -> None:
    original, replacement = MemoryTransport(), MemoryTransport()
    config = sdk.CodexConfig(transport_factory=Mock(side_effect=[original, replacement]))
    reading, release = threading.Event(), threading.Event()
    validate = ThreadReadResponse.model_validate

    def pause_reply(result):
        reading.set()
        assert release.wait(timeout=5)
        return validate(result)

    monkeypatch.setattr(ThreadReadResponse, "model_validate", pause_reply)

    async def scenario() -> None:
        codex = sdk.AsyncCodex(config)
        async with codex:
            restoring = asyncio.create_task(codex.thread_unarchive("thread"))
            request = await asyncio.to_thread(original.next_message)
            assert request["method"] == "thread/unarchive"
            thread = {
                "cliVersion": "1.0.0",
                "createdAt": 1,
                "cwd": "/tmp",
                "ephemeral": False,
                "id": "thread",
                "modelProvider": "mock",
                "preview": "",
                "sessionId": "session",
                "source": "cli",
                "status": {"type": "notLoaded"},
                "turns": [],
                "updatedAt": 1,
            }
            original.respond(id=request["id"], result={"thread": thread})
            restored = await restoring
            pending = asyncio.create_task(restored.turn("private"))
            read = await asyncio.to_thread(original.next_message)
            assert read["method"] == "thread/read"
            if reply is not None:
                thread["status"] = {"type": reply}
                original.respond(id=read["id"], result={"thread": thread})
                assert await asyncio.to_thread(reading.wait, 5)
            original.incoming.put(None)
            assert await asyncio.to_thread(original.closed.wait, 5)

        async with codex:
            release.set()
            with pytest.raises(sdk.TransportClosedError):
                await asyncio.wait_for(pending, 2)
            with pytest.raises(sdk.TransportClosedError):
                await asyncio.wait_for(restored.turn("still private"), 2)

    asyncio.run(scenario())
    assert original.outgoing.empty() and replacement.outgoing.empty()


@pytest.mark.parametrize("close_early", [True, False])
def test_sync_starts_share_a_factory_and_close_retires_the_attempt(
    close_early, monkeypatch
) -> None:
    wire = MemoryTransport()
    entered, release = threading.Event(), threading.Event()

    def open_late():
        entered.set()
        assert release.wait(timeout=10)
        return wire

    factory = Mock(side_effect=open_late)
    client = CodexClient(sdk.CodexConfig(transport_factory=factory))
    with ThreadPoolExecutor(max_workers=2) as pool:
        first = pool.submit(client.start)
        assert entered.wait(timeout=5)
        joined = threading.Event()
        result = client._opening.result

        def wait_for_start():
            joined.set()
            return result(timeout=5)

        monkeypatch.setattr(client._opening, "result", wait_for_start)
        second = pool.submit(client.start)
        assert joined.wait(timeout=5)
        if close_early:
            client.close()
            with pytest.raises(sdk.TransportClosedError):
                second.result(timeout=5)
            release.set()
            with pytest.raises(sdk.TransportClosedError):
                first.result(timeout=5)
            assert client._transport is None
        else:
            release.set()
            first.result(timeout=5)
            second.result(timeout=5)
            client.close()
    factory.assert_called_once_with()
    assert wire.close_count == 1


def test_close_retires_blocked_local_launch_before_connecting_to_remote(monkeypatch) -> None:
    entered, release = threading.Event(), threading.Event()

    process = Mock()
    remote = MemoryTransport()

    def blocked_launch(*args, **kwargs):
        entered.set()
        assert release.wait(timeout=10)
        return process

    monkeypatch.setattr("openai_codex.client._installed_codex_path", lambda: Path(sys.executable))
    monkeypatch.setattr("openai_codex.client.subprocess.Popen", blocked_launch)
    config = sdk.CodexConfig(experimental_api=False)
    client = CodexClient(config)

    def check_waits():
        for wait in (client.wait_for_login_completed, client.wait_for_turn_completed):
            with pytest.raises(sdk.TransportClosedError):
                wait("id")

    check_waits()
    with ThreadPoolExecutor() as pool:
        starting = pool.submit(client.start)
        assert entered.wait(timeout=5)
        try:
            check_waits()
            client.close()
            config.transport_factory = lambda: remote
            client.start()
            client.initialize()
        finally:
            release.set()
        with pytest.raises(sdk.TransportClosedError):
            starting.result(timeout=5)
        process.terminate.assert_called_once_with()
        process.wait.assert_called_once_with(timeout=2)
        for pipe in (process.stdin, process.stdout, process.stderr):
            pipe.close.assert_called_once_with()
        assert client._proc is None
        for item in ("commandExecution", "fileChange"):
            remote.respond(id=5, method=f"item/{item}/requestApproval", params={})
            assert remote.next_message() == {"id": 5, "result": {"decision": "decline"}}
    client.close()
    assert remote.close_count == 1


def test_queued_turn_cannot_cross_a_sync_transport_close() -> None:
    original, replacement = MemoryTransport(), MemoryTransport()
    factory = Mock(side_effect=[original, replacement])
    config = sdk.CodexConfig(transport_factory=factory, experimental_api=False)
    waiting = threading.Event()
    release = threading.Event()

    class Gate:
        def __enter__(self):
            waiting.set()
            assert release.wait(timeout=10)

        def __exit__(self, *args):
            pass

    with ThreadPoolExecutor() as pool, CodexClient(config) as first:
        with first._thread_start_lock("thread"):
            first._thread_start_locks["thread"].lock = Gate()
            queued = pool.submit(first.turn_start, "thread", "private")
            assert waiting.wait(timeout=5)
            first.close()
            with pytest.raises(sdk.TransportClosedError):
                first.start()
            factory.assert_called_once_with()
            with sdk.Codex(config):
                release.set()
                with pytest.raises(sdk.TransportClosedError):
                    queued.result(timeout=5)
    assert original.outgoing.empty()
    assert replacement.outgoing.empty()


def test_close_during_input_normalization_cannot_send_to_a_new_process(monkeypatch) -> None:
    config = sdk.CodexConfig(
        launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()")
    )
    entered, release = threading.Event(), threading.Event()

    def normalize(text):
        entered.set()
        assert release.wait(timeout=10)
        return [{"type": "text", "text": text}]

    with ThreadPoolExecutor() as pool, CodexClient(config) as first:
        monkeypatch.setattr(first, "_normalize_input_items", normalize)
        queued = pool.submit(first.turn_start, "thread", "private")
        assert entered.wait(timeout=5)
        first.close()
        first.start()
        assert first._proc.poll() is None
        release.set()
        with pytest.raises(sdk.TransportClosedError):
            queued.result(timeout=5)


@pytest.mark.parametrize("starter", ["_start_stderr_drain_thread", "_start_reader_thread"])
def test_failed_local_reader_start_releases_completion_waits(monkeypatch, starter) -> None:
    client = CodexClient(
        sdk.CodexConfig(launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()"))
    )
    monkeypatch.setattr(client, starter, Mock(side_effect=RuntimeError("thread unavailable")))
    with pytest.raises(RuntimeError, match="thread unavailable"):
        client.start()
    for wait in (client.wait_for_login_completed, client.wait_for_turn_completed):
        with pytest.raises(sdk.TransportClosedError):
            wait("id")
    client.close()


@pytest.mark.parametrize("opening", [True, False])
def test_busy_shutdown_pool_cannot_delay_session_retirement(monkeypatch, opening) -> None:
    entered, release, unblock_close = threading.Event(), threading.Event(), threading.Event()
    wire = MemoryTransport()

    def block():
        entered.set()
        assert release.wait(timeout=10)

    def open_connection():
        if opening:
            block()
        return wire

    async def scenario():
        client = async_client.AsyncCodexClient(sdk.CodexConfig(transport_factory=open_connection))
        if opening:
            wire.respond(id=1, method="item/commandExecution/requestApproval", params={})
            wire.recv = Mock(wraps=wire.recv)
            pending = asyncio.create_task(client.start())
        else:
            await client.start()
            normalize = client._sync._normalize_input_items

            def block_input(text):
                block()
                return normalize(text)

            monkeypatch.setattr(client._sync, "_normalize_input_items", block_input)
            pending = asyncio.create_task(client.turn_start("thread", "private"))
        assert await asyncio.to_thread(entered.wait, 5)
        closing = asyncio.create_task(client.close())
        await asyncio.sleep(0)  # Detach the session while the shutdown worker is occupied.
        release.set()
        with pytest.raises(sdk.TransportClosedError):
            await asyncio.wait_for(pending, timeout=5)
        if opening:
            assert await asyncio.to_thread(wire.closed.wait, 5)
            wire.recv.assert_not_called()
        assert not closing.done()
        assert wire.outgoing.empty()
        unblock_close.set()
        await closing
        assert wire.close_count == 1

    with ThreadPoolExecutor(max_workers=1) as workers:
        monkeypatch.setattr(async_client, "_CLOSE_EXECUTOR", workers)
        workers.submit(unblock_close.wait, 15)
        try:
            asyncio.run(scenario())
        finally:
            release.set()
            unblock_close.set()


def test_stale_goal_cancellation_does_not_pause_a_replacement_session() -> None:
    original, replacement = MemoryTransport(), MemoryTransport()
    factory = Mock(side_effect=[original, replacement])

    async def scenario():
        client = async_client.AsyncCodexClient(sdk.CodexConfig(transport_factory=factory))
        async with client:
            previous = client.register_goal_operation("thread")
            previous.current_turn_id = "old"
        async with client:
            client.register_goal_operation("thread")
            await asyncio.wait_for(client.cancel_goal_operation(previous), timeout=2)
            assert replacement.outgoing.empty()

    asyncio.run(scenario())


def _ask_question(wire: MemoryTransport, request_id: int, key: str) -> None:
    wire.respond(
        id=request_id,
        method="item/tool/requestUserInput",
        params={
            "threadId": "thread",
            "turnId": "turn",
            "itemId": "item",
            "isBlocking": True,
            "questions": [{"id": key, "header": "Format", "question": "Which format?"}],
        },
    )


def test_custom_transport_drops_an_answer_resolved_while_queued() -> None:
    wire = MemoryTransport()
    with sdk.Codex(wire.config(), on_user_input=lambda req: {req.questions[0].id: "CSV"}) as codex:
        client = codex._client
        router = client._router
        inputs = router.user_input
        assert inputs is not None
        with router.pending_turn("thread") as cursors:
            turn = router.prepare_turn("turn", "thread", cursors, for_handle=True)

        # Stall writes until another subscriber has resolved the first question.
        with client._lock, inputs.condition:
            _ask_question(wire, 0, "old")
            assert inputs.condition.wait_for(lambda: bool(inputs.ready), timeout=5)
            wire.respond(
                method="serverRequest/resolved", params={"threadId": "thread", "requestId": 0}
            )
            assert inputs.condition.wait_for(lambda: not inputs.pending, timeout=5)

        _ask_question(wire, 1, "new")
        assert wire.next_message() == {
            "id": 1,
            "result": {"answers": {"new": {"answers": ["CSV"]}}},
        }
        turn.cursor.close()
    assert wire.outgoing.empty()


@pytest.mark.parametrize("asynchronous", [False, True])
def test_custom_transport_answers_early_questions_on_each_connection(asynchronous) -> None:
    wires = [MemoryTransport() for _ in range(2 if asynchronous else 1)]
    config = sdk.CodexConfig(transport_factory=Mock(side_effect=wires), experimental_api=False)

    def run_sync():
        with sdk.Codex(config, on_user_input=lambda req: {req.questions[0].id: "CSV"}) as codex:
            assert sdk.Thread(codex._client, "thread").run("ask").id == "turn"

    async def run_async():
        loop = asyncio.get_running_loop()

        async def answer(request):
            assert asyncio.get_running_loop() is loop
            return {request.questions[0].id: "CSV"}

        codex = sdk.AsyncCodex(config, on_user_input=answer)
        for _ in wires:
            # Reopen the same client with a new connection and reused server IDs.
            async with codex:
                assert (await sdk.AsyncThread(codex, "thread").run("ask")).id == "turn"

    def ask(wire, key):
        features = wire.next_message()
        assert features["method"] == "experimentalFeature/list"
        feature = {
            "name": "default_mode_request_user_input",
            "stage": "underDevelopment",
            "enabled": True,
            "defaultEnabled": False,
        }
        wire.respond(id=features["id"], result={"data": [feature]})
        start = wire.next_message()
        assert start["method"] == "turn/start"
        _ask_question(wire, 0, key)
        turn = {"id": "turn", "items": []}
        wire.respond(id=start["id"], result={"turn": {**turn, "status": "inProgress"}})
        assert wire.next_message() == {
            "id": 0,
            "result": {"answers": {key: {"answers": ["CSV"]}}},
        }
        wire.respond(
            method="turn/completed",
            params={"threadId": "thread", "turn": {**turn, "status": "completed"}},
        )

    with ThreadPoolExecutor(max_workers=1) as pool:
        task = pool.submit(asyncio.run, run_async()) if asynchronous else pool.submit(run_sync)
        try:
            for index, wire in enumerate(wires):
                ask(wire, f"format-{index}")
            task.result(timeout=5)
        finally:
            # Wake the client before executor shutdown if a server assertion failed.
            for wire in wires:
                wire.incoming.put(None)
    assert all(wire.close_count == 1 and wire.outgoing.empty() for wire in wires)
