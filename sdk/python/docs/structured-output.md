# Validate structured output

Use a schema when your program needs fields it can check. This example
turns a Python code review into a summary and a list of issues.

[Install the SDK and sign in](getting-started.md). The SDK installs
Pydantic. Choose one of these approaches.

| Option          | Where it works                                                                                                           | What your app receives                                                                           |
| --------------- | ------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------ |
| `output_schema` | `run()` and `turn()`, including in 0.180.0                                                                               | JSON text. Your app parses and validates it.                                                     |
| `output_type`   | `run()` in the [source checkout](getting-started.md#developing-from-this-repository). Version 0.180.0 lacks this option. | A validated Pydantic object in `result.parsed` and the original text in `result.final_response`. |

## Request JSON and check the reply

Save this as `review.py`. The same Pydantic class defines the JSON Schema
sent to Codex and validates the text that comes back.

```python
from pydantic import BaseModel, ConfigDict

from openai_codex import ApprovalMode, Codex, Sandbox
from openai_codex.types import TurnStatus


class Review(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    summary: str
    issues: list[str]


def parse_review(text: str | None) -> Review:
    if text is None:
        raise ValueError("Codex returned no review")
    return Review.model_validate_json(text)


def main() -> None:
    with Codex() as codex:
        thread = codex.thread_start(
            sandbox=Sandbox.read_only,
            approval_mode=ApprovalMode.deny_all,
        )
        result = thread.run(
            "Review this function for edge cases: def first(items): return items[0]",
            output_schema=Review.model_json_schema(),
        )
        if result.status != TurnStatus.completed:
            raise RuntimeError(result.status.value)
        review = parse_review(result.final_response)
        print(review.summary)
        for issue in review.issues:
            print("-", issue)


if __name__ == "__main__":
    main()
```

Run `python review.py`. Expect a summary followed by any issues, such
as an `IndexError` on an empty list. Pydantic raises `ValidationError`
for malformed JSON, unexpected fields, or values of the wrong type.
[Verify these cases without calling a model](testing.md).

## Let the SDK parse the reply

In a checkout that supports `output_type`, save this standalone script as
`typed_review.py` in `sdk/python`. Run `uv run python typed_review.py`
from that directory.

```python
from pydantic import BaseModel

from openai_codex import ApprovalMode, Codex, OutputParseError, Sandbox


class Review(BaseModel):
    summary: str
    issues: list[str]


with Codex() as codex:
    thread = codex.thread_start(
        sandbox=Sandbox.read_only,
        approval_mode=ApprovalMode.deny_all,
    )
    try:
        result = thread.run(
            "Review this function for edge cases: def first(items): return items[0]",
            output_type=Review,
        )
    except OutputParseError as exc:
        print("No valid review for turn", exc.result.id, exc.result.status.value)
    else:
        print(result.parsed.summary, result.parsed.issues)
```

Pass the model class to `output_type`. Don't combine it with
`output_schema`. The SDK raises `OutputParseError` for an interrupted
turn, missing text, or invalid data. It keeps the original turn on
`exc.result`. The error can contain sensitive response text, so avoid
logging it verbatim. See [schema restrictions](api-reference.md#structured-output).

If the reply contains valid JSON inside a Markdown code fence, you can
[remove the fence and validate the JSON once more](api-reference.md#repair-invalid-output-once).
The SDK keeps the original text and makes no new model request.
