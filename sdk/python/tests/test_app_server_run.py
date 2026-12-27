from __future__ import annotations

import asyncio
import sys

import pytest
from app_server_harness import (
    AppServerHarness,
    ev_assistant_message,
    ev_completed,
    ev_completed_with_usage,
    ev_failed,
    ev_function_call,
    ev_response_created,
    sse,
)
from app_server_helpers import (
    agent_message_texts_from_items,
    assistant_message_with_phase,
)
from pydantic import BaseModel

from openai_codex import (
    ApprovalMode,
    AsyncCodex,
    Codex,
    OutputParseError,
    Sandbox,
    TurnFailedError,
    is_retryable_error,
)
from openai_codex.generated.v2_all import ErrorNotification, MessagePhase, TurnCompletedNotification
from openai_codex.types import JsonObject


def test_sync_thread_run_uses_mock_responses(
    tmp_path,
) -> None:
    """Drive Thread.run through the pinned app-server and inspect the HTTP request."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_assistant_message("Hello from the mock.", response_id="run-1")

        with Codex(config=harness.app_server_config()) as codex:
            thread = codex.thread_start()
            result = thread.run("hello")

        request = harness.responses.single_request()

    body = request.body_json()
    assert {
        "final_response": result.final_response,
        "agent_messages": agent_message_texts_from_items(result.items),
        "has_usage": result.usage is not None,
        "request_model": body["model"],
        "request_stream": body["stream"],
        "request_user_texts": request.message_input_texts("user")[-1:],
    } == {
        "final_response": "Hello from the mock.",
        "agent_messages": ["Hello from the mock."],
        "has_usage": True,
        "request_model": "mock-model",
        "request_stream": True,
        "request_user_texts": ["hello"],
    }


def test_repair_keeps_one_turn_and_one_tool_call(tmp_path, mcp_conformance_directory) -> None:
    class Review(BaseModel):
        issues: list[str]

    raw = '```json\n{"issues":[]}\n```'
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("tool"),
                    ev_function_call("call", "echo", '{"text":"once"}', namespace="mcp__audit"),
                    ev_completed("tool"),
                ]
            )
        )
        harness.responses.enqueue_assistant_message(raw, response_id="answer")
        config = harness.app_server_config()
        config.experimental_api = False
        server: JsonObject = {
            "command": sys.executable,
            "args": [str(mcp_conformance_directory / "server.py"), "--mode", "2025-06-18"],
        }
        with Codex(config=config) as codex:
            thread = codex.thread_start(
                approval_mode=ApprovalMode.deny_all,
                sandbox=Sandbox.read_only,
                config={"mcp_servers": {"audit": server}},
            )
            with pytest.raises(OutputParseError) as caught:
                thread.run("Echo once and review the result.", output_type=Review)
            result = caught.value.repair(Review, lambda text, _: text.splitlines()[1])
            history = thread.read(include_turns=True).thread.turns

        assert len(harness.responses.requests()) == 2
    assert result.parsed == Review(issues=[])
    assert result.final_response == raw
    assert result.usage is caught.value.result.usage
    assert [turn.id for turn in history] == [result.id]
    assert agent_message_texts_from_items(history[0].items) == [raw]
    items = [item.root for item in history[0].items]
    assert [
        (item.server, item.tool, item.status.value) for item in items if item.type == "mcpToolCall"
    ] == [("audit", "echo", "completed")]


def test_checkout_supports_new_options_and_history_selection(tmp_path) -> None:
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_assistant_message("Options supported")
        with Codex(config=harness.app_server_config()) as codex:
            thread = codex.thread_start()
            result = thread.run("hello", turn_service_tier="default", source="automation")
            resumed = codex.thread_resume(thread.id, include_turns=False)
            forked = codex.thread_fork(thread.id, include_turns=True)
        assert result.final_response == "Options supported"
        assert resumed.id == thread.id
        assert forked.id != thread.id
        assert harness.responses.single_request().message_input_texts("user")[-1:] == ["hello"]


def test_run_params_and_usage_cross_app_server_boundary(tmp_path) -> None:
    """Thread.run should pass overrides and collect app-server token usage."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("run-overrides"),
                    ev_assistant_message("msg-run-overrides", "overrides applied"),
                    ev_completed_with_usage(
                        "run-overrides",
                        input_tokens=11,
                        cached_input_tokens=3,
                        output_tokens=7,
                        reasoning_output_tokens=5,
                        total_tokens=18,
                    ),
                ]
            )
        )

        with Codex(config=harness.app_server_config()) as codex:
            thread = codex.thread_start()
            result = thread.run(
                "use overrides",
                model="mock-model-override",
            )
            request = harness.responses.single_request()

    usage_payload = None
    if result.usage is not None:
        dumped_usage = result.usage.model_dump(by_alias=True, mode="json")
        usage_payload = {
            "last": dumped_usage["last"],
            "total": dumped_usage["total"],
        }
    assert {
        "final_response": result.final_response,
        "request_model": request.body_json()["model"],
        "usage": usage_payload,
    } == {
        "final_response": "overrides applied",
        "request_model": "mock-model-override",
        "usage": {
            "last": {
                "cacheWriteInputTokens": 0,
                "cachedInputTokens": 3,
                "inputTokens": 11,
                "outputTokens": 7,
                "reasoningOutputTokens": 5,
                "totalTokens": 18,
            },
            "total": {
                "cacheWriteInputTokens": 0,
                "cachedInputTokens": 3,
                "inputTokens": 11,
                "outputTokens": 7,
                "reasoningOutputTokens": 5,
                "totalTokens": 18,
            },
        },
    }


def test_async_thread_run_uses_mock_responses(
    tmp_path,
) -> None:
    """Async Thread.run should exercise the same app-server boundary."""

    async def scenario() -> None:
        """Run the async client against a real app-server process."""
        with AppServerHarness(tmp_path) as harness:
            harness.responses.enqueue_assistant_message(
                "Hello async.",
                response_id="async-run-1",
            )

            async with AsyncCodex(config=harness.app_server_config()) as codex:
                thread = await codex.thread_start()
                result = await thread.run("async hello")

            request = harness.responses.single_request()

        assert {
            "final_response": result.final_response,
            "agent_messages": agent_message_texts_from_items(result.items),
            "request_user_texts": request.message_input_texts("user")[-1:],
        } == {
            "final_response": "Hello async.",
            "agent_messages": ["Hello async."],
            "request_user_texts": ["async hello"],
        }

    asyncio.run(scenario())


def test_sync_turn_result_uses_last_unknown_phase_message(tmp_path) -> None:
    """TurnResult should use the last unknown-phase agent message as final text."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("items-last"),
                    ev_assistant_message("msg-items-first", "First message"),
                    ev_assistant_message("msg-items-second", "Second message"),
                    ev_completed("items-last"),
                ]
            )
        )

        with Codex(config=harness.app_server_config()) as codex:
            result = codex.thread_start().run("case: last unknown phase wins")

    assert {
        "final_response": result.final_response,
        "agent_messages": agent_message_texts_from_items(result.items),
    } == {
        "final_response": "Second message",
        "agent_messages": ["First message", "Second message"],
    }


def test_sync_turn_result_preserves_empty_last_message(tmp_path) -> None:
    """TurnResult should preserve an empty final agent message instead of skipping it."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("items-empty"),
                    ev_assistant_message("msg-items-nonempty", "First message"),
                    ev_assistant_message("msg-items-empty", ""),
                    ev_completed("items-empty"),
                ]
            )
        )

        with Codex(config=harness.app_server_config()) as codex:
            result = codex.thread_start().run("case: empty last message")

    assert {
        "final_response": result.final_response,
        "agent_messages": agent_message_texts_from_items(result.items),
    } == {
        "final_response": "",
        "agent_messages": ["First message", ""],
    }


def test_sync_turn_result_does_not_promote_commentary_only_to_final(tmp_path) -> None:
    """TurnResult final_response should stay unset when app-server marks only commentary."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("items-commentary"),
                    assistant_message_with_phase(
                        "msg-items-commentary",
                        "Commentary",
                        MessagePhase.commentary,
                    ),
                    ev_completed("items-commentary"),
                ]
            )
        )

        with Codex(config=harness.app_server_config()) as codex:
            result = codex.thread_start().run("case: commentary only")

    assert {
        "final_response": result.final_response,
        "agent_messages": agent_message_texts_from_items(result.items),
    } == {
        "final_response": None,
        "agent_messages": ["Commentary"],
    }


def test_async_turn_result_uses_last_unknown_phase_message(tmp_path) -> None:
    """Async TurnResult should use the last unknown-phase agent message."""

    async def scenario() -> None:
        """Run one async result-mapping case against a pinned app-server."""
        with AppServerHarness(tmp_path) as harness:
            harness.responses.enqueue_sse(
                sse(
                    [
                        ev_response_created("async-items-last"),
                        ev_assistant_message(
                            "msg-async-items-first",
                            "First async message",
                        ),
                        ev_assistant_message(
                            "msg-async-items-second",
                            "Second async message",
                        ),
                        ev_completed("async-items-last"),
                    ]
                )
            )

            async with AsyncCodex(config=harness.app_server_config()) as codex:
                result = await (await codex.thread_start()).run("case: async last unknown phase")

        assert {
            "final_response": result.final_response,
            "agent_messages": agent_message_texts_from_items(result.items),
        } == {
            "final_response": "Second async message",
            "agent_messages": ["First async message", "Second async message"],
        }

    asyncio.run(scenario())


def test_async_turn_result_does_not_promote_commentary_only_to_final(
    tmp_path,
) -> None:
    """Async TurnResult final_response should stay unset for commentary-only output."""

    async def scenario() -> None:
        """Run one async commentary mapping case against a pinned app-server."""
        with AppServerHarness(tmp_path) as harness:
            harness.responses.enqueue_sse(
                sse(
                    [
                        ev_response_created("async-items-commentary"),
                        assistant_message_with_phase(
                            "msg-async-items-commentary",
                            "Async commentary",
                            MessagePhase.commentary,
                        ),
                        ev_completed("async-items-commentary"),
                    ]
                )
            )

            async with AsyncCodex(config=harness.app_server_config()) as codex:
                result = await (await codex.thread_start()).run("case: async commentary only")

        assert {
            "final_response": result.final_response,
            "agent_messages": agent_message_texts_from_items(result.items),
        } == {
            "final_response": None,
            "agent_messages": ["Async commentary"],
        }

    asyncio.run(scenario())


def test_thread_run_raises_when_real_app_server_reports_failed_turn(tmp_path) -> None:
    """Thread.run should surface the failed turn error emitted by app-server."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("failed-run"),
                    ev_failed("failed-run", "boom from mock model"),
                ]
            )
        )

        with Codex(config=harness.app_server_config()) as codex:
            thread = codex.thread_start()
            with pytest.raises(RuntimeError, match="boom from mock model"):
                thread.run("trigger failure")


@pytest.mark.parametrize(
    ("status", "error_type"),
    [(401, "invalid_api_key"), (429, "usage_limit_reached"), (503, "unavailable")],
)
def test_provider_error_matches_stream_and_run(tmp_path, status, error_type) -> None:
    """A failed turn must preserve the provider classification without retrying the turn."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_error(status, error_type)
        harness.responses.enqueue_error(status, error_type)
        with Codex(config=harness.app_server_config()) as codex:
            thread = codex.thread_start()
            events = list(thread.turn("stream").stream())
            with pytest.raises(TurnFailedError) as caught:
                thread.run("run")

        assert len(harness.responses.requests()) == 2

    (failure,) = [e.payload for e in events if isinstance(e.payload, ErrorNotification)]
    (completed,) = [e.payload for e in events if isinstance(e.payload, TurnCompletedNotification)]
    assert not failure.will_retry
    assert not is_retryable_error(caught.value)
    # Older servers classify some HTTP failures as "other". Preserve what the server sent.
    assert failure.error.codex_error_info is not None
    assert completed.turn.error == failure.error
    assert caught.value.error is not None
    assert caught.value.error.codex_error_info == failure.error.codex_error_info


def test_final_answer_phase_survives_real_app_server_mapping(tmp_path) -> None:
    """TurnResult should use the final-answer item emitted by app-server."""
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("phase-1"),
                    {
                        **ev_assistant_message("msg-commentary", "Commentary"),
                        "item": {
                            **ev_assistant_message("msg-commentary", "Commentary")["item"],
                            "phase": MessagePhase.commentary.value,
                        },
                    },
                    {
                        **ev_assistant_message("msg-final", "Final answer"),
                        "item": {
                            **ev_assistant_message("msg-final", "Final answer")["item"],
                            "phase": MessagePhase.final_answer.value,
                        },
                    },
                    ev_completed("phase-1"),
                ]
            )
        )

        with Codex(config=harness.app_server_config()) as codex:
            result = codex.thread_start().run("choose final answer")

    assert {
        "final_response": result.final_response,
        "items": [
            {
                "text": item.root.text,
                "phase": None if item.root.phase is None else item.root.phase.value,
            }
            for item in result.items
            if item.root.type == "agentMessage"
        ],
    } == {
        "final_response": "Final answer",
        "items": [
            {"text": "Commentary", "phase": MessagePhase.commentary.value},
            {"text": "Final answer", "phase": MessagePhase.final_answer.value},
        ],
    }


def test_turn_diff_reflects_the_last_reported_patch(tmp_path) -> None:
    """Exercise real turn/diff/updated notifications with a deterministic local model."""
    with AppServerHarness(tmp_path) as harness:
        patches = [
            "*** Begin Patch\n*** Add File: note.txt\n+first\n*** End Patch",
            "*** Begin Patch\n*** Update File: note.txt\n@@\n-first\n+second\n*** End Patch",
        ]
        for index, patch in enumerate(patches):
            response_id = f"patch-{index}"
            call = {
                "type": "response.output_item.done",
                "item": {
                    "type": "custom_tool_call",
                    "name": "apply_patch",
                    "call_id": f"call-{index}",
                    "input": patch,
                },
            }
            harness.responses.enqueue_sse(
                sse([ev_response_created(response_id), call, ev_completed(response_id)])
            )
        harness.responses.enqueue_assistant_message("done", response_id="answer")
        harness.responses.enqueue_assistant_message("no edits", response_id="next")

        config = harness.app_server_config()
        config.experimental_api = False
        with Codex(config=config) as codex:
            # Use a model with the native apply_patch tool. The local mock supplies
            # only the fixed patches above in the disposable workspace.
            thread = codex.thread_start(model="gpt-5.5", sandbox=Sandbox.full_access)
            result = thread.run("Create and revise the note.")
            unchanged = thread.run("Read the note.")

    assert result.final_response == "done"
    assert result.diff is not None
    assert result.diff.count("diff --git ") == 1
    assert "note.txt" in result.diff
    assert result.diff.endswith("\n+second\n")
    assert any(item.root.type == "fileChange" for item in result.items)
    assert "+second" not in repr(result)
    assert unchanged.diff is None
