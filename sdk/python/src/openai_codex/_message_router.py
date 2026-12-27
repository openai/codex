from __future__ import annotations

import asyncio
import queue
import threading
import weakref
from collections import deque
from concurrent.futures import Future
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Callable, Generator, TypeVar, final

from ._goal import _GoalOperationState
from ._user_input import UserInput
from .costs import CostTracker
from .errors import CodexError, TransportClosedError, map_jsonrpc_error
from .generated.notification_registry import notification_turn_id
from .generated.v2_all import AccountLoginCompletedNotification, ServerRequestResolvedNotification
from .models import JsonObject, JsonValue, Notification, UnknownNotification

ResultT = TypeVar("ResultT")
ResponseWaiter = Callable[[JsonValue | BaseException], None]
NotificationQueueItem = Notification | BaseException


@final
class LoginCompletion(Future[AccountLoginCompletedNotification | BaseException]):
    """One result for every observer of an async login, including observers that arrive late."""

    def put(self, item: NotificationQueueItem) -> None:
        if isinstance(item, BaseException):
            self.set_result(item)
        elif isinstance(item.payload, AccountLoginCompletedNotification):
            self.set_result(item.payload)


@dataclass
class _TurnState:
    id: str
    thread_id: str | None = None
    events: dict[int, NotificationQueueItem] = field(default_factory=dict)
    first_event: int = 0
    next_event: int = 0
    subscribers: dict[object, int] = field(default_factory=dict)
    completed: bool = False
    input_thread: str | None = None
    input_loop: asyncio.AbstractEventLoop | None = None
    wakeup: Future[None] | None = None

    def wake_async_readers(self) -> None:
        if self.wakeup is not None:
            wakeup, self.wakeup = self.wakeup, None
            wakeup.set_result(None)


class _TurnSubscription:
    """One consumer's cursor over shared unread events."""

    def __init__(self, router: MessageRouter, state: _TurnState, cursor: int) -> None:
        self._router = router
        self._state = state
        self._cursor = cursor
        self._token = object()
        state.subscribers[self._token] = self._cursor
        self._closed = False
        self._release = weakref.finalize(
            self, router._release_turn, weakref.ref(router), state, self._token
        )

    def activate_user_input(self) -> None:
        """Async callers must claim their handle before a callback can run."""
        if handler := self._router.user_input:
            handler.activate(self._state)

    def _read_ready(self) -> Notification | None:
        """Advance this cursor under the router lock only when an event is ready."""
        if self._closed:
            raise TransportClosedError("Turn subscription closed")
        if self._cursor == self._state.next_event:
            if self._state.completed:
                raise TransportClosedError("Turn is no longer streaming")
            return None
        item = self._state.events[self._cursor]
        self._cursor += 1
        self._state.subscribers[self._token] = self._cursor
        self._router._prune_turn_events(self._state)
        if isinstance(item, BaseException):
            raise item
        return item

    def next(self) -> Notification:
        with self._router._turn_condition:
            while (item := self._read_ready()) is None:
                self._router._turn_condition.wait()
            return item

    async def next_async(self) -> Notification:
        # Give cancellation and control calls a turn even when events are buffered.
        with self._router._turn_condition:
            buffered = self._cursor != self._state.next_event
        if buffered:
            await asyncio.sleep(0)
        while True:
            with self._router._turn_condition:
                if (item := self._read_ready()) is not None:
                    return item
                if self._state.wakeup is None:
                    self._state.wakeup = Future()
                wakeup = self._state.wakeup
            # Each reader keeps its own cursor. Shield the shared signal from cancellation.
            try:
                await asyncio.shield(asyncio.wrap_future(wakeup))
            except asyncio.CancelledError:
                # A low-level caller can cancel a read without closing its subscription.
                with self._router._turn_condition:
                    if self._state.wakeup is wakeup:
                        self._state.wake_async_readers()
                raise

    def close(self) -> None:
        with self._router._turn_condition:
            self._closed = True
            self._state.wake_async_readers()
            self._router._turn_condition.notify_all()
        self._release()


@dataclass(frozen=True)
class _TurnRegistration:
    """The exact consumer a call acquired, even if the turn ID is reused."""

    cursor: _TurnSubscription
    created: bool

    @contextmanager
    def consume_async(self) -> Generator[_TurnSubscription, None, None]:
        close_on_exit = True
        try:
            yield self.cursor
        except (asyncio.CancelledError, GeneratorExit):
            # Cancelling a read must leave the caller's pre-existing route open.
            close_on_exit = self.created
            raise
        finally:
            if close_on_exit:
                self.cursor.close()


class MessageRouter:
    """Route reader-thread messages to the SDK operation waiting for them.

    The App Server transport is a single ordered stream, so only the
    reader thread should consume it. This router keeps the rest of the SDK
    from competing for that stream by giving each in-flight JSON-RPC request
    its own queue and each turn consumer its own event cursor.
    """

    def __init__(self, *, buffer_global_notifications: bool = True) -> None:
        """Only low-level clients expose a reader for global notifications."""
        # GC can release abandoned subscriptions during another routing operation.
        self._lock = threading.RLock()
        self._closing = False
        self._closed_reason: str | None = None
        self.user_input: UserInput | None = None
        self._response_waiters: dict[str, ResponseWaiter] = {}
        self._login_notifications: dict[
            str, queue.Queue[NotificationQueueItem] | LoginCompletion
        ] = {}
        self._pending_login_notifications: dict[str, deque[Notification]] = {}
        self._global_readers: dict[asyncio.AbstractEventLoop, deque[Future[None]]] = {}
        self._turn_condition = threading.Condition(self._lock)
        self._turn_states: dict[str, _TurnState] = {}
        # A turn can outlive its handle, even before app-server reports it active.
        self._active_turns: dict[str, _TurnState] = {}
        self._turn_notifications: dict[str, _TurnSubscription] = {}
        self._pending_turn_requests: dict[str, BaseException | None] = {}
        self._goal_operations: dict[str, _GoalOperationState] = {}
        self._cost_trackers: tuple[CostTracker, ...] = ()
        self._global_notifications: queue.Queue[NotificationQueueItem] | None = (
            queue.Queue() if buffer_global_notifications else None
        )

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closing or self._closed_reason is not None

    def retire(self) -> None:
        """Reject queued writes before shutdown can run on a worker."""
        with self._lock:
            self._closing = True
            if self.user_input:
                self.user_input.cancel()

    def ensure_open(self) -> None:
        """Reject work once the reader can no longer deliver a response."""
        with self._lock:
            if self._closed_reason is not None:
                raise TransportClosedError(self._closed_reason)
            if self._closing:
                raise TransportClosedError("App Server transport is closing")

    def create_response_waiter(
        self, request_id: str, decode: Callable[[JsonValue], ResultT]
    ) -> Future[ResultT]:
        """Apply the internal decoder before the reader can process the next message."""
        result: Future[ResultT] = Future()

        def deliver(value: JsonValue | BaseException) -> None:
            if isinstance(value, BaseException):
                result.set_exception(value)
                return
            try:
                result.set_result(decode(value))
            except Exception as exc:
                result.set_exception(exc)

        with self._lock:
            self.ensure_open()
            self._response_waiters[request_id] = deliver
        return result

    def discard_response_waiter(self, request_id: str) -> None:
        """Remove a response waiter when the request could not be written."""

        with self._lock:
            self._response_waiters.pop(request_id, None)

    @staticmethod
    def _next_notification(
        notifications: queue.Queue[NotificationQueueItem], *, block: bool = True
    ) -> Notification:
        item = notifications.get(block=block)
        if isinstance(item, BaseException):
            # Leave EOF for the next reader without retaining this reader's traceback.
            notifications.put(TransportClosedError(str(item)))
            raise item
        return item

    def next_global_notification(self) -> Notification:
        """Block until the next notification that is not scoped to a turn."""

        if self._global_notifications is None:
            raise RuntimeError("Global notifications are disabled for this client")
        return self._next_notification(self._global_notifications)

    def _wake_global_readers(self) -> None:
        # Keep FIFO order within each loop without waiting for a paused loop to resume.
        if not self._global_readers or self._global_notifications is None:
            return
        if self._closed_reason is None and self._global_notifications.empty():
            return
        for readers in self._global_readers.values():
            if not readers[0].done():
                readers[0].set_result(None)

    async def next_global_notification_async(self) -> Notification:
        """Wait for readiness without letting a cancelled reader take an event."""
        if self._global_notifications is None:
            raise RuntimeError("Global notifications are disabled for this client")
        loop = asyncio.get_running_loop()
        ready: Future[None] = Future()
        with self._lock:
            readers = self._global_readers.setdefault(loop, deque())
            readers.append(ready)
            self._wake_global_readers()
        try:
            while True:
                # Yield even for buffered events. Only the resumed task takes an item.
                await asyncio.shield(asyncio.wrap_future(ready))
                with self._lock:
                    try:
                        return self._next_notification(self._global_notifications, block=False)
                    except queue.Empty:
                        # A synchronous reader or another loop got there first.
                        self.ensure_open()
                        ready = Future()
                        readers[0] = ready
        finally:
            with self._lock:
                readers.remove(ready)
                if not readers:
                    del self._global_readers[loop]
                self._wake_global_readers()

    def register_login(self, login_id: str) -> None:
        """Register a queue for one interactive login attempt."""

        login_queue: queue.Queue[NotificationQueueItem] = queue.Queue()
        with self._lock:
            if login_id in self._login_notifications:
                return
            for notification in self._pending_login_notifications.pop(login_id, ()):
                login_queue.put(notification)
            if self._closed_reason is not None:
                login_queue.put(TransportClosedError(self._closed_reason))
            self._login_notifications[login_id] = login_queue

    def login_completion(self, login_id: str) -> LoginCompletion:
        """Give an async handle one shared result, including any early completion."""
        with self._lock:
            source = self._login_notifications.get(login_id)
            if source is None:
                raise TransportClosedError("Login attempt is no longer active")
            if isinstance(source, LoginCompletion):
                return source
            completion = LoginCompletion()
            while not source.empty() and not completion.done():
                completion.put(source.get_nowait())
            if completion.done():
                del self._login_notifications[login_id]
            else:
                self._login_notifications[login_id] = completion
            return completion

    def unregister_login(self, login_id: str) -> None:
        """Stop routing future notifications for one login attempt."""

        with self._lock:
            self._login_notifications.pop(login_id, None)

    def next_login_notification(self, login_id: str) -> Notification:
        """Block until the next notification for a registered login attempt."""

        with self._lock:
            login_queue = self._login_notifications.get(login_id)
        if login_queue is None or isinstance(login_queue, LoginCompletion):
            raise RuntimeError(f"login {login_id!r} is not registered for waiting")
        return self._next_notification(login_queue)

    def has_active_turn(self, thread_id: str) -> bool:
        with self._lock:
            return thread_id in self._active_turns

    @contextmanager
    def pending_turn(self, thread_id: str) -> Generator[dict[str, int], None, None]:
        """Buffer events from the point a turn/start request is sent."""
        with self._lock:
            self.ensure_open()
            cursors = {turn_id: state.next_event for turn_id, state in self._turn_states.items()}
            self._pending_turn_requests[thread_id] = None
        try:
            yield cursors
        finally:
            with self._lock:
                del self._pending_turn_requests[thread_id]
                self._turn_condition.notify_all()
                for state in list(self._turn_states.values()):
                    if state.thread_id in (None, thread_id):
                        self._prune_turn_events(state)

    def prepare_turn(
        self, turn_id: str, thread_id: str, cursors: dict[str, int], *, for_handle: bool
    ) -> _TurnRegistration:
        """Attach the requesting handle or the single low-level consumer."""
        with self._lock:
            state = self._turn_states.setdefault(turn_id, _TurnState(turn_id, thread_id))
            state.thread_id = thread_id
            if not state.completed and (err := self._pending_turn_requests[thread_id]) is not None:
                state.events[state.next_event] = err
                state.next_event += 1
                state.completed = True
                state.wake_async_readers()
                self._turn_condition.notify_all()
            if not state.completed:
                self._active_turns[thread_id] = state
            if not for_handle and turn_id in self._turn_notifications:
                return _TurnRegistration(self._turn_notifications[turn_id], created=False)
            subscription = _TurnSubscription(self, state, cursors.get(turn_id, 0))
            if not for_handle:
                self._turn_notifications[turn_id] = subscription
            elif self.user_input is not None:
                state.input_thread = thread_id
            return _TurnRegistration(subscription, created=True)

    def subscribe_turn(self, turn_id: str) -> _TurnSubscription:
        """Attach a consumer starting at the next event for this turn."""
        with self._lock:
            self.ensure_open()
            state = self._turn_states.setdefault(turn_id, _TurnState(turn_id))
            return _TurnSubscription(self, state, state.next_event)

    @staticmethod
    def _release_turn(
        router_ref: weakref.ReferenceType[MessageRouter], state: _TurnState, token: object
    ) -> None:
        router = router_ref()
        if router is not None:
            with router._lock:
                default = router._turn_notifications.get(state.id)
                if default is not None and default._token is token:
                    del router._turn_notifications[state.id]
                state.subscribers.pop(token, None)
                if not state.subscribers and state.input_thread and router.user_input:
                    router.user_input.cancel(state.input_thread, state.id, decline=True)
                    state.input_thread = None
                router._prune_turn_events(state)

    def _prune_turn_events(self, state: _TurnState) -> None:
        if state.thread_id in self._pending_turn_requests or (
            state.thread_id is None and self._pending_turn_requests
        ):
            return
        consumed = min(state.subscribers.values(), default=state.next_event)
        while state.first_event < consumed:
            del state.events[state.first_event]
            state.first_event += 1
        if not state.subscribers and self._turn_states.get(state.id) is state:
            # The active turn can outlive the last reader and its event loop.
            state.input_loop = None
            del self._turn_states[state.id]

    def register_turn(self, turn_id: str, *, allow_new: bool = True) -> _TurnRegistration:
        """Create or reuse the default low-level consumer."""
        with self._lock:
            if turn_id in self._turn_notifications:
                return _TurnRegistration(self._turn_notifications[turn_id], created=False)
            if not allow_new:
                raise TransportClosedError("App Server transport is not running")
            subscription = self.subscribe_turn(turn_id)
            self._turn_notifications[turn_id] = subscription
            return _TurnRegistration(subscription, created=True)

    def unregister_turn(self, turn_id: str) -> None:
        """Close only the low-level consumer, leaving other handles subscribed."""
        with self._lock:
            if subscription := self._turn_notifications.get(turn_id):
                subscription.close()

    def turn_subscription(self, turn_id: str) -> _TurnSubscription:
        """Look up the default consumer without changing its registration."""
        with self._lock:
            subscription = self._turn_notifications.get(turn_id)
            if subscription is None:
                raise RuntimeError(f"turn {turn_id!r} is not registered for streaming")
            return subscription

    def next_turn_notification(self, turn_id: str) -> Notification:
        """Block until the next event for the default low-level consumer."""
        return self.turn_subscription(turn_id).next()

    def register_goal(self, thread_id: str) -> _GoalOperationState:
        """Register one thread-scoped logical goal operation before it starts."""
        state = _GoalOperationState(thread_id=thread_id)
        state.activate_turn_routing()
        return self._register_goal(state)

    def reserve_goal(self, thread_id: str) -> _GoalOperationState:
        """Reserve a thread route without accepting physical turns yet."""
        return self._register_goal(_GoalOperationState(thread_id=thread_id))

    def _register_goal(self, state: _GoalOperationState) -> _GoalOperationState:
        with self._lock:
            self.ensure_open()
            if state.thread_id in self._goal_operations:
                raise RuntimeError(
                    f"thread {state.thread_id!r} already has an active goal operation"
                )
            self._goal_operations[state.thread_id] = state
        return state

    def unregister_goal(self, state: _GoalOperationState) -> None:
        """Stop routing notifications to a completed logical goal operation."""
        with self._lock:
            if self._goal_operations.get(state.thread_id) is state:
                self._goal_operations.pop(state.thread_id)

    def has_goal(self, thread_id: str) -> bool:
        """Return whether a logical goal operation owns this thread route."""
        with self._lock:
            return thread_id in self._goal_operations

    def owns_goal(self, state: _GoalOperationState) -> bool:
        """Only the original operation can cancel a goal on this connection."""
        with self._lock:
            return self._goal_operations.get(state.thread_id) is state

    @contextmanager
    def track_costs(self) -> Generator[CostTracker, None, None]:
        """Keep observations scoped to this connection, even if the client restarts."""
        # An estimate can trigger GC of an abandoned subscription, which
        # re-enters this router. Share its RLock to avoid a lock inversion.
        tracker = CostTracker(_lock=self._lock)
        with self._lock:
            self._cost_trackers += (tracker,)
        try:
            yield tracker
        finally:
            with self._lock:
                self._cost_trackers = tuple(t for t in self._cost_trackers if t is not tracker)

    def observe_response(self, response: object, params: JsonObject | None) -> None:
        """Record model information after a successful RPC has been validated."""
        with self._lock:
            for tracker in self._cost_trackers:
                tracker._response(response, params)

    def route_response(self, msg: dict[str, JsonValue]) -> None:
        """Deliver a JSON-RPC response or error to its request waiter."""

        # Keep the waiter reachable by fail_all until decoding has succeeded.
        item: JsonValue | BaseException = msg.get("result")
        if "error" in msg:
            err = msg["error"]
            item = CodexError("Malformed JSON-RPC error response")
            if isinstance(err, dict):
                raw_code = err.get("code", -32000)
                try:
                    # Never truncate a malformed code into a retryable queue rejection.
                    if isinstance(raw_code, float) and raw_code.is_integer():
                        raw_code = int(raw_code)
                    code = int(raw_code) if isinstance(raw_code, (int, str)) else None
                except (ValueError, OverflowError):
                    code = None
                if code is not None:
                    try:
                        item = map_jsonrpc_error(
                            code, str(err.get("message", "unknown")), err.get("data")
                        )
                    except RecursionError:
                        item = CodexError("JSON-RPC error response nested too deeply")
        with self._lock:
            waiter = self._response_waiters.pop(str(msg.get("id")), None)
        if waiter is not None:
            waiter(item)

    def route_notification(self, notification: Notification) -> None:
        """Route scoped notifications before falling back to the optional global queue."""

        with self._turn_condition:
            if self._closed_reason is not None:
                return
            if self.user_input and isinstance(
                notification.payload, ServerRequestResolvedNotification
            ):
                self.user_input.cancel(
                    notification.payload.thread_id, request_id=notification.payload.request_id.root
                )
            login_id = self._notification_login_id(notification)
            if login_id is not None:
                login_queue = self._login_notifications.get(login_id)
                if login_queue is None:
                    self._pending_login_notifications.setdefault(login_id, deque()).append(
                        notification
                    )
                else:
                    login_queue.put(notification)
                    if isinstance(login_queue, LoginCompletion) and login_queue.done():
                        del self._login_notifications[login_id]
                return

            # Unsubscribed child turns are pruned during normal routing.
            for tracker in self._cost_trackers:
                tracker._observe(notification.payload)

            turn_id = self._notification_turn_id(notification)
            thread_id = self._notification_thread_id(notification)
            if thread_id is not None and (
                turn_id is not None or notification.method.startswith("thread/goal/")
            ):
                goal_state = self._goal_operations.get(thread_id)
                if goal_state is not None and goal_state.observe(notification):
                    if goal_state.is_finished():
                        self.unregister_goal(goal_state)
                    return
            if turn_id is None:
                if self._global_notifications is None:
                    return
                self._global_notifications.put(notification)
                self._wake_global_readers()
                return
            state = self._turn_states.setdefault(turn_id, _TurnState(turn_id, thread_id))
            state.thread_id = thread_id or state.thread_id
            state.events[state.next_event] = notification
            state.next_event += 1
            if notification.method == "turn/completed":
                state.completed = True
                if thread_id is not None:
                    active = self._active_turns.get(thread_id)
                    if active and active.id == turn_id:
                        self._active_turns.pop(thread_id, None)
                if self.user_input and thread_id:
                    self.user_input.cancel(thread_id, turn_id)
            self._prune_turn_events(state)
            state.wake_async_readers()
            self._turn_condition.notify_all()

    def fail_all(self, exc: BaseException) -> bool:
        """Wake all waiters and give the first caller ownership of shutdown."""

        with self._lock:
            if self._closed_reason is not None:
                return False
            self._closed_reason = str(exc)
            if self.user_input:
                self.user_input.cancel()
            response_waiters = list(self._response_waiters.values())
            self._response_waiters.clear()
            self._active_turns.clear()
            # Fail the queue before an async caller can replace it with a shared completion.
            for login_id, login_queue in list(self._login_notifications.items()):
                login_queue.put(exc)
                if isinstance(login_queue, LoginCompletion):
                    del self._login_notifications[login_id]
            for thread_id in self._pending_turn_requests:
                self._pending_turn_requests[thread_id] = exc
            for state in list(self._turn_states.values()):
                state.events[state.next_event] = exc
                state.next_event += 1
                state.completed = True
                self._prune_turn_events(state)
                state.wake_async_readers()
            self._turn_condition.notify_all()
            goal_operations = list(self._goal_operations.values())
            self._goal_operations.clear()
        # Put the same transport failure into every queue so no SDK call blocks
        # forever waiting for a response that cannot arrive.
        for waiter in response_waiters:
            waiter(exc)
        for goal_operation in goal_operations:
            goal_operation.fail(exc)
        if self._global_notifications is None:
            return True
        self._global_notifications.put(exc)
        with self._lock:
            self._wake_global_readers()
        return True

    def _notification_turn_id(self, notification: Notification) -> str | None:
        """Extract routing ids from generated metadata or raw unknown payloads."""
        payload = notification.payload
        if isinstance(payload, UnknownNotification):
            raw_turn_id = payload.params.get("turnId")
            if isinstance(raw_turn_id, str):
                return raw_turn_id
            raw_turn = payload.params.get("turn")
            if isinstance(raw_turn, dict):
                raw_nested_turn_id = raw_turn.get("id")
                if isinstance(raw_nested_turn_id, str):
                    return raw_nested_turn_id
            return None
        return notification_turn_id(payload)

    def _notification_thread_id(self, notification: Notification) -> str | None:
        """Extract thread ids from typed payloads or raw unknown payloads."""
        payload = notification.payload
        if isinstance(payload, UnknownNotification):
            raw_thread_id = payload.params.get("threadId")
            return raw_thread_id if isinstance(raw_thread_id, str) else None
        thread_id = getattr(payload, "thread_id", None)
        return thread_id if isinstance(thread_id, str) else None

    def _notification_login_id(self, notification: Notification) -> str | None:
        """Extract the login attempt id from completion notifications."""
        if notification.method != "account/login/completed":
            return None

        payload = notification.payload
        if isinstance(payload, AccountLoginCompletedNotification):
            return payload.login_id
        if isinstance(payload, UnknownNotification):
            raw_login_id = payload.params.get("loginId")
            if isinstance(raw_login_id, str):
                return raw_login_id
        return None
