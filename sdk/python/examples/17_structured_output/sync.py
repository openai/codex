"""Collect a typed review and keep the original reply."""

import sys
from pathlib import Path

from pydantic import BaseModel

_EXAMPLES_ROOT = Path(__file__).resolve().parents[1]
if str(_EXAMPLES_ROOT) not in sys.path:
    sys.path.insert(0, str(_EXAMPLES_ROOT))

from _bootstrap import ensure_local_sdk_src, runtime_config

ensure_local_sdk_src()

from openai_codex import Codex, Sandbox


class Review(BaseModel):
    summary: str
    issues: list[str]


with Codex(config=runtime_config()) as codex:
    thread = codex.thread_start(sandbox=Sandbox.read_only)
    result = thread.run("Review the current diff.", output_type=Review)
    print(result.parsed.summary)
    for issue in result.parsed.issues:
        print("-", issue)
    print(result.final_response)
