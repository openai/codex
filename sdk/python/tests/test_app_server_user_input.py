import asyncio
import json

import pytest
from app_server_harness import (
    AppServerHarness,
    ev_completed,
    ev_function_call,
    ev_response_created,
    sse,
)

from openai_codex import AsyncCodex, Codex


@pytest.fixture
def question_server(tmp_path):
    choices = [{"label": color, "description": color} for color in ("Red", "Blue")]
    question = {"id": "color", "header": "Palette", "question": "Which color?", "options": choices}
    arguments = json.dumps({"questions": [question]})
    with AppServerHarness(tmp_path) as harness:
        call = ev_function_call("call-1", "request_user_input", arguments)
        harness.responses.enqueue_sse(sse([ev_response_created("ask"), call, ev_completed("ask")]))
        harness.responses.enqueue_assistant_message("Thanks!", response_id="reply")
        config = harness.app_server_config()
        config.experimental_api = False
        yield config, harness.responses


def _tool_output(responses) -> str:
    _, follow_up = responses.requests()
    (output,) = [item for item in follow_up.input() if item["type"] == "function_call_output"]
    assert output["call_id"] == "call-1"
    return output["output"]


@pytest.mark.parametrize("experimental_api", [True, False])
def test_select_agent_question_option(question_server, experimental_api) -> None:
    config, responses = question_server
    config.experimental_api = experimental_api
    seen = []

    def select(request):
        seen.append(request)
        question = request.questions[0]
        return {question.id: question.options[1].label}

    with Codex(config, on_user_input=select) as codex:
        thread = codex.thread_start()
        result = thread.run("Ask me about the palette.")

    (request,) = seen
    assert (request.thread_id, request.turn_id, request.item_id) == (thread.id, result.id, "call-1")
    assert not request.is_blocking
    assert json.loads(_tool_output(responses)) == {"answers": {"color": {"answers": ["Blue"]}}}
    assert result.final_response == "Thanks!"


@pytest.mark.parametrize("restart", [False, True])
def test_async_write_in_agent_question_answer(question_server, restart) -> None:
    config, responses = question_server

    async def scenario():
        loop = asyncio.get_running_loop()

        async def write_in(request):
            assert asyncio.get_running_loop() is loop
            assert request.questions[0].is_other
            return {request.questions[0].id: "Forest green"}

        codex = AsyncCodex(config, on_user_input=write_in)
        if restart:
            async with codex:
                await codex.thread_start()
        async with codex:
            thread = await codex.thread_start()
            return await thread.run("Ask me about the palette.")

    assert asyncio.run(scenario()).final_response == "Thanks!"
    assert json.loads(_tool_output(responses))["answers"]["color"] == {"answers": ["Forest green"]}


def test_questions_remain_disabled_without_handler(question_server) -> None:
    config, responses = question_server
    with Codex(config) as codex:
        codex.thread_start().run("Ask me about the palette.")
    assert "unavailable in Default mode" in _tool_output(responses)
