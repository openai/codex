import asyncio
import sys
import threading
from unittest.mock import Mock

import pytest

from openai_codex import (
    CodexConfig,
    CodexRpcError,
    ServerBusyError,
    TransportClosedError,
    retry_on_overload,
)
from openai_codex.async_client import AsyncCodexClient
from openai_codex.errors import map_jsonrpc_error
from openai_codex.generated.v2_all import ThreadArchiveResponse
from openai_codex.models import InitializeResponse


def test_retry_stops_at_the_attempt_limit_for_a_full_app_server_queue() -> None:
    # The app-server transport rejects the request before enqueueing it, without error data.
    busy = map_jsonrpc_error(-32001, "Server overloaded; retry later.")
    operation = Mock(side_effect=[busy, busy, "unexpected third attempt"])

    with pytest.raises(ServerBusyError):
        retry_on_overload(operation, max_attempts=2, initial_delay_s=0)
    assert operation.call_count == 2


@pytest.mark.parametrize(
    ("code", "message", "data"),
    [
        (-32001, "MCP event subscription limit reached", None),
        (-32002, "Server overloaded; retry later.", None),
        (-32001, "Server overloaded; retry later.", {"reason": "other"}),
    ],
)
def test_retry_does_not_replay_unrelated_rpc_errors(
    code: int, message: str, data: dict[str, str] | None
) -> None:
    error = map_jsonrpc_error(code, message, data)
    operation = Mock(side_effect=[error, "unexpected retry"])

    with pytest.raises(CodexRpcError) as caught:
        retry_on_overload(operation, initial_delay_s=0)
    assert caught.value is error


def test_async_retry_recovers_from_a_full_app_server_queue(monkeypatch: pytest.MonkeyPatch) -> None:
    client = AsyncCodexClient()
    busy = map_jsonrpc_error(-32001, "Server overloaded; retry later.")
    result = InitializeResponse(userAgent="codex/1.0")
    monkeypatch.setattr(client._sync, "_request_raw", Mock(side_effect=[busy, result.model_dump()]))

    response = asyncio.run(
        client.request_with_retry_on_overload(
            "initialize", {}, response_model=InitializeResponse, max_attempts=2, initial_delay_s=0
        )
    )
    assert response == result


@pytest.mark.parametrize("asynchronous", [False, True])
def test_queue_full_does_not_replay_on_a_replacement_process(
    monkeypatch: pytest.MonkeyPatch, asynchronous: bool
) -> None:
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()")
    )
    client = AsyncCodexClient(config)
    busy = map_jsonrpc_error(-32001, "Server overloaded; retry later.")
    request = Mock(side_effect=[busy, {}])
    monkeypatch.setattr(client._sync, "_request_raw", request)

    def restart(_low: float, _high: float) -> float:
        client._sync.close()
        client._sync.start()
        return 0

    monkeypatch.setattr("random.uniform", restart)
    with client._sync, pytest.raises(TransportClosedError):
        if asynchronous:
            asyncio.run(
                client.request_with_retry_on_overload(
                    "thread/archive", {"threadId": "old"}, response_model=ThreadArchiveResponse
                )
            )
        else:
            client._sync.request_with_retry_on_overload(
                "thread/archive", {"threadId": "old"}, response_model=ThreadArchiveResponse
            )
    assert request.call_count == 1


def test_cancelling_async_backoff_stops_retries(monkeypatch: pytest.MonkeyPatch) -> None:
    client = AsyncCodexClient()
    busy = map_jsonrpc_error(-32000, "busy", {"codex_error_info": "server_overloaded"})
    request = Mock(side_effect=[busy, {"userAgent": "unexpected retry"}])
    monkeypatch.setattr(client._sync, "_request_raw", request)

    async def scenario() -> None:
        loop = asyncio.get_running_loop()

        def cancel_at_backoff(low: float, high: float) -> float:
            loop.call_soon_threadsafe(task.cancel)
            return high

        monkeypatch.setattr("random.uniform", cancel_at_backoff)
        task = asyncio.create_task(
            client.request_with_retry_on_overload(
                "initialize", {}, response_model=InitializeResponse
            )
        )
        with pytest.raises(asyncio.CancelledError):
            await task

    asyncio.run(scenario())
    # asyncio.run also waits for any work still running in the default executor.
    assert request.call_count == 1


def test_cancel_before_overload_reply_prevents_even_an_immediate_retry(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    client = AsyncCodexClient()
    reply = threading.Event()
    request = Mock()
    monkeypatch.setattr(client._sync, "_request_raw", request)

    async def scenario() -> None:
        loop = asyncio.get_running_loop()
        sent = asyncio.Event()

        def reject(*args, **kwargs):
            loop.call_soon_threadsafe(sent.set)
            assert reply.wait(timeout=5)
            raise ServerBusyError(-32000, "busy")

        request.side_effect = reject
        task = asyncio.create_task(
            client.request_with_retry_on_overload(
                "initialize", {}, response_model=InitializeResponse, initial_delay_s=0
            )
        )
        try:
            await asyncio.wait_for(sent.wait(), timeout=5)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        finally:
            reply.set()

    asyncio.run(scenario())
    assert request.call_count == 1
