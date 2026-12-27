"""Handle agent questions without running application code on the stdio reader."""

import asyncio
import inspect
import threading
import time
from collections import Counter
from collections.abc import Awaitable, Callable, Generator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass
from typing import TYPE_CHECKING, cast

from .errors import CodexError
from .generated.v2_all import ToolRequestUserInputParams
from .models import JsonObject

if TYPE_CHECKING:
    from ._message_router import MessageRouter, _TurnState

FEATURE = "default_mode_request_user_input"
_MAX_CALLBACKS = 16
Answers = Mapping[str, str] | None
UserInputHandler = Callable[[ToolRequestUserInputParams], Answers]
AsyncUserInputHandler = Callable[[ToolRequestUserInputParams], Awaitable[Answers]]
Reply = Callable[[Callable[[], JsonObject | None]], None]


def enable_user_input(params: JsonObject) -> JsonObject:
    """Enable questions in Default mode without changing other thread settings."""
    config = params.get("config") or {}
    key = f"features.{FEATURE}"
    if not isinstance(config, dict) or not isinstance(features := config.get("features", {}), dict):
        raise CodexError("on_user_input requires a features table")
    if config.get(key, True) is not True or features.get(FEATURE, True) is not True:
        raise CodexError(f"on_user_input conflicts with disabled {key}")
    if "features" in config:
        return {**params, "config": {**config, "features": {**features, FEATURE: True}}}
    return {**params, "config": {**config, key: True}}


def _answers(request: ToolRequestUserInputParams, answers: Answers) -> JsonObject:
    if not isinstance(answers, Mapping) or set(answers) != {q.id for q in request.questions}:
        return {}
    result: JsonObject = {}
    for question in request.questions:
        value = answers[question.id]
        if type(value) is not str or not value.strip():
            return {}
        if (
            question.options
            and not question.is_other
            and all(value != option.label for option in question.options)
        ):
            return {}
        result[question.id] = {"answers": [value]}
    return result


@dataclass(eq=False, repr=False)
class _Pending:
    id: str | int
    key: tuple[str, str]
    deadline: float
    answers: JsonObject | None = None
    loop: asyncio.AbstractEventLoop | None = None
    task: asyncio.Task[None] | None = None

    def bind(self, state: "_TurnState") -> None:
        if self.loop is None and self.key == (state.input_thread, state.id):
            self.loop = state.input_loop

    @property
    def stranded(self) -> bool:
        return self.answers is None and self.loop is not None and self.loop.is_closed()


class UserInput:
    """The router condition guards both turn ownership and pending requests."""

    def __init__(
        self,
        router: "MessageRouter",
        handler: UserInputHandler | AsyncUserInputHandler,
        timeout_s: float,
        *,
        asynchronous: bool = False,
    ) -> None:
        if not callable(handler) or (not asynchronous and inspect.iscoroutinefunction(handler)):
            raise TypeError("on_user_input must be a compatible callable")
        if not 0 < timeout_s <= threading.TIMEOUT_MAX:
            raise ValueError("user_input_timeout_s must be a positive finite timeout")
        self.router = router
        self.condition = router._turn_condition
        self.handler = handler
        self.timeout_s = timeout_s
        self.asynchronous = asynchronous
        self.pending: dict[str | int, _Pending] = {}
        self.interrupts: Counter[tuple[str, str]] = Counter()
        self.serving: set[_Pending] = set()
        self.running: set[_Pending] = set()
        self.ready: dict[_Pending, Reply] = {}
        self.writing = False

    def activate(self, state: "_TurnState") -> None:
        with self.condition:
            # Capture the claiming loop even for requests that precede the
            # turn/start response. The worker may run after that loop closes.
            state.input_loop = asyncio.get_running_loop()
            for pending in self.serving:
                pending.bind(state)
            self.condition.notify_all()

    def dispatch(self, msg: JsonObject, reply: Reply) -> None:
        deadline = time.monotonic() + self.timeout_s
        request_id = msg.get("id")
        if type(request_id) is not str and type(request_id) is not int:
            return
        params = msg.get("params")
        try:
            request = ToolRequestUserInputParams.model_validate(params, strict=True, by_name=False)
            key = (request.thread_id, request.turn_id)
            ids = {q.id for q in request.questions}
            if (
                not ids
                or len(ids) != len(request.questions)
                or any(q.is_secret is None or q.is_other is None for q in request.questions)
                or not all(
                    value.strip()
                    for value in (*ids, request.item_id, request.thread_id, request.turn_id)
                )
            ):
                raise ValueError
        except ValueError:
            # Preserve routing for malformed questions without retaining the payload.
            thread = params.get("threadId") if isinstance(params, dict) else None
            turn = params.get("turnId") if isinstance(params, dict) else None
            key = (thread if isinstance(thread, str) else "", turn if isinstance(turn, str) else "")
            request = None
        with self.condition:
            if self.router.closed or request_id in self.pending:
                return
            # A loop can disappear without cancelling its subscription. Wake
            # those requests to decline, retaining their ids until write time.
            stranded = [p for p in self.serving if p.stranded]
            if stranded:
                for p in stranded:
                    p.deadline = 0
                self.condition.notify_all()
            pending = _Pending(request_id, key, deadline)
            self.pending[request_id] = pending
            if state := self.router._turn_states.get(key[1]):
                pending.bind(state)
            count = len(self.serving)
            if (
                request is None
                or pending.stranded
                or count - len(stranded) >= _MAX_CALLBACKS
                or count >= 2 * _MAX_CALLBACKS
            ):
                # Even a decline must wait for in-flight interrupts. Bound
                # the number of workers while writes are stalled.
                pending.deadline = 0
                self._queue_reply(pending, reply)
            else:
                self.serving.add(pending)
                threading.Thread(
                    target=self._serve, args=(pending, request, reply), daemon=True
                ).start()

    def _live(self, p: _Pending) -> bool:
        return self.pending.get(p.id) is p and time.monotonic() < p.deadline

    def _serve(self, p: _Pending, request: ToolRequestUserInputParams, reply: Reply) -> None:
        started = False
        try:
            with self.condition:
                # The reader can see a question before turn/start's caller wakes up.
                while self._live(p):
                    state = self.router._turn_states.get(request.turn_id)
                    if state and state.input_thread == request.thread_id and not state.completed:
                        if not self.asynchronous:
                            threading.Thread(
                                target=self._sync, args=(p, request), daemon=True
                            ).start()
                            started = True
                            break
                        if p.loop is not None:
                            p.loop.call_soon_threadsafe(
                                lambda: asyncio.create_task(self._async(p, request))
                            )
                            started = True
                            break
                    elif request.thread_id not in self.router._pending_turn_requests:
                        break
                    self.condition.wait(p.deadline - time.monotonic())
                while started and self._live(p) and p.answers is None:
                    self.condition.wait(p.deadline - time.monotonic())
                if p.task and p.answers is None:
                    p.task.get_loop().call_soon_threadsafe(p.task.cancel)
        except RuntimeError:
            # An application loop can close while its subscription is still alive.
            pass

        with self.condition:
            if self.pending.get(p.id) is p:
                self._queue_reply(p, reply)

    def _queue_reply(self, p: _Pending, reply: Reply) -> None:
        self.serving.discard(p)
        self.ready[p] = reply
        if not self.writing:
            self.writing = True
            threading.Thread(target=self._write_ready, daemon=True).start()
        self.condition.notify_all()

    def _write_ready(self) -> None:
        # One writer also handles overflow. Skip turns awaiting an interrupt
        # result so unrelated turns can still receive their answers.
        while True:
            with self.condition:
                if not self.ready:
                    self.writing = False
                    return
                for p in self.ready:
                    if not self.interrupts[p.key]:
                        reply = self.ready[p]
                        break
                else:
                    self.condition.wait()
                    continue
            reply(lambda p=p: self._claim(p))

    def _claim(self, p: _Pending) -> JsonObject | None:
        # Called under the transport write lock. A queued answer may already
        # have expired or been resolved by a different client.
        with self.condition:
            if self.pending.get(p.id) is not p or self.interrupts[p.key]:
                return None
            answers = p.answers if self._live(p) else None
            self._remove(p)
            return {"id": p.id, "result": {"answers": answers or {}}}

    @contextmanager
    def _callback(self, p: _Pending) -> Generator[JsonObject | None, None, None]:
        # A closed loop can discard queued tasks or strand a running task
        # before its finally block. Count only started callbacks on live loops.
        with self.condition:
            self.running = {active for active in self.running if not active.stranded}
            admitted = self._live(p) and len(self.running) < _MAX_CALLBACKS
            if admitted:
                self.running.add(p)
                if self.asynchronous:
                    p.task = asyncio.current_task()
        answers: JsonObject = {}
        try:
            yield answers if admitted else None
        except BaseException:
            # Keep secrets and application exceptions out of diagnostics.
            answers.clear()
        finally:
            with self.condition:
                self.running.discard(p)
                p.answers = answers
                self.condition.notify_all()

    def _sync(self, p: _Pending, request: ToolRequestUserInputParams) -> None:
        with self._callback(p) as answers:
            if answers is None:
                return
            result = cast(UserInputHandler, self.handler)(request.model_copy(deep=True))
            if inspect.iscoroutine(result):
                result.close()
            else:
                answers.update(_answers(request, result))

    async def _async(self, p: _Pending, request: ToolRequestUserInputParams) -> None:
        with self._callback(p) as answers:
            if answers is None:
                return
            result = await cast(AsyncUserInputHandler, self.handler)(request.model_copy(deep=True))
            answers.update(_answers(request, result))

    def _remove(self, p: _Pending) -> None:
        del self.pending[p.id]
        self.serving.discard(p)
        self.ready.pop(p, None)
        if p.stranded:
            self.running.discard(p)
        self.condition.notify_all()

    def cancel(
        self,
        thread_id: str | None = None,
        turn_id: str | None = None,
        request_id: str | int | None = None,
        *,
        decline: bool = False,
    ) -> None:
        with self.condition:
            for p in list(self.pending.values()):
                if thread_id is not None and p.key[0] != thread_id:
                    continue
                if turn_id is not None and p.key[1] != turn_id:
                    continue
                if request_id is not None and p.id != request_id:
                    continue
                if decline:
                    p.deadline = 0
                    self.condition.notify_all()
                else:
                    self._remove(p)

    @contextmanager
    def interrupt(self, thread_id: str, turn_id: str) -> Generator[None, None, None]:
        key = (thread_id, turn_id)
        with self.condition:
            self.interrupts[key] += 1
        try:
            yield
            with self.condition:
                state = self.router._turn_states.get(turn_id)
                if state and state.input_thread == thread_id:
                    state.input_thread = None
                self.cancel(thread_id, turn_id)
        finally:
            with self.condition:
                self.interrupts[key] -= 1
                if not self.interrupts[key]:
                    del self.interrupts[key]
                self.condition.notify_all()
