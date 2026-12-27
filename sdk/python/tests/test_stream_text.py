import asyncio

import pytest

from openai_codex import TurnFailedError
from openai_codex.async_client import AsyncCodexClient
from openai_codex.client import CodexClient


@pytest.mark.parametrize("async_api", [False, True])
@pytest.mark.parametrize("registered", [False, True])
@pytest.mark.parametrize(
    ("status", "deltas"),
    [
        ("failed", []),
        ("failed", ["partial", " answer"]),
        ("completed", ["complete", " answer"]),
        ("interrupted", ["partial"]),
    ],
)
def test_stream_text_reports_its_turn_outcome(monkeypatch, async_api, registered, status, deltas):
    client = AsyncCodexClient() if async_api else CodexClient()
    sync = client._sync if async_api else client
    if registered:
        client.register_turn_notifications("turn-1")
    client.register_turn_notifications("other")

    def completion(turn_id, status):
        turn = {"id": turn_id, "items": [], "status": status}
        if status == "failed":
            turn["error"] = {
                "message": "provider unavailable",
                "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 503}},
            }
        return sync._coerce_notification("turn/completed", {"threadId": "thread-1", "turn": turn})

    other = completion("other", "failed")
    completed = completion("turn-1", status)

    def request_raw(method, params, *, router):
        router.route_notification(other)
        for delta in deltas:
            router.route_notification(
                sync._coerce_notification(
                    "item/agentMessage/delta",
                    {"threadId": "thread-1", "turnId": "turn-1", "itemId": "msg", "delta": delta},
                )
            )
        router.route_notification(completed)
        return {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}

    monkeypatch.setattr(sync, "_request_raw", request_raw)
    received = []

    async def consume():
        stream = client.stream_text("thread-1", "hello")
        if async_api:
            async for chunk in stream:
                received.append(chunk.delta)
        else:
            received.extend(chunk.delta for chunk in stream)

    if status == "failed":
        with pytest.raises(TurnFailedError, match="provider unavailable") as caught:
            asyncio.run(consume())
        assert caught.value.error == completed.payload.turn.error
    else:
        asyncio.run(consume())
    assert received == deltas
    with pytest.raises(RuntimeError, match="not registered"):
        sync.next_turn_notification("turn-1")

    # Waiting for the other turn still returns its failed completion.
    result = client.wait_for_turn_completed("other")
    assert (asyncio.run(result) if async_api else result) == other.payload
