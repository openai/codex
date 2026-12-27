import asyncio

import pytest

from openai_codex import AsyncCodex, AsyncTurnHandle, TurnHandle, TurnResult
from openai_codex.client import CodexClient
from openai_codex.models import TurnDiffUpdatedNotification
from openai_codex.types import TurnStatus


def test_turn_result_accepts_existing_positional_arguments():
    result = TurnResult("turn", TurnStatus.completed, None, 1, 2, 1000, "done", [], None)
    assert result.diff is None


@pytest.mark.parametrize("async_api", [False, True])
def test_turn_diff_is_the_last_snapshot_for_each_turn(async_api):
    codex = AsyncCodex()
    codex._initialized = True
    client = codex._client._sync if async_api else CodexClient()

    def handle(turn_id):
        if async_api:
            return AsyncTurnHandle(codex, "thread", turn_id)
        return TurnHandle(client, "thread", turn_id)

    def emit(method, **params):
        event = client._coerce_notification(method, {"threadId": "thread", **params})
        client._router.route_notification(event)

    first, second, third = [handle(turn_id) for turn_id in ("first", "second", "third")]
    observer = handle("first")
    emit("turn/diff/updated", turnId="first", diff="initial\n")
    emit("turn/diff/updated", turnId="second", diff="temporary\n")
    emit("turn/diff/updated", turnId="first", diff="replacement\n")
    emit("turn/diff/updated", turnId="second", diff="")
    for turn_id in ("second", "third", "first"):
        emit("turn/completed", turn={"id": turn_id, "status": "completed", "items": []})

    async def collect():
        if async_api:
            results = await asyncio.gather(first.run(), second.run(), third.run())
            events = [event async for event in observer.stream()]
        else:
            results = [first.run(), second.run(), third.run()]
            events = list(observer.stream())
        assert [result.diff for result in results] == ["replacement\n", "", None]
        assert "replacement" not in repr(results[0])
        assert [
            event.payload.diff
            for event in events
            if isinstance(event.payload, TurnDiffUpdatedNotification)
        ] == ["initial\n", "replacement\n"]

    asyncio.run(collect())
