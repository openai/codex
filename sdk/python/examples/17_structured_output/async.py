"""Collect a typed review and keep the original reply."""

import asyncio
import sys
from pathlib import Path

from pydantic import BaseModel

_EXAMPLES_ROOT = Path(__file__).resolve().parents[1]
if str(_EXAMPLES_ROOT) not in sys.path:
    sys.path.insert(0, str(_EXAMPLES_ROOT))

from _bootstrap import ensure_local_sdk_src, runtime_config

ensure_local_sdk_src()

from openai_codex import AsyncCodex, Sandbox


class Review(BaseModel):
    summary: str
    issues: list[str]


async def main() -> None:
    async with AsyncCodex(config=runtime_config()) as codex:
        thread = await codex.thread_start(sandbox=Sandbox.read_only)
        result = await thread.run("Review the current diff.", output_type=Review)
        print(result.parsed.summary)
        for issue in result.parsed.issues:
            print("-", issue)
        print(result.final_response)


if __name__ == "__main__":
    asyncio.run(main())
