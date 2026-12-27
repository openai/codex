from __future__ import annotations

import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).absolute().parents[1]
SRC = ROOT / "src"

src_str = str(SRC)
if src_str in sys.path:
    sys.path.remove(src_str)
sys.path.insert(0, src_str)

for module_name in list(sys.modules):
    if module_name == "openai_codex" or module_name.startswith("openai_codex."):
        sys.modules.pop(module_name)


@pytest.fixture
def mcp_conformance_directory() -> Path:
    repository_root = ROOT.parents[1]
    candidates = (
        repository_root / "public" / "scripts" / "mcp_conformance",
        repository_root / "scripts" / "mcp_conformance",
    )
    fixture_directory = next((candidate for candidate in candidates if candidate.is_dir()), None)
    assert fixture_directory is not None, (
        "MCP conformance fixtures are missing; checked "
        + " and ".join(str(candidate) for candidate in candidates)
    )
    return fixture_directory
