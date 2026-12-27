from __future__ import annotations

import asyncio
import time

import pytest

from openai_codex.async_client import AsyncCodexClient
from openai_codex.models import Notification, UnknownNotification


def test_async_client_allows_concurrent_transport_calls() -> None:
    """Async wrappers should offload sync calls so concurrent awaits can overlap."""

    async def scenario() -> int:
        """Run two blocking sync calls and report peak overlap."""
        client = AsyncCodexClient()
        active = 0
        max_active = 0

        def fake_model_list(include_hidden: bool = False) -> bool:
            """Simulate a blocking sync transport call."""
            nonlocal active, max_active
            active += 1
            max_active = max(max_active, active)
            time.sleep(0.05)
            active -= 1
            return include_hidden

        client._sync.model_list = fake_model_list  # type: ignore[method-assign]
        await asyncio.gather(client.model_list(), client.model_list())
        return max_active

    assert asyncio.run(scenario()) == 2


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
