"""Exercise a built SDK's default runtime in an otherwise isolated environment."""

import runpy
import sys
from dataclasses import replace
from importlib.metadata import Distribution, distribution, version
from pathlib import Path
from tempfile import TemporaryDirectory

from app_server_harness import AppServerHarness
from packaging.requirements import Requirement

import openai_codex
from openai_codex import Codex


def check_runtime(sdk_dist: Distribution) -> str:
    package = "openai-codex-cli-bin"
    installed = version(package)
    pin = Requirement(f"{package}=={installed}")
    assert pin in map(Requirement, sdk_dist.requires or []), f"SDK must depend on {pin}"

    # The isolated Python 3.10 install has no TOML reader. CI checks the lockfile on 3.12.
    if sys.version_info < (3, 11):
        return installed

    import tomllib

    sdk = Path(__file__).resolve().parents[1]
    lock = tomllib.loads((sdk / "uv.lock").read_text())
    (runtime,) = (p for p in lock["package"] if p["name"] == package)
    assert runtime["version"] == installed, (
        f"Locked {package} {runtime['version']} differs from installed {installed}"
    )

    github = sdk.parents[1] / "public" / ".github"
    if not github.is_dir():
        github = sdk.parents[1] / ".github"
    verifier = runpy.run_path(github / "scripts" / "verify_pypi_release.py")
    expected = {
        f"openai_codex_cli_bin-{installed}-py3-none-{platform}.whl"
        for platform in verifier["RUNTIME_PLATFORM_TAGS"]
    }
    missing = expected - {Path(wheel["url"]).name for wheel in runtime["wheels"]}
    assert not missing, f"Missing locked runtime wheels: {sorted(missing)}"
    return installed


def main() -> None:
    sdk_dist = distribution("openai-codex")
    installed_root = Path(sdk_dist.locate_file("")).resolve()
    assert Path(openai_codex.__file__).resolve().is_relative_to(installed_root), (
        "The smoke test must import the installed SDK, not the source checkout"
    )

    runtime_version = check_runtime(sdk_dist)
    with TemporaryDirectory() as directory, AppServerHarness(Path(directory)) as harness:
        harness.responses.enqueue_assistant_message("Installed SDK works")
        config = replace(harness.app_server_config(), codex_bin=None)
        with Codex(config=config) as codex:
            thread = codex.thread_start()
            result = thread.run(
                "Check the installed SDK", turn_service_tier="default", source="automation"
            )
            codex.thread_resume(thread.id, include_turns=False)
            codex.thread_fork(thread.id, include_turns=True)
        assert result.final_response == "Installed SDK works"
        assert harness.responses.single_request().message_input_texts("user")[-1:] == [
            "Check the installed SDK"
        ]

    print(f"Installed SDK passed with CLI runtime {runtime_version}")


if __name__ == "__main__":
    main()
