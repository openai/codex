import asyncio
import gc
import multiprocessing
import sys
import threading
import weakref
from concurrent.futures import ThreadPoolExecutor
from itertools import chain

import pytest

from openai_codex import AsyncCodex, Codex, CodexConfig
from openai_codex._message_router import MessageRouter
from openai_codex._run import _collect_turn_result
from openai_codex.api import AsyncThread, AsyncTurnHandle, Thread, TurnHandle
from openai_codex.async_client import AsyncCodexClient
from openai_codex.client import CodexClient
from openai_codex.errors import TransportClosedError
from openai_codex.models import InitializeResponse


def turn_events(
    client,
    *,
    thread_id="thread-1",
    turn_id="turn-1",
    status="completed",
    text="done",
    summary=(),
    item_id="message",
):
    scope = {"threadId": thread_id, "turnId": turn_id}
    usage = {
        "inputTokens": 2,
        "cachedInputTokens": 0,
        "outputTokens": 3,
        "reasoningOutputTokens": 0,
        "totalTokens": 5,
    }
    return [
        client._coerce_notification(
            "item/completed",
            {
                **scope,
                "completedAtMs": 1,
                "item": {
                    "id": item_id,
                    "type": "agentMessage",
                    "text": text,
                    "phase": "final_answer",
                },
            },
        ),
        client._coerce_notification(
            "thread/tokenUsage/updated", {**scope, "tokenUsage": {"last": usage, "total": usage}}
        ),
        client._coerce_notification(
            "turn/completed",
            {
                "threadId": thread_id,
                "turn": {
                    "id": turn_id,
                    "items": list(summary),
                    "itemsView": "summary" if summary else "notLoaded",
                    "status": status,
                    "error": {"message": "model failed"} if status == "failed" else None,
                },
            },
        ),
    ]


@pytest.mark.parametrize("consumed", [False, True])
def test_late_join_starts_with_future_events(consumed):
    client = CodexClient()
    original = TurnHandle(client, "thread-1", "turn-1")
    events = turn_events(client)
    client._router.route_notification(events[0])
    stream = original.stream()
    previous = [next(stream)] if consumed else []
    joined = TurnHandle(client, "thread-1", "turn-1")
    client._router.route_notification(events[1])
    for event in events[2:]:
        client._router.route_notification(event)

    first_result = _collect_turn_result(chain(previous, stream), turn_id="turn-1")
    joined_result = joined.run()
    assert first_result.final_response == "done"
    assert joined_result.final_response is None
    assert joined_result.usage == first_result.usage
    assert client._router._turn_states == {}


@pytest.mark.parametrize("async_api", [False, True])
@pytest.mark.parametrize(
    ("status", "phase", "summary_text", "later_text", "expected"),
    [
        ("completed", "final_answer", "answer", None, "answer"),
        ("completed", "final_answer", "answer", "", "answer"),
        ("completed", "final_answer", "  answer\n", "  ", "  answer\n"),
        ("completed", "final_answer", "answer", "  live\n", "  live\n"),
        ("completed", "final_answer", "  ", None, None),
        ("completed", "final_answer", None, "", ""),
        ("completed", "final_answer", "", "  ", "  "),
        ("completed", None, "answer", None, "answer"),
        ("completed", "commentary", "progress", None, None),
        ("completed", "partial_answer", "partial", None, None),
        ("interrupted", "final_answer", "answer", None, None),
    ],
)
def test_late_join_recovers_only_a_missed_answer(
    async_api, status, phase, summary_text, later_text, expected
):
    codex = AsyncCodex()
    codex._initialized = True
    client = codex._client._sync
    original = TurnHandle(client, "thread-1", "turn-1")
    summary = []
    if summary_text is not None:
        summary = [{"id": "message", "type": "agentMessage", "text": summary_text, "phase": phase}]
    first_text = summary_text if summary_text is not None else "done"
    item, usage, completed = turn_events(client, status=status, text=first_text, summary=summary)
    client._router.route_notification(item)
    if async_api:
        joined = AsyncTurnHandle(codex, "thread-1", "turn-1")
    else:
        joined = TurnHandle(client, "thread-1", "turn-1")
    later_items = []
    if later_text is not None:
        later, _, _ = turn_events(client, text=later_text, item_id="later")
        client._router.route_notification(later)
        later_items.append(later.payload.item)
    client._router.route_notification(usage)
    client._router.route_notification(completed)

    first = original.run()
    late = asyncio.run(joined.run()) if async_api else joined.run()
    assert first.final_response == (later_text if later_text is not None else first_text)
    assert first.items == [item.payload.item, *later_items]
    assert late.final_response == expected
    assert late.items == later_items
    assert late.usage == first.usage


def test_consumed_deltas_are_released_while_turn_is_active():
    client = CodexClient()
    subscription = client._subscribe_turn_notifications("turn-1")
    state = client._router._turn_states["turn-1"]
    for index in range(1000):
        event = client._coerce_notification(
            "item/agentMessage/delta",
            {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "message",
                "delta": str(index),
            },
        )
        client._router.route_notification(event)
        assert subscription.next() == event
    assert state.events == {}
    assert not state.completed
    subscription.close()


def test_slow_subscriber_keeps_unread_deltas_until_it_consumes_them():
    client = CodexClient()
    fast = client._subscribe_turn_notifications("turn-1")
    slow = client._subscribe_turn_notifications("turn-1")
    event = client._coerce_notification(
        "item/agentMessage/delta",
        {"threadId": "thread-1", "turnId": "turn-1", "itemId": "message", "delta": "hello"},
    )
    client._router.route_notification(event)
    assert fast.next() == event
    assert slow.next() == event
    assert client._router._turn_states["turn-1"].events == {}
    fast.close()
    slow.close()


@pytest.mark.parametrize("async_api", [False, True])
@pytest.mark.parametrize("low_level", [False, True])
@pytest.mark.parametrize("outcome", ["disconnect", "completed", "joined"])
def test_events_or_failure_before_turn_start_returns(monkeypatch, async_api, low_level, outcome):
    codex = AsyncCodex()
    codex._initialized = True
    client = codex._client._sync if async_api else CodexClient()
    events = [] if outcome == "disconnect" else turn_events(client)
    if outcome == "joined":
        # This item is still unread by the original handle when the join request starts.
        original = TurnHandle(client, "thread-1", "turn-1")
        earlier = turn_events(client, text="earlier", item_id="earlier")[0]
        client._router.route_notification(earlier)

    def request_raw(method, params, *, router):
        assert method == "turn/start"
        for event in events:
            client._router.route_notification(event)
        client._router.fail_all(TransportClosedError("transport failed"))
        return {"turn": {"id": "turn-1", "status": "inProgress", "items": []}}

    monkeypatch.setattr(client, "_request_raw", request_raw)
    public = codex._client if async_api else client
    thread = AsyncThread(codex, "thread-1") if async_api else Thread(client, "thread-1")

    async def value(call):
        return await call if async_api else call

    async def scenario():
        if low_level:
            started = await value(public.turn_start("thread-1", "hello"))
            if outcome == "joined":
                assert await value(public.next_turn_notification(started.turn.id)) == events[0]
            assert (
                await value(public.wait_for_turn_completed(started.turn.id))
            ).turn.id == "turn-1"
        else:
            handle = await value(thread.turn("hello"))
            result = await value(handle.run())
            assert result.items == [events[0].payload.item]
            assert result.final_response == "done"

    if outcome == "disconnect":
        with pytest.raises(TransportClosedError, match="transport failed"):
            asyncio.run(scenario())
    else:
        asyncio.run(scenario())
    if outcome == "joined":
        assert original.run().items == [earlier.payload.item, events[0].payload.item]
    assert client._router._turn_states == {}
    assert not client._router.has_active_turn("thread-1")


def test_pending_join_starts_at_request_while_original_handle_finishes():
    client = CodexClient()
    original = TurnHandle(client, "thread-1", "turn-1")
    events = turn_events(client)
    unknown = [client._coerce_notification(name, {"turnId": "turn-1"}) for name in ("old", "live")]
    client._router.route_notification(unknown[0])
    assert original._subscription.next() is unknown[0]

    with client._router.pending_turn("thread-1") as cursors:
        client._router.route_notification(unknown[1])
        assert original._subscription.next() is unknown[1]
        client._router.route_notification(events[0])
        client._router.route_notification(events[1])
        manual = TurnHandle(client, "thread-1", "turn-1")
        client._router.route_notification(events[2])
        result = original.run()
        assert manual.run().usage is None
        subscription = client._router.prepare_turn("turn-1", "thread-1", cursors, for_handle=True)
    joined_handle = TurnHandle(client, "thread-1", "turn-1", _subscription=subscription)
    assert joined_handle._subscription.next() is unknown[1]
    joined = joined_handle.run()
    assert result.final_response == joined.final_response == "done"
    assert joined.usage.last.total_tokens == 5
    assert client._router._turn_states == {}


def test_failed_start_releases_early_completed_state():
    client = CodexClient()
    with pytest.raises(ValueError, match="request failed"):
        with client._router.pending_turn("thread-1"):
            for event in turn_events(client):
                client._router.route_notification(event)
            raise ValueError("request failed")
    assert client._router._turn_states == {}
    assert client._router._pending_turn_requests == {}


@pytest.mark.parametrize("async_api", [False, True])
def test_interleaved_streams_stop_at_their_own_completion(async_api):
    codex = AsyncCodex()
    codex._initialized = True
    client = codex._client._sync
    handle = AsyncTurnHandle if async_api else TurnHandle
    owner = codex if async_api else client
    first = handle(owner, "thread-1", "turn-1").stream()
    second = handle(owner, "thread-2", "turn-2").stream()
    one = turn_events(client, text="one")
    two = turn_events(client, thread_id="thread-2", turn_id="turn-2", text="two")
    for event in chain.from_iterable(zip(two, one, strict=True)):
        client._router.route_notification(event)
    client._router.fail_all(TransportClosedError("end of stream"))

    async def scenario():
        assert await anext(first) == one[0]
        assert [event async for event in second] == two
        assert [event async for event in first] == one[1:]

    if async_api:
        asyncio.run(scenario())
    else:
        assert next(first) == one[0]
        assert list(second) == two
        assert list(first) == one[1:]


def test_closing_one_stream_leaves_other_subscriber_intact():
    client = CodexClient()
    original = TurnHandle(client, "thread-1", "turn-1")
    joined = TurnHandle(client, "thread-1", "turn-1")
    events = turn_events(client)
    client._router.route_notification(events[0])
    stream = original.stream()
    next(stream)
    stream.close()
    for event in events[1:]:
        client._router.route_notification(event)
    assert joined.run().final_response == "done"
    assert client._router._turn_states == {}


@pytest.mark.parametrize("failure", ["transport", "model"])
def test_both_handles_observe_failure_and_release_state(failure):
    client = CodexClient()
    handles = [TurnHandle(client, "thread-1", "turn-1") for _ in range(2)]
    if failure == "transport":
        client._router.fail_all(TransportClosedError("transport failed"))
    else:
        for event in turn_events(client, status="failed"):
            client._router.route_notification(event)
    for handle in handles:
        with pytest.raises((TransportClosedError, RuntimeError), match=f"{failure} failed"):
            handle.run()
    assert client._router._turn_states == {}


@pytest.mark.parametrize("async_api", [False, True])
@pytest.mark.parametrize(
    "error",
    [
        {
            "message": "unavailable",
            "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 503}},
            "additionalDetails": "private diagnostic",
        },
        {"message": "limit reached", "codexErrorInfo": "usageLimitExceeded"},
        {"message": "sign in again", "codexErrorInfo": "unauthorized"},
        None,
    ],
)
def test_run_preserves_failed_turn_error(async_api, error):
    from openai_codex import TurnFailedError, is_retryable_error

    codex = AsyncCodex()
    codex._initialized = True
    client = codex._client._sync
    handle = (
        AsyncTurnHandle(codex, "thread-1", "turn-1")
        if async_api
        else TurnHandle(client, "thread-1", "turn-1")
    )
    event = client._coerce_notification(
        "turn/completed",
        {
            "threadId": "thread-1",
            "turn": {"id": "turn-1", "items": [], "status": "failed", "error": error},
        },
    )
    client._router.route_notification(event)

    with pytest.raises(RuntimeError) as caught:
        if async_api:
            asyncio.run(handle.run())
        else:
            handle.run()

    exc = caught.value
    assert str(exc) == (error["message"] if error else "turn failed with status failed")
    assert isinstance(exc, TurnFailedError)
    assert exc.error == event.payload.turn.error
    assert "private diagnostic" not in repr(exc)
    assert not is_retryable_error(exc)


@pytest.mark.parametrize("async_api", [False, True])
def test_failed_turn_error_is_private_to_each_handle(async_api):
    from openai_codex import TurnFailedError

    codex = AsyncCodex()
    codex._initialized = True
    client = codex._client._sync
    first, second = [
        AsyncTurnHandle(codex, "thread-1", "turn-1")
        if async_api
        else TurnHandle(client, "thread-1", "turn-1")
        for _ in range(2)
    ]
    error = {
        "message": "unavailable",
        "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 503}},
    }
    event = client._coerce_notification(
        "turn/completed",
        {
            "threadId": "thread-1",
            "turn": {"id": "turn-1", "items": [], "status": "failed", "error": error},
        },
    )
    client._router.route_notification(event)

    def run(handle):
        with pytest.raises(TurnFailedError) as caught:
            if async_api:
                asyncio.run(handle.run())
            else:
                handle.run()
        return caught.value

    original = run(first)
    original.error.message = "edited"
    original.error.codex_error_info.root.http_connection_failed.http_status_code = 400
    joined = run(second)
    assert joined.error.model_dump(mode="json", by_alias=True, exclude_none=True) == error
    assert str(joined) == "unavailable"


def test_abandoned_handle_releases_completed_history():
    client = CodexClient()
    handle = TurnHandle(client, "thread-1", "turn-1")
    for event in turn_events(client):
        client._router.route_notification(event)
    with client._router._lock:
        del handle
        gc.collect()
    assert client._router._turn_states == {}


@pytest.mark.skipif("fork" not in multiprocessing.get_all_start_methods(), reason="requires fork")
def test_async_text_stream_starts_after_fork():
    from test_custom_transport import MemoryTransport

    class Server(MemoryTransport):
        def send(self, message):
            super().send(message)
            if not self.outgoing.empty():
                request = self.next_message()
                assert request["method"] == "turn/start"
                turn = {"id": "turn-1", "items": [], "status": "completed"}
                self.respond(id=request["id"], result={"turn": turn})
                self.respond(method="turn/completed", params={"threadId": "thread-1", "turn": turn})

    async def scenario():
        async with AsyncCodexClient(Server().config()) as client:
            await client.initialize()
            assert [delta async for delta in client.stream_text("thread-1", "hello")] == []

    def run_turn():
        asyncio.run(scenario())

    run_turn()  # Start a worker in the parent before forking.
    child = multiprocessing.get_context("fork").Process(target=run_turn)
    child.start()
    try:
        child.join(timeout=5)
        assert child.exitcode == 0
    finally:
        if child.is_alive():
            child.terminate()
            child.join()


def test_sync_completion_wait_leaves_reused_turn_id_alone(monkeypatch):
    client = CodexClient()
    client.register_turn_notifications("turn-1")
    original = client._router.turn_subscription("turn-1")
    read = original.next
    completed = turn_events(client)[-1]

    def reconnect_before_read():
        client._router.fail_all(TransportClosedError("disconnected"))
        client._router = MessageRouter()
        client.register_turn_notifications("turn-1")
        client._router.route_notification(completed)
        return read()

    monkeypatch.setattr(original, "next", reconnect_before_read)
    with pytest.raises(TransportClosedError, match="disconnected"):
        client.wait_for_turn_completed("turn-1")
    assert client.next_turn_notification("turn-1") == completed
    client.unregister_turn_notifications("turn-1")


def test_async_text_stream_stays_on_its_original_connection(monkeypatch):
    async def scenario():
        client = AsyncCodexClient()
        sync = client._sync

        def delta(text):
            return sync._coerce_notification(
                "item/agentMessage/delta",
                {"threadId": "thread-1", "turnId": "turn-1", "itemId": "item", "delta": text},
            )

        def start(method, params, *, router):
            assert method == "turn/start"
            router.route_notification(delta("original"))
            return {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}

        monkeypatch.setattr(sync, "_request_raw", start)
        stream = client.stream_text("thread-1", "hello")
        assert (await anext(stream)).delta == "original"

        sync._router.fail_all(TransportClosedError("disconnected"))
        sync._router = MessageRouter()
        client.register_turn_notifications("turn-1")
        fresh = delta("fresh")
        sync._router.route_notification(fresh)
        with pytest.raises(TransportClosedError, match="disconnected"):
            await anext(stream)
        assert await client.next_turn_notification("turn-1") == fresh
        client.unregister_turn_notifications("turn-1")

    asyncio.run(scenario())


def test_async_turn_leaves_a_worker_available_for_tool_callbacks():
    async def scenario():
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        codex = AsyncCodex()
        codex._initialized = True
        client = codex._client._sync
        turn = AsyncTurnHandle(codex, "thread-1", "turn-1")
        waiting = asyncio.create_task(turn.run())
        await asyncio.sleep(0)  # Let run() start waiting for the first event.

        def finish_turn():
            for event in turn_events(client):
                client._router.route_notification(event)

        try:
            await asyncio.wait_for(asyncio.to_thread(finish_turn), timeout=2)
            result = await asyncio.wait_for(waiting, timeout=2)
            assert result.final_response == "done"
            assert result.usage is not None
            assert result.usage.total.total_tokens == 5
        finally:
            if not waiting.done():
                waiting.cancel()
                await asyncio.gather(waiting, return_exceptions=True)

    asyncio.run(scenario())


@pytest.mark.parametrize("registered", [False, True])
def test_cancelled_completion_wait_releases_only_its_own_subscription(registered):
    async def scenario():
        client = AsyncCodexClient()
        router = client._sync._router
        if registered:
            client.register_turn_notifications("turn-1")
        wait = asyncio.create_task(client.wait_for_turn_completed("turn-1"))
        await asyncio.sleep(0)
        wait.cancel()
        with pytest.raises(asyncio.CancelledError):
            await wait
        if registered:
            completed = turn_events(client._sync)[-1]
            router.route_notification(completed)
            assert await client.next_turn_notification("turn-1") == completed
            client.unregister_turn_notifications("turn-1")
        assert not router._turn_states

    asyncio.run(scenario())


@pytest.mark.parametrize("interactive", [False, True])
def test_cancelled_async_consumer_leaves_other_handle_intact(interactive):
    async def scenario():
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))

        async def decline(request):
            return None

        codex = AsyncCodex(on_user_input=decline if interactive else None)
        codex._initialized = True
        client = codex._client._sync
        original = AsyncTurnHandle(codex, "thread-1", "turn-1")
        joined = AsyncTurnHandle(codex, "thread-1", "turn-1")
        task = asyncio.create_task(original.run())
        # Schedule cancellation after the first read starts.
        loop.call_soon(task.cancel)
        try:
            with pytest.raises(asyncio.CancelledError):
                await task
            assert original._subscription._state.wakeup is None
            # No other reader is running and no events have arrived to free a stuck worker.
            await asyncio.wait_for(asyncio.to_thread(lambda: None), timeout=2)
        finally:
            for event in turn_events(client):
                client._router.route_notification(event)
        assert (await asyncio.wait_for(joined.run(), timeout=2)).final_response == "done"
        assert client._router._turn_states == {}

    asyncio.run(scenario())


def test_idle_async_streams_leave_interrupt_and_close_available():
    async def scenario():
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        codex = AsyncCodex()
        codex._initialized = True
        router = codex._client._sync._router
        handles = [AsyncTurnHandle(codex, "thread-1", "turn-1") for _ in range(2)]
        readers = [asyncio.create_task(handle.run()) for handle in handles]
        try:
            # There is no process. Reaching the transport should report that immediately.
            interrupt = asyncio.create_task(handles[0].interrupt())
            with pytest.raises(TransportClosedError):
                await asyncio.wait_for(interrupt, timeout=2)
            readers[0].cancel()
            with pytest.raises(asyncio.CancelledError):
                await readers[0]
            await asyncio.wait_for(codex.close(), timeout=2)
            with pytest.raises(TransportClosedError, match="not running"):
                await asyncio.wait_for(readers[1], timeout=2)
        finally:
            router.fail_all(TransportClosedError("shutdown"))

    asyncio.run(scenario())


def test_cancellation_releases_turn_before_and_after_start_reply(monkeypatch):
    async def scenario():
        client = AsyncCodexClient()
        entered = threading.Event()
        respond = threading.Event()
        events = turn_events(client._sync)

        def request_raw(method, params, *, router):
            entered.set()
            assert respond.wait(timeout=2)
            for event in events:
                client._sync._router.route_notification(event)
            return {"turn": {"id": "turn-1", "items": [], "status": "inProgress"}}

        monkeypatch.setattr(client._sync, "_request_raw", request_raw)
        task = asyncio.create_task(client.turn_start("thread-1", "hello"))
        try:
            assert await asyncio.to_thread(entered.wait, 2)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        finally:
            respond.set()
        # The single start worker runs the cancellation callback before its next job.
        await asyncio.wait_for(asyncio.wrap_future(executor.submit(lambda: None)), timeout=2)
        assert client._sync._router._turn_states == {}

        # Start again and cancel a text read after the stream has delivered one delta.
        events = [
            client._sync._coerce_notification(
                "item/agentMessage/delta",
                {"threadId": "thread-1", "turnId": "turn-1", "itemId": "msg", "delta": "hi"},
            )
        ]
        stream = client.stream_text("thread-1", "hello")
        assert await asyncio.wait_for(anext(stream), timeout=2) == events[0].payload
        reader = asyncio.create_task(anext(stream))
        await asyncio.create_task(asyncio.to_thread(lambda: None))
        reader.cancel()
        try:
            with pytest.raises(asyncio.CancelledError):
                await reader
            await stream.aclose()
            assert client._sync._router._turn_states == {}
            # Cancelling a reader does not end the server's turn.
            assert client._sync._router.has_active_turn("thread-1")
            client._sync._router.route_notification(turn_events(client._sync)[-1])
            assert not client._sync._router.has_active_turn("thread-1")
        finally:
            client.unregister_turn_notifications("turn-1")

        # Replace a borrowed registration after the start reply but before the reader resumes.
        client.register_turn_notifications("turn-1")
        stream = client.stream_text("thread-1", "join")
        reader = asyncio.create_task(anext(stream))
        await asyncio.sleep(0)
        executor.submit(lambda: None).result(timeout=2)
        assert client._sync._router.has_active_turn("thread-1")
        client.unregister_turn_notifications("turn-1")
        client.register_turn_notifications("turn-1")
        client._sync._router.route_notification(events[0])
        with pytest.raises(TransportClosedError):
            await asyncio.wait_for(reader, timeout=2)
        assert (
            await asyncio.wait_for(client.next_turn_notification("turn-1"), timeout=2) == events[0]
        )
        client.unregister_turn_notifications("turn-1")

    with ThreadPoolExecutor(max_workers=1) as executor:
        monkeypatch.setattr("openai_codex.async_client._TURN_START_EXECUTOR", executor)
        asyncio.run(scenario())


def test_cancelled_queued_start_does_not_send_a_request(monkeypatch):
    with ThreadPoolExecutor(max_workers=1) as executor:
        monkeypatch.setattr("openai_codex.async_client._TURN_START_EXECUTOR", executor)
        release_worker = threading.Event()
        worker_started = threading.Event()
        request_sent = threading.Event()

        def occupy_worker():
            worker_started.set()
            assert release_worker.wait(timeout=5)

        occupied = executor.submit(occupy_worker)
        assert worker_started.wait(timeout=5)
        client = AsyncCodexClient()
        monkeypatch.setattr(client._sync, "_start_turn", lambda *args, **kwargs: request_sent.set())

        async def scenario():
            task = asyncio.create_task(client.turn_start("thread-1", "hello"))
            await asyncio.sleep(0)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task

        try:
            asyncio.run(scenario())
        finally:
            release_worker.set()
        occupied.result(timeout=5)
        executor.submit(lambda: None).result(timeout=5)
        assert not request_sent.is_set()


def test_low_level_start_keeps_implicit_registration_and_explicit_unregister(monkeypatch):
    client = CodexClient()

    def request_raw(method, params, *, router):
        for event in turn_events(client):
            client._router.route_notification(event)
        return {"turn": {"id": "turn-1", "status": "completed", "items": []}}

    monkeypatch.setattr(client, "_request_raw", request_raw)
    started = client.turn_start("thread-1", "hello")
    registered = client._router._turn_notifications[started.turn.id]
    assert client.turn_start("thread-1", "again").turn.id == started.turn.id
    assert client._router._turn_notifications[started.turn.id] is registered
    assert client.next_turn_notification(started.turn.id) == turn_events(client)[0]
    client.unregister_turn_notifications(started.turn.id)
    with pytest.raises(RuntimeError, match="not registered"):
        client.next_turn_notification(started.turn.id)
    assert client._router._turn_states == {}

    # A stream that joined an existing registration must not read or close its replacement.
    delta = client._coerce_notification(
        "item/agentMessage/delta",
        {"threadId": "thread-1", "turnId": "turn-1", "itemId": "msg", "delta": "first"},
    )
    client.register_turn_notifications("turn-1")
    client._router.route_notification(delta)
    stream = client.stream_text("thread-1", "join")
    assert next(stream) == delta.payload
    client.unregister_turn_notifications("turn-1")
    client.register_turn_notifications("turn-1")
    client._router.route_notification(delta)
    with pytest.raises(TransportClosedError):
        next(stream)
    assert client.next_turn_notification("turn-1") == delta
    client.unregister_turn_notifications("turn-1")


@pytest.mark.parametrize("async_api", [False, True])
def test_high_level_runs_release_global_notifications(monkeypatch, async_api):
    statuses = []

    def request_raw(client, method, params, *, router):
        assert method == "turn/start"
        event = client._coerce_notification(
            "thread/status/changed", {"threadId": "thread-1", "status": {"type": "idle"}}
        )
        statuses.append(weakref.ref(event.payload))
        router.route_notification(event)
        for event in turn_events(client):
            router.route_notification(event)
        return {"turn": {"id": "turn-1", "status": "completed", "items": []}}

    monkeypatch.setattr(CodexClient, "start", lambda self: None)
    monkeypatch.setattr(
        CodexClient, "initialize", lambda self: InitializeResponse(userAgent="test/1")
    )
    monkeypatch.setattr(CodexClient, "_request_raw", request_raw)

    async def scenario():
        async with AsyncCodex() as codex:
            thread = AsyncThread(codex, "thread-1")
            for _ in range(3):
                assert (await thread.run("hello")).final_response == "done"
            gc.collect()
            assert [ref() for ref in statuses] == [None] * 3

    if async_api:
        asyncio.run(scenario())
    else:
        with Codex() as codex:
            thread = Thread(codex._client, "thread-1")
            for _ in range(3):
                assert thread.run("hello").final_response == "done"
            gc.collect()
            assert [ref() for ref in statuses] == [None] * 3


@pytest.mark.parametrize("async_api", [False, True])
def test_low_level_clients_buffer_global_notifications_before_first_read(async_api):
    client = AsyncCodexClient() if async_api else CodexClient()
    sync = client._sync if async_api else client
    events = [
        sync._coerce_notification(
            "thread/status/changed", {"threadId": "thread-1", "status": {"type": "idle"}}
        ),
        sync._coerce_notification("unknown", {}),
    ]
    for event in events:
        sync._router.route_notification(event)
    sync._router.fail_all(TransportClosedError("closed"))

    async def read():
        return await client.next_notification() if async_api else client.next_notification()

    async def scenario():
        assert [await read(), await read()] == events
        with pytest.raises(TransportClosedError, match="closed"):
            await read()

    asyncio.run(scenario())


def test_high_level_client_still_drops_global_notifications_after_restart():
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()")
    )
    codex = AsyncCodex(config=config)
    client = codex._client._sync
    # The first launch adopts the router created for this early subscriber.
    pending = AsyncTurnHandle(codex, "thread-1", "turn-1")
    for _ in range(2):
        with client:
            event = client._coerce_notification(
                "thread/status/changed", {"threadId": "thread-1", "status": {"type": "idle"}}
            )
            status = weakref.ref(event.payload)
            client._router.route_notification(event)
            del event
            gc.collect()
            assert status() is None
    with pytest.raises(TransportClosedError):
        asyncio.run(asyncio.wait_for(pending._subscription.next_async(), timeout=2))
