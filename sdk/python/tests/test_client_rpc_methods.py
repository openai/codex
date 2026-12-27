from __future__ import annotations

import asyncio
import io
import json
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from pathlib import Path
from queue import Queue
from typing import get_type_hints

import pytest
from pydantic import ValidationError

from openai_codex import AsyncCodex, AsyncTurnHandle, TurnHandle
from openai_codex._runtime_requirements import CheckoutCapabilities
from openai_codex.async_client import AsyncCodexClient
from openai_codex.client import CodexClient, CodexConfig, _params_dict
from openai_codex.errors import CodexError, InvalidParamsError, TransportClosedError
from openai_codex.generated.notification_registry import notification_turn_id
from openai_codex.generated.v2_all import (
    AbsolutePathBuf,
    AccountRateLimitsUpdatedNotification,
    AccountUpdatedNotification,
    AgentMessageDeltaNotification,
    ApplyPatchGuardianApprovalReviewAction,
    ApprovalsReviewer,
    AuthRecoveryNotification,
    CommandGuardianApprovalReviewAction,
    GetAccountResponse,
    ModelProviderConfigWriteParams,
    ModelProviderConfigWriteResponse,
    ModelProviderListResponse,
    PlanType,
    ReasoningEffort,
    ReasoningEffortOption,
    ReviewDelivery,
    ReviewStartParams,
    ThreadForkParams,
    ThreadListParams,
    ThreadQueueChangedNotification,
    ThreadRealtimeItemCompletedNotification,
    ThreadRealtimeItemStartedNotification,
    ThreadResumeParams,
    ThreadResumeResponse,
    ThreadStartParams,
    ThreadStartResponse,
    ThreadTokenUsageUpdatedNotification,
    TurnCompletedNotification,
    TurnStartParams,
    WarningNotification,
)
from openai_codex.models import InitializeResponse, JsonObject, Notification, UnknownNotification
from openai_codex.types import ThreadSource

ROOT = Path(__file__).absolute().parents[1]


def test_model_provider_responses_preserve_wire_fields_for_each_auth_mode() -> None:
    wire = {
        "data": [
            {
                "id": "openai",
                "name": "OpenAI",
                "canEdit": False,
                "baseUrl": None,
                "settings": {"type": "openai"},
            },
            {
                "id": "amazon-bedrock",
                "name": "Amazon Bedrock Mantle",
                "canEdit": True,
                "baseUrl": None,
                "settings": {"type": "bedrock", "profile": "work", "region": "us-east-1"},
            },
            {
                "id": "gcp",
                "name": "Google Cloud Vertex AI",
                "canEdit": True,
                "baseUrl": None,
                "settings": {
                    "type": "gcp",
                    "projectId": "test-project",
                    "location": "global",
                    "credentialFile": "/host/adc.json",
                },
            },
            *[
                {
                    "id": auth["mode"],
                    "name": "Gateway",
                    "canEdit": True,
                    "baseUrl": "https://gateway.example.test",
                    "settings": {"type": "customGateway", "auth": auth},
                }
                for auth in [
                    {"mode": "none"},
                    {"mode": "environmentVariable", "envKey": "GATEWAY_KEY"},
                    {"mode": "externallyConfigured", "envKey": "EXTERNAL_KEY"},
                ]
            ],
        ],
        "defaultProviderId": "gcp",
        "canChangeDefault": True,
    }
    response = ModelProviderListResponse.model_validate(wire)
    assert response.model_dump(mode="json", by_alias=True) == wire
    for provider in wire["data"]:
        saved = ModelProviderConfigWriteResponse.model_validate({"provider": provider})
        assert saved.model_dump(mode="json", by_alias=True) == {"provider": provider}


@pytest.mark.parametrize(
    "settings",
    [
        {"type": "customGateway", "name": "Gateway", "baseUrl": "https://example.test"},
        {"type": "customGateway", "providerId": "team", "envKey": None},
        {"type": "bedrock", "providerId": "amazon-bedrock", "region": None},
        {"type": "bedrock", "providerId": "amazon-bedrock-runtime", "profile": "work"},
        {"type": "gcp", "providerId": "gcp", "credentialFile": None, "location": "global"},
    ],
)
def test_provider_patch_preserves_explicit_null_and_omitted_fields(settings: dict) -> None:
    wire = {"settings": settings}
    params = ModelProviderConfigWriteParams.model_validate(wire)
    assert params.model_dump(mode="json", by_alias=True, exclude_unset=True) == wire


@pytest.mark.parametrize(
    "settings",
    [
        {"type": "bedrock", "providerId": "gcp", "region": "us-east-1"},
        {"type": "gcp", "providerId": "gcp", "region": "us-east-1"},
    ],
)
def test_provider_patch_rejects_mismatched_id_or_fields(settings: dict) -> None:
    with pytest.raises(ValidationError):
        ModelProviderConfigWriteParams.model_validate({"settings": settings})


def test_inline_review_delivery_round_trips_as_an_enum() -> None:
    wire = {"threadId": "thread-1", "target": {"type": "uncommittedChanges"}, "delivery": "inline"}
    params = ReviewStartParams.model_validate(wire)

    assert params.delivery is ReviewDelivery.inline
    assert params.model_dump(mode="json", by_alias=True) == wire


@pytest.mark.parametrize(
    ("model", "fields"),
    [
        (
            CommandGuardianApprovalReviewAction,
            {"type": "command", "command": "pwd", "source": "shell"},
        ),
        (
            ApplyPatchGuardianApprovalReviewAction,
            {"type": "applyPatch", "files": [AbsolutePathBuf("/workspace/file")]},
        ),
    ],
)
def test_approval_review_paths_preserve_existing_wrappers(model, fields) -> None:
    action = model(cwd=AbsolutePathBuf("/workspace"), **fields)
    expected = {
        **fields,
        "cwd": "/workspace",
    }
    if "files" in expected:
        expected["files"] = ["/workspace/file"]
    assert action.model_dump(mode="json") == expected
    assert isinstance(action.cwd, AbsolutePathBuf)


def _initialized_client(
    monkeypatch: pytest.MonkeyPatch, metadata: JsonObject
) -> tuple[CodexClient, list[tuple[str, JsonObject | None]]]:
    client = CodexClient()
    requests: list[tuple[str, JsonObject | None]] = []

    def request_raw(method: str, params: JsonObject | None, *, router) -> JsonObject:
        requests.append((method, params))
        return metadata if method == "initialize" else {}

    monkeypatch.setattr(client, "_request_raw", request_raw)
    monkeypatch.setattr(client, "_write_message", lambda *_args: None)
    client.initialize()
    requests.clear()
    return client, requests


@pytest.mark.parametrize(
    ("method", "params"),
    [
        ("turn/start", {"input": [], "toolOutput": {"name": "delegate", "output": "Investigate"}}),
        ("turn/start", {"input": [], "turnTrigger": "automation"}),
        ("turn/start", {"input": [], "serviceTierForTurn": "default"}),
        ("thread/resume", {"threadId": "thread-1", "excludeTurns": False}),
        ("thread/fork", {"threadId": "thread-1", "excludeTurns": True}),
    ],
)
@pytest.mark.parametrize("version", ["0.147.0", "0.149.0", "0.151.0-alpha.6", "unknown", ""])
def test_new_options_reject_unsupported_runtime_before_sending(
    monkeypatch: pytest.MonkeyPatch, method: str, params: JsonObject, version: str
) -> None:
    client, requests = _initialized_client(monkeypatch, {"userAgent": f"codex-cli/{version}"})

    with pytest.raises(CodexError, match=r"Codex CLI 0\.151\.0 or newer"):
        client.request(method, params, response_model=InitializeResponse)

    assert requests == []


@pytest.mark.parametrize(
    "metadata",
    [
        {"userAgent": "codex-cli/0.151.0 (Linux)"},
        {"userAgent": "codex-cli 0.153.0"},
        {"userAgent": "codex-cli/0.154.0-alpha.1"},
        {"userAgent": "codex-cli/0.154.0-alpha.1.2"},
        {"userAgent": "codex-cli/0.151.0.post1"},
        {"userAgent": "unknown", "serverInfo": {"name": "codex", "version": "0.153.0"}},
    ],
)
def test_new_options_accept_supported_runtime_metadata(
    monkeypatch: pytest.MonkeyPatch, metadata: JsonObject
) -> None:
    client, requests = _initialized_client(monkeypatch, metadata)
    params = {"input": [], "toolOutput": {"name": "delegate", "output": "Investigate"}}

    client.request("turn/start", params, response_model=InitializeResponse)

    assert requests == [("turn/start", params)]


@pytest.mark.parametrize("supports_options", [True, False])
def test_unversioned_checkout_probes_and_caches_its_own_schema(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, supports_options: bool
) -> None:
    client, requests = _initialized_client(monkeypatch, {"userAgent": "codex-cli/0.0.0"})
    command = ("checkout-codex", "--config", "key=value", "app-server")
    client._checkout_capabilities = CheckoutCapabilities(
        command, str(tmp_path), {"CUSTOM": "value"}
    )
    probes = []

    def generate_schema(args, **kwargs):
        probes.append((args[:-1], kwargs))
        output = Path(args[-1]) / "v2"
        output.mkdir()
        for name, fields in (
            ("TurnStartParams", ["turnTrigger", "serviceTierForTurn"]),
            ("ThreadResumeParams", ["excludeTurns"]),
            ("ThreadForkParams", ["excludeTurns"]),
        ):
            (output / f"{name}.json").write_text(
                json.dumps(
                    {"properties": {field: {} for field in fields} if supports_options else {}}
                )
            )

    monkeypatch.setattr("openai_codex._runtime_requirements.subprocess.run", generate_schema)
    for method, params in (
        ("turn/start", {"input": [], "turnTrigger": "automation"}),
        ("thread/resume", {"threadId": "thread-1", "excludeTurns": False}),
    ):
        if supports_options:
            client.request(method, params, response_model=InitializeResponse)
        else:
            with pytest.raises(CodexError, match="checkout does not support"):
                client.request(method, params, response_model=InitializeResponse)
    assert len(requests) == (2 if supports_options else 0)
    assert probes == [
        (
            [*command, "generate-json-schema", "--experimental", "--out"],
            {
                "cwd": str(tmp_path),
                "env": {"CUSTOM": "value"},
                "capture_output": True,
                "check": True,
                "timeout": 30,
            },
        )
    ]
    client.close()
    assert client._checkout_capabilities is None


def test_unversioned_custom_launch_requires_verifiable_capabilities(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    client, requests = _initialized_client(monkeypatch, {"userAgent": "codex-cli/0.0.0"})
    with pytest.raises(CodexError, match="Cannot verify an unversioned CLI"):
        client.request(
            "turn/start", {"turnTrigger": "automation"}, response_model=InitializeResponse
        )
    assert requests == []


@pytest.mark.parametrize("metadata", [{}, {"userAgent": "codex-cli/0.147.0"}])
def test_ordinary_requests_keep_working_on_old_or_unknown_runtime(
    monkeypatch: pytest.MonkeyPatch, metadata: JsonObject
) -> None:
    client, requests = _initialized_client(monkeypatch, metadata)
    params = {"input": [{"type": "text", "text": "Hello"}], "serviceTier": "default"}

    client.request("turn/start", params, response_model=InitializeResponse)
    client.request("thread/resume", {"threadId": "thread-1"}, response_model=InitializeResponse)
    client.request("thread/fork", {"threadId": "thread-1"}, response_model=InitializeResponse)

    assert requests == [
        ("turn/start", params),
        ("thread/resume", {"threadId": "thread-1"}),
        ("thread/fork", {"threadId": "thread-1"}),
    ]


def test_new_options_require_fresh_initialize_metadata_after_close(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    client, requests = _initialized_client(monkeypatch, {"userAgent": "codex-cli/0.153.0"})
    client.close()

    with pytest.raises(CodexError, match="reported version is 'unknown'"):
        client.request("thread/resume", {"excludeTurns": True}, response_model=InitializeResponse)

    assert requests == []


def test_generated_params_models_are_snake_case_and_dump_by_alias() -> None:
    params = ThreadListParams(search_term="needle", limit=5)

    assert "search_term" in ThreadListParams.model_fields
    dumped = _params_dict(params)
    assert dumped == {"searchTerm": "needle", "limit": 5}


@pytest.mark.parametrize(
    ("model", "required", "key", "value"),
    [
        (ThreadStartParams, {}, "serviceTier", "priority"),
        (ThreadResumeParams, {"threadId": "t"}, "serviceTier", "priority"),
        (ThreadForkParams, {"threadId": "t"}, "serviceTier", "priority"),
        (TurnStartParams, {"threadId": "t", "input": []}, "serviceTier", "priority"),
        (ThreadListParams, {}, "sectionId", "work"),
    ],
)
def test_typed_requests_preserve_omitted_null_and_explicit_values(model, required, key, value):
    """Null clears the tier or selects unsectioned threads. Omission does neither."""
    for option in ({}, {key: None}, {key: value}):
        wire = {**required, **option}
        assert _params_dict(model.model_validate(wire)) == _params_dict(wire) == wire


def test_typed_requests_ignore_unrelated_and_deleted_null_fields() -> None:
    params = ThreadStartParams(service_tier=None).model_copy(update={"section_id": None})
    assert _params_dict(params) == {"serviceTier": None}
    del params.service_tier
    assert _params_dict(params) == {}
    assert _params_dict(ThreadListParams().model_copy(update={"service_tier": None})) == {}


def test_generated_v2_bundle_has_single_shared_plan_type_definition() -> None:
    source = (ROOT / "src" / "openai_codex" / "generated" / "v2_all.py").read_text()
    assert source.count("class PlanType(") == 1


@pytest.mark.parametrize(
    "availability",
    [None, "available", "enrollmentRequired", "unavailableForModel", "default", "futureStatus"],
)
def test_model_list_preserves_daybreak_availability_from_older_and_newer_hosts(
    monkeypatch: pytest.MonkeyPatch, availability: str | None
) -> None:
    access_programs: JsonObject = {"cyber": ["standard", "daybreakBlue", "daybreakRed"]}
    if availability is not None:
        access_programs["daybreakAvailability"] = availability
    wire = {
        "data": [
            {
                "id": "model-id",
                "model": "model-id",
                "displayName": "Model",
                "description": "A caller-visible model",
                "hidden": False,
                "isDefault": False,
                "defaultReasoningEffort": "medium",
                "supportedReasoningEfforts": [],
                "availableAccessPrograms": access_programs,
            }
        ],
        "nextCursor": None,
    }
    client = CodexClient()
    monkeypatch.setattr(client, "_request_raw", lambda _method, _params, *, router: wire)

    response = client.model_list()

    assert response.model_dump(mode="json", by_alias=True, exclude_unset=True) == wire
    programs = response.data[0].available_access_programs
    assert programs is not None
    assert programs.daybreak_availability == (availability or "default")


@pytest.mark.parametrize("plan_type", ["self_serve_business_prolite", "future_plan"])
def test_plan_type_accepts_values_from_newer_runtime(plan_type: str) -> None:
    """New runtime plan values should remain typed when using a codex_bin override."""
    response = GetAccountResponse.model_validate(
        {
            "account": {
                "type": "chatgpt",
                "email": "user@example.com",
                "planType": plan_type,
            },
            "requiresOpenaiAuth": True,
        }
    )
    assert response.account is not None
    assert response.account.root.plan_type.value == plan_type

    client = CodexClient()
    account_updated = client._coerce_notification(
        "account/updated",
        {"authMode": "chatgpt", "planType": plan_type},
    )
    assert isinstance(account_updated.payload, AccountUpdatedNotification)
    assert account_updated.payload.plan_type == PlanType(plan_type)

    rate_limits_updated = client._coerce_notification(
        "account/rateLimits/updated",
        {"rateLimits": {"planType": plan_type}},
    )
    assert isinstance(rate_limits_updated.payload, AccountRateLimitsUpdatedNotification)
    assert rate_limits_updated.payload.rate_limits.plan_type == PlanType(plan_type)


@pytest.mark.parametrize(
    ("effort", "wire_value"),
    [(ReasoningEffort.max, "max"), (ReasoningEffort.ultra, "ultra")],
)
def test_reasoning_effort_preserves_enum_constants_and_accepts_future_values(
    effort: ReasoningEffort, wire_value: str
) -> None:
    """Known effort members and new runtime values should share the enum-style API."""
    known_option = ReasoningEffortOption.model_validate(
        {"description": "Balanced", "reasoningEffort": "medium"}
    )
    future_option = ReasoningEffortOption.model_validate(
        {"description": "Future", "reasoningEffort": "future"}
    )
    turn_params = TurnStartParams(
        thread_id="thread-1",
        input=[],
        effort=effort,
    )

    assert {
        "known_member": ReasoningEffort.medium.value,
        "known_option": known_option.reasoning_effort.value,
        "future_option": future_option.reasoning_effort.value,
        "turn_effort": _params_dict(turn_params)["effort"],
    } == {
        "known_member": "medium",
        "known_option": "medium",
        "future_option": "future",
        "turn_effort": wire_value,
    }


def test_thread_source_preserves_enum_constants_and_accepts_future_values() -> None:
    """Known thread sources and new runtime values should share the enum-style API."""
    start_params = ThreadStartParams(thread_source=ThreadSource.user)
    fork_params = ThreadForkParams(
        thread_id="thread-1",
        thread_source=ThreadSource("future_source"),
    )

    assert {
        "known_member": ThreadSource.user.value,
        "subagent_member": ThreadSource.subagent.value,
        "memory_member": ThreadSource.memory_consolidation.value,
        "start_source": _params_dict(start_params)["threadSource"],
        "fork_source": _params_dict(fork_params)["threadSource"],
    } == {
        "known_member": "user",
        "subagent_member": "subagent",
        "memory_member": "memory_consolidation",
        "start_source": "user",
        "fork_source": "future_source",
    }


def _resume_response() -> JsonObject:
    return {
        "approvalPolicy": "on-request",
        "approvalsReviewer": "auto_review",
        "cwd": "/tmp",
        "model": "gpt-5",
        "modelProvider": "openai",
        "sandbox": {"type": "dangerFullAccess"},
        "thread": {
            "cliVersion": "1.0.0",
            "createdAt": 1,
            "cwd": "/tmp",
            "ephemeral": False,
            "id": "thread-1",
            "modelProvider": "openai",
            "preview": "",
            # The pinned runtime schema requires the session id on threads.
            "sessionId": "session-1",
            "source": "cli",
            "status": {"type": "idle"},
            "turns": [],
            "updatedAt": 1,
        },
    }


def test_thread_resume_response_accepts_auto_review_reviewer() -> None:
    """Start and resume both return the current reviewer and service tier."""
    wire = {**_resume_response(), "serviceTier": "priority"}

    for model in (ThreadStartResponse, ThreadResumeResponse):
        response = model.model_validate(wire)
        assert response.approvals_reviewer is ApprovalsReviewer.auto_review
        assert response.service_tier == "priority"


@pytest.mark.parametrize(
    ("field", "value"),
    [
        ("isolatedDynamicTools", None),
        ("isolatedDynamicTools", False),
        ("isolatedDynamicTools", 1),
        ("instructionSources", None),
        ("instructionSources", ["/home/AGENTS.md"]),
        ("ephemeral", False),
        ("ephemeral", "true"),
        ("environments", None),
        ("environments", [{"environmentId": "local"}]),
        ("id", " "),
        ("status", {"type": "active", "activeFlags": []}),
        ("turns", [{"id": "previous"}]),
        ("path", "/saved.jsonl"),
        ("forkedFromId", "other"),
        ("parentThreadId", "other"),
    ],
)
def test_isolation_requires_explicit_confirmation_before_binding_tools(monkeypatch, field, value):
    wire = {**_resume_response(), "isolatedDynamicTools": True, "instructionSources": []}
    thread = wire["thread"]
    thread.update(ephemeral=True, environments=[])
    target = wire if field in wire else thread
    if value is None:
        del target[field]
    else:
        target[field] = value

    def lookup():
        return "private"

    client = CodexClient()
    monkeypatch.setattr(
        client, "_send_request", lambda router, method, params, decode: decode(wire)
    )
    with pytest.raises(CodexError, match="did not confirm"):
        client.thread_start({"isolatedDynamicTools": True}, tools=[lookup])
    call = {"threadId": thread["id"], "turnId": "turn", "tool": "lookup", "arguments": {}}
    assert not client._tools.dispatch({"id": 1, "params": call}, pytest.fail)


def test_plain_thread_and_turn_requests_keep_the_original_override_signature():
    class TracingClient(CodexClient):
        def request(self, method, params, *, response_model):
            if method == "turn/start":
                return response_model.model_validate(
                    {"turn": {"id": "turn-1", "status": "inProgress", "items": []}}
                )
            return response_model.model_validate(_resume_response())

    client = TracingClient()
    assert client.thread_start().thread.id == "thread-1"
    assert client.thread_resume("thread-1").thread.id == "thread-1"
    assert client.thread_fork("thread-1").thread.id == "thread-1"
    assert client.turn_start("thread-1", "Hello").turn.id == "turn-1"


def test_resume_binds_tools_before_the_reader_can_replay_a_call(monkeypatch):
    client = CodexClient()
    replies = Queue()

    def lookup():
        return "found"

    def respond_and_replay(request, router):
        # Deliver both messages before the requesting thread can return from its write.
        router.route_response({"id": request["id"], "result": _resume_response()})
        params = {"threadId": "thread-1", "turnId": "turn-1", "tool": "lookup", "arguments": {}}
        assert client._tools.dispatch(
            {"id": "call", "params": params}, lambda claim: replies.put(claim())
        )

    monkeypatch.setattr(client, "_write_message", respond_and_replay)
    try:
        client.thread_resume("thread-1", tools=[lookup])
        assert replies.get(timeout=2)["result"]["contentItems"][0]["text"] == "found"
    finally:
        client._tools.close()


def test_notifications_are_typed_with_canonical_v2_methods() -> None:
    client = CodexClient()
    event = client._coerce_notification(
        "thread/tokenUsage/updated",
        {
            "threadId": "thread-1",
            "turnId": "turn-1",
            "tokenUsage": {
                "last": {
                    "cachedInputTokens": 0,
                    "inputTokens": 1,
                    "outputTokens": 2,
                    "reasoningOutputTokens": 0,
                    "totalTokens": 3,
                },
                "total": {
                    "cachedInputTokens": 0,
                    "inputTokens": 1,
                    "outputTokens": 2,
                    "reasoningOutputTokens": 0,
                    "totalTokens": 3,
                },
            },
        },
    )

    assert event.method == "thread/tokenUsage/updated"
    assert isinstance(event.payload, ThreadTokenUsageUpdatedNotification)
    assert event.payload.turn_id == "turn-1"


@pytest.mark.parametrize(
    ("method", "payload_type"),
    [
        ("thread/realtime/item/started", ThreadRealtimeItemStartedNotification),
        ("thread/realtime/item/completed", ThreadRealtimeItemCompletedNotification),
    ],
)
def test_realtime_promotion_notifications_keep_typed_payloads(method, payload_type) -> None:
    params = {
        "threadId": "thread-1",
        "item": {
            "type": "bemItemPromoted",
            "id": "promotion-1",
            "realtimeSessionId": "session-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "presentation": {"type": "wholeItem"},
        },
    }
    event = CodexClient()._coerce_notification(method, params)
    assert isinstance(event.payload, payload_type)
    assert event.payload.model_dump(mode="json", by_alias=True, exclude_unset=True) == params


def test_unknown_notifications_fall_back_to_unknown_payloads() -> None:
    client = CodexClient()
    event = client._coerce_notification(
        "unknown/notification",
        {
            "id": "evt-1",
            "conversationId": "thread-1",
            "msg": {"type": "turn_aborted"},
        },
    )

    assert event.method == "unknown/notification"
    assert isinstance(event.payload, UnknownNotification)
    assert event.payload.params["msg"] == {"type": "turn_aborted"}


@pytest.mark.parametrize(
    ("method", "params", "expected"),
    [
        (
            "modelProvider/authRecoveryCompleted",
            {
                "provider": "openai",
                "message": "Authentication recovered",
                "threadId": "thread-1",
                "turnId": "turn-1",
            },
            AuthRecoveryNotification(
                provider="openai",
                message="Authentication recovered",
                thread_id="thread-1",
                turn_id="turn-1",
            ),
        ),
        (
            "thread/queue/changed",
            {"threadId": "thread-1"},
            ThreadQueueChangedNotification(thread_id="thread-1"),
        ),
        ("warning", {"message": "heads up"}, WarningNotification(message="heads up")),
        (
            "future/notification",
            {"newField": "value"},
            UnknownNotification(params={"newField": "value"}),
        ),
    ],
)
def test_decoded_notifications_match_the_declared_payload_type(method, params, expected) -> None:
    event = CodexClient()._coerce_notification(method, params)

    assert event == Notification(method=method, payload=expected)
    assert isinstance(event.payload, get_type_hints(Notification)["payload"])


def test_invalid_notification_payload_falls_back_to_unknown() -> None:
    client = CodexClient()
    event = client._coerce_notification("thread/tokenUsage/updated", {"threadId": "missing"})

    assert event.method == "thread/tokenUsage/updated"
    assert isinstance(event.payload, UnknownNotification)


def test_generated_notification_turn_id_handles_known_payload_shapes() -> None:
    """Generated routing metadata should cover direct, nested, and unscoped payloads."""
    direct = AgentMessageDeltaNotification.model_validate(
        {
            "delta": "hello",
            "itemId": "item-1",
            "threadId": "thread-1",
            "turnId": "turn-1",
        }
    )
    nested = TurnCompletedNotification.model_validate(
        {
            "threadId": "thread-1",
            "turn": {"id": "turn-2", "items": [], "status": "completed"},
        }
    )
    unscoped = WarningNotification(message="heads up")

    assert [
        notification_turn_id(direct),
        notification_turn_id(nested),
        notification_turn_id(unscoped),
    ] == ["turn-1", "turn-2", None]


def test_turn_notification_router_demuxes_registered_turns() -> None:
    """The router should deliver out-of-order turn events to the matching queues."""
    client = CodexClient()
    client.register_turn_notifications("turn-1")
    client.register_turn_notifications("turn-2")

    client._router.route_notification(
        client._coerce_notification(
            "item/agentMessage/delta",
            {
                "delta": "two",
                "itemId": "item-2",
                "threadId": "thread-1",
                "turnId": "turn-2",
            },
        )
    )
    client._router.route_notification(
        client._coerce_notification(
            "item/agentMessage/delta",
            {
                "delta": "one",
                "itemId": "item-1",
                "threadId": "thread-1",
                "turnId": "turn-1",
            },
        )
    )

    first = client.next_turn_notification("turn-1")
    second = client.next_turn_notification("turn-2")

    assert isinstance(first.payload, AgentMessageDeltaNotification)
    assert isinstance(second.payload, AgentMessageDeltaNotification)
    assert [
        (first.method, first.payload.delta),
        (second.method, second.payload.delta),
    ] == [
        ("item/agentMessage/delta", "one"),
        ("item/agentMessage/delta", "two"),
    ]


def test_goal_notification_router_routes_by_thread_id() -> None:
    """A goal operation should receive turn notifications across physical turn ids."""
    client = CodexClient()
    state = client.register_goal_operation("thread-1")

    client._router.route_notification(
        client._coerce_notification(
            "item/agentMessage/delta",
            {
                "delta": "continued",
                "itemId": "item-1",
                "threadId": "thread-1",
                "turnId": "turn-2",
            },
        )
    )

    event = client.next_goal_notification(state)

    assert isinstance(event.payload, AgentMessageDeltaNotification)
    assert (event.method, event.payload.delta) == (
        "item/agentMessage/delta",
        "continued",
    )


def test_resume_prepared_before_restart_cannot_write_to_new_process():
    server = """
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({"id": request["id"], "result": json.loads(sys.argv[1])}), flush=True)
"""
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", server, json.dumps(_resume_response()))
    )
    preparing = threading.Event()
    release = threading.Event()

    class SlowBindings(list):
        def __iter__(self):
            preparing.set()
            assert release.wait(5)
            return super().__iter__()

    def lookup():
        return "found"

    with ThreadPoolExecutor(max_workers=1) as worker, CodexClient(config) as client:
        pending = worker.submit(client.thread_resume, "thread-1", tools=SlowBindings([lookup]))
        try:
            assert preparing.wait(5)
            client.close()
            client.start()
        finally:
            release.set()
        with pytest.raises(TransportClosedError):
            pending.result(timeout=5)
        assert client.thread_resume("thread-1").thread.id == "thread-1"


def test_resume_cannot_bind_tools_to_a_retired_connection(monkeypatch):
    server = """
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({"id": request["id"], "result": json.loads(sys.argv[1])}), flush=True)
"""
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", server, json.dumps(_resume_response()))
    )

    def lookup():
        return "found"

    with CodexClient(config) as client:
        validate = ThreadResumeResponse.model_validate

        def restart_while_decoding(result):
            client.close()
            client.start()
            return validate(result)

        with monkeypatch.context() as patch:
            patch.setattr(ThreadResumeResponse, "model_validate", restart_while_decoding)
            with pytest.raises(TransportClosedError):
                client.thread_resume("thread-1", tools=[lookup])
        assert client.thread_resume("thread-1", tools=[lookup]).thread.id == "thread-1"


@pytest.mark.parametrize("method", ["thread_start", "thread_resume", "thread_fork"])
@pytest.mark.parametrize("restart_at", ["_request_thread", "_prepare_request_params"])
def test_unbound_thread_request_cannot_move_to_new_process(monkeypatch, method, restart_at):
    server = """
import json, sys
for number, line in enumerate(sys.stdin, start=1):
    response = json.loads(sys.argv[1])
    response["thread"]["id"] = str(number)
    print(json.dumps({"id": json.loads(line)["id"], "result": response}), flush=True)
"""
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", server, json.dumps(_resume_response()))
    )

    async def scenario():
        async with AsyncCodexClient(config) as client:
            original = getattr(client._sync, restart_at)

            def reconnect(*args, **kwargs):
                client._sync.close()
                client._sync.start()
                return original(*args, **kwargs)

            with monkeypatch.context() as patch:
                patch.setattr(client._sync, restart_at, reconnect)
                args = () if method == "thread_start" else ("thread-1",)
                with pytest.raises(TransportClosedError):
                    await getattr(client, method)(*args)
            assert (await client.thread_start()).thread.id == "1"

    asyncio.run(asyncio.wait_for(scenario(), timeout=10))


@pytest.mark.parametrize("pause_at", ["queued", "registering", "registered"])
def test_pending_turn_cannot_send_a_request_on_a_new_connection(monkeypatch, pause_at):
    server = """
import json, sys
for number, line in enumerate(sys.stdin, start=1):
    request = json.loads(line)
    turn = {"id": str(number), "items": [], "status": "completed"}
    print(json.dumps({"id": request["id"], "result": {"turn": turn}}), flush=True)
    params = {"threadId": "thread-1", "turn": turn}
    print(json.dumps({"method": "turn/completed", "params": params}), flush=True)
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server))

    async def scenario():
        async with AsyncCodexClient(config) as client:
            sync = client._sync
            owner, method = {
                "queued": (sync, "_start_turn"),
                "registering": (sync._router, "pending_turn"),
                "registered": (sync, "_prepare_request_params"),
            }[pause_at]
            original = getattr(owner, method)
            entered = threading.Event()
            release = threading.Event()

            def pause(*args, **kwargs):
                entered.set()
                assert release.wait(timeout=5)
                return original(*args, **kwargs)

            monkeypatch.setattr(owner, method, pause)
            pending = asyncio.create_task(client.turn_start("thread-1", "stale"))
            try:
                assert await asyncio.to_thread(entered.wait, 5)
                await client.close()
                await client.start()
            finally:
                release.set()
            with pytest.raises(TransportClosedError):
                await pending

            # Rejecting the response is too late. Only the fresh request can run.
            started = await client.turn_start("thread-1", "fresh")
            assert started.turn.id == "1"
            assert (await client.wait_for_turn_completed("1")).turn.id == "1"

    asyncio.run(asyncio.wait_for(scenario(), timeout=15))


@pytest.mark.parametrize("resume", ["drain", "disconnect", "close"])
def test_sync_text_stream_stays_on_its_original_connection(resume):
    # Send the events before the reply so they're buffered when the stream pauses.
    server = """
import json, sys
request = json.loads(sys.stdin.readline())
text = request["params"]["input"][0]["text"]
scope = {"threadId": "thread", "turnId": "turn", "itemId": "item"}
for delta in [text, "tail"] if text != "disconnect" else [text]:
    print(json.dumps({"method": "item/agentMessage/delta", "params": {**scope, "delta": delta}}))
turn = {"id": "turn", "items": [], "status": "inProgress"}
if text != "disconnect":
    turn["status"] = "completed"
    params = {"threadId": "thread", "turn": turn}
    print(json.dumps({"method": "turn/completed", "params": params}))
print(json.dumps({"id": request["id"], "result": {"turn": turn}}), flush=True)
sys.stdin.read()
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server))
    with CodexClient(config) as client:
        original = client.stream_text("thread", resume)
        assert next(original).delta == resume
        client.close()
        client.start()

        if resume == "drain":
            assert [chunk.delta for chunk in original] == ["tail"]
            return

        fresh = client.turn_start("thread", "fresh")
        if resume == "disconnect":
            with pytest.raises(TransportClosedError):
                next(original)
        else:
            original.close()
        assert client.next_turn_notification(fresh.turn.id).payload.delta == "fresh"
        assert client.wait_for_turn_completed(fresh.turn.id).turn.id == "turn"


def test_manual_handles_reject_a_disconnected_client():
    server = """
import json, sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"id": request["id"], "result": {"userAgent": "test/0.180.0"}}), flush=True)
assert json.loads(sys.stdin.readline())["method"] == "initialized"
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server))

    async def scenario():
        client = AsyncCodex(config)
        pending = AsyncTurnHandle(client, "thread", "turn")
        async with client:
            sync = client._client._sync
            # The peer exited without the application asking for a restart.
            with pytest.raises(TransportClosedError):
                await pending.run()
            with pytest.raises(TransportClosedError):
                AsyncTurnHandle(client, "thread", "turn")
            with pytest.raises(TransportClosedError):
                TurnHandle(sync, "thread", "turn")

    asyncio.run(asyncio.wait_for(scenario(), timeout=5))


def test_async_handle_attaches_before_restart_without_losing_buffered_completion(monkeypatch):
    server = """
import json, sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"id": request["id"], "result": {"userAgent": "test/0.180.0"}}), flush=True)
assert json.loads(sys.stdin.readline())["method"] == "initialized"
for turn_id in ("buffered", "turn"):
    turn = {"id": turn_id, "items": [], "status": "completed", "durationMs": int(sys.argv[1])}
    params = {"threadId": "thread", "turn": turn}
    print(json.dumps({"method": "turn/completed", "params": params}), flush=True)
sys.stdin.read()
"""
    command = (sys.executable, "-c", server)
    config = CodexConfig(launch_args_override=(*command, "1"))

    async def scenario():
        client = AsyncCodex(config)
        try:
            buffered = AsyncTurnHandle(client, "thread", "buffered")
            first = AsyncTurnHandle(client, "thread", "turn")
            assert (await first.run()).duration_ms == 1
            await client.close()

            # Reuse the same turn ID so a stale subscription can't pass this test.
            config.launch_args_override = (*command, "2")
            launching, release = threading.Event(), threading.Event()
            launch = CodexClient._launch_local

            def pause_launch(config, env):
                launching.set()
                assert release.wait(5)
                return launch(config, env)

            monkeypatch.setattr(CodexClient, "_launch_local", staticmethod(pause_launch))
            opening = asyncio.create_task(client.__aenter__())
            try:
                assert await asyncio.to_thread(launching.wait, 3)
                abandoned = AsyncTurnHandle(client, "thread", "buffered")
                pending = asyncio.create_task(abandoned.run())
                await asyncio.sleep(0)  # Wait for the same initialization.
                pending.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await pending
                second = AsyncTurnHandle(client, "thread", "turn")
            finally:
                release.set()
            await opening
            assert (await second.run()).duration_ms == 2
            assert "buffered" not in client._client._sync._router._turn_states
            assert (await buffered.run()).duration_ms == 1
        finally:
            await client.close()

    asyncio.run(asyncio.wait_for(scenario(), timeout=5))


def test_invalid_json_does_not_disconnect_the_client():
    server = """
import json, sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"id": request["id"], "result": {"userAgent": "ok"}}), flush=True)
sys.stdin.read()
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server))
    with ThreadPoolExecutor(max_workers=1) as workers, CodexClient(config) as client:
        cycle = {}
        cycle["self"] = cycle
        with pytest.raises(ValueError, match="Circular reference"):
            client.notify("test/invalid", cycle)
        assert workers.submit(client.initialize).result(timeout=5).userAgent == "ok"


@pytest.mark.parametrize("failed_write", ["tool_reply", "request", "notification"])
def test_reconnect_after_broken_pipe_with_stdout_open(failed_write):
    first = """
import json, os, sys, time
request = json.loads(sys.stdin.readline())
print(json.dumps({"id": request["id"], "result": json.loads(sys.argv[1])}), flush=True)
sys.stdin.readline()
os.close(sys.stdin.fileno())
if sys.argv[2] == "tool_reply":
    params = {"threadId": "thread-1", "turnId": "a", "tool": "lookup", "arguments": {}}
    print(json.dumps({"id": 7, "method": "item/tool/call", "params": params}), flush=True)
else:
    print(json.dumps({"method": "test/closed"}), flush=True)
time.sleep(15)  # Keep stdout open so only the failed write wakes the waiting caller.
"""
    second = """
import json, sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"id": request["id"], "result": {"userAgent": "new"}}), flush=True)
sys.stdin.read()
"""

    def lookup():
        return "found"

    config = CodexConfig(
        launch_args_override=(
            sys.executable,
            "-c",
            first,
            json.dumps(_resume_response()),
            failed_write,
        )
    )
    with ThreadPoolExecutor(max_workers=2) as workers, CodexClient(config) as client:
        workers.submit(client.thread_resume, "thread-1", tools=[lookup]).result(timeout=5)
        config.launch_args_override = (sys.executable, "-c", second)
        waiting = workers.submit(client.initialize)
        if failed_write != "tool_reply":
            assert workers.submit(client.next_notification).result(5).method == "test/closed"
            with pytest.raises(OSError):
                if failed_write == "request":
                    client.initialize()
                else:
                    client.notify("test/write")
        assert isinstance(waiting.exception(timeout=5), OSError)
        client.start()
        assert workers.submit(client.initialize).result(timeout=5).userAgent == "new"


@pytest.mark.parametrize("unexpected_eof", [False, True])
def test_reconnect_after_transport_error_waits_for_teardown(monkeypatch, unexpected_eof):
    first = """
import json, sys
sys.stdin.readline()
print(json.dumps({"method": "test/initializing"}), flush=True)
sys.stdin.read()
"""
    second = """
import json, sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"id": request["id"], "result": json.loads(sys.argv[1])}), flush=True)
params = {"threadId": "thread-1", "turnId": "a", "tool": "lookup", "arguments": {}}
print(json.dumps({"id": 7, "method": "item/tool/call", "params": params}), flush=True)
sys.stdin.read()
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", first))
    client = CodexClient(config)
    attempting = threading.Event()
    connected = threading.Event()
    called = threading.Event()
    release = threading.Event()

    def pause_after_waking(exc):
        wake(exc)
        assert release.wait(5)

    def reconnect():
        with pytest.raises(TransportClosedError):
            client.initialize()
        attempting.set()
        client.start()
        connected.set()

    def lookup():
        called.set()
        return "found"

    with ThreadPoolExecutor(max_workers=2) as workers, client:
        restarting = workers.submit(reconnect)
        assert workers.submit(client.next_notification).result(5).method == "test/initializing"
        config.launch_args_override = (sys.executable, "-c", second, json.dumps(_resume_response()))
        wake = client._router.fail_all
        monkeypatch.setattr(client._router, "fail_all", pause_after_waking)
        closing = workers.submit(client._proc.kill if unexpected_eof else client.close)
        try:
            assert attempting.wait(5)
            assert not connected.wait(0.25)
        finally:
            release.set()
        closing.result(timeout=5)
        restarting.result(timeout=5)
        workers.submit(client.thread_resume, "thread-1", tools=[lookup]).result(timeout=5)
        assert called.wait(2)


@pytest.mark.parametrize("login", [False, True])
def test_close_wakes_all_notification_waiters(monkeypatch, login):
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()")
    )
    with ThreadPoolExecutor(max_workers=2) as workers, CodexClient(config) as client:
        if login:
            client.register_login_notifications("login")
            channel = client._router._login_notifications["login"]
        else:
            channel = client._router._global_notifications

        # Wait until both callers hold the same queue, including for login
        # notifications where close() also unregisters the queue.
        waiting = threading.Barrier(3)
        get = channel.get

        def read(*, block=True):
            waiting.wait(timeout=5)
            return get(block=block, timeout=5)

        monkeypatch.setattr(channel, "get", read)
        readers = [
            workers.submit(client.next_login_notification, "login")
            if login
            else workers.submit(client.next_notification)
            for _ in range(2)
        ]
        waiting.wait(timeout=5)
        client.close()
        errors = [reader.exception(timeout=2) for reader in readers]
        assert all(isinstance(error, TransportClosedError) for error in errors)
        assert errors[0] is not errors[1]


@pytest.mark.parametrize("late_request", ["", "item/fileChange/requestApproval", "item/tool/call"])
def test_restarting_with_inherited_pipes_isolates_old_reader(tmp_path, late_request):
    # The descendant keeps the original stdio pipes open beyond close()'s join.
    first = """
import subprocess, sys
sys.stdin.readline()
subprocess.Popen(
    [sys.executable, "-c", sys.argv[1], sys.argv[2]],
    stdin=sys.stdin, stdout=sys.stdout, stderr=sys.stderr,
)
sys.stdin.read()
"""
    descendant = """
import json, pathlib, sys, time
print(json.dumps({"method": "test/inherited"}), flush=True)
for _ in range(1000):
    if pathlib.Path("release").exists():
        break
    time.sleep(0.01)
print("stale stderr", file=sys.stderr, flush=True)
if sys.argv[1]:
    print(json.dumps({"id": 7, "method": sys.argv[1]}), flush=True)
"""
    second = """
import json, sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"method": "test/initializing"}), flush=True)
assert json.loads(sys.stdin.readline())["method"] == "test/continue"
print(json.dumps({"id": request["id"], "result": {"userAgent": "new"}}), flush=True)
sys.stdin.read()
"""
    approvals = []
    config = CodexConfig(
        cwd=str(tmp_path),
        launch_args_override=(sys.executable, "-c", first, descendant, late_request),
    )
    client = CodexClient(config, approval_handler=lambda method, _: approvals.append(method) or {})
    release = tmp_path / "release"
    with ThreadPoolExecutor(max_workers=3) as workers, client:
        try:
            old_request = workers.submit(client.initialize)
            assert workers.submit(client.next_notification).result(5).method == "test/inherited"
            reader, stderr = client._reader_thread, client._stderr_thread
            client.close()
            assert reader.is_alive()
            with pytest.raises(TransportClosedError):
                old_request.result(timeout=1)

            config.launch_args_override = (sys.executable, "-c", second)
            client.start()
            current = workers.submit(client.initialize)
            assert workers.submit(client.next_notification).result(5).method == "test/initializing"
            release.touch()
            reader.join(timeout=3)
            stderr.join(timeout=3)
            assert not reader.is_alive()
            assert not stderr.is_alive()
            client.notify("test/continue")
            assert current.result(timeout=3).userAgent == "new"
            assert not approvals
            assert "stale stderr" not in client._stderr_tail()
        finally:
            release.touch()


def test_client_reads_utf8_responses_after_invalid_stderr(monkeypatch: pytest.MonkeyPatch) -> None:
    # Simulate a Korean Windows default while keeping the real subprocess pipes.
    monkeypatch.setattr(subprocess, "Popen", partial(subprocess.Popen, encoding="cp949"))
    server = r"""
import json
import sys
request = json.loads(sys.stdin.buffer.readline())
# If the SDK stops draining stderr, the pipe fills before we can reply.
sys.stderr.buffer.write(b"\xff\n" + b"diagnostic\n" * 100_000)
reply = {"id": request["id"], "result": {"userAgent": request["params"]["clientInfo"]["name"]}}
sys.stdout.buffer.write(json.dumps(reply, ensure_ascii=False).encode("utf-8") + b"\n")
sys.stdin.buffer.readline()  # Wait for the initialized notification.
"""
    config = CodexConfig(
        client_name="테스트", launch_args_override=(sys.executable, "-u", "-c", server)
    )
    with ThreadPoolExecutor(max_workers=1) as executor, CodexClient(config) as client:
        assert executor.submit(client.initialize).result(timeout=10).userAgent == "테스트"


def test_client_rejects_invalid_utf8_on_stdout() -> None:
    server = r"""
import sys
sys.stdout.buffer.write(b'{"method":"warning","params":{"message":"\xff"}}\n')
"""
    config = CodexConfig(launch_args_override=(sys.executable, "-c", server))
    with CodexClient(config) as client, pytest.raises(UnicodeDecodeError):
        client.next_notification()


@pytest.mark.parametrize("code", [None, [], "invalid"])
def test_malformed_rpc_error_reaches_the_waiting_request(code) -> None:
    router = CodexClient()._router
    waiter = router.create_response_waiter("request", lambda value: value)
    router.route_response({"id": "request", "error": {"code": code}})

    error = waiter.exception(timeout=0)
    assert isinstance(error, CodexError)
    assert str(error) == "Malformed JSON-RPC error response"


@pytest.mark.parametrize("code", [-32602, "-32602"])
def test_rpc_error_code_selects_the_typed_exception(code) -> None:
    router = CodexClient()._router
    waiter = router.create_response_waiter("request", lambda value: value)
    router.route_response({"id": "request", "error": {"code": code, "message": "Bad input"}})

    error = waiter.exception(timeout=0)
    assert isinstance(error, InvalidParamsError)
    assert error.message == "Bad input"


def test_client_reader_routes_interleaved_turn_notifications_by_turn_id() -> None:
    """Reader-loop routing should preserve order within each interleaved turn stream."""
    client = CodexClient()
    client.register_turn_notifications("turn-1")
    client.register_turn_notifications("turn-2")

    messages: list[dict[str, object]] = [
        {
            "method": "item/agentMessage/delta",
            "params": {
                "delta": "one-a",
                "itemId": "item-1",
                "threadId": "thread-1",
                "turnId": "turn-1",
            },
        },
        {
            "method": "item/agentMessage/delta",
            "params": {
                "delta": "two-a",
                "itemId": "item-2",
                "threadId": "thread-1",
                "turnId": "turn-2",
            },
        },
        {
            "method": "item/agentMessage/delta",
            "params": {
                "delta": "one-b",
                "itemId": "item-3",
                "threadId": "thread-1",
                "turnId": "turn-1",
            },
        },
        {
            "method": "item/agentMessage/delta",
            "params": {
                "delta": "two-b",
                "itemId": "item-4",
                "threadId": "thread-1",
                "turnId": "turn-2",
            },
        },
    ]

    stdout = io.StringIO("".join(json.dumps(message) + "\n" for message in messages))
    client._reader_loop(stdout, client._router, client._tools)

    first_turn_events = [
        client.next_turn_notification("turn-1"),
        client.next_turn_notification("turn-1"),
    ]
    second_turn_events = [
        client.next_turn_notification("turn-2"),
        client.next_turn_notification("turn-2"),
    ]

    first_turn_deltas = [
        event.payload.delta
        for event in first_turn_events
        if isinstance(event.payload, AgentMessageDeltaNotification)
    ]
    second_turn_deltas = [
        event.payload.delta
        for event in second_turn_events
        if isinstance(event.payload, AgentMessageDeltaNotification)
    ]
    assert (first_turn_deltas, second_turn_deltas) == (
        ["one-a", "one-b"],
        ["two-a", "two-b"],
    )


def test_turn_notification_router_starts_at_explicit_registration() -> None:
    """Explicit registration receives events from when the caller attaches."""
    client = CodexClient()
    client.register_turn_notifications("turn-1")
    client._router.route_notification(
        client._coerce_notification(
            "item/agentMessage/delta",
            {
                "delta": "early",
                "itemId": "item-1",
                "threadId": "thread-1",
                "turnId": "turn-1",
            },
        )
    )

    event = client.next_turn_notification("turn-1")

    assert isinstance(event.payload, AgentMessageDeltaNotification)
    assert (event.method, event.payload.delta) == (
        "item/agentMessage/delta",
        "early",
    )


def test_turn_notification_router_clears_unregistered_turn_when_completed() -> None:
    """A completed unregistered turn should not leave a pending queue behind."""
    client = CodexClient()
    client._router.route_notification(
        client._coerce_notification(
            "item/agentMessage/delta",
            {
                "delta": "early",
                "itemId": "item-1",
                "threadId": "thread-1",
                "turnId": "turn-1",
            },
        )
    )
    client._router.route_notification(
        client._coerce_notification(
            "turn/completed",
            {
                "threadId": "thread-1",
                "turn": {"id": "turn-1", "items": [], "status": "completed"},
            },
        )
    )

    assert client._router._turn_states == {}


def test_turn_notification_router_routes_unknown_turn_notifications() -> None:
    """Unknown notifications should still route when their raw params carry a turn id."""
    client = CodexClient()
    client.register_turn_notifications("turn-1")
    client.register_turn_notifications("turn-2")

    client._router.route_notification(
        Notification(
            method="unknown/direct",
            payload=UnknownNotification(params={"turnId": "turn-1"}),
        )
    )
    client._router.route_notification(
        Notification(
            method="unknown/nested",
            payload=UnknownNotification(params={"turn": {"id": "turn-2"}}),
        )
    )

    first = client.next_turn_notification("turn-1")
    second = client.next_turn_notification("turn-2")

    assert [first.method, second.method] == ["unknown/direct", "unknown/nested"]
