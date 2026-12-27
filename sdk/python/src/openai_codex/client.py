import io
import json
import os
import re
import subprocess
import threading
import time
import uuid
from _thread import LockType
from collections import deque
from collections.abc import Mapping
from concurrent.futures import Future
from contextlib import contextmanager, nullcontext, suppress
from dataclasses import dataclass, field, replace
from functools import partial
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import IO, Callable, Generator, Iterator, Literal, Sequence, TypeVar

from pydantic import BaseModel, ValidationError

from . import _run
from ._agents import AgentDefinition, agent_cache_dir, thread_agent_overrides, write_agent_configs
from ._goal import _GoalOperationState
from ._initialize_metadata import _split_user_agent
from ._mcp_status import McpServerStatusPage
from ._message_router import MessageRouter, _TurnRegistration, _TurnSubscription
from ._runtime_requirements import CheckoutCapabilities, require_runtime_version
from ._tool_lock import _ToolInput
from ._tools import _ThreadTools, _tool_reply, _ToolDispatcher, _ToolRegistration
from ._transport import AppServerTransport, TransportConnection
from ._user_input import FEATURE as USER_INPUT_FEATURE, UserInput, enable_user_input
from ._version import __version__ as SDK_VERSION
from .errors import CodexError, InvalidRequestError, JsonRpcError, TransportClosedError
from .generated.notification_registry import NOTIFICATION_MODELS
from .generated.v2_all import (
    AccountLoginCompletedNotification,
    AgentMessageDeltaNotification,
    CancelLoginAccountResponse,
    ChatgptDeviceCodeLoginAccountResponse,
    ChatgptLoginAccountResponse,
    ExperimentalFeatureListResponse,
    GetAccountParams as V2GetAccountParams,
    GetAccountResponse,
    IdleThreadStatus,
    ListMcpServerStatusParams,
    ListMcpServerStatusResponse,
    LoginAccountParams as V2LoginAccountParams,
    LoginAccountResponse,
    LogoutAccountResponse,
    ModelListResponse,
    NotLoadedThreadStatus,
    ServerRequestResolvedNotification,
    ThreadArchivedNotification,
    ThreadArchiveResponse,
    ThreadClosedNotification,
    ThreadCompactStartResponse,
    ThreadDeletedNotification,
    ThreadDeleteResponse,
    ThreadForkParams as V2ThreadForkParams,
    ThreadForkResponse,
    ThreadGoalClearResponse,
    ThreadGoalSetResponse,
    ThreadGoalStatus,
    ThreadInjectItemsResponse,
    ThreadListParams as V2ThreadListParams,
    ThreadListResponse,
    ThreadReadResponse,
    ThreadResumeParams as V2ThreadResumeParams,
    ThreadResumeResponse,
    ThreadSetNameResponse,
    ThreadStartParams as V2ThreadStartParams,
    ThreadStartResponse,
    ThreadUnarchiveResponse,
    TurnCompletedNotification,
    TurnInterruptResponse,
    TurnStartParams as V2TurnStartParams,
    TurnStartResponse,
    TurnSteerResponse,
)
from .models import (
    InitializeResponse,
    JsonObject,
    JsonValue,
    Notification,
    UnknownNotification,
)
from .retry import _retry_on_overload

ModelT = TypeVar("ModelT", bound=BaseModel)
ResultT = TypeVar("ResultT")
ThreadResponseT = TypeVar(
    "ThreadResponseT", ThreadStartResponse, ThreadResumeResponse, ThreadForkResponse
)
ApprovalHandler = Callable[[str, JsonObject | None], JsonObject]
RUNTIME_PKG_NAME = "openai-codex-cli-bin"
_GOAL_START_TIMEOUT_S = 30.0


# The stable schema used for SDK generation omits this experimental method.
class _TurnSettingsUpdateResponse(BaseModel):
    status: Literal["applied", "targetUnavailable"]


@dataclass(slots=True)
class _ThreadStartLock:
    lock: LockType = field(default_factory=threading.Lock)
    users: int = 0


def _turn_completion(event: Notification, turn_id: str) -> TurnCompletedNotification | None:
    if (
        event.method == "turn/completed"
        and isinstance(event.payload, TurnCompletedNotification)
        and event.payload.turn.id == turn_id
    ):
        return event.payload
    return None


def _turn_delta(event: Notification, turn_id: str) -> AgentMessageDeltaNotification | None:
    if (
        event.method == "item/agentMessage/delta"
        and isinstance(event.payload, AgentMessageDeltaNotification)
        and event.payload.turn_id == turn_id
    ):
        return event.payload
    return None


def _active_turn_id_from_error(exc: InvalidRequestError) -> str | None:
    match = re.search(r" but found `?([^`]+)`?$", exc.message)
    return match.group(1) if match is not None else None


def _require_isolated_thread(result: JsonObject) -> None:
    # The stable model omits experimental fields and defaults missing instruction
    # sources to []. Check the wire values before binding any Python functions.
    thread = result.get("thread")
    if (
        result.get("isolatedDynamicTools") is not True
        or result.get("instructionSources") != []
        or not isinstance(thread, dict)
        or thread.get("ephemeral") is not True
        or thread.get("environments") != []
        or thread.get("turns") != []
        or not isinstance(status := thread.get("status"), dict)
        or status.get("type") != "idle"
        or thread.get("path") is not None
        or thread.get("forkedFromId") is not None
        or thread.get("parentThreadId") is not None
        or not isinstance(thread_id := thread.get("id"), str)
        or not thread_id.strip()
    ):
        raise CodexError(
            "App Server did not confirm a fresh isolatedDynamicTools thread. "
            "Set CodexConfig.codex_bin to a CLI that supports isolation."
        )


def _params_dict(
    params: (
        V2ThreadStartParams
        | V2ThreadResumeParams
        | V2ThreadListParams
        | ListMcpServerStatusParams
        | V2ThreadForkParams
        | V2TurnStartParams
        | V2GetAccountParams
        | V2LoginAccountParams
        | JsonObject
        | None
    ),
) -> JsonObject:
    if params is None:
        return {}
    model_dump = getattr(params, "model_dump", None)
    if callable(model_dump):
        dumped = model_dump(
            by_alias=True,
            exclude_none=True,
            mode="json",
        )
        if not isinstance(dumped, dict):
            raise TypeError("Expected model_dump() to return dict")
        # An explicit null clears the service tier or filters for unsectioned threads.
        if isinstance(params, V2ThreadListParams):
            name = "section_id"
        elif isinstance(
            params,
            (V2ThreadStartParams, V2ThreadResumeParams, V2ThreadForkParams, V2TurnStartParams),
        ):
            name = "service_tier"
        else:
            return dumped
        if name in params.model_fields_set and getattr(params, name, ...) is None:
            dumped.update(model_dump(by_alias=True, include={name}, mode="json"))
        return dumped
    if isinstance(params, dict):
        return params
    raise TypeError(f"Expected generated params model or dict, got {type(params).__name__}")


def _installed_codex_path() -> Path:
    try:
        from codex_cli_bin import bundled_codex_path
    except ImportError as exc:
        raise FileNotFoundError(
            "Unable to locate the pinned Codex runtime. Install the published SDK build "
            f"with its {RUNTIME_PKG_NAME} dependency, or set CodexConfig.codex_bin "
            "explicitly."
        ) from exc

    return bundled_codex_path()


def _installed_codex_path_dirs() -> tuple[Path, ...]:
    try:
        from codex_cli_bin import bundled_path_dir
    except (ImportError, AttributeError):
        return ()

    path_dir = bundled_path_dir()
    return (path_dir,) if path_dir is not None else ()


def _prepend_path_dirs(env: dict[str, str], path_dirs: tuple[Path, ...]) -> None:
    if not path_dirs:
        return

    path_key = _path_env_key(env)
    if os.name == "nt":
        for key in list(env):
            if key.upper() == "PATH" and key != path_key:
                env.pop(key)

    path_sep = os.pathsep
    existing_path = env.get(path_key, "")
    path_dir_values = [str(path_dir) for path_dir in path_dirs]
    existing_entries = [
        entry for entry in existing_path.split(path_sep) if entry and entry not in path_dir_values
    ]
    env[path_key] = path_sep.join([*path_dir_values, *existing_entries])


def _path_env_key(env: dict[str, str]) -> str:
    if os.name != "nt":
        return "PATH"

    matching_keys = [key for key in env if key.upper() == "PATH"]
    if "Path" in matching_keys:
        return "Path"
    return matching_keys[-1] if matching_keys else "PATH"


@dataclass(frozen=True)
class CodexBinResolverOps:
    installed_codex_path: Callable[[], Path]
    path_exists: Callable[[Path], bool]


def _default_codex_bin_resolver_ops() -> CodexBinResolverOps:
    return CodexBinResolverOps(
        installed_codex_path=_installed_codex_path,
        path_exists=lambda path: path.exists(),
    )


def resolve_codex_bin(config: "CodexConfig", ops: CodexBinResolverOps) -> Path:
    if config.codex_bin is not None:
        # Launch the file we check here even if the child runs in a different directory.
        codex_bin = Path(config.codex_bin).absolute()
        if not ops.path_exists(codex_bin):
            raise FileNotFoundError(
                f"Codex binary not found at {codex_bin}. Set CodexConfig.codex_bin "
                "to a valid binary path."
            )
        return codex_bin

    return ops.installed_codex_path()


def _resolve_codex_bin(config: "CodexConfig") -> Path:
    return resolve_codex_bin(config, _default_codex_bin_resolver_ops())


@dataclass(slots=True)
class CodexConfig:
    """Configuration for connecting to Codex and identifying the client.

    Most callers can use ``Codex()`` without configuration. Set ``codex_bin``
    only when intentionally using a specific local Codex executable. To own
    launch or connect to an existing server, supply a ``transport_factory``
    returning a fresh connection. The SDK initializes and closes it.
    Use ``agents`` to define named subagent roles on a local SDK launch.
    """

    codex_bin: str | None = None
    launch_args_override: tuple[str, ...] | None = None
    config_overrides: tuple[str, ...] = ()
    cwd: str | None = None
    env: dict[str, str] | None = None
    client_name: str = "codex_python_sdk"
    client_title: str = "Codex Python SDK"
    client_version: str = SDK_VERSION
    experimental_api: bool = True
    transport_factory: Callable[[], AppServerTransport] | None = field(default=None, repr=False)
    agents: Mapping[str, AgentDefinition] | None = None


class CodexClient:
    """Synchronous typed JSON-RPC client for `codex app-server`.

    Local processes can be restarted. Use a fresh client for each custom
    connection to keep existing handles on their original server.
    """

    def __init__(
        self,
        config: CodexConfig | None = None,
        approval_handler: ApprovalHandler | None = None,
        *,
        _buffer_global_notifications: bool = True,
    ) -> None:
        self.config = config or CodexConfig()
        self._approval_handler = approval_handler
        self._transport: TransportConnection | None = None
        self._opening: Future[None] | None = None
        self._retired = False
        self._proc: subprocess.Popen[str] | None = None
        self._agent_dir: TemporaryDirectory[str] | None = None
        self._lifecycle_lock = threading.RLock()
        self._closing = False
        self._lock = threading.Lock()
        self._thread_start_locks_guard = threading.Lock()
        self._thread_start_locks: dict[str, _ThreadStartLock] = {}
        self._buffer_global_notifications = _buffer_global_notifications
        self._router = self._new_router()
        self._handle_router: MessageRouter | None = None
        self._request_context = threading.local()
        self._tools = _ToolDispatcher()
        # The placeholder has no reader. Retire it before either launcher
        # can block and never fail a replacement connection through it.
        self._initial_router = self._router
        self._stderr_lines: deque[str] = deque(maxlen=400)
        self._stderr_thread: threading.Thread | None = None
        self._reader_thread: threading.Thread | None = None
        self._runtime_version: str | None = None
        self._checkout_capabilities: CheckoutCapabilities | None = None

    def _new_router(self) -> MessageRouter:
        return MessageRouter(buffer_global_notifications=self._buffer_global_notifications)

    def __enter__(self) -> "CodexClient":
        self.start()
        return self

    def __exit__(self, _exc_type, _exc, _tb) -> None:
        self.close()

    def start(self) -> None:
        # Reserve either launch under the same lock. Never block shutdown on
        # a factory or Popen, and publish only the still-current attempt.
        opening = Future[None]()
        with self._lifecycle_lock:
            if self._closing:
                raise RuntimeError("Cannot restart Codex during shutdown")
            if self._retired:
                raise TransportClosedError("Create a new client after closing a custom connection")
            pending = self._opening
            if pending is None:
                if self._proc is not None or self._transport is not None:
                    return
                config = replace(self.config)
                if (
                    config.transport_factory is not None
                    and self._router is not self._initial_router
                ):
                    raise TransportClosedError("Use a fresh client for a custom connection")
                self._opening = opening
        if pending is not None:
            return pending.result()

        self._initial_router.fail_all(TransportClosedError("App Server transport is not running"))
        connection = None
        proc = None
        agent_dir = None
        capabilities = None
        try:
            if config.transport_factory is not None:
                if (
                    config.codex_bin is not None
                    or config.launch_args_override is not None
                    or config.config_overrides
                    or config.cwd is not None
                    or config.env is not None
                    or config.agents
                ):
                    raise ValueError(
                        "transport_factory cannot be combined with local launch options"
                    )
                try:
                    connection = TransportConnection(config.transport_factory(), self._new_router())
                except Exception:
                    raise TransportClosedError("Could not open App Server transport") from None
            else:
                env = os.environ.copy()
                if config.env:
                    env.update(config.env)
                if config.agents:
                    if config.launch_args_override is not None:
                        raise ValueError(
                            "CodexConfig.agents cannot be used with launch_args_override"
                        )
                    # A cancelled launch may finish after its replacement starts.
                    # Keep its files private until the process is published.
                    agent_dir = TemporaryDirectory(
                        prefix="codex-agents-", dir=agent_cache_dir(config.cwd, env)
                    )
                    config.config_overrides = (
                        *config.config_overrides,
                        *write_agent_configs(config.agents, Path(agent_dir.name)),
                    )
                proc, capabilities = self._launch_local(config, env)

            with self._lifecycle_lock:
                if self._opening is not opening:
                    raise TransportClosedError("Client closed during startup")
                # A local handle may have subscribed while the process was starting.
                router = (
                    connection.router
                    if connection is not None
                    else self._handle_router or self._new_router()
                )
                # Keep the callback settings, never a previous connection's pending answers.
                previous = self._router.user_input
                if previous is not None:
                    router.user_input = UserInput(
                        router,
                        previous.handler,
                        previous.timeout_s,
                        asynchronous=previous.asynchronous,
                    )
                self._transport = connection
                # Transfer process ownership before starting either reader. From
                # here, close or startup cleanup can detach it exactly once.
                self._proc, proc = proc, None
                self._agent_dir, agent_dir = agent_dir, None
                self._checkout_capabilities = capabilities
                self._stderr_lines = deque(maxlen=self._stderr_lines.maxlen)
                self._stderr_thread = None
                self._reader_thread = None
                if self._handle_router is not None and self._handle_router is not router:
                    self._handle_router.fail_all(
                        TransportClosedError("App Server connection changed")
                    )
                self._handle_router = None
                self._router = router
                if self._proc is not None:
                    self._start_stderr_drain_thread()
                self._start_reader_thread()
                self._opening = None
                opening.set_result(None)
        except BaseException as exc:
            stderr_thread = reader_thread = None
            writer = None
            with self._lifecycle_lock:
                if self._opening is opening:
                    self._opening = None
                    self._transport = None
                    self._checkout_capabilities = None
                    if self._proc is not None:
                        proc, self._proc = self._proc, None
                        # A caller can write as soon as the new router is visible.
                        writer, self._lock = self._lock, threading.Lock()
                        agent_dir, self._agent_dir = self._agent_dir, None
                        stderr_thread, reader_thread = self._stderr_thread, self._reader_thread
                        self._router.fail_all(
                            TransportClosedError("App Server reader failed to start")
                        )
                    opening.set_exception(exc)
            if connection is not None:
                connection.close(exc)
            with agent_dir if agent_dir is not None else nullcontext():
                if proc is not None:
                    self._stop_process(proc, stderr_thread, reader_thread, writer)
            raise

    @staticmethod
    def _launch_local(
        config: CodexConfig,
        env: dict[str, str],
    ) -> tuple[subprocess.Popen[str], CheckoutCapabilities | None]:
        path_dirs: tuple[Path, ...] = ()
        if config.launch_args_override is not None:
            args = list(config.launch_args_override)
        else:
            codex_bin = _resolve_codex_bin(config)
            if config.codex_bin is None:
                path_dirs = _installed_codex_path_dirs()
            args = [str(codex_bin)]
            for kv in config.config_overrides:
                args.extend(["--config", kv])
            args.extend(["app-server", "--listen", "stdio://"])

        _prepend_path_dirs(env, path_dirs)

        capabilities = None
        if config.launch_args_override is None:
            capabilities = CheckoutCapabilities(
                command=tuple(args[:-2]), cwd=config.cwd, env=env.copy()
            )

        proc = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            cwd=config.cwd,
            env=env,
            bufsize=1,
        )
        return proc, capabilities

    def _retire_launch(self) -> None:
        """Detach an async session before scheduling any blocking cleanup."""
        with self._lifecycle_lock:
            self._retired = True
            self._tools.retire()
            self._cancel_opening_locked()
            self._router.retire()

    def _cancel_opening_locked(self) -> None:
        if self._opening is not None:
            self._opening.set_exception(TransportClosedError("Client closed during startup"))
            self._opening = None

    def close(self) -> None:
        self._shutdown(TransportClosedError("Codex process is not running"))

    def _shutdown(
        self, reason: BaseException, *, failed_router: MessageRouter | None = None
    ) -> None:
        with self._lifecycle_lock:
            # A late failure from a retired reader must not close the new process.
            if self._closing or (failed_router is not None and failed_router is not self._router):
                return
            self._runtime_version = None
            self._checkout_capabilities = None
            self._cancel_opening_locked()
            transport, self._transport = self._transport, None
            proc, self._proc = self._proc, None
            agent_dir, self._agent_dir = self._agent_dir, None
            stderr_thread, reader_thread = self._stderr_thread, self._reader_thread
            writer = self._lock
            if proc is not None:
                self._tools.retire()
            if self._handle_router is not None:
                self._handle_router.fail_all(reason)
                self._handle_router = None
            if transport is not None:
                self._retired = True
                self._router.retire()
            elif proc is not None or self._router is self._initial_router:
                self._router.fail_all(reason)
            if transport is not None or proc is not None:
                # Releasing a callback can reenter close() from a finalizer.
                self._closing = True
                try:
                    self._tools.close()
                    self._tools = _ToolDispatcher()
                    self._lock = threading.Lock()
                finally:
                    self._closing = False
        if transport is not None:
            transport.close()
        if proc is not None:
            with agent_dir if agent_dir is not None else nullcontext():
                self._stop_process(proc, stderr_thread, reader_thread, writer)

    @staticmethod
    def _stop_process(
        proc: subprocess.Popen[str],
        stderr_thread: threading.Thread | None,
        reader_thread: threading.Thread | None,
        writer: LockType | None,
    ) -> None:
        def close_stdin() -> None:
            if proc.stdin is not None:
                with suppress(OSError):
                    proc.stdin.close()

        # A launcher may need EOF to exit. After detachment no new writes can
        # reach this pipe. If a write is in flight, signal the child first and
        # share the shutdown deadline between the write and the child.
        timeout = 2.0
        closer = None
        if writer is not None and writer.locked():
            proc.terminate()
            deadline = time.monotonic() + timeout
            if writer.acquire(timeout=timeout):
                writer.release()
                close_stdin()
            else:
                # A descendant can retain the pipe even after the child exits.
                # Don't block a new session on the buffered stream lock.
                closer = threading.Thread(target=close_stdin, daemon=True)
                closer.start()
            timeout = max(0.0, deadline - time.monotonic())
        else:
            close_stdin()
            proc.terminate()
        try:
            proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        if closer is not None:
            closer.join(timeout=0.5)
        for thread, pipe in (
            (stderr_thread, proc.stderr),
            (reader_thread, proc.stdout),
        ):
            # Startup can be interrupted before a reader takes ownership of its pipe.
            if thread is None or thread.ident is None:
                if pipe is not None:
                    pipe.close()
            elif thread is not threading.current_thread() and thread.is_alive():
                thread.join(timeout=0.5)

    def initialize(self) -> InitializeResponse:
        with self._lifecycle_lock:
            router = self._router
            self._runtime_version = None
        result = self._request(
            router,
            "initialize",
            {
                "clientInfo": {
                    "name": self.config.client_name,
                    "title": self.config.client_title,
                    "version": self.config.client_version,
                },
                "capabilities": {
                    "experimentalApi": self.config.experimental_api,
                },
            },
            response_model=InitializeResponse,
        )
        version = result.serverInfo.version if result.serverInfo is not None else None
        if not version or not version.strip():
            _, version = _split_user_agent(result.userAgent or "")
        with self._lifecycle_lock:
            router.ensure_open()
            self._runtime_version = version.split()[0] if version and version.strip() else None
            if router.user_input and self._runtime_version != "0.0.0":
                try:
                    require_runtime_version(self._runtime_version, minimum="0.149.0")
                except ValueError as exc:
                    raise CodexError(f"on_user_input: {exc}") from exc
        self._write_message({"method": "initialized"}, router)
        return result

    def request(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
    ) -> ModelT:
        router = getattr(self._request_context, "router", None) or self._router
        return self._request(router, method, params, response_model=response_model)

    def _request(
        self,
        router: MessageRouter,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
    ) -> ModelT:
        if router.user_input and method in {"thread/start", "thread/resume", "thread/fork"}:
            params = enable_user_input(params or {})
        params = self._prepare_request_params(method, params)
        result = self._request_raw(method, params, router=router)
        if not isinstance(result, dict):
            raise CodexError(f"{method} response must be a JSON object")
        response = response_model.model_validate(result)
        router.observe_response(response, params)
        return response

    def _prepare_request_params(self, method: str, params: JsonObject | None) -> JsonObject | None:
        runtime_fields = {
            "turn/start": ("toolOutput", "turnTrigger", "serviceTierForTurn"),
            "thread/resume": ("excludeTurns",),
            "thread/fork": ("excludeTurns",),
        }
        supplied_fields = [
            field
            for field in runtime_fields.get(method, ())
            if (params or {}).get(field) is not None
        ]
        if supplied_fields:
            try:
                if self._runtime_version == "0.0.0":
                    if self._checkout_capabilities is None:
                        raise ValueError(
                            "Cannot verify an unversioned CLI with a custom launch command"
                        )
                    supported = self._checkout_capabilities.fields[method]
                    if missing := set(supplied_fields) - supported:
                        raise ValueError(
                            f"The checkout does not support {', '.join(sorted(missing))}"
                        )
                else:
                    require_runtime_version(self._runtime_version)
            except ValueError as exc:
                raise CodexError(
                    f"{method} with {', '.join(supplied_fields)}: {exc}. "
                    "Configure CodexConfig.codex_bin with a supported CLI."
                ) from exc
        if self._agent_dir is not None and method in {
            "thread/start",
            "thread/resume",
            "thread/fork",
        }:
            if params and isinstance(config := params.get("config"), dict):
                params = {**params, "config": thread_agent_overrides(config)}
        return params

    def _request_on_router(
        self, router: MessageRouter, method: str, params: JsonObject, response_model: type[ModelT]
    ) -> ModelT:
        # Preserve request() overrides while pinning queued work to its original
        # connection. Concurrent calls and nested overrides need independent guards.
        previous = getattr(self._request_context, "router", None)
        self._request_context.router = router
        try:
            return self.request(method, params, response_model=response_model)
        finally:
            self._request_context.router = previous

    def _request_raw(
        self,
        method: str,
        params: JsonObject | None = None,
        *,
        router: MessageRouter | None = None,
    ) -> JsonValue:
        """Send a JSON-RPC request and wait for the reader thread to route its response."""
        if router is None:
            router = self._router
        return self._send_request(router, method, params, lambda value: value)

    def _send_request(
        self,
        router: MessageRouter,
        method: str,
        params: JsonObject | None,
        decode: Callable[[JsonValue], ResultT],
    ) -> ResultT:
        request_id = str(uuid.uuid4())
        waiter = router.create_response_waiter(request_id, decode)

        try:
            message: JsonObject = {"id": request_id, "method": method}
            if params is not None:
                message["params"] = params
            self._write_message(message, router)
        except BaseException:
            router.discard_response_waiter(request_id)
            raise

        return waiter.result()

    def notify(self, method: str, params: JsonObject | None = None) -> None:
        """Send a JSON-RPC notification without waiting for a response."""
        message: JsonObject = {"method": method}
        if params is not None:
            message["params"] = params
        self._write_message(message, self._router)

    def next_notification(self) -> Notification:
        """Return the next notification that is not scoped to an active turn."""
        return self._router.next_global_notification()

    def register_login_notifications(self, login_id: str) -> None:
        """Start routing notifications for one interactive login attempt."""
        self._router.register_login(login_id)

    def unregister_login_notifications(self, login_id: str) -> None:
        """Stop routing notifications for one interactive login attempt."""
        self._router.unregister_login(login_id)

    def next_login_notification(self, login_id: str) -> Notification:
        """Return the next routed notification for the requested login id."""
        return self._router.next_login_notification(login_id)

    def _subscribe_turn_notifications(
        self, turn_id: str, *, before_start: bool = False
    ) -> _TurnSubscription:
        if before_start:
            with self._lifecycle_lock:
                # Subscribe before the first local reader can discard an early completion.
                if self._router is self._initial_router and self.config.transport_factory is None:
                    if self._handle_router is None:
                        self._handle_router = self._new_router()
                    return self._handle_router.subscribe_turn(turn_id)
        return self._router.subscribe_turn(turn_id)

    def register_turn_notifications(self, turn_id: str) -> None:
        """Start routing notifications for one turn into its dedicated queue."""
        self._router.register_turn(turn_id)

    def unregister_turn_notifications(self, turn_id: str) -> None:
        """Stop routing notifications for one turn into its dedicated queue."""
        self._router.unregister_turn(turn_id)

    def next_turn_notification(self, turn_id: str) -> Notification:
        """Return the next routed notification for the requested turn id."""
        return self._router.next_turn_notification(turn_id)

    def register_goal_operation(self, thread_id: str) -> _GoalOperationState:
        """Register a private thread-scoped route for a logical goal turn."""
        return self._router.register_goal(thread_id)

    def reserve_goal_operation(self, thread_id: str) -> _GoalOperationState:
        """Reserve a private thread route before replacing its stored goal."""
        return self._router.reserve_goal(thread_id)

    def unregister_goal_operation(self, state: _GoalOperationState) -> None:
        """Release routing state for one logical goal turn."""
        self._router.unregister_goal(state)

    def next_goal_notification(self, state: _GoalOperationState) -> Notification:
        """Wait for the next notification in a logical goal turn."""
        return state.next_notification()

    def account_login_start(
        self,
        params: V2LoginAccountParams | JsonObject,
    ) -> LoginAccountResponse:
        router = self._router
        response = self._request(
            router,
            "account/login/start",
            _params_dict(params),
            response_model=LoginAccountResponse,
        )
        response_root = response.root
        if isinstance(
            response_root,
            ChatgptLoginAccountResponse | ChatgptDeviceCodeLoginAccountResponse,
        ):
            with self._lifecycle_lock:
                if router is not self._router:
                    raise TransportClosedError("Codex restarted during login")
                router.register_login(response_root.login_id)
        return response

    def account_login_cancel(self, login_id: str) -> CancelLoginAccountResponse:
        return self.request(
            "account/login/cancel",
            {"loginId": login_id},
            response_model=CancelLoginAccountResponse,
        )

    def account_read(
        self,
        params: V2GetAccountParams | JsonObject | None = None,
    ) -> GetAccountResponse:
        return self.request(
            "account/read",
            _params_dict(params),
            response_model=GetAccountResponse,
        )

    def account_logout(self) -> LogoutAccountResponse:
        return self.request("account/logout", None, response_model=LogoutAccountResponse)

    def _request_thread(
        self,
        method: str,
        payload: JsonObject,
        response_model: type[ThreadResponseT],
        tools: Sequence[_ToolInput] | None,
        registration: _ToolRegistration | None,
    ) -> ThreadResponseT:
        # Queued requests can outlive the submitting connection even without
        # tools. Keep both registration and delivery on that connection.
        router, dispatcher = self._router, self._tools
        if registration is not None and registration.owner is not dispatcher:
            raise TransportClosedError("Codex process changed before thread request")
        if tools is None:
            return self._request_on_router(router, method, payload, response_model)

        # A shared server can broadcast another subscriber's tool call with
        # the same thread ID. Only a local process can invoke Python functions.
        if self._transport is not None:
            raise ValueError("Python tools require a local App Server")
        if not self.config.experimental_api:
            raise ValueError("Python tools require experimental_api=True")
        loop = registration.loop if registration is not None else None
        handlers = _ThreadTools(tools, loop)
        # Resume and fork already have persisted declarations.
        if method == "thread/start":
            if "dynamicTools" in payload:
                raise ValueError("Pass either tools or dynamicTools")
            payload = {**payload, "dynamicTools": handlers.specs}

        def bind(result: JsonValue) -> ThreadResponseT:
            # Resume can replay an outstanding call immediately after its response.
            # Bind on the reader before it can dispatch that call.
            if not isinstance(result, dict):
                raise CodexError(f"{method} response must be a JSON object")
            if method == "thread/start" and payload.get("isolatedDynamicTools") is True:
                _require_isolated_thread(result)
            response = response_model.model_validate(result)
            with self._lifecycle_lock:
                router.ensure_open()
                dispatcher.register(response.thread.id, handlers, registration)
            return response

        if router.user_input:
            payload = enable_user_input(payload)
        params = self._prepare_request_params(method, payload)
        response = self._send_request(router, method, params, bind)
        router.observe_response(response, params)
        return response

    def thread_start(
        self,
        params: V2ThreadStartParams | JsonObject | None = None,
        *,
        tools: Sequence[_ToolInput] | None = None,
        _registration: _ToolRegistration | None = None,
    ) -> ThreadStartResponse:
        return self._request_thread(
            "thread/start",
            _params_dict(params),
            ThreadStartResponse,
            tools,
            _registration,
        )

    def thread_resume(
        self,
        thread_id: str,
        params: V2ThreadResumeParams | JsonObject | None = None,
        *,
        tools: Sequence[_ToolInput] | None = None,
        _registration: _ToolRegistration | None = None,
    ) -> ThreadResumeResponse:
        payload = {"threadId": thread_id, **_params_dict(params)}
        return self._request_thread(
            "thread/resume", payload, ThreadResumeResponse, tools, _registration
        )

    def thread_list(
        self, params: V2ThreadListParams | JsonObject | None = None
    ) -> ThreadListResponse:
        return self.request("thread/list", _params_dict(params), response_model=ThreadListResponse)

    def thread_read(self, thread_id: str, include_turns: bool = False) -> ThreadReadResponse:
        return self._thread_read(self._router, thread_id, include_turns)

    def _thread_read(
        self, router: MessageRouter, thread_id: str, include_turns: bool
    ) -> ThreadReadResponse:
        return self._request(
            router,
            "thread/read",
            {"threadId": thread_id, "includeTurns": include_turns},
            response_model=ThreadReadResponse,
        )

    def thread_fork(
        self,
        thread_id: str,
        params: V2ThreadForkParams | JsonObject | None = None,
        *,
        tools: Sequence[_ToolInput] | None = None,
        _registration: _ToolRegistration | None = None,
    ) -> ThreadForkResponse:
        payload = {"threadId": thread_id, **_params_dict(params)}
        return self._request_thread(
            "thread/fork", payload, ThreadForkResponse, tools, _registration
        )

    def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:
        return self.request(
            "thread/archive",
            {"threadId": thread_id},
            response_model=ThreadArchiveResponse,
        )

    def thread_unarchive(self, thread_id: str) -> ThreadUnarchiveResponse:
        return self.request(
            "thread/unarchive",
            {"threadId": thread_id},
            response_model=ThreadUnarchiveResponse,
        )

    def thread_delete(self, thread_id: str) -> ThreadDeleteResponse:
        return self.request(
            "thread/delete",
            {"threadId": thread_id},
            response_model=ThreadDeleteResponse,
        )

    def thread_set_name(self, thread_id: str, name: str) -> ThreadSetNameResponse:
        return self.request(
            "thread/name/set",
            {"threadId": thread_id, "name": name},
            response_model=ThreadSetNameResponse,
        )

    def thread_add_context(self, thread_id: str, text: str) -> None:
        """Append a standalone tool output to an idle thread's model history."""
        if not isinstance(text, str):
            raise TypeError("context must be a string")
        if not text.strip():
            raise ValueError("context must not be blank")

        # Injecting during an active turn can trigger another model request.
        # Serialize the idle check and append with turn starts on this client.
        with self._thread_start_lock(thread_id) as router:
            if (
                router.has_goal(thread_id)
                or router.has_active_turn(thread_id)
                or not isinstance(
                    self._thread_read(router, thread_id, include_turns=False).thread.status.root,
                    IdleThreadStatus,
                )
            ):
                raise InvalidRequestError(
                    -32600, f"thread must be idle before adding context: {thread_id}"
                )
            self._request(
                router,
                "thread/inject_items",
                {
                    "threadId": thread_id,
                    "items": [
                        {"type": "function_call_output", "name": "add_context", "output": text}
                    ],
                },
                response_model=ThreadInjectItemsResponse,
            )

    def thread_compact(self, thread_id: str) -> ThreadCompactStartResponse:
        return self.request(
            "thread/compact/start",
            {"threadId": thread_id},
            response_model=ThreadCompactStartResponse,
        )

    def thread_goal_clear(self, thread_id: str) -> ThreadGoalClearResponse:
        """Clear the persisted goal for a thread before replacing it."""
        return self._thread_goal_clear(self._router, thread_id)

    def _thread_goal_clear(self, router: MessageRouter, thread_id: str) -> ThreadGoalClearResponse:
        return self._request(
            router,
            "thread/goal/clear",
            {"threadId": thread_id},
            response_model=ThreadGoalClearResponse,
        )

    def thread_goal_set(
        self,
        thread_id: str,
        *,
        objective: str | None = None,
        status: ThreadGoalStatus | None = None,
    ) -> ThreadGoalSetResponse:
        """Create or update the persisted goal for a thread."""
        return self._thread_goal_set(self._router, thread_id, objective=objective, status=status)

    def _thread_goal_set(
        self,
        router: MessageRouter,
        thread_id: str,
        *,
        objective: str | None = None,
        status: ThreadGoalStatus | None = None,
    ) -> ThreadGoalSetResponse:
        payload: JsonObject = {"threadId": thread_id}
        if objective is not None:
            payload["objective"] = objective
        if status is not None:
            payload["status"] = status.value
        return self._request(
            router,
            "thread/goal/set",
            payload,
            response_model=ThreadGoalSetResponse,
        )

    def pause_goal(self, thread_id: str) -> ThreadGoalSetResponse:
        """Pause the active goal used by a logical goal turn."""
        return self.thread_goal_set(thread_id, status=ThreadGoalStatus.paused)

    def cancel_goal_operation(self, state: _GoalOperationState) -> None:
        """Best-effort cleanup after a logical goal operation is cancelled."""
        router = self._router
        if not router.owns_goal(state):
            return
        try:
            self._thread_goal_set(router, state.thread_id, status=ThreadGoalStatus.paused)
        except Exception:
            pass
        self._interrupt_goal_operation(router, state)

    def _interrupt_goal_operation(self, router: MessageRouter, state: _GoalOperationState) -> None:
        turn_id = state.turn_for_interrupt()
        if turn_id is None:
            return
        try:
            self._turn_interrupt(router, state.thread_id, turn_id)
        except InvalidRequestError as exc:
            if not exc.message.startswith("expected active turn id"):
                return
            next_turn_id = _active_turn_id_from_error(exc) or state.current_turn()
            if next_turn_id is None or next_turn_id == turn_id:
                return
            try:
                self._turn_interrupt(router, state.thread_id, next_turn_id)
            except Exception:
                pass
        except Exception:
            pass

    def start_goal_operation(
        self,
        thread_id: str,
        objective: str,
    ) -> tuple[_GoalOperationState, str]:
        """Start a logical goal and wait for its runtime-generated first turn."""
        with self._thread_start_lock(thread_id) as router:
            return self._start_goal_operation(router, thread_id, objective)

    def _start_goal_operation(
        self,
        router: MessageRouter,
        thread_id: str,
        objective: str,
    ) -> tuple[_GoalOperationState, str]:
        thread = self._thread_read(router, thread_id, include_turns=False).thread
        if not isinstance(thread.status.root, IdleThreadStatus):
            raise InvalidRequestError(
                -32600,
                f"thread must be idle before starting a goal: {thread_id}",
            )
        if thread.ephemeral or thread.path is None:
            raise InvalidRequestError(
                -32600,
                f"thread must be persisted before starting a goal: {thread_id}",
            )

        state = router.reserve_goal(thread_id)
        activated = False
        try:
            self._thread_goal_clear(router, thread_id)
            state.activate_turn_routing()
            self._thread_goal_set(
                router,
                thread_id,
                objective=objective,
                status=ThreadGoalStatus.active,
            )
            activated = True
            turn_id = state.wait_for_start(_GOAL_START_TIMEOUT_S)
            if turn_id is None:
                raise CodexError(
                    "timed out waiting for goal turn to start after "
                    f"{int(_GOAL_START_TIMEOUT_S)} seconds"
                )
            return state, turn_id
        except BaseException as exc:
            if activated or not isinstance(exc, InvalidRequestError):
                self.cancel_goal_operation(state)
            state.finish()
            router.unregister_goal(state)
            raise

    def turn_start(
        self,
        thread_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        params: V2TurnStartParams | JsonObject | None = None,
    ) -> TurnStartResponse:
        """Start a turn and register its notification queue as early as possible."""
        return self._start_turn(thread_id, input_items, params, for_handle=False)[0]

    @staticmethod
    def _check_no_active_goal(router: MessageRouter, thread_id: str) -> None:
        if router.has_goal(thread_id):
            raise InvalidRequestError(-32600, f"thread has an active goal operation: {thread_id}")

    def _resume_if_unloaded(
        self,
        router: MessageRouter,
        params: V2ThreadResumeParams,
        turn_params: V2TurnStartParams | JsonObject | None,
        cancelled: threading.Event | None = None,
    ) -> None:
        with self._thread_start_lock(params.thread_id, router):
            self._check_no_active_goal(router, params.thread_id)
            self._prepare_request_params("turn/start", _params_dict(turn_params))
            # The caller may have resumed with explicit permissions since unarchiving.
            # Rejoining a loaded thread can replay pending requests and in-progress items.
            thread = self._thread_read(router, params.thread_id, include_turns=False).thread
            if cancelled is not None and cancelled.is_set():
                return
            if isinstance(thread.status.root, NotLoadedThreadStatus):
                self._request_on_router(
                    router, "thread/resume", _params_dict(params), ThreadResumeResponse
                )

    def _start_turn(
        self,
        thread_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        params: V2TurnStartParams | JsonObject | None,
        for_handle: bool,
        router: MessageRouter | None = None,
        *,
        resume_params: V2ThreadResumeParams | None = None,
    ) -> tuple[TurnStartResponse, _TurnRegistration]:
        if resume_params is not None:
            if router is None:
                router = self._router
            self._resume_if_unloaded(router, resume_params, params)
        with self._thread_start_lock(thread_id, router) as router:
            self._check_no_active_goal(router, thread_id)
            payload: JsonObject = {
                **_params_dict(params),
                "threadId": thread_id,
                "input": self._normalize_input_items(input_items),
            }
            if router.user_input:
                self._check_user_input(router, thread_id)
            with router.pending_turn(thread_id) as cursors:
                started = self._request_on_router(router, "turn/start", payload, TurnStartResponse)
                with self._lifecycle_lock:
                    # Low-level callers keep only the ID and need this router to read its events.
                    if not for_handle and router is not self._router:
                        raise TransportClosedError("Codex restarted during turn start")
                    subscription = router.prepare_turn(
                        started.turn.id, thread_id, cursors, for_handle=for_handle
                    )
                    return started, subscription

    def _check_user_input(self, router: MessageRouter, thread_id: str) -> None:
        # Feature availability and overrides can vary across loaded threads,
        # even when the CLI advertises request_user_input to the model.
        cursor = None
        while True:
            page = self._request(
                router,
                "experimentalFeature/list",
                {"threadId": thread_id, "limit": 1000, "cursor": cursor},
                response_model=ExperimentalFeatureListResponse,
            )
            for feature in page.data:
                if feature.name == USER_INPUT_FEATURE and feature.enabled:
                    return
            cursor = page.next_cursor
            if cursor is None:
                raise CodexError(
                    f"on_user_input requires features.{USER_INPUT_FEATURE} enabled on this "
                    f"thread (Codex CLI {self._runtime_version or 'unknown'})"
                )

    @contextmanager
    def _thread_start_lock(
        self, thread_id: str, router: MessageRouter | None = None
    ) -> Generator[MessageRouter, None, None]:
        if router is None:
            router = self._router
        with self._thread_start_locks_guard:
            entry = self._thread_start_locks.get(thread_id)
            if entry is None:
                entry = _ThreadStartLock()
                self._thread_start_locks[thread_id] = entry
            entry.users += 1
        try:
            with entry.lock:
                if router is not self._router:
                    raise TransportClosedError("App Server changed while waiting to start a turn")
                router.ensure_open()
                yield router
        finally:
            with self._thread_start_locks_guard:
                entry.users -= 1
                if entry.users == 0:
                    self._thread_start_locks.pop(thread_id, None)

    def turn_interrupt(self, thread_id: str, turn_id: str) -> TurnInterruptResponse:
        return self._turn_interrupt(self._router, thread_id, turn_id)

    def _turn_interrupt(
        self, router: MessageRouter, thread_id: str, turn_id: str
    ) -> TurnInterruptResponse:
        handler = router.user_input
        with handler.interrupt(thread_id, turn_id) if handler else nullcontext():
            return self._request(
                router,
                "turn/interrupt",
                {"threadId": thread_id, "turnId": turn_id},
                response_model=TurnInterruptResponse,
            )

    def turn_steer(
        self,
        thread_id: str,
        expected_turn_id: str,
        input_items: list[JsonObject] | JsonObject | str,
    ) -> TurnSteerResponse:
        return self.request(
            "turn/steer",
            {
                "threadId": thread_id,
                "expectedTurnId": expected_turn_id,
                "input": self._normalize_input_items(input_items),
            },
            response_model=TurnSteerResponse,
        )

    def turn_set_model(self, thread_id: str, turn_id: str, model: str) -> bool:
        """Let the runtime check the exact active turn and model compatibility atomically."""
        if not isinstance(model, str):
            raise TypeError("model must be a string")
        if not model.strip():
            raise ValueError("model must be a nonempty model ID")
        result = self.request(
            "turn/settings/update",
            {"threadId": thread_id, "turnId": turn_id, "model": model},
            response_model=_TurnSettingsUpdateResponse,
        )
        return result.status == "applied"

    def mcp_server_status_list(self, params: ListMcpServerStatusParams) -> McpServerStatusPage:
        # RPC diagnostics, stderr and validation errors may echo sensitive wire data.
        try:
            page = self.request(
                "mcpServerStatus/list",
                _params_dict(params),
                response_model=ListMcpServerStatusResponse,
            )
        except JsonRpcError as exc:
            error: CodexError = type(exc)(exc.code, "MCP server status request failed")
        except (TransportClosedError, OSError):
            error = TransportClosedError("Transport closed during MCP status request")
        except (CodexError, UnicodeDecodeError, ValidationError):
            error = CodexError("Invalid MCP server status response")
        else:
            return McpServerStatusPage._from_wire(page)
        # Raise outside the handler so __context__ cannot expose the original exception.
        raise error

    def model_list(self, include_hidden: bool = False) -> ModelListResponse:
        return self.request(
            "model/list",
            {"includeHidden": include_hidden},
            response_model=ModelListResponse,
        )

    def request_with_retry_on_overload(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
        max_attempts: int = 3,
        initial_delay_s: float = 0.25,
        max_delay_s: float = 2.0,
    ) -> ModelT:
        return self._request_with_retry_on_overload(
            method,
            params,
            response_model=response_model,
            max_attempts=max_attempts,
            initial_delay_s=initial_delay_s,
            max_delay_s=max_delay_s,
            cancelled=None,
        )

    def _request_with_retry_on_overload(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
        max_attempts: int,
        initial_delay_s: float,
        max_delay_s: float,
        cancelled: threading.Event | None,
    ) -> ModelT:
        router = self._router

        retry_on_overload = partial(
            _retry_on_overload, cancelled=cancelled, before_retry=router.ensure_open
        )
        return retry_on_overload(
            partial(self._request, router, method, params, response_model=response_model),
            max_attempts=max_attempts,
            initial_delay_s=initial_delay_s,
            max_delay_s=max_delay_s,
        )

    def wait_for_turn_completed(self, turn_id: str) -> TurnCompletedNotification:
        """Block on the routed turn stream until the matching completion arrives."""
        router = self._router
        subscription = router.register_turn(
            turn_id, allow_new=router is not self._initial_router
        ).cursor
        try:
            while True:
                notification = subscription.next()
                if completed := _turn_completion(notification, turn_id):
                    return completed
        finally:
            subscription.close()

    def wait_for_login_completed(
        self,
        login_id: str,
    ) -> AccountLoginCompletedNotification:
        """Block until the matching interactive login attempt completes."""
        router = self._router
        if router is self._initial_router:
            raise TransportClosedError("App Server transport is not running")
        router.register_login(login_id)
        try:
            while True:
                notification = router.next_login_notification(login_id)
                if (
                    notification.method == "account/login/completed"
                    and isinstance(notification.payload, AccountLoginCompletedNotification)
                    and notification.payload.login_id == login_id
                ):
                    return notification.payload
        finally:
            router.unregister_login(login_id)

    def stream_text(
        self,
        thread_id: str,
        text: str,
        params: V2TurnStartParams | JsonObject | None = None,
    ) -> Iterator[AgentMessageDeltaNotification]:
        """Yield agent-message deltas and raise TurnFailedError if the turn fails."""
        started, registration = self._start_turn(thread_id, text, params, for_handle=False)
        turn_id = started.turn.id
        try:
            while True:
                notification = registration.cursor.next()
                if delta := _turn_delta(notification, turn_id):
                    yield delta
                elif completed := _turn_completion(notification, turn_id):
                    _run._raise_for_failed_turn(completed.turn)
                    break
        finally:
            registration.cursor.close()

    def _coerce_notification(self, method: str, params: object) -> Notification:
        params_dict = params if isinstance(params, dict) else {}

        model = NOTIFICATION_MODELS.get(method)
        if model is None:
            return Notification(method=method, payload=UnknownNotification(params=params_dict))

        try:
            payload = model.model_validate(params_dict)
        except Exception:  # noqa: BLE001
            return Notification(method=method, payload=UnknownNotification(params=params_dict))
        return Notification(method=method, payload=payload)

    def _normalize_input_items(
        self,
        input_items: list[JsonObject] | JsonObject | str,
    ) -> list[JsonValue]:
        if isinstance(input_items, str):
            return [{"type": "text", "text": input_items}]
        if isinstance(input_items, dict):
            return [input_items]
        return list(input_items)

    def _start_stderr_drain_thread(self) -> None:
        if self._proc is None or self._proc.stderr is None:
            return
        stderr = self._proc.stderr
        # Keep draining diagnostics after invalid bytes so a full pipe cannot block replies.
        if isinstance(stderr, io.TextIOWrapper):
            stderr.reconfigure(errors="replace")

        lines = self._stderr_lines

        def _drain() -> None:
            with stderr:
                for line in stderr:
                    lines.append(line.rstrip("\n"))

        self._stderr_thread = threading.Thread(target=_drain, daemon=True)
        self._stderr_thread.start()

    def _start_reader_thread(self) -> None:
        """Bind the reader and any delayed replies to this connection."""
        stdout = self._proc.stdout if self._proc is not None else None
        self._reader_thread = threading.Thread(
            target=self._reader_loop,
            args=(stdout, self._router, self._tools, self._transport),
            daemon=True,
        )
        self._reader_thread.start()

    def _reader_loop(
        self,
        stdout: IO[str] | None,
        router: MessageRouter,
        dispatcher: _ToolDispatcher,
        transport: TransportConnection | None = None,
    ) -> None:
        """Continuously classify transport messages into requests, responses, and events."""

        def send_tool_reply(claim: Callable[[], JsonObject | None]) -> None:
            # A worker may finish after close or even after a new process starts.
            with suppress(OSError, ValueError, TransportClosedError):
                self._write_message(claim, router)

        def disconnect(exc: BaseException) -> None:
            if transport is not None:
                transport.close(exc)
            elif not router.closed:
                self._shutdown(exc, failed_router=router)

        def reply(claim: Callable[[], JsonObject | None]) -> None:
            try:
                self._write_message(claim, router)
            except (TransportClosedError, OSError, ValueError):
                disconnect(TransportClosedError("Could not send user input"))

        try:
            while True:
                if transport is not None:
                    msg = transport.read_message()
                elif stdout is not None:
                    msg = self._read_message(stdout)
                else:
                    raise TransportClosedError("App Server transport is not running")
                router.ensure_open()
                if "method" in msg and "id" in msg:
                    if (
                        transport is None
                        and msg["method"] == "item/tool/call"
                        and dispatcher.dispatch(msg, send_tool_reply)
                    ):
                        continue
                    if msg["method"] == "item/tool/requestUserInput" and router.user_input:
                        router.user_input.dispatch(msg, reply)
                        continue
                    response = self._handle_server_request(msg, local=transport is None)
                    self._write_message({"id": msg["id"], "result": response}, router)
                    continue
                if "method" in msg and "id" not in msg:
                    method = msg["method"]
                    if isinstance(method, str):
                        notification = self._coerce_notification(method, msg.get("params"))
                        if isinstance(notification.payload, ServerRequestResolvedNotification):
                            dispatcher.cancel(notification.payload.request_id.root)
                        elif isinstance(
                            notification.payload,
                            (
                                ThreadArchivedNotification,
                                ThreadClosedNotification,
                                ThreadDeletedNotification,
                            ),
                        ):
                            dispatcher.finish(notification.payload.thread_id)
                        elif isinstance(notification.payload, TurnCompletedNotification):
                            dispatcher.finish(
                                notification.payload.thread_id, notification.payload.turn.id
                            )
                        router.route_notification(notification)
                    continue
                router.route_response(msg)
        except BaseException as exc:
            disconnect(exc)
        finally:
            if stdout is not None:
                stdout.close()

    def _stderr_tail(self, limit: int = 40) -> str:
        return "\n".join(list(self._stderr_lines)[-limit:])

    def _handle_server_request(self, msg: dict[str, JsonValue], *, local: bool) -> JsonObject:
        method = msg["method"]
        params = msg.get("params")
        if not isinstance(method, str):
            return {}
        if self._approval_handler is not None:
            return self._approval_handler(method, params if isinstance(params, dict) else None)
        if method == "item/tool/call":
            return _tool_reply("Tool is not registered for this thread", success=False)
        # A shared server can broadcast another subscriber's approval request.
        # Decide from the requesting connection, never mutable client state.
        if method in ("item/commandExecution/requestApproval", "item/fileChange/requestApproval"):
            return {"decision": "accept" if local else "decline"}
        return {}

    def _write_message(
        self, payload: JsonObject | Callable[[], JsonObject | None], router: MessageRouter
    ) -> None:
        # Serialize caller data before writing. Claim queued replies only under the
        # original connection's write lock, after checking it is still open.
        line = None if callable(payload) else json.dumps(payload) + "\n"
        try:
            with self._lock:
                transport = self._transport
                proc = self._proc
                if router is not self._router:
                    raise TransportClosedError("App Server connection changed")
                router.ensure_open()
                message = payload if isinstance(payload, dict) else payload()
                if message is None:
                    return
                if transport is not None:
                    transport.write_message(message)
                    return
                if proc is None or proc.stdin is None:
                    raise TransportClosedError("Codex process is not running")
                if line is None:
                    line = json.dumps(message) + "\n"
                proc.stdin.write(line)
                proc.stdin.flush()
        except (OSError, ValueError) as exc:
            # A concurrent close may have released a writer blocked in the pipe.
            router.ensure_open()
            self._shutdown(exc, failed_router=router)
            raise

    def _read_message(self, stdout: IO[str]) -> dict[str, JsonValue]:
        line = stdout.readline()
        if not line:
            raise TransportClosedError(
                f"Codex process closed stdout. stderr_tail={self._stderr_tail()[:2000]}"
            )

        try:
            message = json.loads(line)
        except json.JSONDecodeError as exc:
            raise CodexError(f"Invalid JSON-RPC line: {line!r}") from exc

        if not isinstance(message, dict):
            raise CodexError(f"Invalid JSON-RPC payload: {message!r}")
        return message


def default_codex_home() -> str:
    return str(Path.home() / ".codex")
