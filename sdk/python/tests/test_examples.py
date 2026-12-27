"""Run the sync and async examples without a live model or user credentials."""

import runpy
from pathlib import Path
from unittest.mock import Mock

import pytest
from app_server_harness import AppServerHarness, ev_failed, ev_response_created, sse
from app_server_helpers import assert_quickstart_output

from openai_codex import AsyncThread, AsyncTurnHandle, Thread, TurnHandle
from openai_codex.client import CodexClient
from openai_codex.generated.v2_all import (
    ModelListResponse,
    TurnInterruptResponse,
    TurnSteerResponse,
)

EXAMPLES = Path(__file__).absolute().parents[1] / "examples"


@pytest.fixture(params=["sync.py", "async.py"])
def example(request, tmp_path, monkeypatch, capsys):
    monkeypatch.syspath_prepend(str(EXAMPLES))
    with AppServerHarness(tmp_path) as harness:
        monkeypatch.setattr("_bootstrap.runtime_config", harness.app_server_config)

        def run(folder: str) -> str:
            runpy.run_path(str(EXAMPLES / folder / request.param), run_name="__main__")
            return capsys.readouterr().out

        yield run, harness.responses


def test_quickstart(example) -> None:
    run, responses = example
    responses.enqueue_assistant_message("Hello from the mock.")

    out = run("01_quickstart_constructor")

    assert_quickstart_output(out)
    assert "Hello from the mock." in out


def test_image_example_sends_a_data_url(example) -> None:
    run, responses = example
    responses.enqueue_assistant_message("Image received.")

    run("07_image_and_text")

    [url] = responses.single_request().message_image_urls("user")
    assert url.startswith("data:image/")


def test_retry_example_reports_a_failed_turn_once(example) -> None:
    run, responses = example
    responses.enqueue_sse(sse([ev_response_created("failed"), ev_failed("failed", "model failed")]))

    out = run("10_error_handling_and_retry")

    assert "Turn failed:" in out and "model failed" in out
    assert "Text:" not in out
    assert len(responses.requests()) == 1


@pytest.mark.parametrize(
    ("efforts", "expected"),
    [
        (["focused", "high", "medium"], "high"),
        (["focused", "custom"], "custom"),
    ],
)
def test_model_selection_accepts_new_efforts(example, monkeypatch, efforts, expected) -> None:
    run, responses = example
    catalog = ModelListResponse.model_validate(
        {
            "data": [
                {
                    "id": "mock-model",
                    "model": "mock-model",
                    "displayName": "Example",
                    "description": "",
                    "hidden": False,
                    "isDefault": True,
                    "defaultReasoningEffort": efforts[-1],
                    "supportedReasoningEfforts": [
                        {"reasoningEffort": effort, "description": effort} for effort in efforts
                    ],
                }
            ]
        }
    )
    monkeypatch.setattr(CodexClient, "model_list", Mock(return_value=catalog))
    responses.enqueue_assistant_message("First answer")
    responses.enqueue_assistant_message('{"summary":"done","actions":[]}', response_id="second")

    run("13_model_select_and_turn_params")

    assert [r.body_json()["reasoning"]["effort"] for r in responses.requests()] == [expected] * 2


def test_turn_controls_wait_for_the_active_turn(example, monkeypatch) -> None:
    run, _ = example
    turns = [("first", "completed"), ("second", "interrupted")]
    timeline: list[tuple[str, str]] = []

    client = CodexClient()

    def start_turn(thread, input):
        thread_id = thread.id
        turn_id, status = turns.pop(0)
        turn = {"id": turn_id, "status": "inProgress", "items": []}

        def notifications():
            # Returning a turn handle does not mean the server is ready for controls.
            timeline.append((turn_id, "started"))
            yield client._coerce_notification("turn/started", {"threadId": thread_id, "turn": turn})
            if status == "completed":
                for text in ("original", "revised"):
                    yield client._coerce_notification(
                        "item/completed",
                        {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "completedAtMs": 1,
                            "item": {"id": text, "type": "agentMessage", "text": text},
                        },
                    )
            timeline.append((turn_id, "completed"))
            yield client._coerce_notification(
                "turn/completed", {"threadId": thread_id, "turn": {**turn, "status": status}}
            )

        async def async_notifications():
            for event in notifications():
                yield event

        def steer(input):
            timeline.append((turn_id, "steer"))
            return TurnSteerResponse(turn_id=turn_id)

        def interrupt():
            timeline.append((turn_id, "interrupt"))
            return TurnInterruptResponse()

        async_api = isinstance(thread, AsyncThread)
        handle = Mock(spec=AsyncTurnHandle if async_api else TurnHandle)
        handle.stream.return_value = async_notifications() if async_api else notifications()
        handle.steer.side_effect = steer
        handle.interrupt.side_effect = interrupt
        return handle

    async def start_async_turn(thread, input):
        return start_turn(thread, input)

    monkeypatch.setattr(Thread, "turn", start_turn)
    monkeypatch.setattr(AsyncThread, "turn", start_async_turn)

    out = run("14_turn_controls")

    assert timeline == [
        ("first", "started"),
        ("first", "steer"),
        ("first", "completed"),
        ("second", "started"),
        ("second", "interrupt"),
        ("second", "completed"),
    ]
    assert "steer.assistant.preview: revised" in out.splitlines()
    assert "interrupt.final.status: interrupted" in out
