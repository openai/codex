from __future__ import annotations

import ast
import json
import os
import runpy
import shutil
import subprocess
import sys
from pathlib import Path
from typing import get_args, get_type_hints

import pytest
from pydantic import ValidationError

ROOT = Path(__file__).resolve().parents[1]
SCHEMA_DIR = ROOT.parents[1] / "codex-rs/app-server-protocol/schema/json"
V2_BUNDLE = SCHEMA_DIR / "codex_app_server_protocol.v2.schemas.json"
GENERATED_TARGETS = [
    Path("src/openai_codex/generated/notification_registry.py"),
    Path("src/openai_codex/generated/v2_all.py"),
    Path("src/openai_codex/api.py"),
]

# Bazel passes the two generated directories to this module as runfiles.
if __name__ == "__main__":
    os.environ["CODEX_SDK_EXPORTS"], os.environ["CODEX_SDK_SCHEMA"] = sys.argv[1:3]
    raise SystemExit(
        pytest.main(["--noconftest", "-p", "no:cacheprovider", __file__, *sys.argv[3:]])
    )

GENERATED_SDK = None
if "CODEX_SDK_EXPORTS" in os.environ:
    from python.runfiles import Runfiles

    # Keep the SDK root in the runfiles tree when source files are symlinks.
    ROOT = Path(__file__).absolute().parents[1]
    runfiles = Runfiles.CreateOrRaise()
    GENERATED_SDK = Path(runfiles.Rlocation(os.environ["CODEX_SDK_EXPORTS"]))
    SCHEMA_DIR = Path(runfiles.Rlocation(os.environ["CODEX_SDK_SCHEMA"])) / "json"
    V2_BUNDLE = SCHEMA_DIR / V2_BUNDLE.name

requires_repository = pytest.mark.skipif(
    GENERATED_SDK is not None, reason="The repository schema refresh script runs outside Bazel."
)


def _regenerate_sdk(tmp_path: Path, format_output: bool) -> Path:
    sdk = tmp_path / "sdk" / "python"
    sdk.mkdir(parents=True)
    for directory in ("src", "scripts"):
        shutil.copytree(
            ROOT / directory, sdk / directory, ignore=shutil.ignore_patterns("__pycache__")
        )
    for name in ("pyproject.toml", "release_version.py"):
        shutil.copyfile(ROOT / name, sdk / name)

    env = os.environ.copy()
    python_bin = str(Path(sys.executable).parent)
    env["PATH"] = f"{python_bin}{os.pathsep}{env.get('PATH', '')}"

    command = [
        sys.executable,
        "scripts/update_sdk_artifacts.py",
        "generate-types",
        "--schema-dir",
        str(SCHEMA_DIR),
    ]
    if not format_output:
        command.append("--no-format")
    subprocess.run(
        command,
        cwd=sdk,
        check=True,
        env=env,
    )

    return sdk


@pytest.mark.parametrize("format_output", [False] if GENERATED_SDK is not None else [True, False])
def test_generated_files_are_up_to_date(tmp_path, format_output):
    """Both generation modes preserve the reviewed API, with optional formatting."""
    checked_in = {path: (ROOT / path).read_bytes() for path in GENERATED_TARGETS}
    sdk = GENERATED_SDK or _regenerate_sdk(tmp_path, format_output)
    for path, expected in checked_in.items():
        actual = (sdk / path).read_bytes()
        # Keep pytest from diffing large single-line AST dumps on a mismatch.
        if format_output:
            matches = expected == actual
        else:
            matches = ast.dump(ast.parse(expected)) == ast.dump(ast.parse(actual))
        assert matches, f"Regeneration changed {path}"


@requires_repository
@pytest.mark.parametrize("mode", ["repository", "scratch", "experimental"])
def test_schema_refresh_only_updates_python_for_repository_schemas(monkeypatch, tmp_path, mode):
    script = ROOT.parents[1] / "codex-rs/app-server-protocol/scripts/write_schema_fixtures.py"
    arguments = {
        "repository": [],
        "scratch": ["--schema-root", str(tmp_path / "schema")],
        "experimental": ["--experimental"],
    }[mode]
    calls = []
    monkeypatch.setattr(sys, "argv", [str(script), *arguments])
    monkeypatch.setattr(subprocess, "run", lambda args, **kwargs: calls.append((args, kwargs)))

    runpy.run_path(str(script), run_name="__main__")

    assert [args[0] for args, _kwargs in calls] == (
        ["cargo", sys.executable] if mode == "repository" else ["cargo"]
    )
    assert all(kwargs["check"] for _args, kwargs in calls)
    if mode == "repository":
        runner = ROOT.parents[1] / "codex-rs/scripts/run_locked_python_tool.py"
        assert calls[1][0][1] == str(runner)
        assert calls[1][0][-3:] == [
            "generate-types",
            "--schema-dir",
            str(SCHEMA_DIR),
        ]


@requires_repository
def test_schema_generation_failure_does_not_update_python(monkeypatch):
    script = ROOT.parents[1] / "codex-rs/app-server-protocol/scripts/write_schema_fixtures.py"
    calls = []

    def fail(args, **_kwargs):
        calls.append(args[0])
        raise subprocess.CalledProcessError(1, args)

    monkeypatch.setattr(sys, "argv", [str(script)])
    monkeypatch.setattr(subprocess, "run", fail)
    with pytest.raises(subprocess.CalledProcessError):
        runpy.run_path(str(script), run_name="__main__")
    assert calls == ["cargo"]


def test_generated_models_cover_v2_wire_fields():
    """Regeneration can be reproducible even when it silently drops fields."""
    from openai_codex.generated import v2_all

    definitions = json.loads(V2_BUNDLE.read_bytes())["definitions"]
    for name, schema in definitions.items():
        # Tagged unions expose their fields on the variants under .root.
        if "properties" not in schema or "oneOf" in schema:
            continue
        model = getattr(v2_all, name)
        wire_names = {field.alias or key for key, field in model.model_fields.items()}
        missing = schema["properties"].keys() - wire_names
        assert not missing, f"{name} is missing wire fields {missing}"


def test_v2_notifications_dispatch_to_their_declared_payload_models():
    from openai_codex.generated import v2_all
    from openai_codex.generated.notification_registry import NOTIFICATION_MODELS
    from openai_codex.models import Notification

    definitions = json.loads(V2_BUNDLE.read_bytes())["definitions"]
    payload_types = get_args(get_type_hints(Notification)["payload"])
    for variant in definitions["ServerNotification"]["oneOf"]:
        properties = variant["properties"]
        (method,) = properties["method"]["enum"]
        payload = properties["params"]["$ref"].removeprefix("#/definitions/")
        model = NOTIFICATION_MODELS[method]
        assert model is getattr(v2_all, payload), method
        assert model in payload_types, method


@pytest.mark.parametrize("classification", ["futureError", {"futureError": {"code": 42}}])
def test_turn_errors_preserve_unknown_classifications(classification):
    from openai_codex.generated.v2_all import TurnError

    wire = {"message": "Turn failed", "codexErrorInfo": classification}
    error = TurnError.model_validate(wire)
    assert error.model_dump(mode="json", by_alias=True, exclude_unset=True) == wire


@pytest.mark.parametrize(
    "payload",
    [
        {"type": "modelProviderNotConfigured", "modelProvider": "old-provider"},
        {
            "type": "modelProviderMismatch",
            "modelProvider": "old-provider",
            "currentModelProvider": "current-provider",
        },
        {
            "type": "modelProviderPolicyConflict",
            "modelProvider": "old-provider",
            "requiredModelProvider": "required-provider",
        },
    ],
)
def test_model_provider_errors_round_trip_wire_names(payload):
    from openai_codex.generated.v2_all import ModelProviderError

    error = ModelProviderError.model_validate(payload)
    assert error.model_dump(by_alias=True) == payload


@pytest.mark.parametrize(
    "payload",
    [
        {"type": "turnStarted", "position": 1, "turnId": "t1", "startedAt": 10},
        {
            "type": "turnCompleted",
            "position": 4,
            "turnId": "t1",
            "status": "completed",
            "error": None,
            "startedAt": 10,
            "completedAt": 11,
            "durationMs": 950,
        },
    ],
)
def test_timeline_turn_boundaries_round_trip_wire_names(payload):
    from openai_codex.generated.v2_all import ThreadTimelineEntry

    entry = ThreadTimelineEntry.model_validate(payload)
    assert entry.model_dump(mode="json", by_alias=True) == payload


@pytest.mark.parametrize(
    "receipt",
    [
        {"type": "turnInputAccepted", "handoffId": "h1", "turnId": "t1", "mode": "start"},
        {"type": "sessionInputSaved", "reason": "sessionEnd"},
    ],
)
def test_realtime_input_receipts_round_trip_wire_names(receipt):
    from openai_codex.generated.v2_all import ThreadRealtimeItem

    payload = {
        "id": "r1",
        "realtimeSessionId": "s1",
        "inputItemId": "i1",
        "sourceEventIds": ["e1"],
        "input": "hello",
        **receipt,
    }
    item = ThreadRealtimeItem.model_validate(payload)
    assert item.model_dump(mode="json", by_alias=True, exclude_unset=True) == payload


def test_answer_display_is_read_in_thread_history_and_notifications():
    from openai_codex.generated.v2_all import ItemCompletedNotification, ThreadItemsListResponse

    display = {
        "version": 1,
        "mode": "show",
        "trustedContacts": "check",
        "annotation": {"kind": "wellbeingHelpline", "subject": "answer"},
    }
    item = {
        "id": "a",
        "type": "agentMessage",
        "text": "answer",
        "moderation": {"moderated": True, "display": {**display, "additionalV1Field": True}},
    }
    history = ThreadItemsListResponse.model_validate({"data": [{"turnId": "u", "item": item}]})
    event = ItemCompletedNotification.model_validate(
        {"threadId": "t", "turnId": "u", "completedAtMs": 1, "item": item}
    )
    for envelope in (history.data[0].item, event.item):
        assert (
            envelope.root.moderation.display.model_dump(
                mode="json", by_alias=True, exclude_none=True
            )
            == display
        )
    item["moderation"] = {"moderated": False, "display": {"version": 2, "mode": "new"}}
    moderated = ItemCompletedNotification.model_validate(
        {"threadId": "t", "turnId": "u", "completedAtMs": 1, "item": item}
    ).item.root.moderation
    assert moderated.moderated is True
    assert moderated.display is None


def test_compact_feature_rows_preserve_stage_and_wire_shape():
    from openai_codex.generated.v2_all import ExperimentalFeatureListResponse

    feature = {"name": "x", "stage": "stable", "enabled": True, "defaultEnabled": False}
    full = ExperimentalFeatureListResponse.model_validate({"data": [feature]})
    payload = {"data": [], "states": [["x", "stable", True, False], feature]}
    compact = ExperimentalFeatureListResponse.model_validate(payload)
    assert compact.states is not None
    row, record = compact.states
    assert row.root.root[1] is record.root.stage is full.data[0].stage
    assert compact.model_dump(mode="json", by_alias=True, exclude_unset=True) == payload


def test_python_codegen_schema_annotation_adds_stable_variant_titles() -> None:
    """Schema annotations should give generated protocol classes stable names."""
    from runtime_helpers import _load_update_script_module

    script = _load_update_script_module()
    schema = json.loads(V2_BUNDLE.read_bytes())
    script._annotate_schema(schema)
    definitions = schema["definitions"]

    server_notification_titles = {
        variant.get("title")
        for variant in definitions["ServerNotification"]["oneOf"]
        if isinstance(variant, dict)
    }
    assert "ErrorServerNotification" in server_notification_titles
    assert "ThreadStartedServerNotification" in server_notification_titles
    assert "ErrorNotification" not in server_notification_titles
    assert "Thread/startedNotification" not in server_notification_titles

    ask_for_approval_titles = [
        variant.get("title") for variant in definitions["AskForApproval"]["oneOf"]
    ]
    assert ask_for_approval_titles == [
        "AskForApprovalValue",
        "GranularAskForApproval",
    ]

    from openai_codex.generated.v2_all import ReasoningSummary

    reasoning_values, disabled = definitions["ReasoningSummary"]["oneOf"]
    assert reasoning_values["title"] == "ReasoningSummaryValue"
    assert disabled["enum"] == ["none"]
    assert ReasoningSummary.model_validate("none").root == "none"


def test_generated_chatgpt_account_email_is_required_nullable() -> None:
    from openai_codex.generated.v2_all import ChatgptAccount

    account = ChatgptAccount.model_validate({"email": None, "planType": "pro", "type": "chatgpt"})
    assert account.email is None
    assert ChatgptAccount.model_fields["email"].is_required()

    with pytest.raises(ValidationError):
        ChatgptAccount.model_validate({"planType": "pro", "type": "chatgpt"})


@pytest.mark.parametrize("link_id", ["link_calendar", None])
def test_generated_resource_read_target_requires_explicit_account(link_id: str | None) -> None:
    from openai_codex.generated.v2_all import McpResourceReadTarget

    payload = {"connectorId": "calendar", "linkId": link_id}
    target = McpResourceReadTarget.model_validate(payload)
    assert target.model_dump(by_alias=True) == payload

    with pytest.raises(ValidationError):
        McpResourceReadTarget.model_validate({"connectorId": "calendar"})


def test_generated_inline_image_class_names_remain_stable() -> None:
    """Keep the existing Python class names when image references expand."""
    from openai_codex.generated.v2_all import (
        ImageUserInput,
        InputImageContentItem,
        InputImageFunctionCallOutputContentItem,
    )

    assert ImageUserInput.__name__ == "ImageUserInput"
    assert InputImageContentItem.__name__ == "InputImageContentItem"
    assert (
        InputImageFunctionCallOutputContentItem.__name__
        == "InputImageFunctionCallOutputContentItem"
    )


def test_generated_audio_inputs_preserve_inline_and_file_shapes() -> None:
    """Existing audio imports still work, and file references round-trip through the unions."""
    from openai_codex.generated.v2_all import (
        AudioUserInput,
        ContentItem,
        FileIdUserInput1,
        InputAudioContentItem,
        InputAudioFunctionCallOutputContentItem,
        UserInput,
    )

    audio_url = "data:audio/wav;base64,YXVkaW8="
    for model, wire in [
        (InputAudioFunctionCallOutputContentItem, {"type": "input_audio", "audio_url": audio_url}),
        (AudioUserInput, {"type": "audio", "url": audio_url}),
        (InputAudioContentItem, {"type": "input_audio", "audio_url": audio_url}),
        (UserInput, {"type": "audio", "fileId": "file_audio"}),
        (FileIdUserInput1, {"type": "audio", "fileId": "file_audio"}),
        (ContentItem, {"type": "input_audio", "file_id": "file_audio"}),
    ]:
        audio = model.model_validate(wire)
        assert audio.model_dump(by_alias=True, exclude_unset=True, mode="json") == wire


def test_generated_image_generation_thread_item_alias_remains_available() -> None:
    """Existing SDK callers can still construct and validate inline image-generation items."""
    from openai_codex.generated.v2_all import (
        ImageGenerationThreadItem,
        ResultThreadItem,
    )

    item = ImageGenerationThreadItem.model_validate(
        {
            "failure": None,
            "id": "image_1",
            "result": "aW1hZ2U=",
            "revisedPrompt": None,
            "savedPath": None,
            "status": "completed",
            "transparentBackground": None,
            "type": "imageGeneration",
        }
    )

    assert ImageGenerationThreadItem is ResultThreadItem
    assert isinstance(item, ResultThreadItem)
