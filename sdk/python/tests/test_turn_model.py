import asyncio
import json
from threading import Event
from unittest.mock import Mock

import pytest
from app_server_harness import (
    AppServerHarness,
    ev_completed,
    ev_function_call,
    ev_response_created,
    sse,
)
from pydantic import ValidationError

from openai_codex import (
    AsyncCodex,
    Codex,
    InvalidRequestError,
    MethodNotFoundError,
    ServerBusyError,
    TurnHandle,
)
from openai_codex.client import CodexClient


@pytest.mark.parametrize("status, accepted", [("applied", True), ("targetUnavailable", False)])
def test_set_model_preserves_completion_that_arrives_before_the_reply(
    monkeypatch, status, accepted
):
    client = CodexClient()
    turn = TurnHandle(client, "thread-a", "turn-a")

    def complete_before_reply(method, params, *, router):
        assert router is client._router
        assert (method, params) == (
            "turn/settings/update",
            {"threadId": "thread-a", "turnId": "turn-a", "model": "other"},
        )
        completed = client._coerce_notification(
            "turn/completed",
            {"threadId": "thread-a", "turn": {"id": "turn-a", "items": [], "status": "completed"}},
        )
        router.route_notification(completed)
        return {"status": status}

    monkeypatch.setattr(client, "_request_raw", complete_before_reply)
    assert turn.set_model("other") is accepted
    assert turn.run().id == turn.id


def test_set_model_reports_invalid_input_and_unsupported_runtimes(monkeypatch):
    client = CodexClient()
    turn = TurnHandle(client, "thread-a", "turn-a")
    request = Mock(side_effect=[MethodNotFoundError(-32601, "unsupported"), {"status": "unknown"}])
    monkeypatch.setattr(client, "_request_raw", request)

    with pytest.raises(ValueError):
        turn.set_model("  ")
    with pytest.raises(TypeError):
        turn.set_model(None)
    request.assert_not_called()
    with pytest.raises(MethodNotFoundError):
        turn.set_model("other")
    with pytest.raises(ValidationError):
        turn.set_model("other")
    assert request.call_count == 2


def test_set_model_does_not_retry_on_overload(monkeypatch):
    client = CodexClient()
    turn = TurnHandle(client, "thread-a", "turn-a")
    request = Mock(side_effect=ServerBusyError(-32001, "Server overloaded; retry later."))
    monkeypatch.setattr(client, "_request_raw", request)

    with pytest.raises(ServerBusyError):
        turn.set_model("other")
    request.assert_called_once()


@pytest.mark.parametrize(
    "experimental, feature, reason",
    [
        (False, True, "experimentalApi"),
        (True, False, "step_model_switching"),
    ],
)
def test_set_model_requires_opt_in(tmp_path, experimental, feature, reason):
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_assistant_message("done")
        config = harness.app_server_config()
        config.experimental_api = experimental
        with Codex(config) as codex:
            thread = codex.thread_start(config={"features.step_model_switching": feature})
            turn = thread.turn("continue normally")
            with pytest.raises(InvalidRequestError, match=reason):
                turn.set_model("other-model")
            assert turn.run().final_response == "done"
        assert harness.responses.single_request().body_json()["model"] == "mock-model"


def test_async_set_model_affects_only_later_steps_of_the_target_turn(tmp_path, monkeypatch):
    # Give both mock models compatible metadata independent of the CLI's bundled catalog.
    catalog = tmp_path / "models.json"
    catalog.write_text(
        json.dumps(
            {
                "models": [
                    {
                        "slug": slug,
                        "display_name": slug,
                        "supported_reasoning_levels": [],
                        "shell_type": "shell_command",
                        "visibility": "list",
                        "supported_in_api": True,
                        "priority": 1,
                        "base_instructions": "You are a test assistant.",
                        "support_verbosity": False,
                        "truncation_policy": {"mode": "tokens", "limit": 10000},
                        "experimental_supported_tools": [],
                        "supports_reasoning_summaries": False,
                        "supports_parallel_tool_calls": True,
                        "context_window": 128000,
                    }
                    for slug in ("mock-model", "other-model")
                ]
            }
        )
    )
    settings = {"features.step_model_switching": True}
    tool_step = sse(
        [
            ev_response_created("step"),
            ev_function_call(
                "plan", "update_plan", '{"plan":[{"step":"read","status":"completed"}]}'
            ),
            ev_completed("step"),
        ]
    )
    started, release = Event(), Event()

    with AppServerHarness(tmp_path) as harness:
        responses = harness.responses
        responses.enqueue_assistant_message("previous", response_id="previous")
        responses.enqueue_sse(tool_step)
        responses.enqueue_assistant_message("parallel", response_id="parallel")
        responses.enqueue_assistant_message("switched", response_id="switched")
        responses.enqueue_assistant_message("next", response_id="next")
        next_response = responses._next_response

        def hold_response():
            response = next_response()
            started.set()
            assert release.wait(60)
            return response

        async def run():
            config = harness.app_server_config()
            config.config_overrides = (f"model_catalog_json={json.dumps(str(catalog))}",)
            async with AsyncCodex(config) as codex:
                thread = await codex.thread_start(config=settings)
                other = await codex.thread_start(config=settings)
                stale = await thread.turn("previous")
                await stale.run()
                monkeypatch.setattr(responses, "_next_response", hold_response)
                turn = await thread.turn("make a plan")
                try:
                    assert await asyncio.to_thread(started.wait, 60)
                    started.clear()
                    parallel = await other.turn("parallel")
                    assert await asyncio.to_thread(started.wait, 60)
                    with pytest.raises(InvalidRequestError):
                        await turn.set_model("unknown-model")
                    assert await turn.set_model("other-model") is True
                    assert await stale.set_model("mock-model") is False
                finally:
                    release.set()
                assert (await parallel.run()).final_response == "parallel"
                result = await turn.run()
                assert (result.id, result.final_response) == (turn.id, "switched")
                assert await turn.set_model("other-model") is False
                assert (await thread.run("next")).final_response == "next"

        asyncio.run(run())
        requests = responses.requests()

    assert [request.body_json()["model"] for request in requests] == [
        "mock-model",
        "mock-model",
        "mock-model",
        "other-model",
        "mock-model",
    ]
    assert [item["type"] for item in requests[3].input() if item.get("call_id") == "plan"] == [
        "function_call",
        "function_call_output",
    ]
