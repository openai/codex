import asyncio
from dataclasses import replace

import pytest

from openai_codex import (
    AsyncCodex,
    AsyncTurnHandle,
    InvalidRequestError,
    SubagentEvent,
    SubagentMessage,
    TransportClosedError,
    TurnHandle,
)
from openai_codex._message_router import MessageRouter
from openai_codex.client import CodexClient
from openai_codex.types import (
    CollabAgentStatus,
    CollabAgentTool,
    CollabAgentToolCallStatus,
    SubAgentActivityKind,
)

ACTIVITY = {
    "type": "subAgentActivity",
    "id": "spawn",
    "agentThreadId": "a",
    "agentPath": "/root/a",
    "kind": "started",
}
CALL = {
    "type": "collabAgentToolCall",
    "id": "spawn",
    "tool": "spawnAgent",
    "status": "inProgress",
    "senderThreadId": "parent",
    "receiverThreadIds": [],
    "agentsStates": {},
}


def route(client, item, *, started=False, turn="turn", thread="parent", timestamped=True):
    method = "item/started" if started else "item/completed"
    timestamp = {"startedAtMs": 1} if started else {"completedAtMs": 2}
    if not timestamped:
        timestamp = {}
    event = client._coerce_notification(
        method, {"threadId": thread, "turnId": turn, "item": item, **timestamp}
    )
    client._router.route_notification(event)
    return event


def finish(client, turn="turn"):
    event = client._coerce_notification(
        "turn/completed",
        {"threadId": "parent", "turn": {"id": turn, "items": [], "status": "completed"}},
    )
    client._router.route_notification(event)
    return event


@pytest.mark.parametrize("async_api", [False, True])
def test_tool_progress_and_multiple_targets_preserve_raw_stream_and_result(async_api):
    codex = AsyncCodex()
    codex._initialized = True
    client = codex._client._sync

    def handle():
        if async_api:
            return AsyncTurnHandle(codex, "parent", "turn")
        return TurnHandle(client, "parent", "turn")

    tracked, raw, collected = handle(), handle(), handle()
    spawned = {
        **CALL,
        "status": "completed",
        "receiverThreadIds": ["a"],
        "agentsStates": {"a": {"status": "pendingInit"}},
    }
    wait = {
        **CALL,
        "id": "wait",
        "tool": "wait",
        "status": "completed",
        "receiverThreadIds": ["", "b", "a", "b"],
        "agentsStates": {
            "a": {"status": "completed", "message": "found it"},
            "c": {"status": "errored", "message": "no access"},
        },
    }
    events = [
        route(client, CALL, started=True),
        route(client, spawned),
        route(client, wait),
        route(client, wait),
        route(client, {"type": "agentMessage", "id": "m", "text": "parent answer"}),
        finish(client),
    ]

    async def consume():
        if async_api:
            updates = [update async for update in tracked.subagent_events()]
            original = [event async for event in raw.stream()]
            return updates, original, await collected.run()
        return list(tracked.subagent_events()), list(raw.stream()), collected.run()

    updates, original, result = asyncio.run(consume())
    spawn = SubagentEvent(
        "spawn",
        None,
        tool=CollabAgentTool.spawn_agent,
        tool_status=CollabAgentToolCallStatus.in_progress,
    )
    waiting = SubagentEvent(
        "wait",
        "b",
        tool=CollabAgentTool.wait,
        tool_status=CollabAgentToolCallStatus.completed,
    )
    assert updates == [
        spawn,
        replace(
            spawn,
            agent_thread_id="a",
            tool_status=CollabAgentToolCallStatus.completed,
            agent_status=CollabAgentStatus.pending_init,
        ),
        waiting,
        replace(
            waiting,
            agent_thread_id="a",
            agent_status=CollabAgentStatus.completed,
            message="found it",
        ),
        replace(
            waiting,
            agent_thread_id="c",
            agent_status=CollabAgentStatus.errored,
            message="no access",
        ),
    ]
    assert original == events
    assert result.items == [event.payload.item for event in events[1:-1]]
    assert result.final_response == "parent answer"
    assert client._router._turn_states == {}


def test_lifecycle_duplicates_and_concurrent_turns():
    client = CodexClient()
    first = TurnHandle(client, "parent", "turn")
    second = TurnHandle(client, "parent", "other")
    route(client, ACTIVITY, started=True)
    stream = first.subagent_events()
    started = SubagentEvent("spawn", "a", SubAgentActivityKind.started, "/root/a")
    assert next(stream) == started
    route(client, ACTIVITY, turn="other")
    route(client, {**ACTIVITY, "completedAtMs": 2})
    route(client, {**ACTIVITY, "id": "unrelated"}, thread="unrelated")
    route(client, {**ACTIVITY, "id": "send", "kind": "interacted"})
    route(client, {**ACTIVITY, "id": "done", "kind": "completed"}, turn="other")
    route(client, {**ACTIVITY, "id": "stop", "kind": "interrupted"})
    finish(client, "other")
    finish(client)
    assert list(stream) == [
        replace(started, item_id="send", activity=SubAgentActivityKind.interacted),
        replace(started, item_id="stop", activity=SubAgentActivityKind.interrupted),
    ]
    assert list(second.subagent_events()) == [
        started,
        replace(started, item_id="done", activity=SubAgentActivityKind.completed),
    ]
    assert client._router._turn_states == {}


def test_unknown_fields_retain_available_child_state_without_guessing():
    client = CodexClient()
    turn = TurnHandle(client, "parent", "turn")
    route(client, {"type": "futureItem", "id": "other"})
    route(client, {**ACTIVITY, "agentThreadId": None})
    route(client, {"type": "subAgentActivity", "id": "x", "agentThreadId": "a", "kind": "new"})
    route(
        client,
        {
            **CALL,
            "tool": "futureTool",
            "status": "futureStatus",
            "receiverThreadIds": [None, [], "a"],
            "agentsStates": {
                "a": {"status": "new", "message": "partial"},
                "b": {"status": "running", "message": {}},
            },
        },
    )
    finish(client)
    assert list(turn.subagent_events()) == [
        SubagentEvent("x", "a"),
        SubagentEvent("spawn", "a", message="partial"),
        SubagentEvent("spawn", "b", agent_status=CollabAgentStatus.running),
    ]


def test_close_partial_stream_and_propagate_transport_failure():
    client = CodexClient()
    first = TurnHandle(client, "parent", "turn").subagent_events()
    second = TurnHandle(client, "parent", "turn").subagent_events()
    route(client, ACTIVITY)
    assert next(first) == next(second)
    first.close()
    client._router.fail_all(TransportClosedError("lost connection"))
    with pytest.raises(TransportClosedError, match="lost connection"):
        next(second)
    assert client._router._turn_states == {}


def test_cancelled_async_wait_releases_only_its_own_subscription():
    async def scenario():
        codex = AsyncCodex()
        codex._initialized = True
        client = codex._client._sync
        stream = AsyncTurnHandle(codex, "parent", "turn").subagent_events()
        other = AsyncTurnHandle(codex, "parent", "turn")
        route(client, ACTIVITY)
        started = await anext(stream)
        pending = asyncio.create_task(anext(stream))
        await asyncio.sleep(0)
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        finish(client)
        assert [item async for item in other.subagent_events()] == [started]
        assert client._router._turn_states == {}

    asyncio.run(scenario())


@pytest.mark.parametrize("async_api", [False, True])
def test_buffered_child_completion_never_reads_from_a_new_connection(monkeypatch, async_api):
    async def scenario():
        codex = AsyncCodex()
        codex._initialized = True  # Deliver simulated events on the active session.
        client = codex._client._sync

        def handle():
            if async_api:
                return AsyncTurnHandle(codex, "parent", "turn")
            return TurnHandle(client, "parent", "turn")

        buffered = handle().subagent_events()
        history = handle().subagent_events(include_child_messages=True)
        route(client, ACTIVITY)
        route(client, {**ACTIVITY, "id": "done", "kind": "completed"})
        finish(client)

        # Async reconnect replaces the session. A local sync restart replaces its router.
        if async_api:
            await codex.close()
            codex._client._session = CodexClient()
        else:
            client.close()
            client._router = MessageRouter()

        def reject_write(*args):
            pytest.fail("sent an old child ID to a replacement connection")

        async def consume(stream):
            return [event async for event in stream] if async_api else list(stream)

        monkeypatch.setattr(CodexClient, "_write_message", reject_write)
        events = await consume(buffered)
        assert [event.item_id for event in events] == ["spawn", "done"]
        with pytest.raises(TransportClosedError):
            await consume(history)

    asyncio.run(scenario())


@pytest.mark.parametrize("async_api", [False, True])
@pytest.mark.parametrize(
    "history",
    [
        "single",
        "multiple",
        "unrelated",
        "unavailable",
        "default",
        "raw_activity",
        "raw_spawn",
        "wrong_sender",
    ],
)
def test_optional_child_messages_are_scoped_and_deduplicated(monkeypatch, async_api, history):
    codex = AsyncCodex()
    codex._initialized = True
    client = codex._client._sync
    reads = []

    def request(method, params, *, router):
        assert router is client._router
        reads.append((method, params))
        if history == "unavailable":
            raise InvalidRequestError(-32600, "ephemeral thread")
        child_turn = {
            "id": "child-turn",
            "status": "completed",
            "items": [{"id": "m", "type": "agentMessage", "text": "answer"}],
        }
        turns = [child_turn]
        if history == "multiple":
            turns = [
                {**child_turn, "id": "unknown"},
                {**child_turn, "id": "old", "rootTurnId": "elsewhere"},
                {**child_turn, "rootTurnId": "turn"},
                {**child_turn, "id": "live", "rootTurnId": "turn", "status": "inProgress"},
            ]
        return {
            "thread": {
                "id": "a",
                "parentThreadId": "other" if history == "unrelated" else "parent",
                "cliVersion": "0.179.0",
                "createdAt": 1,
                "updatedAt": 2,
                "cwd": "/tmp",
                "ephemeral": False,
                "modelProvider": "test",
                "preview": "",
                "sessionId": "session",
                "status": {"type": "idle"},
                "source": {
                    "subAgent": {"thread_spawn": {"depth": 1, "parent_thread_id": "parent"}}
                },
                "turns": turns,
            }
        }

    monkeypatch.setattr(client, "_request_raw", request)
    handle = (
        AsyncTurnHandle(codex, "parent", "turn")
        if async_api
        else TurnHandle(client, "parent", "turn")
    )
    done = {**ACTIVITY, "id": "done", "kind": "completed"}
    spawn = {
        **CALL,
        "status": "completed",
        "receiverThreadIds": ["a"],
        "agentsStates": {"unknown": {"status": "completed"}},
    }
    if history == "wrong_sender":
        spawn["senderThreadId"] = "someone-else"
    start = spawn if history in ("single", "raw_spawn", "wrong_sender") else ACTIVITY
    timestamped = history not in ("raw_spawn", "raw_activity", "wrong_sender")
    route(client, start, started=True, timestamped=timestamped)
    route(client, start, timestamped=timestamped)
    route(client, done, started=True)
    route(client, done)
    route(client, {**done, "id": "again"})
    finish(client)

    async def consume():
        options = {} if history == "default" else {"include_child_messages": True}
        stream = handle.subagent_events(**options)
        if async_api:
            return [event async for event in stream]
        return list(stream)

    events = asyncio.run(consume())
    messages = (SubagentMessage("child-turn", "m", "answer", None),)
    first = events[0]
    assert first.agent_thread_id == "a"
    assert (
        first.activity == SubAgentActivityKind.started or first.tool == CollabAgentTool.spawn_agent
    )
    if history in ("single", "multiple", "raw_activity", "raw_spawn"):
        assert [(e.item_id, e.child_messages) for e in events if e.child_messages] == [
            ("done", messages),
        ]
    else:
        assert not any(e.child_messages for e in events)
    expected_reads = 0 if history in ("default", "wrong_sender") else 2
    assert reads == [("thread/read", {"threadId": "a", "includeTurns": True})] * expected_reads
    assert client._router._turn_states == {}
