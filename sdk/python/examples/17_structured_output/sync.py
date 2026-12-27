"""Collect a typed review and keep the original reply."""

import sys
from pathlib import Path

from pydantic import BaseModel

_EXAMPLES_ROOT = Path(__file__).resolve().parents[1]
if str(_EXAMPLES_ROOT) not in sys.path:
    sys.path.insert(0, str(_EXAMPLES_ROOT))

from _bootstrap import ensure_local_sdk_src, runtime_config

ensure_local_sdk_src()

from openai_codex import Codex, OutputParseError, Sandbox


class Review(BaseModel):
    summary: str
    issues: list[str]


def unwrap_json(text: str, _error: ValueError | RecursionError) -> str:
    """Remove a Markdown code fence without changing the review inside it."""
    if not (text.startswith("```json\n") and text.endswith("\n```")):
        raise ValueError("Expected a fenced JSON block")
    return text.removeprefix("```json\n").removesuffix("\n```")


with Codex(config=runtime_config()) as codex:
    thread = codex.thread_start(sandbox=Sandbox.read_only)
    try:
        result = thread.run("Review the current diff.", output_type=Review)
    except OutputParseError as exc:
        result = exc.repair(Review, unwrap_json)
    print(result.parsed.summary)
    for issue in result.parsed.issues:
        print("-", issue)
    print(result.final_response)
