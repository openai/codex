"""Run one text prompt with only the Python functions supplied by the application."""

from collections.abc import Callable, Sequence
from dataclasses import replace

from .api import AsyncCodex, AsyncThread, Codex, Thread, TurnResult
from .client import CodexConfig
from .models import JsonObject

__all__ = ["run", "run_async"]


def _prepare_job(
    input: str,
    tools: Sequence[Callable[..., object]],
    base_instructions: str,
    developer_instructions: str,
    config: CodexConfig | None,
) -> tuple[CodexConfig, tuple[Callable[..., object], ...], JsonObject]:
    for name, value in (
        ("input", input),
        ("base_instructions", base_instructions),
        ("developer_instructions", developer_instructions),
    ):
        if not isinstance(value, str) or not value.strip():
            raise ValueError(f"{name} must be a nonblank string")
    functions = tuple(tools)
    if not functions:
        raise ValueError("An isolated job requires at least one Python tool")

    config = CodexConfig() if config is None else replace(config)
    if config.transport_factory is not None or config.launch_args_override is not None:
        raise ValueError("Isolated jobs require the SDK's local App Server launcher")
    if config.agents or config.config_overrides:
        raise ValueError("Isolated jobs cannot use agents or config_overrides")
    if config.experimental_api is not True:
        raise ValueError("Isolated jobs require experimental_api=True")
    # Don't carry mutable containers into a queued async launch.
    config.agents = None
    config.config_overrides = ()
    if config.env is not None:
        config.env = config.env.copy()
    return (
        config,
        functions,
        {
            "isolatedDynamicTools": True,
            "ephemeral": True,
            "environments": [],
            "baseInstructions": base_instructions,
            "developerInstructions": developer_instructions,
        },
    )


def run(
    input: str,
    *,
    tools: Sequence[Callable[..., object]],
    base_instructions: str,
    developer_instructions: str,
    config: CodexConfig | None = None,
) -> TurnResult:
    """Run one isolated turn. Functions run with your application's permissions.

    Each call opens its own local client and closes it on exit. If the CLI
    cannot confirm isolation, the SDK raises CodexError before sending input.
    """
    config, tools, params = _prepare_job(
        input, tools, base_instructions, developer_instructions, config
    )
    with Codex(config) as codex:
        started = codex._client.thread_start(params, tools=tools)
        return Thread(codex._client, started.thread.id).run(input)


async def run_async(
    input: str,
    *,
    tools: Sequence[Callable[..., object]],
    base_instructions: str,
    developer_instructions: str,
    config: CodexConfig | None = None,
) -> TurnResult:
    """Run one isolated turn with sync or async Python functions.

    Cancellation closes this job's client. A sync function already running
    can still finish and have side effects, but its result is discarded.
    """
    config, tools, params = _prepare_job(
        input, tools, base_instructions, developer_instructions, config
    )
    async with AsyncCodex(config) as codex:
        started = await codex._client.thread_start(params, tools=tools)
        return await AsyncThread(codex, started.thread.id).run(input)
