import asyncio
from dataclasses import replace

from app_server_harness import (
    AppServerHarness,
    CapturedResponsesRequest,
    ev_completed,
    ev_function_call,
    ev_response_created,
    sse,
)

from openai_codex import AgentDefinition, AsyncCodex, Codex
from openai_codex.types import ReasoningEffort


def _role_descriptions(request: CapturedResponsesRequest) -> str:
    tools = request.body_json()["tools"]
    namespace = next(tool for tool in tools if tool.get("name") == "multi_agent_v1")
    spawn = next(tool for tool in namespace["tools"] if tool["name"] == "spawn_agent")
    return spawn["parameters"]["properties"]["agent_type"]["description"]


def test_spawn_uses_configured_agent(tmp_path) -> None:
    with AppServerHarness(tmp_path) as harness:
        with (harness.codex_home / "config.toml").open("a", encoding="utf-8") as config_file:
            config_file.write(
                '\n[agents.writer]\ndescription = "Draft release notes."\n'
                '[agents.reviewer]\ndescription = "Review release notes."\n'
            )
        config = harness.app_server_config()
        config.experimental_api = False
        reviewer = AgentDefinition(
            description="Review a patch.",
            instructions='Look for "off by one" errors.\nCite the line.',
            model="gpt-5.4",
            reasoning_effort=ReasoningEffort.high,
        )
        config.agents = {"reviewer": reviewer}
        harness.responses.enqueue_sse(
            sse(
                [
                    ev_response_created("spawn"),
                    ev_function_call(
                        "call-review",
                        "spawn_agent",
                        '{"agent_type":"reviewer","message":"Review this patch."}',
                        namespace="multi_agent_v1",
                    ),
                    ev_completed("spawn"),
                ]
            )
        )
        # The child and the parent's next request can arrive in either order.
        for response_id in ("first", "second"):
            harness.responses.enqueue_assistant_message("Done.", response_id=response_id)
        with Codex(config=config) as codex:
            thread = codex.thread_start(config={"agents": {"max_depth": 2}})
            thread.run("Delegate to the reviewer.")
            parent, *rest = harness.responses.wait_for_requests(3)

    roles = _role_descriptions(parent)
    assert reviewer.description in roles
    assert "Review release notes." not in roles
    assert "Draft release notes." in roles
    assert reviewer.instructions not in parent.message_input_texts("developer")
    (child,) = [request for request in rest if request.body_json()["model"] == reviewer.model]
    assert child.body_json()["reasoning"]["effort"] == "high"
    assert reviewer.instructions in child.message_input_texts("developer")


def test_defining_agents_respects_disabled_subagents(tmp_path) -> None:
    with AppServerHarness(tmp_path) as harness:
        config = harness.app_server_config()
        config.config_overrides = ("agents.enabled=false",)
        config.agents = {"reviewer": AgentDefinition(description="Review a patch.")}
        harness.responses.enqueue_assistant_message("Done.")
        with Codex(config=config) as codex:
            codex.thread_start().run("Review this patch.")
        tools = harness.responses.single_request().body_json()["tools"]
        assert not any(
            t.get("name") == "spawn_agent" for ns in tools for t in ns.get("tools", [ns])
        )


def test_async_clients_isolate_same_named_agents_in_shared_home(tmp_path) -> None:
    async def scenario() -> None:
        with AppServerHarness(tmp_path) as harness:
            base = harness.app_server_config()
            a = replace(base, agents={"reviewer": AgentDefinition(description="Review APIs.")})
            b = replace(base, agents={"reviewer": AgentDefinition(description="Review tests.")})
            for response_id in ("first", "second"):
                harness.responses.enqueue_assistant_message("Done.", response_id=response_id)

            async with AsyncCodex(config=a) as first, AsyncCodex(config=b) as second:
                one, two = await asyncio.gather(first.thread_start(), second.thread_start())
                await asyncio.gather(one.run("First"), two.run("Second"))

            roles = {
                request.message_input_texts("user")[-1]: _role_descriptions(request)
                for request in harness.responses.requests()
            }
            assert "Review APIs." in roles["First"] and "Review tests." not in roles["First"]
            assert "Review tests." in roles["Second"] and "Review APIs." not in roles["Second"]

    asyncio.run(scenario())
