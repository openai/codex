from __future__ import annotations

import asyncio
import threading
from concurrent.futures import ThreadPoolExecutor

import pytest

from openai_codex import TransportClosedError
from openai_codex.async_client import AsyncCodexClient
from openai_codex.generated.v2_all import TurnCompletedNotification
from openai_codex.models import Notification, UnknownNotification


def test_async_client_allows_concurrent_transport_calls() -> None:
    """Async wrappers should offload sync calls so concurrent awaits can overlap."""

    async def scenario() -> list[bool]:
        client = AsyncCodexClient()
        both_running = threading.Barrier(2)

        def fake_model_list(include_hidden: bool = False) -> bool:
            both_running.wait(timeout=5)
            return include_hidden

        client._sync.model_list = fake_model_list  # type: ignore[method-assign]
        return await asyncio.gather(client.model_list(), client.model_list(include_hidden=True))

    assert asyncio.run(scenario()) == [False, True]


@pytest.mark.parametrize("cancel_when", ["waiting", "woken", "buffered"])
def test_cancelled_global_read_preserves_notifications(cancel_when: str) -> None:
    client = AsyncCodexClient()
    router = client._sync._router
    first = client._sync._coerce_notification("test/first", {})
    second = client._sync._coerce_notification("test/second", {})

    async def cancel_read() -> None:
        if cancel_when == "buffered":
            router.route_notification(first)
        reader = asyncio.create_task(client.next_notification())
        # Let the read start, then cancel before it can resume.
        await asyncio.sleep(0)
        if cancel_when == "woken":
            router.route_notification(first)
        reader.cancel()
        with pytest.raises(asyncio.CancelledError):
            await reader
        if cancel_when == "waiting":
            router.route_notification(first)
        router.route_notification(second)
        router.fail_all(TransportClosedError("stdout closed"))

    async def drain() -> None:
        assert await client.next_notification() == first
        assert await client.next_notification() == second
        with pytest.raises(TransportClosedError, match="stdout closed"):
            await client.next_notification()

    # Shutting down the first loop also drains any abandoned worker.
    asyncio.run(cancel_read())
    asyncio.run(asyncio.wait_for(drain(), timeout=2))


@pytest.mark.parametrize("cancel_first", [False, True])
def test_global_readers_take_distinct_notifications_in_order(cancel_first: bool) -> None:
    async def scenario() -> None:
        client = AsyncCodexClient()
        router = client._sync._router
        first = client._sync._coerce_notification("test/first", {})
        second = client._sync._coerce_notification("test/second", {})
        cancelled = asyncio.create_task(client.next_notification()) if cancel_first else None
        waiting = asyncio.create_task(client.next_notification())
        await asyncio.sleep(0)
        router.route_notification(first)
        router.route_notification(second)
        if cancelled is not None:
            cancelled.cancel()
        try:
            # Start another read before the waiting task has resumed.
            later = await client.next_notification()
            assert [await waiting, later] == [first, second]
        finally:
            router.fail_all(TransportClosedError("stdout closed"))
        if cancelled is not None:
            with pytest.raises(asyncio.CancelledError):
                await cancelled

    asyncio.run(asyncio.wait_for(scenario(), timeout=2))


def test_global_read_rejects_an_event_from_a_detached_session() -> None:
    async def scenario() -> None:
        client = AsyncCodexClient()
        session = client._sync
        reader = asyncio.create_task(client.next_notification())
        await asyncio.sleep(0)
        session._router.route_notification(session._coerce_notification("test/stale", {}))
        # Detach the session before the reader can resume.
        await client.close()
        with pytest.raises(TransportClosedError):
            await asyncio.wait_for(reader, timeout=2)

    asyncio.run(scenario())


def test_paused_loop_does_not_delay_global_notification_eof() -> None:
    client = AsyncCodexClient()
    loop = asyncio.new_event_loop()
    try:
        waiting = loop.create_task(client.next_notification())
        loop.run_until_complete(asyncio.sleep(0))
        client._sync._router.fail_all(TransportClosedError("stdout closed"))
        with pytest.raises(TransportClosedError, match="stdout closed"):
            asyncio.run(asyncio.wait_for(client.next_notification(), timeout=2))
        with pytest.raises(TransportClosedError, match="stdout closed"):
            loop.run_until_complete(asyncio.wait_for(waiting, timeout=2))
    finally:
        loop.close()


def test_idle_global_readers_leave_the_default_executor_available() -> None:
    async def scenario() -> None:
        asyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(max_workers=1))
        client = AsyncCodexClient()
        readers = [asyncio.create_task(client.next_notification()) for _ in range(2)]
        await asyncio.sleep(0)
        try:
            await asyncio.wait_for(asyncio.to_thread(lambda: None), timeout=2)
        finally:
            client._sync._router.fail_all(TransportClosedError("stdout closed"))
            for reader in readers:
                with pytest.raises(TransportClosedError, match="stdout closed"):
                    await asyncio.wait_for(reader, timeout=2)

    asyncio.run(scenario())


@pytest.mark.parametrize(
    "read", [AsyncCodexClient.next_turn_notification, AsyncCodexClient.wait_for_turn_completed]
)
@pytest.mark.parametrize("ready_before_cancel", [False, True])
def test_cancelled_read_preserves_the_registered_turn(read, ready_before_cancel):
    client = AsyncCodexClient()
    router = client._sync._router
    completed = client._sync._coerce_notification(
        "turn/completed",
        {
            "threadId": "thread-1",
            "turn": {"id": "turn-1", "items": [], "status": "completed"},
        },
    )

    async def cancel_read():
        client.register_turn_notifications("turn-1")
        event = Notification(
            method="unknown/direct",
            payload=UnknownNotification(params={"turnId": "turn-1"}),
        )
        router.route_notification(event)
        assert await asyncio.wait_for(client.next_turn_notification("turn-1"), timeout=2) == event
        reader = asyncio.create_task(read(client, "turn-1"))
        # Queue work behind the read so cancellation reaches a waiting reader.
        await asyncio.create_task(asyncio.to_thread(lambda: None))
        if ready_before_cancel:
            router.route_notification(completed)
        reader.cancel()
        with pytest.raises(asyncio.CancelledError):
            await reader
        if not ready_before_cancel:
            router.route_notification(completed)

    async def finish():
        result = await asyncio.wait_for(client.next_turn_notification("turn-1"), timeout=2)
        assert result == completed
        client.unregister_turn_notifications("turn-1")
        with pytest.raises(RuntimeError, match="not registered"):
            await asyncio.wait_for(client.next_turn_notification("turn-1"), timeout=2)

    # Closing the first loop drains any abandoned worker before the next read.
    asyncio.run(cancel_read())
    asyncio.run(finish())


def test_cancelled_wait_releases_its_implicit_registration():
    async def scenario():
        client = AsyncCodexClient()
        reader = asyncio.create_task(client.wait_for_turn_completed("turn-1"))
        await asyncio.create_task(asyncio.to_thread(lambda: None))
        reader.cancel()
        try:
            with pytest.raises(asyncio.CancelledError):
                await reader
            with pytest.raises(RuntimeError, match="not registered"):
                await asyncio.wait_for(client.next_turn_notification("turn-1"), timeout=2)
        finally:
            client.unregister_turn_notifications("turn-1")

    asyncio.run(scenario())


def test_async_turn_waits_share_the_registered_cursor_and_leave_workers_available() -> None:
    async def scenario() -> None:
        asyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(max_workers=1))
        client = AsyncCodexClient()
        router = client._sync._router
        event = Notification(
            method="unknown/direct",
            payload=UnknownNotification(params={"turnId": "turn-1"}),
        )
        completed = TurnCompletedNotification.model_validate(
            {
                "threadId": "thread-1",
                "turn": {"id": "turn-1", "items": [], "status": "completed"},
            }
        )
        client.register_turn_notifications("turn-1")
        router.route_notification(event)
        assert await client.next_turn_notification("turn-1") == event

        waiting = asyncio.create_task(client.wait_for_turn_completed("turn-1"))
        await asyncio.sleep(0)  # Let the waiter enter the empty subscription.
        try:
            # A tool may need the only worker for a nested SDK call before the turn can finish.
            await asyncio.wait_for(asyncio.to_thread(lambda: None), timeout=2)
        finally:
            router.route_notification(Notification(method="turn/completed", payload=completed))
        assert await waiting == completed
        assert not router._turn_states

    asyncio.run(scenario())
