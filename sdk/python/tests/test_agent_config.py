import asyncio
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from enum import Enum
from pathlib import Path, PureWindowsPath
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from openai_codex import AgentDefinition, AsyncCodex, Codex, CodexConfig, TransportClosedError
from openai_codex._agents import _sandbox_path, thread_agent_overrides
from openai_codex.async_client import AsyncCodexClient
from openai_codex.client import CodexClient
from openai_codex.types import InitializeResponse, ReasoningEffort

try:
    import tomllib
except ModuleNotFoundError:
    import tomli as tomllib

QA = AgentDefinition(description="Test")


@pytest.fixture
def launch(monkeypatch):
    process = Mock(stdin=None, stdout=None, stderr=None)
    popen = Mock(return_value=process)
    monkeypatch.setattr("openai_codex.client.subprocess.Popen", popen)
    # The fake process has no stdout for a reader to consume.
    monkeypatch.setattr(CodexClient, "_start_reader_thread", lambda self: None)
    return popen


@pytest.fixture
def role_cache(tmp_path, monkeypatch) -> Path:
    # Bazel tests may have no writable home directory.
    monkeypatch.setattr("openai_codex.client.agent_cache_dir", lambda cwd, env: tmp_path)
    return tmp_path


@pytest.mark.parametrize("agents", [None, {}])
def test_no_agents_preserves_launch_command(agents, launch) -> None:
    config = CodexConfig(
        codex_bin=sys.executable, config_overrides=("agents.max_depth=2",), agents=agents
    )
    with CodexClient(config):
        command = [sys.executable, "--config", "agents.max_depth=2"]
        assert launch.call_args.args[0] == [*command, "app-server", "--listen", "stdio://"]


@pytest.mark.parametrize("prefix", ["\\\\?\\", "\\\\.\\"])
def test_windows_sandbox_path_aliases(prefix) -> None:
    drive = PureWindowsPath(r"C:\Users\alice\AppData\Local")
    unc = PureWindowsPath(r"\\server\share\alice\Local")
    assert _sandbox_path(PureWindowsPath(prefix + str(drive))) == drive
    assert _sandbox_path(PureWindowsPath(prefix + r"UNC\server\share\alice\Local")) == unc


@pytest.mark.parametrize("root", ["cwd", "TMPDIR", "TeMp", "tmp"])
def test_agent_files_reject_sandbox_writable_cache(root, launch, monkeypatch) -> None:
    home = str(Path.home())
    platform = "win32" if root in {"TeMp", "tmp"} else "linux"
    monkeypatch.setattr("openai_codex._agents.sys", SimpleNamespace(platform=platform))
    monkeypatch.setenv("LOCALAPPDATA", home)
    config = CodexConfig(
        codex_bin=sys.executable,
        cwd=home if root == "cwd" else None,
        env={root: home} if root != "cwd" else None,
        agents={"qa": QA},
    )
    with pytest.raises(ValueError, match="user cache"):
        Codex(config)
    launch.assert_not_called()


def test_client_owns_role_files_and_preserves_caller_config(launch, tmp_path, monkeypatch) -> None:
    class Role(str, Enum):
        reviewer = "CON"

    temp = tmp_path / "temp = 🐍"
    temp.mkdir()
    monkeypatch.setattr("openai_codex.client.agent_cache_dir", lambda cwd, env: temp.resolve())
    instructions = 'Use "quotes", \\paths, π, and 🐍.\n[features]\r\nflag=true\x7f'
    config = CodexConfig(
        codex_bin=sys.executable,
        env={"CODEX_HOME": str(tmp_path)},
        config_overrides=("agents.max_depth=3",),
        agents={
            Role.reviewer: AgentDefinition(description="Review code.", instructions=instructions),
            "con": AgentDefinition(description="Check tests."),
        },
    )
    with CodexClient(config) as client:
        client.start()
        launch.assert_called_once()
        args = launch.call_args.args[0]
        assert args[1:3] == ["--config", "agents.max_depth=3"]
        assert launch.call_args.kwargs["env"]["CODEX_HOME"] == str(tmp_path)
        paths = [
            Path(tomllib.loads(arg)["agents"][name]["config_file"])
            for arg, name in zip([args[4], args[6]], ["CON", "con"], strict=True)
        ]
        assert all(path.is_absolute() and path.is_relative_to(temp.resolve()) for path in paths)
        assert [tomllib.loads(path.read_text(encoding="utf-8")) for path in paths] == [
            {"description": "Review code.", "developer_instructions": instructions},
            {"description": "Check tests."},
        ]
        assert all("Use " not in arg and "Review code." not in arg for arg in args)
    assert list(temp.iterdir()) == []
    assert config.config_overrides == ("agents.max_depth=3",)
    assert config.env == {"CODEX_HOME": str(tmp_path)}


@pytest.mark.parametrize("dotted_first", [False, True])
def test_thread_role_overrides_merge_individual_fields(dotted_first) -> None:
    nested = {"agents": {"qa": {"config_file": "restricted.toml", "description": "Original"}}}
    dotted = {
        "agents.qa": {"nickname_candidates": ["Ada"], "description": "Override"},
        "agents.qa.nickname_candidates": ["Lin"],
    }
    config = dotted | nested if dotted_first else nested | dotted
    assert thread_agent_overrides(config) == {
        "agents.qa.config_file": "restricted.toml",
        "agents.qa.description": "Override",
        "agents.qa.nickname_candidates": ["Lin"],
    }


@pytest.mark.parametrize("method", ["thread/start", "thread/resume", "thread/fork"])
def test_thread_config_preserves_role_files_and_dotted_settings(method, launch, role_cache) -> None:
    config = CodexConfig(codex_bin=sys.executable, agents={"qa": QA})
    agents = {"qa": {"nickname_candidates": ["Ada"]}, "max_depth": 1}
    params = {"config": {"agents": agents, "agents.max_depth": 2, "model": "local"}}
    with CodexClient(config) as client:
        client._request_raw = Mock(return_value={})
        client.request(method, params, response_model=InitializeResponse)
        client._request_raw.assert_called_once_with(
            method,
            {
                "config": {
                    "agents.qa.nickname_candidates": ["Ada"],
                    "agents.max_depth": 2,
                    "model": "local",
                }
            },
            router=client._router,
        )
    assert params["config"]["agents"] == {"qa": {"nickname_candidates": ["Ada"]}, "max_depth": 1}


@pytest.mark.parametrize(
    "name", ["", "../a", "a.b", "x=y", "a\\b", "a\n", "max_threads", "enabled"]
)
def test_invalid_agent_name_fails_before_launch(name, launch, role_cache) -> None:
    config = CodexConfig(codex_bin=sys.executable, agents={name: QA})
    with pytest.raises(ValueError):
        Codex(config)
    launch.assert_not_called()


@pytest.mark.parametrize(
    "values",
    [
        {"description": " "},
        {"instructions": "\t"},
        {"model": ""},
        {"reasoning_effort": ReasoningEffort("unknown")},
    ],
)
def test_invalid_agent_fields(values) -> None:
    with pytest.raises(ValueError, match="AgentDefinition"):
        AgentDefinition(**{"description": "Test", **values})


def test_agents_reject_custom_launch_command(launch) -> None:
    config = CodexConfig(launch_args_override=("other",), agents={"qa": QA})
    with pytest.raises(ValueError, match="launch_args_override"):
        Codex(config)
    launch.assert_not_called()


@pytest.mark.parametrize("asynchronous", [False, True])
def test_agents_reject_custom_transport_before_opening(asynchronous, launch, role_cache) -> None:
    factory = Mock()
    config = CodexConfig(transport_factory=factory, agents={"qa": QA})
    with pytest.raises(ValueError, match="transport_factory"):
        if asynchronous:
            asyncio.run(AsyncCodex(config).models())
        else:
            Codex(config)
    factory.assert_not_called()
    launch.assert_not_called()
    assert list(role_cache.iterdir()) == []


def test_late_launch_removes_only_its_own_role_files(launch, role_cache) -> None:
    entered, release = threading.Event(), threading.Event()
    first = Mock(stdin=None, stdout=None, stderr=None)
    second = Mock(stdin=None, stdout=None, stderr=None)

    def start(*args, **kwargs):
        if not entered.is_set():
            entered.set()
            assert release.wait(timeout=10)
            return first
        return second

    launch.side_effect = start
    config = CodexConfig(codex_bin=sys.executable, agents={"qa": QA})
    client = CodexClient(config)
    with ThreadPoolExecutor(max_workers=1) as pool:
        starting = pool.submit(client.start)
        try:
            assert entered.wait(timeout=5)
            (old,) = role_cache.rglob("*.toml")
            client.close()
            client.start()
            (current,) = set(role_cache.rglob("*.toml")) - {old}
            assert old.is_file()
            release.set()
            with pytest.raises(TransportClosedError):
                starting.result(timeout=5)
            first.terminate.assert_called_once()
            second.terminate.assert_not_called()
            assert not old.parent.exists()
            assert current.is_file()
        finally:
            release.set()
            client.close()
    second.terminate.assert_called_once()
    assert list(role_cache.iterdir()) == []


def test_launch_failure_removes_agent_files(launch, role_cache) -> None:
    launch.side_effect = OSError("launch failed")
    config = CodexConfig(codex_bin=sys.executable, agents={"qa": QA})
    with pytest.raises(OSError, match="launch failed"):
        CodexClient(config).start()
    assert list(role_cache.iterdir()) == []


def test_interrupted_start_replaces_role_files_and_router_on_retry(
    launch, role_cache, monkeypatch
) -> None:
    client = CodexClient(CodexConfig(codex_bin=sys.executable, agents={"qa": QA}))
    original_router = client._router

    def role_file() -> Path:
        override = launch.call_args.args[0][2]
        return Path(tomllib.loads(override)["agents"]["qa"]["config_file"])

    with monkeypatch.context() as patch:
        patch.setattr(client, "_start_reader_thread", Mock(side_effect=KeyboardInterrupt))
        with pytest.raises(KeyboardInterrupt):
            client.start()
    launch.return_value.terminate.assert_called_once()
    assert original_router.closed
    failed_router = client._router
    assert failed_router.closed
    first = role_file()
    assert first.is_relative_to(role_cache)
    assert not first.parent.exists()

    with client:
        assert client._router is not original_router
        assert client._router is not failed_router
        assert not client._router.closed
        second = role_file()
        assert second != first
        assert second.is_file()
    assert not second.parent.exists()


@pytest.mark.parametrize("initial", [None, {}, {"qa": QA}])
def test_direct_async_start_snapshots_roles_before_dispatch(
    initial, launch, role_cache, monkeypatch
) -> None:
    agents = None if initial is None else initial.copy()
    config = CodexConfig(codex_bin=sys.executable, agents=agents)
    client = AsyncCodexClient(config)
    start = client._sync.start

    def change_roles_before_worker_starts():
        if agents is None:
            config.agents = {"late": QA}
        else:
            agents.clear()
            agents["late"] = QA
        start()

    monkeypatch.setattr(client._sync, "start", change_roles_before_worker_starts)

    async def scenario():
        async with client:
            args = launch.call_args.args[0]
            if initial:
                assert list(tomllib.loads(args[2])["agents"]) == ["qa"]
            else:
                assert "--config" not in args
        assert list(role_cache.iterdir()) == []

    asyncio.run(scenario())


def test_direct_async_start_keeps_roles_until_close(launch, role_cache) -> None:
    async def scenario():
        config = CodexConfig(codex_bin=sys.executable, agents={"qa": QA})
        async with AsyncCodexClient(config):
            launch.assert_called_once()
            assert list(role_cache.rglob("*.toml"))
        launch.return_value.terminate.assert_called_once()
        assert list(role_cache.iterdir()) == []

    asyncio.run(scenario())


@pytest.mark.parametrize(("direct", "reject_close"), [(False, False), (True, False), (True, True)])
def test_cancelled_async_startup_removes_agent_files(
    launch, role_cache, direct, reject_close, monkeypatch
) -> None:
    if reject_close:
        closed_pool = ThreadPoolExecutor()
        closed_pool.shutdown()
        monkeypatch.setattr("openai_codex.async_client._CLOSE_EXECUTOR", closed_pool)

    async def scenario():
        loop = asyncio.get_running_loop()
        loop.set_default_executor(ThreadPoolExecutor(max_workers=1))
        release_worker = threading.Event()
        loop.run_in_executor(None, release_worker.wait, 10)
        started = asyncio.Event()
        resume = threading.Event()

        def blocked_launch(*args, **kwargs):
            loop.call_soon_threadsafe(started.set)
            assert resume.wait(timeout=10)
            return launch.return_value

        launch.side_effect = blocked_launch
        config = CodexConfig(codex_bin=sys.executable, agents={"qa": QA})
        if direct:
            task = asyncio.create_task(AsyncCodexClient(config).start())
        else:
            task = asyncio.create_task(AsyncCodex(config).models())
        try:
            await asyncio.wait_for(started.wait(), timeout=5)
            assert list(role_cache.iterdir())
            # asyncio.run cancels every outstanding task during shutdown.
            for pending in asyncio.all_tasks() - {asyncio.current_task()}:
                pending.cancel()
            # Let the first cancellation reach the launch waiter, then cancel again.
            await asyncio.sleep(0)
            task.cancel()
            resume.set()
            done, _ = await asyncio.wait({task}, timeout=5)
            assert done, "cleanup waited for the caller's default executor"
            with pytest.raises(asyncio.CancelledError):
                await task
            launch.return_value.terminate.assert_called_once()
            assert list(role_cache.iterdir()) == []
        finally:
            resume.set()
            release_worker.set()

    asyncio.run(scenario())
