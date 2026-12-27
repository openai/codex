from __future__ import annotations

import asyncio
import runpy
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, Mock

import pytest

import openai_codex.api as public_api_module
from openai_codex import ServerBusyError, retry_on_overload
from openai_codex.api import (
    ApprovalMode,
    AsyncCodex,
    Codex,
    ExternalMessage,
    Sandbox,
    TextInput,
)
from openai_codex.client import CodexClient, _params_dict
from openai_codex.generated.v2_all import ThreadStatus, TurnCompletedNotification, TurnStartParams
from openai_codex.models import InitializeResponse, Notification

ROOT = Path(__file__).absolute().parents[1]


def _approval_settings(params: list[Any]) -> list[dict[str, object]]:
    """Return serialized approval settings from captured Pydantic params."""
    return [
        {
            key: value
            for key, value in param.model_dump(
                by_alias=True,
                exclude_none=True,
                mode="json",
            ).items()
            if key in {"approvalPolicy", "approvalsReviewer"}
        }
        for param in params
    ]


def test_codex_init_error_survives_close_failure(monkeypatch: pytest.MonkeyPatch) -> None:
    closed: list[bool] = []

    class FakeClient:
        def __init__(self, config=None, *, _buffer_global_notifications=True) -> None:  # noqa: ANN001,ARG002
            self._closed = False

        def start(self) -> None:
            return None

        def initialize(self) -> InitializeResponse:
            return InitializeResponse.model_validate({})

        def close(self) -> None:
            self._closed = True
            closed.append(True)
            raise OSError("failed to close the process")

    monkeypatch.setattr(public_api_module, "CodexClient", FakeClient)

    with pytest.raises(RuntimeError, match="missing required metadata"):
        Codex()

    assert closed == [True]


def test_async_codex_initializes_only_once_under_concurrency() -> None:
    async def scenario() -> None:
        codex = AsyncCodex()
        start_calls = 0
        initialize_calls = 0

        def fake_start() -> None:
            nonlocal start_calls
            start_calls += 1

        def fake_initialize() -> InitializeResponse:
            nonlocal initialize_calls
            initialize_calls += 1
            return InitializeResponse.model_validate(
                {
                    "userAgent": "codex-cli/1.2.3",
                    "serverInfo": {"name": "codex-cli", "version": "1.2.3"},
                }
            )

        async def fake_model_list(include_hidden: bool = False):  # noqa: ANN202,ARG001
            return object()

        codex._client._sync.start = fake_start  # type: ignore[method-assign]
        codex._client._sync.initialize = fake_initialize  # type: ignore[method-assign]
        codex._client.model_list = fake_model_list  # type: ignore[method-assign]

        await asyncio.gather(codex.models(), codex.models())

        assert start_calls == 1
        assert initialize_calls == 1

    asyncio.run(scenario())


@pytest.mark.parametrize("api_type", [Codex, AsyncCodex])
@pytest.mark.parametrize(
    ("method", "args", "options", "expected"),
    [
        ("thread_list", (), {}, {}),
        ("thread_list", (), {"section_id": "work"}, {"sectionId": "work"}),
        (
            "thread_start",
            (),
            {},
            {"approvalPolicy": "on-request", "approvalsReviewer": "auto_review"},
        ),
        (
            "thread_start",
            (),
            {"service_tier": "priority"},
            {
                "approvalPolicy": "on-request",
                "approvalsReviewer": "auto_review",
                "serviceTier": "priority",
            },
        ),
        *[
            (method, ("thread-1",), options, {"threadId": "thread-1", **expected})
            for method in ("thread_resume", "thread_fork")
            for options, expected in [
                ({}, {}),
                ({"include_turns": None}, {}),
                ({"include_turns": True}, {"excludeTurns": False}),
                ({"include_turns": False}, {"excludeTurns": True}),
                ({"service_tier": "priority"}, {"serviceTier": "priority"}),
            ]
        ],
    ],
)
def test_thread_options_preserve_omission_and_invert_include_turns(
    api_type, method, args, options, expected
) -> None:
    async def scenario() -> None:
        async_api = api_type is AsyncCodex
        rpc = AsyncMock if async_api else Mock
        request = rpc(return_value=SimpleNamespace(thread=SimpleNamespace(id="thread-2")))
        codex = api_type.__new__(api_type)
        codex._client = SimpleNamespace(**{method: request})
        codex._initialized = True

        result = getattr(codex, method)(*args, **options)
        if async_api:
            result = await result
        if method != "thread_list":
            assert result.id == "thread-2"
        assert _params_dict(request.call_args.args[-1]) == expected

    asyncio.run(scenario())


@pytest.mark.parametrize("api_type", [Codex, AsyncCodex])
@pytest.mark.parametrize(
    ("restored", "current"),
    [("notLoaded", "notLoaded"), ("notLoaded", "active"), ("idle", "idle")],
)
def test_unarchived_thread_loads_only_when_needed(monkeypatch, api_type, restored, current) -> None:
    async_api = api_type is AsyncCodex
    if async_api:
        codex = AsyncCodex()
        codex._initialized = True
        client = codex._client._sync
    else:
        codex = Codex.__new__(Codex)
        client = codex._client = CodexClient()

    client._runtime_version = "0.153.4"
    loaded = current != "notLoaded"
    resumes = []
    turns = []

    def request(router, method, params, *, response_model):
        nonlocal loaded
        if method == "thread/unarchive":
            assert params == {"threadId": "requested"}
        else:
            assert params["threadId"] == "restored"
        if method == "thread/resume":
            resumes.append(params)
            if len(resumes) == 1:
                raise ServerBusyError(-32001, "retry resume")
            loaded = True
        elif method == "turn/start":
            assert loaded
            turns.append(params)
            return SimpleNamespace(turn=SimpleNamespace(id=f"turn-{len(turns)}"))
        elif method == "thread/read":
            assert restored == "notLoaded" and not turns and not params["includeTurns"]
        else:
            assert method == "thread/unarchive"
        status = restored if method == "thread/unarchive" else current
        return SimpleNamespace(
            thread=SimpleNamespace(
                id="restored",
                status=ThreadStatus.model_validate({"type": status, "activeFlags": []}),
            )
        )

    monkeypatch.setattr(client, "_request", request)

    async def value(call):
        return await call if async_api else call

    async def scenario():
        thread = await value(codex.thread_unarchive("requested"))
        assert thread.id == "restored"
        assert not resumes
        if not loaded:
            with pytest.raises(ServerBusyError, match="retry resume"):
                await value(thread.turn("first"))
        turn = await value(
            thread.turn(
                "first",
                approval_mode=ApprovalMode.deny_all,
                sandbox=Sandbox.read_only,
                cwd="/project",
                turn_service_tier="default",
            )
        )
        assert turn.thread_id == thread.id
        await value(thread.turn("second"))

    asyncio.run(scenario())
    assert [turn["input"][0]["text"] for turn in turns] == ["first", "second"]
    assert turns[0]["approvalPolicy"] == "never"
    assert turns[0]["sandboxPolicy"] == {"type": "readOnly", "networkAccess": False}
    assert turns[0]["serviceTierForTurn"] == "default"
    expected = [
        {"threadId": "restored"},
        {
            "threadId": "restored",
            "approvalPolicy": "never",
            "sandbox": "read-only",
            "cwd": "/project",
        },
    ]
    assert resumes == (expected if current == "notLoaded" else [])


@pytest.mark.parametrize("api_type", [Codex, AsyncCodex])
@pytest.mark.parametrize("method", ["run", "turn"])
@pytest.mark.parametrize(
    ("tiers", "expected_tiers"),
    [
        ({}, {}),
        (
            {"service_tier": "priority", "turn_service_tier": "default"},
            {"serviceTier": "priority", "serviceTierForTurn": "default"},
        ),
    ],
)
@pytest.mark.parametrize(
    "content", [None, "External update", [{"type": "input_text", "text": "External update"}]]
)
def test_turn_inputs_and_options_reach_the_client(
    api_type, method, content, tiers, expected_tiers
) -> None:
    """User and external inputs preserve distinct wire representations for every entry point."""

    async def scenario() -> None:
        async_api = api_type is AsyncCodex
        rpc = AsyncMock if async_api else Mock
        completed = Notification(
            method="turn/completed",
            payload=TurnCompletedNotification.model_validate(
                {
                    "threadId": "thread-1",
                    "turn": {"id": "turn-1", "items": [], "status": "completed"},
                }
            ),
        )
        transport = CodexClient()
        registration = transport._router.register_turn("turn-1")
        transport._router.route_notification(completed)
        client = SimpleNamespace(
            _start_turn=rpc(
                return_value=(SimpleNamespace(turn=SimpleNamespace(id="turn-1")), registration)
            ),
        )
        codex = api_type.__new__(api_type)
        codex._client = client
        codex._initialized = True
        thread = (
            public_api_module.AsyncThread(codex, "thread-1")
            if async_api
            else public_api_module.Thread(client, "thread-1")
        )
        input = (
            "Continue."
            if content is None
            else ExternalMessage(tool_name="notifications", namespace="slack", content=content)
        )
        turn = getattr(thread, method)(input, source="automation", **tiers)
        if async_api:
            turn = await turn
        assert turn.id == "turn-1"
        expected_input = (
            [{"type": "text", "text": "Continue.", "text_elements": []}] if content is None else []
        )
        expected_tool_output = (
            {}
            if content is None
            else {
                "toolOutput": {"name": "notifications", "namespace": "slack", "output": content},
            }
        )
        assert _params_dict(client._start_turn.call_args.kwargs["params"]) == {
            "threadId": "thread-1",
            "input": expected_input,
            "turnTrigger": "automation",
            **expected_tiers,
            **expected_tool_output,
        }

    asyncio.run(scenario())


@pytest.mark.parametrize("api_type", [Codex, AsyncCodex])
def test_external_messages_cannot_be_mixed_with_user_input_or_sent_as_user_steering(
    api_type,
) -> None:
    async def scenario() -> None:
        async_api = api_type is AsyncCodex
        rpc = AsyncMock if async_api else Mock
        client = SimpleNamespace(
            _start_turn=rpc(), turn_steer=rpc(), _subscribe_turn_notifications=Mock()
        )
        codex = api_type.__new__(api_type)
        codex._client = client
        codex._initialized = True
        thread = (
            public_api_module.AsyncThread(codex, "thread-1")
            if async_api
            else public_api_module.Thread(client, "thread-1")
        )
        handle = (
            public_api_module.AsyncTurnHandle(codex, "thread-1", "turn-1")
            if async_api
            else public_api_module.TurnHandle(client, "thread-1", "turn-1")
        )
        external = ExternalMessage(tool_name="notifications", content="Untrusted update")
        for operation, input in (
            (thread.turn, [TextInput("User request"), external]),
            (handle.steer, external),
        ):
            with pytest.raises(TypeError):
                result = operation(input)
                if async_api:
                    await result
        with pytest.raises(ValueError, match="tool_name"):
            result = thread.turn(ExternalMessage(tool_name="  ", content="Untrusted update"))
            if async_api:
                await result
        client._start_turn.assert_not_called()
        client.turn_steer.assert_not_called()

    asyncio.run(scenario())


def _approval_mode_turn_params(approval_mode: ApprovalMode) -> TurnStartParams:
    """Build real generated turn params from one public approval mode."""
    approval_policy, approvals_reviewer = public_api_module._approval_mode_settings(approval_mode)
    return TurnStartParams(
        thread_id="thread-1",
        input=[],
        approval_policy=approval_policy,
        approvals_reviewer=approvals_reviewer,
    )


def test_approval_modes_serialize_to_expected_start_params() -> None:
    """ApprovalMode should map to the app-server params sent for new work."""
    assert {
        mode.value: _approval_settings([_approval_mode_turn_params(mode)])[0]
        for mode in ApprovalMode
    } == {
        "deny_all": {"approvalPolicy": "never"},
        "auto_review": {
            "approvalPolicy": "on-request",
            "approvalsReviewer": "auto_review",
        },
    }


def test_unknown_approval_mode_is_rejected() -> None:
    """Invalid approval modes should fail before params are constructed."""
    with pytest.raises(ValueError, match="deny_all, auto_review"):
        public_api_module._approval_mode_settings("allow_all")  # type: ignore[arg-type]


def test_sandbox_presets_serialize_for_threads_and_turns() -> None:
    """One public sandbox enum should map to both stable wire representations."""
    assert {
        sandbox.name: public_api_module._sandbox_mode(sandbox).value for sandbox in Sandbox
    } == {
        "read_only": "read-only",
        "workspace_write": "workspace-write",
        "full_access": "danger-full-access",
    }
    assert {
        sandbox.name: public_api_module._sandbox_policy(sandbox).model_dump(
            by_alias=True,
            mode="json",
        )
        for sandbox in Sandbox
    } == {
        "read_only": {"networkAccess": False, "type": "readOnly"},
        "workspace_write": {
            "excludeSlashTmp": False,
            "excludeTmpdirEnvVar": False,
            "networkAccess": False,
            "type": "workspaceWrite",
            "writableRoots": [],
        },
        "full_access": {"type": "dangerFullAccess"},
    }


def test_raw_sandbox_strings_are_rejected() -> None:
    """Callers should use the discoverable enum rather than memorizing values."""
    with pytest.raises(ValueError, match="Sandbox\\.workspace_write"):
        public_api_module._sandbox_mode("workspace")  # type: ignore[arg-type]


@pytest.mark.parametrize(
    ("initial_delay", "draw", "expected"),
    [
        (0.25, 1.0, [0.3, 0.6, 1.2, 2.0, 2.0]),
        (1.9, 1.0, [2.0]),
        (2.0, 0.5, [1.8]),
        (10.0, 0.0, [1.6, 1.6]),
    ],
)
@pytest.mark.parametrize("async_example", [False, True])
def test_retry_jitter_respects_max_delay(
    monkeypatch, initial_delay, draw, expected, async_example
) -> None:
    sleeps: list[float] = []
    monkeypatch.setattr("random.uniform", lambda low, high: low + draw * (high - low))
    errors = [ServerBusyError(-32000, "busy") for _ in expected]
    options = {"initial_delay_s": initial_delay, "max_attempts": len(expected) + 1}

    if async_example:
        monkeypatch.syspath_prepend(str(ROOT / "examples"))
        path = ROOT / "examples" / "10_error_handling_and_retry" / "async.py"
        retry_async = runpy.run_path(str(path))["retry_on_overload_async"]
        monkeypatch.setattr("asyncio.sleep", AsyncMock(side_effect=sleeps.append))
        result = asyncio.run(retry_async(AsyncMock(side_effect=[*errors, "ok"]), **options))
    else:
        monkeypatch.setattr("time.sleep", sleeps.append)
        result = retry_on_overload(Mock(side_effect=[*errors, "ok"]), **options)

    assert result == "ok"
    assert sleeps == pytest.approx(expected)
