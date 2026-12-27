import asyncio
import multiprocessing
import pickle
from concurrent.futures import ProcessPoolExecutor
from typing import TYPE_CHECKING
from unittest.mock import AsyncMock, Mock

import pytest
from app_server_harness import AppServerHarness
from pydantic import AliasPath, BaseModel, Field, RootModel, ValidationError, field_validator
from pydantic_core import PydanticCustomError

from openai_codex import (
    AsyncCodex,
    AsyncThread,
    Codex,
    OutputParseError,
    ParsedTurnResult,
    Thread,
    TurnResult,
    is_retryable_error,
)
from openai_codex._output import parse_turn_result
from openai_codex.types import TurnStatus


class Issue(BaseModel):
    line: int = Field(gt=0)
    suggestion: str | None = None


class Review(BaseModel):
    issues: list[Issue] = Field(alias="findings")


if TYPE_CHECKING:
    from typing_extensions import assert_type

    async def check_run_types(thread: Thread, async_thread: AsyncThread) -> None:
        def repair(text: str, error: ValueError | RecursionError) -> str:
            return text.strip()

        try:
            result = thread.run("Review", output_type=Review)
        except OutputParseError as exc:
            result = exc.repair(Review, repair)
        assert_type(result, ParsedTurnResult[Review])
        assert_type(result.parsed, Review)
        try:
            async_result = await async_thread.run("Review", output_type=Review)
        except OutputParseError as exc:
            async_result = exc.repair(Review, repair)
        assert_type(async_result, ParsedTurnResult[Review])
        assert_type(async_result.parsed, Review)
        assert_type(thread.run("Review"), TurnResult)
        assert_type(await async_thread.run("Review", output_schema={}), TurnResult)


@pytest.mark.parametrize("use_async", [False, True])
def test_structured_output_across_app_server(tmp_path, use_async):
    raw = '{ "issues": [{"line": 3, "suggestion": null}] }'
    with AppServerHarness(tmp_path) as harness:
        harness.responses.enqueue_assistant_message(raw)

        async def run_async():
            async with AsyncCodex(config=harness.app_server_config()) as codex:
                thread = await codex.thread_start()
                return await thread.run("Review", output_type=Review)

        if use_async:
            result = asyncio.run(run_async())
        else:
            with Codex(config=harness.app_server_config()) as codex:
                result = codex.thread_start().run("Review", output_type=Review)

        request = harness.responses.single_request().body_json()

    assert isinstance(result, TurnResult)
    assert result.parsed == Review(findings=[Issue(line=3)])
    assert result.final_response == raw
    assert result.items and result.usage is not None
    assert request["text"]["format"]["strict"] is True
    schema = request["text"]["format"]["schema"]
    assert schema["additionalProperties"] is False
    assert schema["required"] == ["issues"]
    assert schema["properties"]["issues"]["items"] == {"$ref": "#/$defs/Issue"}
    issue = schema["$defs"]["Issue"]
    assert issue["additionalProperties"] is False
    assert issue["required"] == ["line", "suggestion"]
    assert issue["properties"]["suggestion"]["anyOf"] == [{"type": "string"}, {"type": "null"}]
    assert "default" not in issue["properties"]["suggestion"]


@pytest.fixture(params=[Thread, AsyncThread])
def run(request, monkeypatch):
    """Capture each turn start and let tests control how collection ends."""
    use_async = request.param is AsyncThread
    mock = AsyncMock if use_async else Mock
    turn = mock()
    monkeypatch.setattr(request.param, "turn", turn)
    thread = request.param(Mock(), "thread")

    def invoke(**kwargs):
        result = thread.run("Review", **kwargs)
        return asyncio.run(result) if use_async else result

    return invoke, turn


def test_annotated_reference_with_path_alias(run):
    class Report(BaseModel):
        issue: Issue = Field(description="First finding", validation_alias=AliasPath("issues", 0))

    invoke, turn = run
    raw = '{"issue":{"line":3}}'
    turn.return_value.run.return_value = TurnResult(
        "id", TurnStatus.completed, None, 1, 2, 1, raw, [], None
    )
    assert invoke(output_type=Report).parsed.issue == Issue(line=3)
    field = turn.call_args.kwargs["output_schema"]["properties"]["issue"]
    assert field == {"description": "First finding", "anyOf": [{"$ref": "#/$defs/Issue"}]}


def test_overlapping_aliases_cannot_supply_two_fields_from_one_key(run):
    class Pair(BaseModel):
        a: int = Field(alias="b")
        b: int = Field(alias="c")

    invoke, turn = run
    turn.return_value.run.return_value = TurnResult(
        "id", TurnStatus.completed, None, 1, 2, 1, '{"b":2}', [], None
    )
    with pytest.raises(OutputParseError):
        invoke(output_type=Pair)
    assert turn.call_args.kwargs["output_schema"]["required"] == ["a", "b"]


@pytest.mark.parametrize("literal", ["NaN", "Infinity", "-Infinity"])
def test_non_json_numbers_are_rejected(run, literal):
    class Score(BaseModel):
        score: float

    invoke, turn = run
    raw = '{"score":' + literal + "}"
    turn.return_value.run.return_value = TurnResult(
        "id", TurnStatus.completed, None, 1, 2, 1, raw, [], None
    )
    with pytest.raises(OutputParseError) as caught:
        invoke(output_type=Score)
    assert caught.value.result.final_response == raw
    with pytest.raises(OutputParseError, match="exhausted"):
        caught.value.repair(Score, lambda text, _: text)
    turn.assert_called_once()


def test_nested_root_models_produce_a_strict_object(run):
    invoke, turn = run
    raw = '{"line":3,"suggestion":null}'
    turn.return_value.run.return_value = TurnResult(
        "id", TurnStatus.completed, None, 1, 2, 1, raw, [], None
    )

    result = invoke(output_type=RootModel[RootModel[Issue]])

    assert result.parsed.root.root == Issue(line=3)
    schema = turn.call_args.kwargs["output_schema"]
    assert schema["type"] == "object"
    assert schema["required"] == ["line", "suggestion"]
    assert schema["additionalProperties"] is False


def test_recursive_schema_keeps_nested_references(run):
    class Node(BaseModel):
        children: list["Node"]

    invoke, turn = run
    raw = '{"children":[{"children":[]}]}'
    turn.return_value.run.return_value = TurnResult(
        "id", TurnStatus.completed, None, 1, 2, 1, raw, [], None
    )
    assert invoke(output_type=Node).parsed == Node(children=[Node(children=[])])
    schema = turn.call_args.kwargs["output_schema"]
    assert schema["type"] == "object"
    assert schema["properties"]["children"]["items"] == {"$ref": "#/$defs/Node"}
    assert schema["$defs"]["Node"]["additionalProperties"] is False


@pytest.mark.parametrize("schema", [None, {}, {"type": "object"}])
def test_untyped_run_preserves_schema_and_plain_result(run, schema):
    invoke, turn = run
    original = TurnResult("id", TurnStatus.completed, None, 1, 2, 1, "plain text", [], None)
    turn.return_value.run.return_value = original
    assert invoke(output_schema=schema) is original
    assert turn.call_args.kwargs["output_schema"] is schema


def test_invalid_output_options_fail_before_start(run):
    invoke, turn = run
    with pytest.raises(ValueError, match="output_type and output_schema"):
        invoke(output_type=Review, output_schema={})
    with pytest.raises(TypeError, match="BaseModel"):
        invoke(output_type=Review(findings=[]))
    with pytest.raises(TypeError, match="BaseModel"):
        invoke(output_type=BaseModel)
    with pytest.raises(ValueError, match="object at the root"):
        invoke(output_type=RootModel[list[int]])
    with pytest.raises(ValueError, match="object at the root"):
        invoke(output_type=RootModel[RootModel[list[int]]])
    with pytest.raises(ValueError, match="fixed fields"):
        invoke(output_type=RootModel[dict[str, str]])

    class First(RootModel["Second"]):
        pass

    class Second(RootModel[First]):
        pass

    First.model_rebuild()
    with pytest.raises(ValueError, match="circular reference"):
        invoke(output_type=First)

    class EmptyTuple(BaseModel):
        value: tuple[()]

    with pytest.raises(ValueError, match="concrete type"):
        invoke(output_type=EmptyTuple)
    turn.assert_not_called()


@pytest.mark.parametrize(
    "text",
    [
        "invalid",
        "",
        "{}",
        '{"issues":[{"line":"3"}]}',
        '{"issues":[{"line":0}]}',
        '{"issues":[],"extra":true}',
    ],
)
def test_bad_reply_preserves_result_without_retry(run, text):
    invoke, turn = run
    original = TurnResult("id", TurnStatus.completed, None, 1, 2, 1, text, [], None)
    turn.return_value.run.return_value = original
    with pytest.raises(OutputParseError) as caught:
        invoke(output_type=Review)
    assert caught.value.result is original
    assert isinstance(caught.value.validation_error, ValueError)
    assert not is_retryable_error(caught.value)
    turn.assert_called_once()
    turn.return_value.run.assert_called_once()


def test_repair_uses_original_model_once(run):
    invoke, turn = run
    raw = '{"issues":[{"line":"3"}]}'
    original = TurnResult("id", TurnStatus.completed, None, 1, 2, 1, raw, [], None)
    turn.return_value.run.return_value = original
    with pytest.raises(OutputParseError) as caught:
        invoke(output_type=Review)
    error = caught.value

    def fix(text, validation_error):
        assert text == raw
        assert validation_error is error.validation_error
        with pytest.raises(OutputParseError, match="exhausted"):
            error.repair(Review, lambda *_: pytest.fail("reentered repair"))
        return text.replace('"3"', "3")

    with pytest.raises(ValueError, match="same output_type"):
        error.repair(Issue, fix)
    result = error.repair(Review, fix)
    assert result.parsed == Review(findings=[Issue(line=3)])
    assert result.final_response == raw
    assert result.items is original.items
    assert error.result is original
    with pytest.raises(OutputParseError, match="exhausted"):
        error.repair(Review, fix)
    turn.assert_called_once()
    turn.return_value.run.assert_called_once()


@pytest.mark.parametrize(
    "replacement",
    [
        "malformed",
        '{"issues":[{"line":"3"}]}',
        '{"issues":[],"extra":true}',
        '{"findings":[]}',
        b'{"issues":[]}',
        RuntimeError("sensitive callback details"),
    ],
)
def test_failed_repair_preserves_both_errors_and_stops(run, replacement):
    invoke, turn = run
    raw = "sensitive invalid JSON"
    original = TurnResult("id", TurnStatus.completed, None, 1, 2, 1, raw, [], None)
    turn.return_value.run.return_value = original
    with pytest.raises(OutputParseError) as caught:
        invoke(output_type=Review)
    callback = Mock(return_value=replacement)
    if isinstance(replacement, Exception):
        callback.side_effect = replacement
    with pytest.raises(OutputParseError, match="exhausted") as failed:
        caught.value.repair(Review, callback)
    error = failed.value
    assert error.result is original
    assert error.validation_error is caught.value.validation_error
    assert "sensitive" not in str(error)
    assert not is_retryable_error(error)
    if isinstance(replacement, Exception):
        assert error.repair_error is replacement
    else:
        assert isinstance(error.repair_error, (ValueError, TypeError))
    restored = pickle.loads(pickle.dumps(error))
    assert restored.result == original
    assert str(restored.validation_error) == str(error.validation_error)
    assert restored.repair_error is None
    for exc in (caught.value, error, restored):
        with pytest.raises(OutputParseError, match="exhausted"):
            exc.repair(Review, callback)
    callback.assert_called_once_with(raw, caught.value.validation_error)
    turn.assert_called_once()
    turn.return_value.run.assert_called_once()


def test_output_parse_error_leaves_process_pool_usable():
    invalid = TurnResult("id", TurnStatus.completed, None, 1, 2, 1, '{"issues":5}', [], None)
    valid = TurnResult("id2", TurnStatus.completed, None, 1, 2, 1, '{"issues":[]}', [], None)
    with ProcessPoolExecutor(
        max_workers=1, mp_context=multiprocessing.get_context("spawn")
    ) as pool:
        with pytest.raises(OutputParseError) as caught:
            pool.submit(parse_turn_result, invalid, Review).result()
        assert caught.value.result == invalid
        assert isinstance(caught.value.validation_error, ValueError)
        callback = Mock()
        with pytest.raises(OutputParseError) as restored:
            caught.value.repair(Review, callback)
        assert restored.value is caught.value
        callback.assert_not_called()
        assert pool.submit(parse_turn_result, valid, Review).result().parsed == Review(findings=[])


def test_output_parse_error_survives_pickling_with_custom_validation_error(run):
    class Score(BaseModel):
        score: int

        @field_validator("score")
        @classmethod
        def check_score(cls, score: int) -> int:
            if score < 0:
                raise PydanticCustomError("negative_score", "Score must be nonnegative")
            return score

    invoke, turn = run
    original = TurnResult("id", TurnStatus.completed, None, 1, 2, 1, '{"score":-1}', [], None)
    turn.return_value.run.return_value = original
    with pytest.raises(OutputParseError) as caught:
        invoke(output_type=Score)

    error = caught.value
    restored = pickle.loads(pickle.dumps(error))
    assert isinstance(error.validation_error, ValidationError)
    assert isinstance(restored, OutputParseError)
    assert str(restored) == str(error)
    assert restored.result == original
    assert isinstance(restored.validation_error, ValueError)
    assert str(restored.validation_error) == str(error.validation_error)


@pytest.mark.parametrize(
    ("status", "text", "message"),
    [
        (TurnStatus.completed, None, "without a final response"),
        (TurnStatus.interrupted, '{"issues":[]}', "interrupted"),
    ],
)
def test_no_output_or_interrupted_turn_skips_parsing(run, status, text, message):
    invoke, turn = run
    original = TurnResult("id", status, None, 1, 2, 1, text, [], None)
    turn.return_value.run.return_value = original
    with pytest.raises(OutputParseError, match=message) as caught:
        invoke(output_type=Review)
    assert caught.value.result is original
    assert caught.value.validation_error is None
    callback = Mock()
    with pytest.raises(OutputParseError, match=message):
        caught.value.repair(Review, callback)
    callback.assert_not_called()
    restored = pickle.loads(pickle.dumps(caught.value))
    assert restored.result == original
    assert restored.validation_error is None
    turn.assert_called_once()


@pytest.mark.parametrize("error", [RuntimeError("turn failed"), asyncio.CancelledError()])
def test_turn_failure_or_cancellation_propagates(run, error):
    invoke, turn = run
    turn.return_value.run.side_effect = error
    with pytest.raises(type(error)) as caught:
        invoke(output_type=Review)
    assert caught.value is error
    turn.assert_called_once()
