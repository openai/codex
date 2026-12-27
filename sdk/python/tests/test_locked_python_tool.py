import hashlib
import os
import subprocess
import sys
from pathlib import Path


def test_formatter_uses_the_locked_wheel_from_the_configured_index(tmp_path: Path) -> None:
    """Simulate an offline mirror with a stale project manifest."""
    env = {key: val for key, val in os.environ.items() if not key.startswith("UV_")}
    env.update(UV_OFFLINE="1", UV_NO_CACHE="1", UV_NO_CONFIG="1", UV_PYTHON=sys.executable)

    package = tmp_path / "stub"
    source = package / "src" / "ruff"
    source.mkdir(parents=True)
    (source / "__init__.py").write_text('def main(): print("from the mirror")\n')
    (package / "pyproject.toml").write_text(
        '[build-system]\nrequires = ["uv_build"]\nbuild-backend = "uv_build"\n'
        '[project]\nname = "ruff"\nversion = "1.0"\n[project.scripts]\nruff = "ruff:main"\n'
    )
    index = tmp_path / "index"
    subprocess.run(
        ["uv", "build", "--wheel", "--out-dir", index / "ruff", package], check=True, env=env
    )
    wheel = next((index / "ruff").glob("*.whl"))
    digest = hashlib.sha256(wheel.read_bytes()).hexdigest()
    wheel.with_name("index.html").write_text(f'<a href="{wheel.name}#sha256={digest}">ruff</a>')

    manifest = tmp_path / "pyproject.toml"
    manifest.write_text('[dependency-groups]\nformat = ["ruff"]\n')
    subprocess.run(
        ["uv", "lock", "--project", tmp_path, "--default-index", index.as_uri()],
        check=True,
        env=env,
    )
    lock = tmp_path / "uv.lock"
    before = lock.read_text()

    env["UV_DEFAULT_INDEX"] = index.rename(tmp_path / "mirror").as_uri()
    manifest.write_text('[dependency-groups]\nformat = ["ruff==2"]\n')
    runner = Path(__file__).resolve().parents[3] / "codex-rs/scripts/run_locked_python_tool.py"
    command = [sys.executable, runner, "--project", tmp_path, "--only-group", "format", "ruff"]
    assert subprocess.check_output(command, env=env, text=True).strip() == "from the mirror"
    assert lock.read_text() == before

    # The index and the locked package version still agree, but the hashes differ.
    lock.write_text(before.replace(digest, "0" * 64))
    assert subprocess.run(command, env=env).returncode != 0
