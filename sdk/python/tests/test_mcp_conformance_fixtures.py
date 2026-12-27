import os
import subprocess
import sys
from pathlib import Path


def test_mcp_conformance_fixture_self_tests(mcp_conformance_directory: Path) -> None:
    env = os.environ.copy()
    env["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
    result = subprocess.run(
        [sys.executable, "-m", "pytest", "-q", str(mcp_conformance_directory)],
        cwd=Path(__file__).resolve().parents[3],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )

    assert result.returncode == 0, (
        f"MCP conformance fixture self-tests failed with exit "
        f"{result.returncode}.\n"
        f"Fixture directory: {mcp_conformance_directory}\n"
        f"STDOUT:\n{result.stdout}\n"
        f"STDERR:\n{result.stderr}"
    )
