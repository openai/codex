import asyncio
import gc
import json
import sys
import threading
import weakref
from collections.abc import Iterable
from concurrent.futures import ThreadPoolExecutor
from contextvars import ContextVar
from datetime import date
from queue import Queue
from typing import Annotated

import pytest
from app_server_harness import (
    AppServerHarness,
    ev_completed,
    ev_function_call,
    ev_response_created,
    sse,
)
from pydantic import (
    AliasChoices,
    AliasPath,
    BaseModel,
    ConfigDict,
    Field,
    ValidationError,
    WithJsonSchema,
)

from openai_codex import AsyncCodex, Codex, CodexConfig, ToolLock
from openai_codex._tools import _ThreadTools, _ToolDispatcher
from openai_codex.client import CodexClient


def _record(send):
    def write(claim):
        if (reply := claim()) is not None:
            send(reply)

    return write


@pytest.mark.parametrize("async_api", [False, True])
def test_python_tool_round_trip(tmp_path, async_api):
    """A tool can call back into the SDK while a turn is waiting for its output."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("tool"),
                    ev_function_call("call-1", "lookup", '{"number": 7, "day": "2026-01-02"}'),
                    ev_completed("tool"),
                ]
            )
        )
        harness.responses.enqueue_assistant_message("Found it.")

        async def scenario():
            loop = asyncio.get_running_loop()
            loop.set_default_executor(ThreadPoolExecutor(max_workers=1))

            async def lookup(number: int, day: date):
                """Look up a record."""
                assert asyncio.get_running_loop() is loop
                assert day == date(2026, 1, 2)
                return {"number": number, "thread": (await thread.read()).thread.id}

            async with AsyncCodex(harness.app_server_config()) as codex:
                thread = await codex.with_tools(tools=[lookup]).thread_start()
                return thread.id, await thread.run("Look up record 7.")

        if async_api:
            thread_id, result = asyncio.run(asyncio.wait_for(scenario(), 30))
        else:

            def lookup(number: int, day: date):
                """Look up a record."""
                assert day == date(2026, 1, 2)
                return {"number": number, "thread": thread.read().thread.id}

            with Codex(harness.app_server_config()) as codex:
                thread = codex.with_tools(tools=[lookup]).thread_start()
                thread_id, result = thread.id, thread.run("Look up record 7.")

        first, second = harness.responses.requests()
        tool = next(t for t in first.body_json()["tools"] if t.get("name") == "lookup")
        assert tool["description"] == "Look up a record."
        assert tool["parameters"]["properties"]["number"]["type"] == "integer"
        output = next(
            item["output"]
            for item in second.input()
            if item.get("type") == "function_call_output" and item["call_id"] == "call-1"
        )
        assert json.loads(output) == {"number": 7, "thread": thread_id}
        assert result.final_response == "Found it."


def test_generated_tool_schemas_keep_python_defaults_private():
    class Settings(BaseModel):
        token: str = Field(default="nested-secret", alias="default")

    def lookup(settings: Settings, default: str = "function-secret"):
        return settings.token, default

    bound = _ThreadTools([lookup], None)
    assert "secret" not in json.dumps(bound.specs)
    schema = bound.specs[0]["inputSchema"]
    assert schema["properties"]["default"]["type"] == "string"
    assert schema["required"] == ["settings"]
    assert schema["$defs"]["Settings"]["properties"]["default"]["type"] == "string"
    assert bound.handlers["lookup"].prepare({"settings": {}})() == (
        "nested-secret",
        "function-secret",
    )
    assert bound.handlers["lookup"].prepare({"settings": {"default": "supplied"}})() == (
        "supplied",
        "function-secret",
    )


def test_reject_ambiguous_tool_arguments_before_starting_a_thread():
    def publish(project: int, draft: Annotated[int, Field(alias="project")] = 7):
        pytest.fail("One argument cannot authorize a different draft")

    class Args(BaseModel):
        project: int
        draft: int = Field(validation_alias=AliasChoices("draftId", "project"))

    def publish_nested(args: Args):
        pytest.fail("One argument cannot authorize a different draft")

    for handler in (publish, publish_nested):
        with pytest.raises(ValueError, match="distinct aliases"):
            CodexClient().thread_start(tools=[handler])


def test_nested_tool_aliases_follow_each_models_validation_settings():
    class Project(BaseModel):
        project: int = Field(alias="projectId")
        draft: int = Field(alias="project")

    class Ambiguous(Project):
        model_config = ConfigDict(populate_by_name=True)

    def publish(values: Ambiguous):
        pytest.fail("One argument cannot supply both fields")

    def read(values: Project):
        return values.project, values.draft

    with pytest.raises(ValueError, match="distinct aliases"):
        CodexClient().thread_start(tools=[publish])

    prepare = _ThreadTools([read], None).handlers["read"].prepare
    assert prepare({"values": {"projectId": 2, "project": 8}})() == (2, 8)


def test_reject_tool_aliases_that_can_ignore_or_replace_validated_input():
    class Preview(BaseModel):
        model_config = ConfigDict(validate_by_alias=False, validate_by_name=True)
        dry_run: bool = Field(alias="dryRun", default=False)

    class PreviewPath(BaseModel):
        dry_run: bool = Field(validation_alias=AliasPath("dryRun"), default=False)

    class Team(BaseModel):
        member: str = Field(validation_alias=AliasPath("project", "team"), default="admin")

    class Options(BaseModel):
        model_config = ConfigDict(extra="allow")
        dry_run: bool = Field(alias="dryRun")

    def preview(options: Preview): ...
    def preview_path(options: PreviewPath): ...
    def assign(team: Team): ...
    def update(options: Options): ...
    def publish(dry_run: Annotated[bool, Field(alias="dryRun")], **kwargs: str): ...
    def choose(
        dry_run: Annotated[bool, Field(validation_alias=AliasChoices("dryRun", "preview"))],
    ): ...

    for tool in (preview, preview_path, assign, update, publish, choose):
        with pytest.raises(ValueError, match="alias"):
            _ThreadTools([tool], None)


def test_partial_rebind_replaces_only_the_supplied_handlers():
    def lookup():
        return "unchanged"

    def handler(value):
        def update():
            return value

        return update

    dispatcher = _ToolDispatcher()
    dispatcher.register("one", _ThreadTools([lookup, handler("old")], None))
    dispatcher.register("one", _ThreadTools([handler("new")], None))
    replies = Queue()
    try:
        for name, text in [("lookup", "unchanged"), ("update", "new")]:
            params = {"threadId": "one", "turnId": "a", "tool": name, "arguments": {}}
            assert dispatcher.dispatch({"id": name, "params": params}, _record(replies.put))
            assert replies.get(timeout=2)["result"]["contentItems"][0]["text"] == text
    finally:
        dispatcher.close()


@pytest.mark.parametrize("failure", [ValueError, GeneratorExit])
def test_tool_calls_are_scoped_and_fail_without_disclosing_exception_details(failure):
    """Only a matching thread and valid arguments can invoke the registered function."""
    calls = []

    def lookup(number: int) -> str:
        calls.append(number)
        raise failure("private detail")

    dispatcher = _ToolDispatcher()
    replies = Queue()
    dispatcher.register("one", _ThreadTools([lookup], None))
    try:
        params = {"threadId": "two", "turnId": "a", "tool": "lookup", "arguments": {"number": 7}}
        assert not dispatcher.dispatch({"id": 0, "params": params}, _record(replies.put))
        params["threadId"] = "one"
        # Unbound names and namespaces still belong to the custom request handler.
        for overrides in ({"namespace": "different"}, {"tool": "missing"}):
            assert not dispatcher.dispatch(
                {"id": 0, "params": {**params, **overrides}}, _record(replies.put)
            )
        for i, (overrides, message) in enumerate(
            [
                ({"arguments": []}, "Invalid tool call"),
                ({"arguments": {"number": "wrong"}}, "Invalid tool arguments"),
                ({}, "Python tool failed"),
            ]
        ):
            assert dispatcher.dispatch(
                {"id": i, "params": {**params, **overrides}}, _record(replies.put)
            )
            assert replies.get(timeout=2) == {
                "id": i,
                "result": {
                    "success": False,
                    "contentItems": [{"type": "inputText", "text": message}],
                },
            }
        assert calls == [7]
    finally:
        dispatcher.close()


def test_tool_replies_replace_unpaired_surrogates():
    # Undecodable bytes in a filesystem path can appear as lone surrogates.
    def filename():
        return "bad-\udcff/ok-\U0001f40d"

    dispatcher = _ToolDispatcher()
    dispatcher.register("one", _ThreadTools([filename], None))
    replies = Queue()
    try:
        params = {"threadId": "one", "turnId": "a", "tool": "filename", "arguments": {}}
        assert dispatcher.dispatch({"id": 1, "params": params}, _record(replies.put))
        result = replies.get(timeout=2)["result"]
        assert result["success"]
        assert result["contentItems"][0]["text"] == "bad-\ufffd/ok-\U0001f40d"
    finally:
        dispatcher.close()


@pytest.mark.parametrize("arguments", [{}, []])
def test_resolved_request_drops_a_reply_waiting_for_the_writer(arguments):
    """A second request can reuse the ID while the first is waiting on stdin."""
    ready = threading.Event()
    sent = threading.Event()

    def lookup():
        return "private"

    server = """
import json, sys
for line in sys.stdin:
    print(json.dumps({"method": "test/received", "params": json.loads(line)}), flush=True)
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server))
    with CodexClient(config) as client:

        def write(reply):
            ready.set()
            client._write_message(reply, client._router)
            sent.set()

        client._tools.register("one", _ThreadTools([lookup], None))
        params = {"threadId": "one", "turnId": "a", "tool": "lookup", "arguments": arguments}
        with client._lock:
            assert client._tools.dispatch({"id": 1, "params": params}, write)
            assert ready.wait(2)
            client._tools.cancel(1)
            assert client._tools.dispatch({"id": 1, "params": params}, _record(lambda _: None))
        assert sent.wait(2)
        client.notify("marker")
        assert client.next_notification().payload.params == {"method": "marker"}


def test_tool_on_stopped_loop_fails_without_scheduling_work():
    loop = asyncio.new_event_loop()
    dispatcher = _ToolDispatcher()
    calls = []
    replies = Queue()

    async def lookup():
        calls.append("stale")

    try:
        dispatcher.register("one", _ThreadTools([lookup], loop))
        params = {"threadId": "one", "turnId": "a", "tool": "lookup", "arguments": {}}
        assert dispatcher.dispatch({"id": 1, "params": params}, _record(replies.put))
        assert not replies.get(timeout=2)["result"]["success"]
        loop.run_until_complete(asyncio.sleep(0))
        assert not calls
    finally:
        dispatcher.close()
        loop.close()


def test_replayed_requests_do_not_repeat_side_effects():
    started = threading.Event()
    release = threading.Event()
    calls = []
    replies = Queue()

    def write():
        calls.append("write")
        started.set()
        assert release.wait(5)
        return "done"

    dispatcher = _ToolDispatcher()
    dispatcher.register("one", _ThreadTools([write], None))
    params = {"threadId": "one", "turnId": "a", "tool": "write", "arguments": {}}
    request = {"id": 7, "params": params}
    try:
        assert dispatcher.dispatch(request, _record(replies.put))
        assert started.wait(2)
        assert dispatcher.dispatch(request, _record(replies.put))
        release.set()
        assert replies.get(timeout=2)["result"]["success"]
        # The reader can still see a queued replay before serverRequest/resolved.
        assert dispatcher.dispatch(request, _record(replies.put))
        dispatcher.cancel(7)
        assert not dispatcher._pending
    finally:
        release.set()
        dispatcher.close()
    assert calls == ["write"]
    assert replies.empty()


@pytest.mark.parametrize("operation", ["archive", "delete"])
def test_removing_thread_releases_bound_handlers_while_client_stays_open(
    tmp_path, monkeypatch, operation
):
    class Store:
        def lookup(self):
            return "ok"

    with AppServerHarness(tmp_path) as harness:
        monkeypatch.setenv("CODEX_SQLITE_HOME", str(harness.codex_home))
        harness.responses.enqueue_assistant_message("Ready")
        with Codex(harness.app_server_config()) as codex:
            store = Store()
            reference = weakref.ref(store)
            thread = codex.with_tools(tools=[store.lookup]).thread_start()
            del store
            thread.run("Start.")
            assert reference() is not None
            if operation == "archive":
                codex.thread_archive(thread.id)
            else:
                codex.thread_delete(thread.id, confirm=True)
            codex.thread_list(archived=True)
            gc.collect()
            assert reference() is None


def test_async_validation_leaves_the_loop_free_and_honors_cancellation():
    from pydantic import AfterValidator

    calls = []

    async def scenario():
        loop = asyncio.get_running_loop()
        owner = threading.get_ident()
        started = asyncio.Event()
        finished = asyncio.Event()
        release = threading.Event()
        workers = []
        caller = ContextVar("caller", default="other")
        caller.set("dispatch")

        def slow_validate(value):
            caller.set("validator")
            workers.append(threading.get_ident())
            loop.call_soon_threadsafe(started.set)
            try:
                if workers[-1] != owner:
                    assert release.wait(5)
                return value
            finally:
                loop.call_soon_threadsafe(finished.set)

        async def lookup(value: Annotated[str, AfterValidator(slow_validate)]):
            assert asyncio.get_running_loop() is loop
            calls.append((caller.get(), value))
            return "ok"

        def ready():
            return "available"

        dispatcher = _ToolDispatcher()
        dispatcher._validation = ThreadPoolExecutor(max_workers=1)
        dispatcher.register("one", _ThreadTools([lookup, ToolLock().read(ready)], loop))
        replies = Queue()

        def send(request_id, arguments, tool="lookup"):
            params = {"threadId": "one", "turnId": "a", "tool": tool, "arguments": arguments}
            assert dispatcher.dispatch({"id": request_id, "params": params}, _record(replies.put))

        # A busy default executor must not prevent the tool from validating its input.
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        busy = loop.run_in_executor(None, release.wait, 5)
        try:
            send(1, {"value": "cancelled"})
            await asyncio.wait_for(started.wait(), 2)
            assert workers[0] != owner
            dispatcher.cancel(1)
            release.set()
            await busy
            await asyncio.wait_for(finished.wait(), 2)

            started.clear()
            release.clear()
            send(2, {"value": "ok"})
            await asyncio.wait_for(started.wait(), 2)
            # A validator can wait for another turn that needs a locked sync reply.
            send(4, {}, tool="ready")
            reply = await asyncio.to_thread(replies.get, timeout=2)
            assert reply["id"] == 4 and reply["result"]["success"]
            release.set()
            reply = await asyncio.to_thread(replies.get, timeout=2)
            assert reply["id"] == 2 and reply["result"]["success"]
            send(3, {})
            reply = await asyncio.to_thread(replies.get, timeout=2)
            assert reply["id"] == 3 and not reply["result"]["success"]
            assert calls == [("dispatch", "ok")]
        finally:
            release.set()
            dispatcher.close()

    asyncio.run(scenario())


def test_async_system_exit_returns_failure_without_stopping_the_host_loop():
    async def scenario():
        async def stop():
            raise SystemExit("private detail")

        dispatcher = _ToolDispatcher()
        dispatcher.register("one", _ThreadTools([stop], asyncio.get_running_loop()))
        replies = Queue()
        try:
            params = {"threadId": "one", "turnId": "a", "tool": "stop", "arguments": {}}
            assert dispatcher.dispatch({"id": 1, "params": params}, _record(replies.put))
            reply = await asyncio.to_thread(replies.get, timeout=2)
            assert reply["result"]["success"] is False
            assert "private detail" not in str(reply)
        finally:
            dispatcher.close()

    asyncio.run(scenario())


def test_sync_tool_cancellation_replies_with_failure():
    def stop():
        raise asyncio.CancelledError()

    dispatcher = _ToolDispatcher()
    dispatcher.register("one", _ThreadTools([stop], None))
    replies = Queue()
    params = {"threadId": "one", "turnId": "a", "tool": "stop", "arguments": {}}
    try:
        assert dispatcher.dispatch({"id": 1, "params": params}, _record(replies.put))
        assert replies.get(timeout=2)["result"]["success"] is False
    finally:
        dispatcher.close()


@pytest.mark.parametrize("close", [False, True])
def test_cancel_async_tool(close):
    """Resolved requests and client shutdown cancel pending coroutines and suppress late replies."""

    async def scenario():
        started, stopped = asyncio.Event(), asyncio.Event()
        replies = []

        async def wait():
            started.set()
            try:
                await asyncio.Event().wait()
            finally:
                stopped.set()

        dispatcher = _ToolDispatcher()
        dispatcher.register("one", _ThreadTools([wait], asyncio.get_running_loop()))
        params = {"threadId": "one", "turnId": "a", "tool": "wait", "arguments": {}}
        try:
            dispatcher.dispatch({"id": "call", "params": params}, _record(replies.append))
            await asyncio.wait_for(started.wait(), 2)
            if close:
                dispatcher.close()
            else:
                dispatcher.cancel("call")
            await asyncio.wait_for(stopped.wait(), 2)
            assert replies == []
        finally:
            dispatcher.close()

    asyncio.run(scenario())


def test_finish_prevents_a_queued_async_tool_from_starting():
    async def scenario():
        calls, replies = [], []

        async def write():
            calls.append("write")

        dispatcher = _ToolDispatcher()
        dispatcher.register("one", _ThreadTools([write], asyncio.get_running_loop()))
        try:
            params = {"threadId": "one", "turnId": "a", "tool": "write", "arguments": {}}
            assert dispatcher.dispatch({"id": 1, "params": params}, _record(replies.append))
            # Withdraw the request before the event loop schedules the coroutine.
            dispatcher.finish("one", "a")
            await asyncio.sleep(0)
            await asyncio.sleep(0)
            assert calls == []
            assert replies == []
        finally:
            dispatcher.close()

    asyncio.run(scenario())


def test_interrupt_cancels_running_async_tool(tmp_path):
    async def scenario(harness):
        started, stopped = asyncio.Event(), asyncio.Event()

        async def wait():
            """Wait for an external signal."""
            started.set()
            try:
                await asyncio.Event().wait()
            finally:
                stopped.set()

        async with AsyncCodex(harness.app_server_config()) as codex:
            thread = await codex.with_tools(tools=[wait]).thread_start()
            turn = await thread.turn("Wait.")
            await asyncio.wait_for(started.wait(), 15)
            await turn.interrupt()
            assert (await turn.run()).status.value == "interrupted"
            await asyncio.wait_for(stopped.wait(), 2)

    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("wait"),
                    ev_function_call("call", "wait", "{}"),
                    ev_completed("wait"),
                ]
            )
        )
        asyncio.run(scenario(harness))


def test_busy_sync_tools_do_not_block_other_turns_or_start_after_cancellation():
    async def scenario():
        release = threading.Event()
        started = threading.Event()
        calls = []
        replies = Queue()

        def block():
            calls.append("block")
            started.set()
            release.wait(5)

        async def ready():
            return "done"

        dispatcher = _ToolDispatcher()
        dispatcher._workers = ThreadPoolExecutor(max_workers=1)
        dispatcher.register("one", _ThreadTools([block, ready], asyncio.get_running_loop()))

        def send(request_id, turn, name):
            params = {"threadId": "one", "turnId": turn, "tool": name, "arguments": {}}
            assert dispatcher.dispatch({"id": request_id, "params": params}, _record(replies.put))

        try:
            send(1, "a", "block")
            assert await asyncio.to_thread(started.wait, 2)
            send(2, "a", "block")
            send(3, "b", "ready")
            reply = await asyncio.to_thread(replies.get, timeout=2)
            assert reply["id"] == 3
            dispatcher.finish("one", "a")
            release.set()
            dispatcher._workers.shutdown()
            assert calls == ["block"]
            assert replies.empty()
        finally:
            release.set()
            dispatcher.close()

    asyncio.run(scenario())


@pytest.mark.parametrize("delivery", ["before_cancel", "during_cancel", "after_cancel"])
def test_cancelled_resume_keeps_the_live_threads_tool_handler(tmp_path, monkeypatch, delivery):
    def handler(value):
        def lookup():
            return value

        return lookup

    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_assistant_message("Ready", response_id="seed")
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("r1"),
                    ev_function_call("call", "lookup", "{}"),
                    ev_completed("r1"),
                ]
            )
        )
        harness.responses.enqueue_assistant_message("Done")

        async def scenario():
            async with AsyncCodex(harness.app_server_config()) as codex:
                thread = await codex.with_tools(tools=[handler("original")]).thread_start()
                await thread.run("Start.")

                # Control when the reader binds the replacement relative to cancellation.
                router = codex._client._sync._router
                loop = asyncio.get_running_loop()
                received = loop.create_future()
                with monkeypatch.context() as patch:
                    patch.setattr(
                        router,
                        "route_response",
                        lambda msg: loop.call_soon_threadsafe(received.set_result, msg),
                    )
                    resume = asyncio.create_task(
                        codex.with_tools(tools=[handler("replacement")]).thread_resume(thread.id)
                    )
                    response = await received
                assert response["result"]["thread"]["id"] == thread.id
                if delivery == "before_cancel":
                    router.route_response(response)
                resume.cancel()
                if delivery == "during_cancel":
                    router.route_response(response)
                with pytest.raises(asyncio.CancelledError):
                    await resume
                if delivery == "after_cancel":
                    router.route_response(response)
                return await thread.run("Look up a record.")

        result = asyncio.run(asyncio.wait_for(scenario(), 30))
        call = next(item.root for item in result.items if item.root.type == "dynamicToolCall")
        assert call.content_items[0].root.text == "original"


@pytest.mark.parametrize("is_async", [False, True])
def test_withdrawing_a_resume_cancels_its_running_replay_and_rejects_late_results(is_async):
    dispatcher = _ToolDispatcher()
    replies = Queue()
    started = threading.Event()
    release = threading.Event()
    actions = []

    async def scenario():
        gate = asyncio.Event()

        if is_async:

            async def lookup():
                started.set()
                await gate.wait()
                actions.append("after cancellation")
                return "private"
        else:

            def lookup():
                started.set()
                assert release.wait(5)
                return "private"

        async def resume():
            with dispatcher.pending_registration() as registration:
                tools = _ThreadTools([lookup], asyncio.get_running_loop())
                dispatcher.register("one", tools, registration)
                params = {"threadId": "one", "turnId": "turn", "tool": "lookup", "arguments": {}}
                assert dispatcher.dispatch({"id": 1, "params": params}, _record(replies.put))
                await asyncio.Event().wait()

        task = asyncio.create_task(resume())
        try:
            assert await asyncio.to_thread(started.wait, 2)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        finally:
            release.set()
            gate.set()
        reply = await asyncio.to_thread(replies.get, timeout=2)
        assert reply["result"]["success"] is False
        assert "private" not in str(reply)
        assert actions == []

    try:
        asyncio.run(scenario())
    finally:
        dispatcher.close()


@pytest.mark.parametrize("cancel_newer", [False, True])
def test_overlapping_resumes_never_restore_a_cancelled_handler(cancel_newer):
    dispatcher = _ToolDispatcher()
    replies = Queue()

    def tools(value):
        def lookup():
            return value

        return _ThreadTools([lookup], None)

    async def scenario():
        release = asyncio.Event()

        async def bind(value):
            with dispatcher.pending_registration() as registration:
                dispatcher.register("one", tools(value), registration)
                await release.wait()

        async def call(request_id):
            params = {"threadId": "one", "turnId": "turn", "tool": "lookup", "arguments": {}}
            assert dispatcher.dispatch({"id": request_id, "params": params}, _record(replies.put))
            reply = await asyncio.to_thread(replies.get, timeout=2)
            return reply["result"]["contentItems"][0]["text"]

        dispatcher.register("one", tools("original"))
        older = asyncio.create_task(bind("older"))
        newer = asyncio.create_task(bind("newer"))
        await asyncio.sleep(0)
        assert await call(1) == "newer"  # Immediate replay before either caller returns.
        older.cancel()
        with pytest.raises(asyncio.CancelledError):
            await older
        assert await call(2) == "newer"
        if cancel_newer:
            newer.cancel()
            with pytest.raises(asyncio.CancelledError):
                await newer
        else:
            release.set()
            await newer
        assert await call(3) == ("original" if cancel_newer else "newer")

    try:
        asyncio.run(scenario())
    finally:
        dispatcher.close()


@pytest.mark.parametrize("is_async", [False, True])
def test_cancelled_resume_fails_a_replay_still_validating(is_async):
    from pydantic import AfterValidator

    started = threading.Event()
    release = threading.Event()
    calls = []
    replies = Queue()
    dispatcher = _ToolDispatcher()

    def validate(value):
        started.set()
        assert release.wait(5)
        return value

    argument = Annotated[str, AfterValidator(validate)]

    if is_async:

        async def lookup(value: argument):
            calls.append(value)
            return "replacement"

    else:

        def lookup(value: argument):
            calls.append(value)
            return "replacement"

    async def resume():
        with dispatcher.pending_registration() as registration:
            tools = _ThreadTools([lookup], asyncio.get_running_loop())
            dispatcher.register("one", tools, registration)
            params = {
                "threadId": "one",
                "turnId": "a",
                "tool": "lookup",
                "arguments": {"value": "x"},
            }
            assert dispatcher.dispatch({"id": 1, "params": params}, _record(replies.put))
            await asyncio.Event().wait()

    async def scenario():
        task = asyncio.create_task(resume())
        try:
            assert await asyncio.to_thread(started.wait, 2)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        finally:
            release.set()
        reply = await asyncio.to_thread(replies.get, timeout=2)
        assert calls == []
        assert reply["id"] == 1
        assert not reply["result"]["success"]

    try:
        asyncio.run(scenario())
    finally:
        dispatcher.close()


@pytest.mark.parametrize("operation", ["finish", "close", "replace", "async_replace"])
def test_releasing_a_handler_allows_reentrant_dispatcher_calls(operation):
    dispatcher = _ToolDispatcher()
    released = threading.Event()

    def cleanup():
        dispatcher.cancel(1)
        released.set()

    def lookup():
        return "old"

    weakref.finalize(lookup, cleanup).atexit = False
    dispatcher.register("one", _ThreadTools([lookup], None))
    del lookup

    def release():
        def lookup():
            return "ok"

        async def resume():
            with dispatcher.pending_registration() as registration:
                dispatcher.register("one", _ThreadTools([lookup], None), registration)

        if operation == "finish":
            dispatcher.finish("one")
        elif operation == "close":
            dispatcher.close()
        elif operation == "replace":
            dispatcher.register("one", _ThreadTools([lookup], None))
        else:
            asyncio.run(resume())

    worker = threading.Thread(target=release, daemon=True)
    worker.start()
    worker.join(5)
    assert not worker.is_alive()
    assert released.is_set()
    dispatcher.close()


@pytest.mark.parametrize("unexpected_eof", [False, True])
def test_tool_finalizer_can_close_but_cannot_restart_during_shutdown(unexpected_eof):
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()")
    )
    client = CodexClient(config)
    client.start()
    process = client._proc
    events = []

    def cleanup():
        client.close()
        events.append("closed")
        try:
            client.start()
        except RuntimeError:
            events.append("restart rejected")

    def lookup():
        return "ok"

    weakref.finalize(lookup, cleanup).atexit = False
    client._tools.register("one", _ThreadTools([lookup], None))
    del lookup
    try:
        if unexpected_eof:
            closing = client._reader_thread
            process.kill()
        else:
            closing = threading.Thread(target=client.close, daemon=True)
            closing.start()
        closing.join(5)
        assert not closing.is_alive()
        assert events == ["closed", "restart rejected"]
        assert client._proc is None
    finally:
        if process.poll() is None:
            process.kill()
        if client._proc is not None:
            client._proc.kill()


def test_close_stops_a_server_that_stopped_reading_a_tool_reply():
    def lookup():
        return "x" * (4 * 1024 * 1024)

    server = """
import json, sys, time
params = {"threadId": "one", "turnId": "a", "tool": "lookup", "arguments": {}}
print(json.dumps({"id": 1, "method": "item/tool/call", "params": params}), flush=True)
assert sys.stdin.buffer.read(1) == b"{"
print(json.dumps({"method": "test/replyStarted", "params": {}}), flush=True)
time.sleep(30)
"""
    client = CodexClient(CodexConfig(launch_args_override=(sys.executable, "-c", server)))
    client._tools.register("one", _ThreadTools([lookup], None))
    with client, ThreadPoolExecutor(max_workers=1) as worker:
        process = client._proc
        try:
            # The server has read one byte of a reply larger than the pipe.
            event = worker.submit(client.next_notification).result(timeout=5)
            assert event.method == "test/replyStarted"
            worker.submit(client.close).result(timeout=5)
            assert process.poll() is not None
            assert process.stdin.closed
        finally:
            if process.poll() is None:
                process.kill()


def test_bind_saved_tools_on_resume_and_fork(tmp_path):
    calls = []

    def lookup(number: int):
        """Look up a record."""
        calls.append(number)
        return number

    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_assistant_message("Ready", response_id="seed")
        with Codex(harness.app_server_config()) as codex:
            bound = codex.with_tools(tools=[lookup])
            original = bound.thread_start()
            original.run("Start.")

        with Codex(harness.app_server_config()) as codex:
            bound = codex.with_tools(tools=[lookup])
            for i, open_thread in enumerate((bound.thread_resume, bound.thread_fork)):
                thread = open_thread(original.id)
                harness.responses.enqueue_sse(
                    sse(
                        [
                            ev_response_created(f"r{i}"),
                            ev_function_call(f"call-{i}", "lookup", json.dumps({"number": i})),
                            ev_completed(f"r{i}"),
                        ]
                    )
                )
                harness.responses.enqueue_assistant_message("Done", response_id=f"answer-{i}")
                thread.run("Look up a record.")
        assert calls == [0, 1]
        for request in harness.responses.requests():
            assert any(tool.get("name") == "lookup" for tool in request.body_json()["tools"])


def test_tools_reject_lazy_validation_before_starting_a_thread():
    def process(values: Iterable[int]):
        return "ok"

    def advertised_as_array(values: Annotated[Iterable[int], WithJsonSchema({"type": "array"})]):
        return "ok"

    for handler in (process, advertised_as_array):
        with pytest.raises(TypeError, match="list"):
            CodexClient().thread_start(tools=[handler])

    calls = []

    def eager(values: list[int]):
        calls.append(values)

    prepare = _ThreadTools([eager], None).handlers["eager"].prepare
    with pytest.raises(ValidationError):
        prepare({"values": ["bad"]})
    assert not calls
    prepare({"values": [1]})()
    assert calls == [[1]]


def test_invalid_tool_registrations_fail_before_starting_a_thread():
    """Reject ambiguous or unsupported registrations before sending a request."""

    def lookup():
        return "ok"

    async def async_lookup():
        return "ok"

    def exec_command():
        return "reserved"

    with pytest.raises(ValueError, match="Reserved tool name"):
        CodexClient().thread_start(tools=[exec_command])
    with pytest.raises(ValueError, match="Duplicate tool name"):
        CodexClient().thread_start(tools=[lookup, lookup])
    with pytest.raises(TypeError, match="AsyncCodex"):
        CodexClient().thread_start(tools=[async_lookup])
    with pytest.raises(ValueError, match="experimental_api"):
        CodexClient(CodexConfig(experimental_api=False)).thread_start(tools=[lookup])


@pytest.mark.parametrize("async_api", [False, True])
def test_tool_bindings_are_local_to_the_view(tmp_path, async_api):
    def lookup(number: int) -> str:
        """Look up an issue."""
        return str(number)

    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_assistant_message("Bound.")
        harness.responses.enqueue_assistant_message("Plain.")

        async def run():
            async with AsyncCodex(harness.app_server_config()) as codex:
                bound = codex.with_tools(tools=[lookup])
                thread = await bound.thread_start()
                await thread.run("First prompt.")
                plain = await codex.thread_start()
                await plain.run("Second prompt.")

        if async_api:
            asyncio.run(run())
        else:
            with Codex(harness.app_server_config()) as codex:
                bound = codex.with_tools(tools=[lookup])
                bound.thread_start().run("First prompt.")
                codex.thread_start().run("Second prompt.")

        first, second = harness.responses.requests()
        assert "lookup" in {tool.get("name") for tool in first.body_json()["tools"]}
        assert "lookup" not in {tool.get("name") for tool in second.body_json()["tools"]}


def test_custom_transport_cannot_register_or_run_local_tools():
    from test_custom_transport import MemoryTransport

    wire = MemoryTransport()
    calls = []

    def lookup():
        """Look up a local value."""
        calls.append(True)
        return "found"

    config = CodexConfig(transport_factory=lambda: wire, experimental_api=True)
    with Codex(config) as codex:
        view = codex.with_tools(tools=[lookup])
        for method, args in (
            (view.thread_start, ()),
            (view.thread_resume, ("shared",)),
            (view.thread_fork, ("shared",)),
        ):
            with pytest.raises(ValueError, match="local App Server"):
                method(*args)
        wire.respond(
            id=17,
            method="item/tool/call",
            params={"threadId": "shared", "turnId": "other", "tool": "lookup", "arguments": {}},
        )
        reply = wire.next_message()
        assert reply["id"] == 17
        assert reply["result"]["success"] is False
        assert not calls
    assert wire.close_count == 1


def test_closing_async_client_retires_tool_before_shutdown_worker_runs(monkeypatch):
    from pydantic import AfterValidator

    from openai_codex.async_client import AsyncCodexClient

    validating, release = threading.Event(), threading.Event()
    closing, finish = threading.Event(), threading.Event()
    replies = Queue()
    calls = []

    def validate(value):
        validating.set()
        assert release.wait(5)
        return value

    def lookup(value: Annotated[str, AfterValidator(validate)]):
        calls.append(value)

    async def scenario():
        config = CodexConfig(
            launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()")
        )
        client = AsyncCodexClient(config)
        await client.start()
        session = client._sync
        shutdown = session.close

        def paused_close():
            closing.set()
            try:
                assert finish.wait(5)
            finally:
                shutdown()

        monkeypatch.setattr(session, "close", paused_close)
        session._tools.register("one", _ThreadTools([lookup], None))
        params = {"threadId": "one", "turnId": "a", "tool": "lookup", "arguments": {"value": "x"}}
        assert session._tools.dispatch({"id": 1, "params": params}, _record(replies.put))
        task = None
        try:
            assert await asyncio.to_thread(validating.wait, 2)
            task = asyncio.create_task(client.close())
            assert await asyncio.to_thread(closing.wait, 2)
            release.set()
            await asyncio.to_thread(replies.get, timeout=2)
            assert calls == []
        finally:
            release.set()
            finish.set()
            if task is None:
                await client.close()
            else:
                await task

    asyncio.run(scenario())
