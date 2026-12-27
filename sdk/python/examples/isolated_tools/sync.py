"""Run a single ownership lookup with only the app's function available."""

import argparse
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from _bootstrap import ensure_local_sdk_src

ensure_local_sdk_src()

from openai_codex import CodexConfig, isolated_tools


def lookup_owner(component: str) -> str:
    """Return the team responsible for a component."""
    return {"search": "retrieval", "login": "identity"}.get(component, "unknown")


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("codex_bin", help="Path to Codex CLI 0.179.0 or newer")
result = isolated_tools.run(
    "Who owns search?",
    tools=[lookup_owner],
    base_instructions="Answer service ownership questions.",
    developer_instructions="Call lookup_owner and return only the team name.",
    config=CodexConfig(codex_bin=parser.parse_args().codex_bin),
)
print(result.final_response)
