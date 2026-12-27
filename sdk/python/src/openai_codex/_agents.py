"""Translate client-scoped subagent roles into Codex role configuration files."""

import json
import os
import re
import sys
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path, PurePath, PureWindowsPath

from .generated.v2_all import ReasoningEffort
from .models import JsonObject

# These are settings in the CLI's [agents] table, not role names.
_AGENT_SETTINGS = {
    "default_subagent_model",
    "default_subagent_reasoning_effort",
    "enabled",
    "interrupt_message",
    "job_max_runtime_seconds",
    "max_concurrent_threads_per_session",
    "max_depth",
    "max_threads",
}


@dataclass(frozen=True, slots=True, kw_only=True)
class AgentDefinition:
    """A named subagent role for CodexConfig.agents.

    Codex shows the description to the parent when choosing a role. Instructions
    apply to the child as developer instructions. Omitted settings follow the
    runtime's normal inheritance rules.
    """

    description: str
    instructions: str | None = field(default=None, repr=False)
    model: str | None = None
    reasoning_effort: ReasoningEffort | None = None

    def __post_init__(self) -> None:
        for key, value in (
            ("description", self.description),
            ("instructions", self.instructions),
            ("model", self.model),
        ):
            if value is None and key != "description":
                continue
            if not isinstance(value, str) or not value.strip():
                raise ValueError(f"AgentDefinition.{key} must be a non-empty string")
        effort = self.reasoning_effort
        if effort is not None and effort not in tuple(ReasoningEffort):
            raise ValueError("AgentDefinition.reasoning_effort must be a supported ReasoningEffort")


def _toml_string(value: str) -> str:
    # JSON string escapes also work in TOML basic strings. Keep non-BMP characters
    # intact (TOML forbids surrogate pairs) and escape DEL, which TOML forbids raw.
    return json.dumps(value, ensure_ascii=False).replace("\x7f", "\\u007f")


def _sandbox_path(path: PurePath) -> PurePath:
    """Compare resolved drive and UNC paths using Codex's Windows namespace rules."""
    if isinstance(path, PureWindowsPath):
        value = str(path)
        if value.startswith(("\\\\?\\", "\\\\.\\")):
            target = value[4:]
            if target[:4].upper() == "UNC\\":
                return PureWindowsPath("\\\\" + target[4:])
            if re.match(r"[A-Za-z]:\\", target):
                return PureWindowsPath(target)
    return path


def agent_cache_dir(cwd: str | None, env: Mapping[str, str]) -> Path:
    """Keep role files outside the default workspace-write sandbox's writable roots."""
    # The SDK host owns these files. Do not take the cache path from the child
    # environment or fall back to the system temp directory on failure.
    home = Path.home()
    if sys.platform == "darwin":
        cache = home / "Library" / "Caches"
    elif sys.platform == "win32":
        cache = Path(os.environ.get("LOCALAPPDATA") or home / "AppData" / "Local")
    else:
        cache = home / ".cache"
    cache = cache.resolve()
    workspace = Path(cwd or ".").resolve()
    writable = [workspace]
    if sys.platform == "win32":
        # The Windows sandbox takes both paths from the workload environment.
        writable.extend(
            Path(value).resolve()
            for key, value in env.items()
            if key.upper() in {"TEMP", "TMP"} and Path(value).is_absolute()
        )
    else:
        writable.append(Path("/tmp").resolve())
        if tmpdir := env.get("TMPDIR"):
            writable.append((workspace / tmpdir).resolve())
    cache_key = _sandbox_path(cache)
    if any(cache_key.is_relative_to(_sandbox_path(root)) for root in writable):
        raise ValueError(
            "CodexConfig.agents requires a user cache outside the workspace and temp directories"
        )
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    return cache


def write_agent_configs(agents: Mapping[str, AgentDefinition], directory: Path) -> list[str]:
    """Return dotted overrides for the private role files owned by one client."""
    if not isinstance(agents, Mapping):
        raise TypeError("CodexConfig.agents must map names to AgentDefinition objects")

    overrides = []
    for index, (name, agent) in enumerate(agents.items()):
        match = re.fullmatch(r"[A-Za-z0-9_-]+", name) if isinstance(name, str) else None
        if match is None:
            raise ValueError(
                "Agent names must use only ASCII letters, digits, underscores or hyphens"
            )
        # Use the matched string even when a str enum formats as "Role.member".
        name = match.group()
        if name in _AGENT_SETTINGS:
            raise ValueError(f"agents.{name} is a reserved Codex setting")
        if not isinstance(agent, AgentDefinition):
            raise TypeError(f"agents.{name} must be an AgentDefinition")

        # Never use caller-controlled names as paths, even on case-insensitive filesystems.
        path = directory / f"{index}.toml"
        settings = {
            "description": agent.description,
            "developer_instructions": agent.instructions,
            "model": agent.model,
            "model_reasoning_effort": agent.reasoning_effort,
        }
        with path.open("x", encoding="utf-8") as file:
            for key, value in settings.items():
                if value is not None:
                    file.write(f"{key} = {_toml_string(value)}\n")
        overrides.append(f"agents.{name}.config_file={_toml_string(str(path))}")
    return overrides


def thread_agent_overrides(config: JsonObject) -> JsonObject:
    """Keep thread settings from replacing the launcher's entire agents table."""
    overrides = config.copy()

    def expand(key: str) -> None:
        table = overrides.get(key)
        if isinstance(table, dict):
            del overrides[key]
            for name, value in table.items():
                if "." in name:
                    raise ValueError(
                        "Use dotted agents overrides at the top level of thread config"
                    )
                # Merge a mixed agents / agents.<role> pair before expanding
                # the role. Only a more specific setting for the same field wins.
                dotted = f"{key}.{name}"
                explicit = overrides.get(dotted)
                if isinstance(value, dict) and isinstance(explicit, dict):
                    overrides[dotted] = {**value, **explicit}
                else:
                    overrides.setdefault(dotted, value)

    expand("agents")
    # A role table can also overwrite config_file when setting only nicknames.
    for key in list(overrides):
        if key.startswith("agents.") and key.count(".") == 1:
            expand(key)
    return overrides
