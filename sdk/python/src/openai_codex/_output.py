"""Pydantic structured output for collected turns."""

import json
from collections.abc import Callable
from dataclasses import dataclass, fields
from typing import Any, Generic, NoReturn, TypeVar

from pydantic import BaseModel

from ._run import TurnResult
from .errors import CodexError
from .generated.v2_all import TurnStatus
from .models import JsonObject

OutputT = TypeVar("OutputT", bound=BaseModel)


@dataclass(slots=True, kw_only=True)
class ParsedTurnResult(TurnResult, Generic[OutputT]):
    """A completed turn with its original text and validated output."""

    parsed: OutputT


class OutputParseError(CodexError):
    """A typed run ended without a usable response. Inspect result for the original turn."""

    def __init__(
        self,
        message: str,
        result: TurnResult,
        validation_error: ValueError | RecursionError | None = None,
        *,
        output_type: type[BaseModel] | None = None,
        repair_error: Exception | None = None,
    ) -> None:
        super().__init__(message)
        self.result = result
        self.validation_error = validation_error
        self.repair_error = repair_error
        self._output_type = output_type
        self._repair_attempted = False

    def repair(
        self,
        output_type: type[OutputT],
        callback: Callable[[str, ValueError | RecursionError], str],
    ) -> ParsedTurnResult[OutputT]:
        """Validate one replacement JSON string without running another turn.

        Pass the same model class as run(). The callback receives the original
        text and validation error. Missing or interrupted output cannot be repaired.
        """
        text = self.result.final_response
        if self._output_type is None or self.validation_error is None or text is None:
            raise self from None
        if output_type is not self._output_type:
            raise ValueError("Repair requires the same output_type passed to run()")
        if self._repair_attempted:
            raise OutputParseError(
                "Output repair exhausted after one attempt", self.result, self.validation_error
            ) from None

        # Consume the attempt before calling user code, including on reentry.
        self._repair_attempted = True
        try:
            replacement = callback(text, self.validation_error)
            if not isinstance(replacement, str):
                raise TypeError("The repair callback must return a JSON string")
            return _parse_response(self.result, output_type, replacement)
        except Exception as exc:
            raise OutputParseError(
                "Output repair exhausted after one attempt",
                self.result,
                self.validation_error,
                repair_error=exc,
            ) from None

    def __reduce__(
        self,
    ) -> tuple[type["OutputParseError"], tuple[str, TurnResult, ValueError | None]]:
        # Process pools reconstruct exceptions from their constructor arguments.
        # Pydantic cannot always unpickle custom validation errors.
        error = self.validation_error
        diagnostic = ValueError(str(error)) if error is not None else None
        return type(self), (str(self), self.result, diagnostic)


def _strict_schema(schema: dict[str, Any]) -> None:
    """Normalize Pydantic's validation schema for the strict Responses format."""
    schema.pop("default", None)
    for keyword in ("oneOf", "allOf", "prefixItems", "patternProperties", "uniqueItems"):
        if keyword in schema:
            raise ValueError(f"output_type uses unsupported JSON Schema keyword {keyword!r}")

    # A strict $ref must stand alone. Keep field annotations such as
    # descriptions on the enclosing schema without expanding recursive types.
    if "$ref" in schema and len(schema) > 1:
        schema["anyOf"] = [{"$ref": schema.pop("$ref")}]

    if schema.get("type") == "object":
        properties = schema.get("properties")
        if properties is None or schema.get("additionalProperties", False) is not False:
            raise ValueError("output_type requires objects with fixed fields and no extra keys")
        schema["additionalProperties"] = False
        schema["required"] = list(properties)
        for field in properties.values():
            _strict_schema(field)
    elif schema.get("type") == "array":
        _strict_schema(schema.get("items", {}))
    elif not any(key in schema for key in ("type", "$ref", "anyOf")):
        raise ValueError("output_type requires a concrete type for each field")

    for definition in schema.get("$defs", {}).values():
        _strict_schema(definition)
    for option in schema.get("anyOf", []):
        _strict_schema(option)


def output_schema_for_run(
    output_schema: JsonObject | None, output_type: type[BaseModel] | None
) -> JsonObject | None:
    if output_type is None:
        return output_schema
    if output_schema is not None:
        raise ValueError("output_type and output_schema are mutually exclusive")
    if (
        not isinstance(output_type, type)
        or not issubclass(output_type, BaseModel)
        or output_type is BaseModel
    ):
        raise TypeError("output_type must be a Pydantic BaseModel subclass")

    # Use one key per field, even when one field's alias is another's name.
    schema = output_type.model_json_schema(by_alias=False)
    # Recursive models and nested RootModels can point through several definitions.
    # Follow only the root chain so nested references stay intact.
    seen: set[str] = set()
    while isinstance(ref := schema.get("$ref"), str) and ref.startswith("#/$defs/"):
        if ref in seen:
            raise ValueError("output_type has a circular reference at the root of its JSON schema")
        seen.add(ref)
        definition = schema["$defs"][ref.removeprefix("#/$defs/")]
        del schema["$ref"]
        schema = {**definition, **schema}
    if schema.get("type") != "object" or "anyOf" in schema:
        raise ValueError("output_type must have an object at the root of its JSON schema")
    _strict_schema(schema)
    return schema


def _reject_non_json_number(value: str) -> NoReturn:
    raise ValueError(f"Invalid JSON number {value}")


def parse_turn_result(result: TurnResult, output_type: type[OutputT]) -> ParsedTurnResult[OutputT]:
    if result.status != TurnStatus.completed:
        raise OutputParseError(
            f"Cannot parse output with turn status {result.status.value}", result
        )
    if result.final_response is None:
        raise OutputParseError("Turn completed without a final response", result)

    try:
        return _parse_response(result, output_type, result.final_response)
    except (ValueError, RecursionError) as exc:
        # ValidationError can include sensitive response text in its traceback.
        raise OutputParseError(
            "Final response did not match output_type", result, exc, output_type=output_type
        ) from None


def _parse_response(
    result: TurnResult, output_type: type[OutputT], text: str
) -> ParsedTurnResult[OutputT]:
    # Pydantic accepts nonstandard numeric literals even in strict mode.
    # Check JSON syntax first, then retain JSON-mode validation for dates, etc.
    json.loads(text, parse_constant=_reject_non_json_number)
    parsed = output_type.model_validate_json(
        text, strict=True, extra="forbid", by_alias=False, by_name=True
    )
    return ParsedTurnResult(
        **{field.name: getattr(result, field.name) for field in fields(TurnResult)},
        parsed=parsed,
    )
