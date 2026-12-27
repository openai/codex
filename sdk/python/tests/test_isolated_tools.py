import asyncio
import threading

import pytest
from app_server_harness import (
    AppServerHarness,
    ev_completed,
    ev_function_call,
    ev_response_created,
    sse,
)

from openai_codex import (
    AgentDefinition,
    Codex,
    CodexConfig,
    CodexError,
    LocalImageInput,
    isolated_tools,
)
from openai_codex._runtime_requirements import require_runtime_version

JOB = {
    "input": "Who owns search?",
    "base_instructions": "Answer service ownership questions.",
    "developer_instructions": "Use lookup and return the team name.",
}


def lookup(component: str) -> str:
    """Look up the team responsible for a component."""
    return {"search": "retrieval"}[component]


@pytest.fixture
def app(tmp_path):
    with AppServerHarness(tmp_path) as harness:
        (harness.codex_home / "AGENTS.md").write_text("Ambient home instructions")
        (harness.workspace / "AGENTS.md").write_text("Ambient workspace instructions")
        with Codex(harness.app_server_config()) as ordinary:
            # The 0.179 alphas already acknowledge isolation, including hotfix
            # builds such as 0.179.0-alpha.5.2. CI also tests a checkout CLI (0.0.0).
            version = ordinary.metadata.serverInfo.version
            legacy = False
            if version != "0.0.0":
                try:
                    require_runtime_version(version, minimum="0.179.0a0")
                except ValueError:
                    legacy = True
            yield harness, ordinary, legacy


def _enqueue_lookup(harness):
    harness.responses.enqueue_sse(
        sse(
            [
                ev_response_created("lookup"),
                ev_function_call("call-1", "lookup", '{"component":"search"}'),
                ev_completed("lookup"),
            ]
        )
    )
    harness.responses.enqueue_assistant_message("The retrieval team.")


@pytest.mark.parametrize("async_api", [False, True])
def test_isolated_job_and_ordinary_thread(app, async_api):
    harness, ordinary, legacy = app
    config = harness.app_server_config()

    async def async_lookup_job():
        loop = asyncio.get_running_loop()

        async def lookup(component: str):
            assert asyncio.get_running_loop() is loop
            return {"search": "retrieval"}[component]

        return await isolated_tools.run_async(**JOB, tools=[lookup], config=config)

    def run():
        if async_api:
            return asyncio.run(asyncio.wait_for(async_lookup_job(), 30))
        return isolated_tools.run(**JOB, tools=[lookup], config=config)

    _enqueue_lookup(harness)
    if legacy:
        with pytest.raises(CodexError, match="did not confirm"):
            run()
        assert harness.responses.requests() == []
    else:
        assert run().final_response == "The retrieval team."
        first, second = harness.responses.requests()
        for request in (first, second):
            assert [t["name"] for t in request.body_json()["tools"]] == ["lookup"]
            assert b"Ambient" not in request.body
        assert first.message_input_texts("user") == [JOB["input"]]
        assert first.message_input_texts("developer") == [
            JOB["base_instructions"],
            JOB["developer_instructions"],
        ]
        assert not list(harness.codex_home.rglob("rollout-*.jsonl"))
        _enqueue_lookup(harness)

    thread = ordinary.with_tools(tools=[lookup]).thread_start()
    assert thread.run(JOB["input"]).final_response == "The retrieval team."
    requests = harness.responses.requests()
    tools = requests[-2].body_json()["tools"]
    assert len(tools) > 1 and any(t.get("name") == "lookup" for t in tools)
    for request in requests[1::2]:
        assert [
            item["output"] for item in request.input() if item["type"] == "function_call_output"
        ] == ["retrieval"]


def test_isolated_job_rejects_a_builtin_call(app):
    harness, _, legacy = app
    if legacy:
        pytest.skip("This CLI cannot start an isolated job")
    harness.responses.enqueue_sse(
        sse(
            [
                ev_response_created("shell"),
                ev_function_call("cmd", "exec_command", '{"cmd":"echo unexpected"}'),
                ev_completed("shell"),
            ]
        )
    )
    harness.responses.enqueue_assistant_message("Unavailable.")
    result = isolated_tools.run(**JOB, tools=[lookup], config=harness.app_server_config())
    assert result.final_response == "Unavailable."
    _, second = harness.responses.requests()
    assert [i["output"] for i in second.input() if i["type"] == "function_call_output"] == [
        "unsupported call: exec_command"
    ]


@pytest.mark.parametrize("async_tool", [False, True])
def test_cancellation_closes_only_the_job_and_discards_late_results(app, async_tool):
    harness, ordinary, legacy = app
    if legacy:
        pytest.skip("This CLI cannot start an isolated job")
    _enqueue_lookup(harness)

    async def scenario():
        loop = asyncio.get_running_loop()
        started, finished = asyncio.Event(), asyncio.Event()
        release = threading.Event()

        if async_tool:

            async def lookup(component: str):
                started.set()
                try:
                    await asyncio.Event().wait()
                finally:
                    finished.set()
        else:

            def lookup(component: str):
                loop.call_soon_threadsafe(started.set)
                release.wait(30)
                loop.call_soon_threadsafe(finished.set)
                return "late output"

        job = asyncio.create_task(
            isolated_tools.run_async(**JOB, tools=[lookup], config=harness.app_server_config())
        )
        try:
            await asyncio.wait_for(started.wait(), 15)
            job.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(job, 5)
            if not async_tool:
                assert not finished.is_set()
        finally:
            release.set()
        await asyncio.wait_for(finished.wait(), 5)

    asyncio.run(scenario())
    assert ordinary.thread_start().run("Another question.").final_response == "The retrieval team."
    first, second = harness.responses.requests()
    assert first.message_input_texts("user") == [JOB["input"]]
    assert second.message_input_texts("user")[-1] == "Another question."
    assert b"late output" not in second.body


@pytest.mark.parametrize(
    "options",
    [
        {"tools": []},
        {"input": LocalImageInput("image.png")},
        {"base_instructions": "  "},
        {"developer_instructions": None},
        {"config": CodexConfig(experimental_api=False)},
        {"config": CodexConfig(transport_factory=pytest.fail)},
        {"config": CodexConfig(launch_args_override=("custom",))},
        {"config": CodexConfig(config_overrides=('sandbox_mode="danger-full-access"',))},
        {"config": CodexConfig(agents={"reader": AgentDefinition(description="Read files")})},
    ],
)
def test_reject_incompatible_job_options(options):
    with pytest.raises(ValueError):
        isolated_tools.run(**{**JOB, "tools": [lookup], **options})


@pytest.mark.parametrize("option", ["thread_id", "review", "ephemeral", "environments", "sandbox"])
def test_isolated_job_does_not_accept_thread_or_turn_overrides(option):
    with pytest.raises(TypeError, match=option):
        isolated_tools.run(**JOB, tools=[lookup], **{option: "override"})
