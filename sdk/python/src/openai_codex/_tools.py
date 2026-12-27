"""Run explicitly registered Python functions for app-server dynamic tool calls."""

import asyncio
import inspect
import json
import threading
from collections.abc import Callable, Generator, Sequence
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
from functools import partial, wraps
from typing import Any

from pydantic import TypeAdapter, ValidationError
from pydantic.json_schema import GenerateJsonSchema, JsonSchemaValue
from pydantic_core import core_schema

from .generated.v2_all import FunctionDynamicToolSpec
from .models import JsonObject, JsonValue


class _ToolJsonSchema(GenerateJsonSchema):
    def default_schema(self, schema: core_schema.WithDefaultSchema) -> JsonSchemaValue:
        # Keep Python defaults local, including defaults on nested models.
        return self.generate_inner(schema["schema"])


def _check_tool_aliases(node: dict[str, Any], config: dict[str, Any]) -> None:
    # Only advertise keys the validator will actually bind. Otherwise it can
    # silently substitute a default or overwrite a validated value with an extra.
    kind = node.get("type")
    arguments = kind in ("arguments", "arguments-v3")
    with_names = config.get("validate_by_name", False)
    extras = config.get("extra_fields_behavior") == "allow"
    if arguments:
        with_names = node.get("validate_by_name", False)
        extras = node.get("var_kwargs_schema") is not None
        fields = [(a["name"], a.get("alias")) for a in node["arguments_schema"]]
    elif kind in ("model-fields", "typed-dict"):
        fields = [(name, field.get("validation_alias")) for name, field in node["fields"].items()]
    elif kind == "dataclass-args":
        fields = [(f["name"], f.get("validation_alias")) for f in node["fields"]]
    else:
        return

    seen: set[str] = set()
    for name, alias in fields:
        if alias is None or alias == name:
            keys = {name}
        elif extras or not config.get("validate_by_alias", True):
            raise ValueError(f"Tool alias for {name} can be ignored or overwritten")
        elif isinstance(alias, list):
            # Only nested AliasChoices with single keys are represented
            # correctly in both the schema and the validator.
            if arguments or any(not isinstance(path, list) or len(path) != 1 for path in alias):
                raise ValueError(f"Use a single key for the tool alias on {name}")
            keys = {path[0] for path in alias}
        else:
            keys = {alias}
        if with_names:
            keys.add(name)
        if seen.intersection(keys):
            raise ValueError(f"Tool arguments must use distinct aliases: {name}")
        seen.update(keys)


def _tool_input_schema(adapter: TypeAdapter[Any]) -> dict[str, Any]:
    # Pydantic validates Iterable items only as the callback consumes them.
    # Inspect the validator schema because a JSON Schema override can hide this.
    def check_eager(node: object, config: dict[str, Any]) -> None:
        if isinstance(node, dict):
            kind = node.get("type")
            if kind in ("model", "dataclass", "typed-dict"):
                config = node.get("config", {})
            _check_tool_aliases(node, config)
            if kind == "generator":
                raise TypeError(
                    "Use list[T] instead of Iterable[T] to validate arguments before tool calls"
                )
            for key, value in node.items():
                if isinstance(kind, str) and key in ("metadata", "default", "serialization"):
                    continue
                check_eager(value, config)
        elif isinstance(node, (list, tuple)):
            for item in node:
                check_eager(item, config)

    check_eager(adapter.core_schema, {})
    return adapter.json_schema(schema_generator=_ToolJsonSchema)


def _tool_text(text: str) -> str:
    # The app-server JSON parser rejects lone surrogates, which can occur in
    # Python filesystem paths. Preserve valid pairs and replace only unpaired ones.
    if text.isascii():
        return text
    return text.encode("utf-16-le", "surrogatepass").decode("utf-16-le", "replace")


def _tool_reply(text: str, *, success: bool) -> JsonObject:
    return {"success": success, "contentItems": [{"type": "inputText", "text": text}]}


def _function_reply(value: object) -> JsonObject:
    text = _tool_text(value) if isinstance(value, str) else json.dumps(value, allow_nan=False)
    return _tool_reply(text, success=True)


@dataclass
class _Tool:
    prepare: Callable[[JsonObject], Callable[[], Any]]
    loop: asyncio.AbstractEventLoop | None
    previous: "_Tool | None" = None
    withdrawn: bool = False


class _ThreadTools:
    def __init__(
        self,
        functions: Sequence[Callable[..., object]],
        loop: asyncio.AbstractEventLoop | None,
    ) -> None:
        self.handlers: dict[str, _Tool] = {}
        self.specs: list[JsonValue] = [self._bind(fn, loop) for fn in functions]

    def _bind(
        self,
        fn: Callable[..., object],
        loop: asyncio.AbstractEventLoop | None,
    ) -> JsonObject:
        if not (inspect.isfunction(fn) or inspect.ismethod(fn)):
            raise TypeError("Tools must be Python functions or bound methods")
        name = fn.__name__
        description = inspect.getdoc(fn) or ""
        is_async = inspect.iscoroutinefunction(fn)

        # TypeAdapter calls its target during validation. Defer the actual
        # function so a withdrawn replay never starts it or creates a coroutine.
        @wraps(fn)
        def defer(*args: Any, **kwargs: Any) -> Callable[[], object]:
            return partial(fn, *args, **kwargs)

        adapter = TypeAdapter(defer)
        schema = _tool_input_schema(adapter)
        if schema.get("type") != "object":
            raise TypeError(f"Tool {name} must take named arguments")

        def prepare_function(arguments: JsonObject) -> Callable[[], Any]:
            # Preserve JSON validation for types such as dates and UUIDs.
            return adapter.validate_json(json.dumps(arguments, allow_nan=False), strict=True)

        handler = _Tool(prepare_function, loop if is_async else None)
        if name in {"exec_command", "shell_command"}:
            raise ValueError(f"Reserved tool name: {name}")
        if name in self.handlers:
            raise ValueError(f"Duplicate tool name: {name}")
        if is_async and loop is None:
            raise TypeError(f"Use AsyncCodex for async tool {name}")
        self.handlers[name] = handler
        spec = FunctionDynamicToolSpec(
            type="function", name=name, description=description, input_schema=schema
        )
        return spec.model_dump(by_alias=True, exclude_none=True, mode="json")


@dataclass
class _PendingCall:
    thread_id: str
    turn_id: str | None
    tool: _Tool | None
    future: Future[object] | None = None

    def cancel(self) -> None:
        if self.future is not None:
            self.future.cancel()


@dataclass
class _ToolRegistration:
    owner: "_ToolDispatcher"
    loop: asyncio.AbstractEventLoop
    cancelled: bool = False
    thread_id: str | None = None
    installed: dict[str, _Tool] = field(default_factory=dict)


class _ToolDispatcher:
    """Keep user code off the stdout reader so tools can make other SDK calls."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._threads: dict[str, dict[str, _Tool]] = {}
        self._workers = ThreadPoolExecutor(thread_name_prefix="codex-tool")
        # Sync callbacks can wait for an async tool on another turn.
        self._validation = ThreadPoolExecutor(thread_name_prefix="codex-tool-validation")
        # A callback can be waiting for another turn whose reply must be sent.
        self._replies = ThreadPoolExecutor(max_workers=1, thread_name_prefix="codex-tool-reply")
        self._pending: dict[str | int, _PendingCall] = {}
        self._retired = False

    def retire(self) -> None:
        """Stop new invocations immediately, even if the shutdown worker is busy."""
        with self._lock:
            self._retired = True

    @contextmanager
    def pending_registration(self) -> Generator[_ToolRegistration, None, None]:
        registration = _ToolRegistration(self, asyncio.get_running_loop())
        try:
            yield registration
        except asyncio.CancelledError:
            # Cancelling to_thread leaves the response decoder on the reader.
            # Order cancellation, registration and dispatch under the same lock.
            with self._lock:
                registration.cancelled = True
                if registration.thread_id is not None:
                    self._withdraw(registration.thread_id, registration.installed)
                withdrawn = [
                    call.future
                    for call in self._pending.values()
                    if call.tool is not None and call.tool.withdrawn and call.future is not None
                ]
            # Cancelling a future can immediately reenter the dispatcher.
            for future in withdrawn:
                future.cancel()
            raise
        else:
            with self._lock:
                previous = [tool.previous for tool in registration.installed.values()]
                for tool in registration.installed.values():
                    tool.previous = None
            # Dropping a handler can run application code that reenters the dispatcher.
            del previous

    def _withdraw(self, thread_id: str, installed: dict[str, _Tool]) -> None:
        current = self._threads.get(thread_id)
        if current is None:
            return
        for key, tool in installed.items():
            tool.withdrawn = True
            if current.get(key) is not tool:
                continue  # A newer resume owns this name.
            previous = tool.previous
            while previous is not None and previous.withdrawn:
                previous = previous.previous
            if previous is None:
                del current[key]
            else:
                current[key] = previous
        if not current:
            del self._threads[thread_id]

    def register(
        self, thread_id: str, tools: _ThreadTools, registration: _ToolRegistration | None = None
    ) -> None:
        with self._lock:
            if registration is not None and registration.cancelled:
                return
            # Resuming a live thread may rebind only some of its saved declarations.
            current = self._threads.setdefault(thread_id, {})
            if registration is None:
                # Keep current alive until the lock is released.
                self._threads[thread_id] = current | tools.handlers
                return
            # Replay must see the new handlers immediately, even before the
            # awaiting caller receives the response. Keep their predecessors
            # until that caller either accepts the bindings or cancels.
            registration.thread_id = thread_id
            for key, tool in tools.handlers.items():
                bound = replace(tool, previous=current.get(key))
                current[key] = registration.installed[key] = bound

    def dispatch(
        self, msg: JsonObject, send: Callable[[Callable[[], JsonObject | None]], None]
    ) -> bool:
        request_id, params = msg["id"], msg.get("params")
        if not isinstance(request_id, (str, int)) or not isinstance(params, dict):
            return False
        thread_id, turn_id = params.get("threadId"), params.get("turnId")
        name, arguments = params.get("tool"), params.get("arguments")
        if not isinstance(thread_id, str):
            return False
        if not isinstance(name, str) or params.get("namespace") is not None:
            return False
        with self._lock:
            if self._retired:
                return False
            # Resume can replay an outstanding request, even after we sent the reply.
            if request_id in self._pending:
                return True
            tools = self._threads.get(thread_id)
            if tools is None:
                return False
            tool = tools.get(name)
            if tool is None:
                return False  # Let the low-level handler serve other saved tools.
            pending = _PendingCall(thread_id, turn_id if isinstance(turn_id, str) else None, tool)

            def reply(result: JsonObject) -> None:
                def claim() -> JsonObject | None:
                    # The writer may wait behind a full pipe. Check ownership
                    # after acquiring the write lock, without holding ours for I/O.
                    with self._lock:
                        if self._pending.get(request_id) is not pending:
                            return None
                        pending.future = None
                        pending.tool = None
                        if tool.withdrawn:
                            return {
                                "id": request_id,
                                "result": _tool_reply("Python tool failed", success=False),
                            }
                        return {"id": request_id, "result": result}

                send(claim)

            def fail(message: str) -> bool:
                self._pending[request_id] = pending
                self._replies.submit(reply, _tool_reply(message, success=False))
                return True

            if not isinstance(turn_id, str) or not isinstance(arguments, dict):
                return fail("Invalid tool call")

            def check_active() -> None:
                # Resume cancellation can withdraw the handler while the server
                # still expects a reply. Only a cancelled request suppresses it.
                with self._lock:
                    if (
                        self._retired
                        or self._pending.get(request_id) is not pending
                        or tool.withdrawn
                    ):
                        raise asyncio.CancelledError

            def prepare() -> Callable[[], Any]:
                check_active()
                return tool.prepare(arguments)

            def invoke_sync() -> object:
                call = prepare()
                check_active()
                return call()

            async def invoke_async() -> object:
                try:
                    call = await asyncio.get_running_loop().run_in_executor(
                        self._validation, prepare
                    )
                    check_active()
                    return await call()
                except (SystemExit, KeyboardInterrupt) as exc:
                    # asyncio re-raises these on the host loop even if the task has a waiter.
                    raise RuntimeError("Python tool exited") from exc

            if tool.loop is None:
                future = self._workers.submit(invoke_sync)
            else:
                if not tool.loop.is_running():
                    return fail("Tool loop closed")
                call = invoke_async()
                try:
                    future = asyncio.run_coroutine_threadsafe(call, tool.loop)
                except RuntimeError:
                    call.close()
                    return fail("Tool loop closed")
            pending.future = future
            self._pending[request_id] = pending

        def send_result(done: Future[object]) -> None:
            try:
                result = _function_reply(done.result())
            except ValidationError:
                result = _tool_reply("Invalid tool arguments", success=False)
            except BaseException:
                # Even a callback that exits its worker must produce a terminal reply.
                # Exception messages and tracebacks can contain private application data.
                result = _tool_reply("Python tool failed", success=False)
            reply(result)

        def complete(done: Future[object]) -> None:
            # The callback can run on the asyncio loop or the reader. Keep blocking
            # writes on a worker and discard results for requests the server withdrew.
            with self._lock:
                if self._pending.get(request_id) is pending:
                    self._replies.submit(send_result, done)

        future.add_done_callback(complete)
        return True

    def cancel(self, request_id: str | int) -> None:
        with self._lock:
            pending = self._pending.pop(request_id, None)
        if pending is not None:
            pending.cancel()

    def finish(self, thread_id: str, turn_id: str | None = None) -> None:
        """Release calls for a completed turn, or all bindings for an unloaded thread."""
        # Interrupted turns can withdraw calls without serverRequest/resolved.
        with self._lock:
            removed = self._threads.pop(thread_id, None) if turn_id is None else None
            cancelled = [
                self._pending.pop(key)
                for key, call in list(self._pending.items())
                if call.thread_id == thread_id and (turn_id is None or call.turn_id == turn_id)
            ]
        del removed
        for call in cancelled:
            call.cancel()

    def close(self) -> None:
        with self._lock:
            threads, self._threads = self._threads, {}
            pending, self._pending = self._pending, {}
        del threads
        for call in pending.values():
            call.cancel()
        self._workers.shutdown(wait=False, cancel_futures=True)
        self._validation.shutdown(wait=False, cancel_futures=True)
        self._replies.shutdown(wait=False, cancel_futures=True)
