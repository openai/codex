import asyncio
import queue
import threading
from concurrent.futures import ThreadPoolExecutor

import pytest

from openai_codex import AsyncCodex, AsyncTurnHandle, Codex, CodexError
from openai_codex._user_input import UserInput, enable_user_input
from openai_codex.client import CodexClient

QUESTION = {
    "header": "Format",
    "id": "format",
    "question": "Which format?",
    "options": [{"label": "CSV", "description": "Tabular"}],
}


def message(*questions, thread="t", turn="u", id=0):
    params = {"threadId": thread, "turnId": turn, "itemId": "item", "isBlocking": True}
    return {"id": id, "params": {**params, "questions": list(questions) or [QUESTION]}}


def setup_route(handler, *, timeout=30, asynchronous=False):
    client = CodexClient()
    router = client._router
    router.user_input = UserInput(router, handler, timeout, asynchronous=asynchronous)
    replies = queue.Queue()

    def reply(claim):
        if result := claim():
            replies.put(result)

    with router.pending_turn("t") as cursors:
        sub = router.prepare_turn("u", "t", cursors, for_handle=True)
    return client, sub, router.user_input, reply, replies


@pytest.mark.parametrize(
    "answer", [None, {}, {"other": "CSV"}, {"format": [1]}, {"format": "invalid"}]
)
def test_invalid_answers_decline_the_whole_request(answer):
    _, sub, inputs, reply, replies = setup_route(lambda _: answer)
    inputs.dispatch(message(), reply)
    assert replies.get(timeout=10) == {"id": 0, "result": {"answers": {}}}
    sub.cursor.close()


def test_invalid_request_ids_are_ignored_and_zero_is_answered():
    _, sub, inputs, reply, replies = setup_route(lambda _: {"format": "CSV"})
    with inputs.condition:
        inputs.dispatch({"params": message()["params"]}, reply)
        for invalid in (None, False, True, 0.0, [], {}):
            inputs.dispatch(message(id=invalid), reply)
        assert not inputs.pending
        assert replies.empty()
    inputs.dispatch(message(id=0), reply)
    result = replies.get(timeout=10)
    assert type(result["id"]) is int and result["id"] == 0
    assert result["result"]["answers"] == {"format": {"answers": ["CSV"]}}
    sub.cursor.close()


def test_only_claimed_turn_receives_well_formed_questions():
    seen = []

    def handler(request):
        seen.append(request.turn_id)
        return {"name": "Ada", "format": "CSV"}

    client, sub, inputs, reply, replies = setup_route(handler)
    for msg in (
        message(thread="other"),
        message(turn="other"),
        message(QUESTION, QUESTION),
        message({**QUESTION, "isOther": "yes"}),
        message({**QUESTION, "isSecret": None}),
    ):
        inputs.dispatch(msg, reply)
        assert replies.get(timeout=10) == {"id": 0, "result": {"answers": {}}}
    with client._router.pending_turn("another") as cursors:
        name = {"id": "name", "header": "Name", "question": "Name?"}
        inputs.dispatch(message(QUESTION, name, thread="another", turn="new", id="q"), reply)
        joined = client._router.prepare_turn("new", "another", cursors, for_handle=True)
    assert replies.get(timeout=10) == {
        "id": "q",
        "result": {"answers": {"name": {"answers": ["Ada"]}, "format": {"answers": ["CSV"]}}},
    }
    assert seen == ["new"]
    joined.cursor.close()
    sub.cursor.close()


@pytest.mark.parametrize(
    "action", ["resolve", "complete", "abandon", "fail", "timeout", "interrupt"]
)
def test_late_answers_cannot_escape(action):
    claims = queue.Queue()
    release = threading.Event()
    client, sub, inputs, reply, replies = setup_route(lambda _: {"format": "CSV"})

    def delayed(claim):
        claims.put(claim)
        release.wait(20)

    inputs.dispatch(message(), delayed)
    claim = claims.get(timeout=10)
    if action == "resolve":
        client._router.route_notification(
            client._coerce_notification("serverRequest/resolved", {"threadId": "t", "requestId": 0})
        )
    elif action == "complete":
        params = {"threadId": "t", "turn": {"id": "u", "items": [], "status": "completed"}}
        client._router.route_notification(client._coerce_notification("turn/completed", params))
    elif action == "interrupt":
        with inputs.interrupt("t", "u"):
            pass
    elif action == "fail":
        client._router.fail_all(CodexError("closed"))
    elif action == "timeout":
        with inputs.condition:
            inputs.pending[0].deadline = 0
    else:
        sub.cursor.close()
    reply(claim)
    release.set()
    if action in ("abandon", "timeout"):
        assert replies.get(timeout=10) == {"id": 0, "result": {"answers": {}}}
    assert replies.empty()
    assert client._router.has_active_turn("t") is (action not in ("complete", "fail"))
    sub.cursor.close()


def test_question_arriving_during_shutdown_cannot_reopen_the_route():
    client, sub, inputs, reply, replies = setup_route(lambda _: {"format": "CSV"})
    # The reader may have parsed a question just before close acquired the lock.
    with inputs.condition:
        client._router.fail_all(CodexError("closed"))
        inputs.dispatch(message(), reply)
        assert not inputs.pending
        assert replies.empty()
    sub.cursor.close()


def test_rejected_interrupt_and_joined_turn_preserve_owner():
    client, sub, inputs, reply, replies = setup_route(lambda _: {"format": "CSV"})
    with client._router.pending_turn("t") as cursors:
        joined = client._router.prepare_turn("u", "t", cursors, for_handle=True)
    sub.cursor.close()
    with pytest.raises(CodexError), inputs.interrupt("t", "u"):
        inputs.dispatch(message(), reply)
        with inputs.condition:
            assert inputs.condition.wait_for(lambda: inputs.pending[0].answers is not None, 10)
        assert replies.empty()
        raise CodexError("rejected")
    answer = {"format": {"answers": ["CSV"]}}
    assert replies.get(timeout=10) == {"id": 0, "result": {"answers": answer}}
    joined.cursor.close()


def test_callback_exception_does_not_disclose_secret(caplog, capsys):
    def handler(request):
        raise ValueError("sensitive value")

    _, sub, inputs, reply, replies = setup_route(handler)
    inputs.dispatch(message({**QUESTION, "isSecret": True}), reply)
    assert replies.get(timeout=10) == {"id": 0, "result": {"answers": {}}}
    assert "sensitive value" not in caplog.text + str(capsys.readouterr())
    sub.cursor.close()


def test_async_timeout_cancels_callback_and_ignores_late_value():
    async def scenario():
        cancelled = asyncio.Event()

        async def handler(request):
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                cancelled.set()
                return {"format": "CSV"}

        client, sub, inputs, reply, replies = setup_route(handler, timeout=1, asynchronous=True)
        sub.cursor.activate_user_input()
        inputs.dispatch(message(), reply)
        await asyncio.wait_for(cancelled.wait(), 10)
        assert await asyncio.to_thread(replies.get, True, 10) == {
            "id": 0,
            "result": {"answers": {}},
        }
        assert replies.empty()
        sub.cursor.close()
        assert client._router.has_active_turn("t")
        assert sub.cursor._state.input_loop is None

    asyncio.run(scenario())


@pytest.mark.parametrize("api", [Codex, AsyncCodex])
@pytest.mark.parametrize("value", [0, -1, float("nan"), float("inf")])
def test_invalid_timeout_rejected_before_launch(api, value):
    with pytest.raises(ValueError, match="user_input_timeout_s"):
        api(on_user_input=lambda _: None, user_input_timeout_s=value)


def test_feature_merge_preserves_config_and_rejects_conflicts():
    config = {"features": {"other": True}}
    assert enable_user_input({"config": config}) == {
        "config": {"features": {"other": True, "default_mode_request_user_input": True}}
    }
    assert config == {"features": {"other": True}}
    with pytest.raises(CodexError, match="disabled"):
        enable_user_input({"config": {"features.default_mode_request_user_input": False}})


@pytest.mark.parametrize("enabled", [False, None])
def test_missing_or_disabled_feature_fails_before_turn_start(monkeypatch, enabled):
    client, *_ = setup_route(lambda _: None)

    def rpc(method, params, *, router):
        assert router is client._router
        assert method == "experimentalFeature/list"
        assert params["threadId"] == "t"
        feature = {
            "name": "default_mode_request_user_input",
            "enabled": enabled,
            "stage": "underDevelopment",
            "defaultEnabled": False,
        }
        return {"data": [] if enabled is None else [feature]}

    monkeypatch.setattr(client, "_request_raw", rpc)
    with pytest.raises(CodexError, match="on_user_input requires"):
        client._start_turn("t", "ask", None, True)


def test_old_runtime_fails_at_initialization(monkeypatch):
    client, *_ = setup_route(lambda _: None)
    monkeypatch.setattr(
        client, "_request_raw", lambda *_, router: {"userAgent": "codex-cli/0.131.0"}
    )
    with pytest.raises(CodexError, match="on_user_input.*0.149.0"):
        client.initialize()


@pytest.mark.parametrize("cancel", [False, True])
@pytest.mark.parametrize("started", [False, True])
def test_closed_loop_does_not_consume_capacity(monkeypatch, started, cancel):
    monkeypatch.setattr("openai_codex._user_input._MAX_CALLBACKS", 1)

    loop = asyncio.new_event_loop()
    retained = loop.create_future()

    async def handler(request):
        if asyncio.get_running_loop() is loop:
            loop.stop()
            await retained
        return {"format": "CSV"}

    _, sub, inputs, reply, replies = setup_route(handler, asynchronous=True)
    queued = threading.Event()
    enqueue = loop.call_soon_threadsafe

    def schedule(*args):
        enqueue(*args)
        queued.set()

    monkeypatch.setattr(loop, "call_soon_threadsafe", schedule)
    sub.cursor._state.input_loop = loop
    inputs.dispatch(message(), reply)
    assert queued.wait(10)
    if started:
        loop.call_later(10, loop.stop)
        loop.run_forever()
        assert inputs.pending[0].task is not None

        # Only the intentionally stranded task's destruction warning is expected.
        def on_error(loop, context):
            if context["message"] != "Task was destroyed but it is pending!":
                loop.default_exception_handler(context)

        loop.set_exception_handler(on_error)
    loop.close()
    if cancel:
        inputs.cancel(decline=True)
        assert replies.get(timeout=10) == {"id": 0, "result": {"answers": {}}}

    async def next_question():
        sub.cursor.activate_user_input()
        inputs.dispatch(message(id=1), reply)
        responses = [
            await asyncio.to_thread(replies.get, True, 10) for _ in range(1 if cancel else 2)
        ]
        return {r["id"]: r["result"]["answers"] for r in responses}

    answers = asyncio.run(next_question())
    assert answers.pop(1) == {"format": {"answers": ["CSV"]}}
    assert answers == ({} if cancel else {0: {}})
    sub.cursor.close()


def test_stream_leaves_the_only_executor_worker_free_for_user_input():
    async def handler(request):
        return await asyncio.to_thread(lambda: {"format": "CSV"})

    async def scenario():
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        client, sub, inputs, reply, replies = setup_route(handler, timeout=2, asynchronous=True)
        sub.cursor.activate_user_input()
        codex = AsyncCodex()
        codex._initialized = True
        handle = AsyncTurnHandle(codex, "t", "u", _subscription=sub)

        def respond(claim):
            reply(claim)
            params = {"threadId": "t", "turn": {"id": "u", "items": [], "status": "completed"}}
            client._router.route_notification(client._coerce_notification("turn/completed", params))

        # Deliver the question only once run() is waiting for a stream event.
        loop.call_soon(loop.call_soon, inputs.dispatch, message(), respond)
        await handle.run()
        assert replies.get_nowait()["result"]["answers"] == {"format": {"answers": ["CSV"]}}

    asyncio.run(asyncio.wait_for(scenario(), timeout=10))


def test_activation_binds_early_question_before_worker_runs(monkeypatch):
    monkeypatch.setattr("openai_codex._user_input._MAX_CALLBACKS", 1)
    seen = []

    async def handler(request):
        seen.append(request.turn_id)
        return {"format": "CSV"}

    client, sub, inputs, reply, replies = setup_route(handler, asynchronous=True)

    async def activate():
        sub.cursor.activate_user_input()

    # Hold the routing lock until the first loop has closed and the second
    # question has arrived, so neither worker can have run at admission.
    with inputs.condition:
        inputs.dispatch(message(), reply)
        asyncio.run(activate())
        with client._router.pending_turn("other") as cursors:
            inputs.dispatch(message(thread="other", turn="v", id=1), reply)
            other = client._router.prepare_turn("v", "other", cursors, for_handle=True)

    async def receive():
        other.cursor.activate_user_input()
        replies_by_id = [await asyncio.to_thread(replies.get, True, 10) for _ in range(2)]
        return {r["id"]: r["result"]["answers"] for r in replies_by_id}

    assert asyncio.run(receive()) == {0: {}, 1: {"format": {"answers": ["CSV"]}}}
    assert seen == ["v"]
    sub.cursor.close()
    other.cursor.close()


@pytest.mark.parametrize("rejected", [False, True])
def test_closed_loop_decline_waits_for_interrupt_result(monkeypatch, rejected):
    monkeypatch.setattr("openai_codex._user_input._MAX_CALLBACKS", 1)

    async def handler(request):
        return {"format": "CSV"}

    client, sub, inputs, reply, replies = setup_route(handler, asynchronous=True)

    async def activate():
        sub.cursor.activate_user_input()

    asyncio.run(activate())
    try:
        with inputs.interrupt("t", "u"):
            # Leave more declines queued than the service worker limit.
            for request_id in range(3):
                inputs.dispatch(message(id=request_id), reply)
            inputs.dispatch(message(QUESTION, QUESTION, id=4), reply)
            assert set(inputs.pending) == {0, 1, 2, 4}
            assert replies.empty()

            # An unrelated turn must still be able to collect a real answer.
            async def other_turn():
                with client._router.pending_turn("other") as cursors:
                    other = client._router.prepare_turn("v", "other", cursors, for_handle=True)
                other.cursor.activate_user_input()
                inputs.dispatch(message(thread="other", turn="v", id=3), reply)
                answer = await asyncio.to_thread(replies.get, True, 10)
                other.cursor.close()
                return answer

            assert asyncio.run(other_turn()) == {
                "id": 3,
                "result": {"answers": {"format": {"answers": ["CSV"]}}},
            }
            if rejected:
                raise CodexError("rejected")
    except CodexError:
        assert [replies.get(timeout=10) for _ in range(4)] == [
            {"id": request_id, "result": {"answers": {}}} for request_id in (0, 1, 2, 4)
        ]
    assert not inputs.pending
    assert replies.empty()
    sub.cursor.close()
