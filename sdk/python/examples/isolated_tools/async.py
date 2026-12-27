"""Run a single ownership lookup using an async application function."""

import argparse
import asyncio
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _bootstrap import ensure_local_sdk_src

ensure_local_sdk_src()

from openai_codex import CodexConfig, isolated_tools


async def lookup_owner(component: str) -> str:
    """Return the team responsible for a component."""
    return {"search": "retrieval", "login": "identity"}.get(component, "unknown")


async def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("codex_bin", help="Path to Codex CLI 0.179.0 or newer")
    result = await isolated_tools.run_async(
        "Who owns search?",
        tools=[lookup_owner],
        base_instructions="Answer service ownership questions.",
        developer_instructions="Call lookup_owner and return only the team name.",
        config=CodexConfig(codex_bin=parser.parse_args().codex_bin),
    )
    print(result.final_response)


if __name__ == "__main__":
    asyncio.run(main())
