import asyncio
import json
import threading
from concurrent.futures import ThreadPoolExecutor
from functools import partial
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
from pydantic import AfterValidator

from openai_codex import AsyncCodex, ToolLock
from openai_codex._tools import _ThreadTools, _ToolDispatcher


def _send(dispatcher, replies, request, tool, **arguments):
    def send(claim):
        if (message := claim()) is not None:
            replies.put(message)

    params = {"threadId": "one", "turnId": request, "tool": tool, "arguments": arguments}
    assert dispatcher.dispatch({"id": request, "params": params}, send)


def test_readers_overlap_but_cannot_pass_a_queued_writer():
    lock = ToolLock()
    entered, replies = Queue(), Queue()
    gates = {key: threading.Event() for key in ("a", "b", "first", "second")}

    def read(key: str):
        entered.put(key)
        if key in gates:
            assert gates[key].wait(5)

    def write(key: str):
        read(key)

    dispatcher = _ToolDispatcher()
    dispatcher._workers = ThreadPoolExecutor(max_workers=2)
    dispatcher.register("one", _ThreadTools([lock.read(read), lock.write(write)], None))
    send = partial(_send, dispatcher, replies)
    try:
        send("a", "read", key="a")
        assert entered.get(timeout=2) == "a"
        send("cancel", "write", key="first")
        send("b", "read", key="b")
        dispatcher.cancel("cancel")
        assert entered.get(timeout=2) == "b"
        send("first", "write", key="first")
        send("second", "write", key="second")
        send("late", "read", key="late")
        # Rebinding read does not change queued calls. An ordinary call can
        # still use the free worker while the other calls wait for the lock.
        dispatcher.register("one", _ThreadTools([read], None))
        send("free", "read", key="free")
        gates["a"].set()
        assert entered.get(timeout=2) == "free"
        gates["b"].set()
        assert entered.get(timeout=2) == "first"
        send("marker", "read", key="marker")
        assert entered.get(timeout=2) == "marker"
        gates["first"].set()
        assert entered.get(timeout=2) == "second"
        gates["second"].set()
        assert entered.get(timeout=2) == "late"
        assert all(replies.get(timeout=2)["result"]["success"] for _ in range(7))
    finally:
        for gate in gates.values():
            gate.set()
        dispatcher.close()


@pytest.mark.parametrize("stage", ["sync", "async", "validation"])
def test_cancelled_tool_keeps_exclusive_access_until_work_finishes(stage):
    lock, replies = ToolLock(), Queue()
    started, release, cleanup = threading.Event(), threading.Event(), threading.Event()
    calls = []

    def block(value):
        started.set()
        assert release.wait(5)
        calls.append("finished")
        return value

    if stage == "sync":

        def write(n: int):
            block(n)
    elif stage == "validation":

        async def write(n: Annotated[int, AfterValidator(block)]):
            calls.append("unexpected")
    else:

        async def write(n: int):
            started.set()
            try:
                await asyncio.Event().wait()
            finally:
                cleanup.set()
                await asyncio.to_thread(block, n)

    def read():
        calls.append("read")

    def ordinary():
        calls.append("ordinary")

    async def scenario():
        first, second = _ToolDispatcher(), _ToolDispatcher()
        second._workers = ThreadPoolExecutor(max_workers=1)
        first.register("one", _ThreadTools([lock.write(write)], asyncio.get_running_loop()))
        second.register("one", _ThreadTools([lock.read(read), ordinary], None))
        try:
            _send(first, replies, "running", "write", n=1)
            assert await asyncio.to_thread(started.wait, 2)
            first.close()
            if stage == "async":
                assert await asyncio.to_thread(cleanup.wait, 2)
            _send(second, replies, "next", "read")
            _send(second, replies, "free", "ordinary")
            assert (await asyncio.to_thread(replies.get, timeout=2))["id"] == "free"
            assert calls == ["ordinary"]
            release.set()
            assert (await asyncio.to_thread(replies.get, timeout=2))["id"] == "next"
            assert calls == ["ordinary", "finished", "read"]
        finally:
            release.set()
            first.close()
            second.close()

    asyncio.run(scenario())


@pytest.mark.parametrize("code_mode", [False, True])
def test_exclusive_tools_in_direct_and_code_mode_calls(tmp_path, code_mode):
    stock = 2

    async def scenario(harness):
        async def take(n: int):
            """Reserve items."""
            nonlocal stock
            if n > stock:
                raise ValueError("private")
            remaining = stock - n
            await thread.read()
            stock = remaining
            return f"{remaining} left"

        async with AsyncCodex(harness.app_server_config()) as codex:
            view = codex.with_tools(tools=[ToolLock().write(take)])
            thread = await view.thread_start(config={"features": {"code_mode": code_mode}})
            return await thread.run("Try to reserve five items, then two single items.")

    calls = [ev_function_call(f"take-{i}", "take", f'{{"n":{n}}}') for i, n in enumerate((5, 1, 1))]
    if code_mode:
        code = "text(await Promise.all([tools.take({n:5}),tools.take({n:1}),tools.take({n:1})]));"
        item = {"type": "custom_tool_call", "call_id": "code", "name": "exec", "input": code}
        calls = [{"type": "response.output_item.done", "item": item}]
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse([ev_response_created("reserve"), *calls, ev_completed("reserve")])
        )
        harness.responses.enqueue_assistant_message("Done.")
        result = asyncio.run(asyncio.wait_for(scenario(harness), 30))
        _, second = harness.responses.requests()
        assert result.final_response == "Done."
        assert stock == 0
        outputs = [item["output"] for item in second.input() if item["type"].endswith("_output")]
        if code_mode:
            outputs = json.loads(outputs[0][-1]["text"])
        assert sorted(outputs) == ["0 left", "1 left", "Python tool failed"]
