from app_server_harness import (
    AppServerHarness,
    ev_completed,
    ev_function_call,
    ev_response_created,
    sse,
)

from openai_codex import Codex
from openai_codex.types import CollabAgentTool, CollabAgentToolCallStatus


def test_parent_observes_spawn_without_experimental_api(tmp_path) -> None:
    with AppServerHarness(tmp_path) as harness:
        config = harness.app_server_config()
        config.experimental_api = False
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("delegate"),
                    ev_function_call(
                        "spawn",
                        "spawn_agent",
                        '{"message":"Check the README."}',
                        namespace="multi_agent_v1",
                    ),
                    ev_completed("delegate"),
                ]
            )
        )
        # The parent and child can request their answers in either order.
        for response_id in ("one", "two"):
            harness.responses.enqueue_assistant_message("Done.", response_id=response_id)
        with Codex(config=config) as codex:
            turn = codex.thread_start().turn("Delegate this task.")
            started, completed = [
                event
                for event in turn.subagent_events()
                if event.tool == CollabAgentTool.spawn_agent
            ]

    assert started.item_id == completed.item_id == "spawn"
    assert started.tool_status == CollabAgentToolCallStatus.in_progress
    assert completed.tool_status == CollabAgentToolCallStatus.completed
    assert completed.agent_thread_id and completed.agent_thread_id != turn.thread_id
