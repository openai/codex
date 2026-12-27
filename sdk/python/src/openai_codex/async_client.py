from __future__ import annotations

import asyncio
import contextlib
import os
import threading
from collections.abc import Mapping
from concurrent.futures import Future, ThreadPoolExecutor
from contextvars import copy_context
from dataclasses import replace
from typing import AsyncIterator, Callable, ParamSpec, Sequence, TypeVar

from pydantic import BaseModel

from . import _initialize_metadata, _run
from ._goal import _GoalOperationState
from ._mcp_status import McpServerStatusPage
from ._message_router import LoginCompletion, _TurnRegistration, _TurnSubscription
from ._tool_lock import _ToolInput
from ._user_input import AsyncUserInputHandler, UserInput
from .client import CodexClient, CodexConfig, _turn_completion, _turn_delta
from .errors import TransportClosedError
from .generated.v2_all import (
    AccountLoginCompletedNotification,
    AgentMessageDeltaNotification,
    CancelLoginAccountResponse,
    GetAccountParams as V2GetAccountParams,
    GetAccountResponse,
    ListMcpServerStatusParams,
    LoginAccountParams as V2LoginAccountParams,
    LoginAccountResponse,
    LogoutAccountResponse,
    ModelListResponse,
    ThreadArchiveResponse,
    ThreadCompactStartResponse,
    ThreadDeleteResponse,
    ThreadForkParams as V2ThreadForkParams,
    ThreadForkResponse,
    ThreadGoalClearResponse,
    ThreadGoalSetResponse,
    ThreadGoalStatus,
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
from .models import InitializeResponse, JsonObject, Notification

ModelT = TypeVar("ModelT", bound=BaseModel)
ParamsT = ParamSpec("ParamsT")
ReturnT = TypeVar("ReturnT")

_START_EXECUTOR: ThreadPoolExecutor
_CLOSE_EXECUTOR: ThreadPoolExecutor
_TURN_START_EXECUTOR: ThreadPoolExecutor


def _reset_executors() -> None:
    global _START_EXECUTOR, _CLOSE_EXECUTOR, _TURN_START_EXECUTOR
    # A blocked factory or pending turn must never consume shutdown capacity.
    _START_EXECUTOR = ThreadPoolExecutor(thread_name_prefix="codex-start")
    _CLOSE_EXECUTOR = ThreadPoolExecutor(thread_name_prefix="codex-close")
    _TURN_START_EXECUTOR = ThreadPoolExecutor(thread_name_prefix="codex-turn-start")


_reset_executors()
if hasattr(os, "register_at_fork"):
    # A fork copies the pools but leaves their worker threads in the parent.
    os.register_at_fork(after_in_child=_reset_executors)


async def _finish_lifecycle_worker(worker: asyncio.Future[ReturnT]) -> None:
    """Retire a lifecycle worker without replacing the original failure."""
    done = asyncio.gather(worker, return_exceptions=True)
    while not done.done():
        with contextlib.suppress(asyncio.CancelledError):
            await asyncio.shield(done)


class AsyncCodexClient:
    """Async wrapper around CodexClient using thread offloading."""

    def __init__(
        self,
        config: CodexConfig | None = None,
        *,
        on_user_input: AsyncUserInputHandler | None = None,
        user_input_timeout_s: float = 120.0,
        _buffer_global_notifications: bool = True,
    ) -> None:
        """Create the wrapped sync client that owns the connection."""
        self._config = config
        self._buffer_global_notifications = _buffer_global_notifications
        self._on_user_input = on_user_input
        self._user_input_timeout_s = user_input_timeout_s
        self._used_custom_transport = False
        self._session: CodexClient | None = self._new_session()
        self._opening: asyncio.Future[None] | None = None

    def _new_session(self) -> CodexClient:
        session = CodexClient(
            config=self._config, _buffer_global_notifications=self._buffer_global_notifications
        )
        if self._on_user_input is not None:
            router = session._router
            router.user_input = UserInput(
                router, self._on_user_input, self._user_input_timeout_s, asynchronous=True
            )
        return session

    @property
    def _sync(self) -> CodexClient:
        if self._session is None:
            raise TransportClosedError("App Server connection closed")
        return self._session

    async def __aenter__(self) -> "AsyncCodexClient":
        """Open the Codex connection when entering an async context."""
        await self.start()
        return self

    async def __aexit__(self, _exc_type, _exc, _tb) -> None:
        """Close the Codex connection when leaving an async context."""
        await self.close()

    async def _call_sync(
        self,
        fn: Callable[ParamsT, ReturnT],
        /,
        *args: ParamsT.args,
        **kwargs: ParamsT.kwargs,
    ) -> ReturnT:
        """Run a blocking sync-client operation without blocking the event loop."""
        session = self._session
        result = await asyncio.to_thread(fn, *args, **kwargs)
        # A late response must never create a handle on a replacement server.
        if session is not self._session:
            raise TransportClosedError("Client closed during request")
        return result

    def _startup_session(self) -> CodexClient:
        if self._session is None:
            self._session = self._new_session()
        # The launch worker and its cancellation policy need the same snapshot,
        # even when the caller adds or removes roles before the worker runs.
        if self._opening is None and self._config is not None:
            config = replace(self._config)
            if isinstance(config.agents, Mapping):
                config.agents = dict(config.agents)
            self._session.config = config
        return self._session

    async def _start_and_initialize(self) -> InitializeResponse:
        """Start a session or close it before the caller can retry."""
        sync = self._startup_session()
        if sync.config.transport_factory is not None:
            # Unlike Popen, a caller's factory may block indefinitely. Retire
            # the attempt immediately and let it close any late connection.
            try:
                await self._start(sync)
                return _initialize_metadata.validate_initialize_metadata(await self.initialize())
            except BaseException:
                if sync is self._session:
                    await _finish_lifecycle_worker(asyncio.create_task(self.close()))
                raise

        loop = asyncio.get_running_loop()
        # A blocked initialize RPC needs a second worker to close its transport,
        # even if the caller's default executor has no free threads.
        workers = ThreadPoolExecutor(max_workers=2)
        try:
            start = loop.run_in_executor(workers, copy_context().run, sync.start)
            initialize = None
            try:
                await asyncio.shield(start)
                if sync is not self._session:
                    raise TransportClosedError("Client closed during startup")
                initialize = loop.run_in_executor(workers, copy_context().run, sync.initialize)
                payload = await asyncio.shield(initialize)
                if sync is not self._session:
                    raise TransportClosedError("Client closed during initialization")
                return _initialize_metadata.validate_initialize_metadata(payload)
            except BaseException:
                # Cancellation only interrupts the wait. Let a late launch finish
                # before closing, then let the old RPC finish before reuse.
                await _finish_lifecycle_worker(start)
                await _finish_lifecycle_worker(
                    loop.run_in_executor(workers, copy_context().run, sync.close)
                )
                if initialize is not None:
                    await _finish_lifecycle_worker(initialize)
                raise
        finally:
            workers.shutdown(wait=False)

    async def start(self) -> None:
        """Start the wrapped sync client in a worker thread."""
        await self._start(self._startup_session())

    async def _start(self, sync: CodexClient) -> None:
        # Concurrent starts share one launch. Cancelling a joiner must not
        # cancel the worker or close the initiating caller's connection.
        opening = self._opening
        worker = None
        # Keep a worker for role cleanup even if shutdown cannot start another thread.
        role_executor = (
            ThreadPoolExecutor(max_workers=1) if opening is None and sync.config.agents else None
        )
        try:
            if opening is None:
                worker = (role_executor or _START_EXECUTOR).submit(copy_context().run, sync.start)
                waiter = asyncio.wrap_future(worker)
                self._opening = waiter
            else:
                waiter = asyncio.shield(opening)
            await waiter
        except asyncio.CancelledError:
            if sync is not self._session:
                raise TransportClosedError("Client closed during startup") from None
            if worker is not None and role_executor is not None:
                # Retire immediately, then wait for both owners of the files:
                # close handles a published process, start handles a late one.
                closing = self._begin_close(role_executor)
                await _finish_lifecycle_worker(asyncio.wrap_future(worker))
                if closing is not None:
                    await _finish_lifecycle_worker(closing)
            elif opening is None:
                await self.close()
            raise
        finally:
            if role_executor is not None:
                role_executor.shutdown(wait=False)
            if opening is None and sync is self._session:
                self._opening = None
        if sync is not self._session:
            raise TransportClosedError("Client closed during startup")
        if sync._transport is not None:
            self._used_custom_transport = True

    async def close(self) -> None:
        """Close even if every default worker is waiting on a response."""
        if closing := self._begin_close():
            await asyncio.shield(closing)

    def _begin_close(
        self, executor: ThreadPoolExecutor | None = None
    ) -> asyncio.Future[None] | None:
        """Reserve a worker before detaching the session, then release it to close."""
        sync = self._session
        if sync is None:
            return None
        detached = Future[bool]()

        def close_session() -> None:
            # A fast worker must not finish before a queued start is retired.
            if detached.result():
                sync.close()

        try:
            closing = (executor or _CLOSE_EXECUTOR).submit(copy_context().run, close_session)
            self._session = None
            sync._retire_launch()
            opening, self._opening = self._opening, None
            if opening is not None:
                opening.cancel()
        finally:
            # submit() can enqueue work before failing to start a thread.
            detached.set_result(self._session is not sync)
        return asyncio.wrap_future(closing)

    async def initialize(self) -> InitializeResponse:
        """Initialize the Codex session."""
        return await self._call_sync(self._sync.initialize)

    def _subscribe_turn_notifications(
        self, turn_id: str, *, before_start: bool = False
    ) -> _TurnSubscription:
        if before_start and self._session is None:
            self._session = self._new_session()
        return self._sync._subscribe_turn_notifications(turn_id, before_start=before_start)

    def register_turn_notifications(self, turn_id: str) -> None:
        """Register a turn notification queue on the wrapped sync client."""
        self._sync.register_turn_notifications(turn_id)

    def _login_completion(self, login_id: str) -> LoginCompletion:
        return self._sync._router.login_completion(login_id)

    def register_login_notifications(self, login_id: str) -> None:
        """Register a login notification queue on the wrapped sync client."""
        self._sync.register_login_notifications(login_id)

    def unregister_login_notifications(self, login_id: str) -> None:
        """Unregister a login notification queue on the wrapped sync client."""
        self._sync.unregister_login_notifications(login_id)

    def unregister_turn_notifications(self, turn_id: str) -> None:
        """Unregister a turn notification queue on the wrapped sync client."""
        self._sync.unregister_turn_notifications(turn_id)

    def register_goal_operation(self, thread_id: str) -> _GoalOperationState:
        """Register a logical goal route on the wrapped sync client."""
        return self._sync.register_goal_operation(thread_id)

    def unregister_goal_operation(self, state: _GoalOperationState) -> None:
        """Release one logical goal route."""
        self._sync.unregister_goal_operation(state)

    async def request(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
    ) -> ModelT:
        """Send a typed JSON-RPC request through the wrapped sync client."""
        return await self._call_sync(
            self._sync.request,
            method,
            params,
            response_model=response_model,
        )

    async def account_login_start(
        self,
        params: V2LoginAccountParams | JsonObject,
    ) -> LoginAccountResponse:
        """Start one account login attempt through the wrapped sync client."""
        return await self._call_sync(self._sync.account_login_start, params)

    async def account_login_cancel(self, login_id: str) -> CancelLoginAccountResponse:
        """Cancel one active account login attempt through the wrapped sync client."""
        return await self._call_sync(self._sync.account_login_cancel, login_id)

    async def account_read(
        self,
        params: V2GetAccountParams | JsonObject | None = None,
    ) -> GetAccountResponse:
        """Read current account state through the wrapped sync client."""
        return await self._call_sync(self._sync.account_read, params)

    async def account_logout(self) -> LogoutAccountResponse:
        """Clear the active account session through the wrapped sync client."""
        return await self._call_sync(self._sync.account_logout)

    async def thread_start(
        self,
        params: V2ThreadStartParams | JsonObject | None = None,
        *,
        tools: Sequence[_ToolInput] | None = None,
    ) -> ThreadStartResponse:
        """Start a thread using the wrapped sync client."""
        with self._sync._tools.pending_registration() as registration:
            return await self._call_sync(
                self._sync.thread_start,
                params,
                tools=tools,
                _registration=registration,
            )

    async def thread_resume(
        self,
        thread_id: str,
        params: V2ThreadResumeParams | JsonObject | None = None,
        *,
        tools: Sequence[_ToolInput] | None = None,
    ) -> ThreadResumeResponse:
        """Resume a thread using the wrapped sync client."""
        with self._sync._tools.pending_registration() as registration:
            return await self._call_sync(
                self._sync.thread_resume,
                thread_id,
                params,
                tools=tools,
                _registration=registration,
            )

    async def thread_list(
        self, params: V2ThreadListParams | JsonObject | None = None
    ) -> ThreadListResponse:
        """List threads using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_list, params)

    async def thread_read(self, thread_id: str, include_turns: bool = False) -> ThreadReadResponse:
        """Read a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_read, thread_id, include_turns)

    async def thread_fork(
        self,
        thread_id: str,
        params: V2ThreadForkParams | JsonObject | None = None,
        *,
        tools: Sequence[_ToolInput] | None = None,
    ) -> ThreadForkResponse:
        """Fork a thread using the wrapped sync client."""
        with self._sync._tools.pending_registration() as registration:
            return await self._call_sync(
                self._sync.thread_fork,
                thread_id,
                params,
                tools=tools,
                _registration=registration,
            )

    async def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:
        """Archive a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_archive, thread_id)

    async def thread_unarchive(self, thread_id: str) -> ThreadUnarchiveResponse:
        """Unarchive a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_unarchive, thread_id)

    async def thread_delete(self, thread_id: str) -> ThreadDeleteResponse:
        """Delete a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_delete, thread_id)

    async def thread_set_name(self, thread_id: str, name: str) -> ThreadSetNameResponse:
        """Rename a thread using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_set_name, thread_id, name)

    async def thread_add_context(self, thread_id: str, text: str) -> None:
        """Append context through the wrapped sync client."""
        await self._call_sync(self._sync.thread_add_context, thread_id, text)

    async def thread_compact(self, thread_id: str) -> ThreadCompactStartResponse:
        """Start thread compaction using the wrapped sync client."""
        return await self._call_sync(self._sync.thread_compact, thread_id)

    async def thread_goal_clear(self, thread_id: str) -> ThreadGoalClearResponse:
        """Clear the persisted goal through the wrapped sync client."""
        return await self._call_sync(self._sync.thread_goal_clear, thread_id)

    async def thread_goal_set(
        self,
        thread_id: str,
        *,
        objective: str | None = None,
        status: ThreadGoalStatus | None = None,
    ) -> ThreadGoalSetResponse:
        """Create or update a persisted goal through the wrapped sync client."""
        return await self._call_sync(
            self._sync.thread_goal_set,
            thread_id,
            objective=objective,
            status=status,
        )

    async def pause_goal(self, thread_id: str) -> ThreadGoalSetResponse:
        """Pause the active goal through the wrapped sync client."""
        return await self._call_sync(self._sync.pause_goal, thread_id)

    async def cancel_goal_operation(self, state: _GoalOperationState) -> None:
        """Stop continuation work after a logical goal operation is cancelled."""
        await self._call_sync(self._sync.cancel_goal_operation, state)

    async def start_goal_operation(
        self,
        thread_id: str,
        objective: str,
    ) -> tuple[_GoalOperationState, str]:
        """Start a logical goal through the wrapped sync client."""
        sync = self._sync
        operation: Future[tuple[_GoalOperationState, str]] = Future()

        def start_operation() -> None:
            try:
                operation.set_result(sync.start_goal_operation(thread_id, objective))
            except BaseException as exc:
                operation.set_exception(exc)

        worker = threading.Thread(
            target=start_operation,
            name="codex-goal-start",
            daemon=True,
        )
        worker.start()
        try:
            return await asyncio.shield(asyncio.wrap_future(operation))
        except asyncio.CancelledError:

            def cleanup_cancelled_start(
                completed: Future[tuple[_GoalOperationState, str]],
            ) -> None:
                try:
                    state, _ = completed.result()
                except BaseException:
                    return

                def stop_cancelled_goal() -> None:
                    try:
                        sync.cancel_goal_operation(state)
                    finally:
                        state.finish()
                        sync.unregister_goal_operation(state)

                threading.Thread(
                    target=stop_cancelled_goal,
                    name="codex-goal-start-cleanup",
                    daemon=True,
                ).start()

            operation.add_done_callback(cleanup_cancelled_start)
            raise

    async def turn_start(
        self,
        thread_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        params: V2TurnStartParams | JsonObject | None = None,
    ) -> TurnStartResponse:
        """Start a turn, releasing an unclaimed result if the caller is cancelled."""
        return (await self._start_turn(thread_id, input_items, params, for_handle=False))[0]

    async def _start_turn(
        self,
        thread_id: str,
        input_items: list[JsonObject] | JsonObject | str,
        params: V2TurnStartParams | JsonObject | None,
        for_handle: bool,
        *,
        resume_params: V2ThreadResumeParams | None = None,
    ) -> tuple[TurnStartResponse, _TurnRegistration]:
        session = self._sync
        router = session._router
        if resume_params is not None:
            # Keep a stalled read or resume off the caller's default executor.
            cancelled = threading.Event()
            try:
                await asyncio.get_running_loop().run_in_executor(
                    _TURN_START_EXECUTOR,
                    copy_context().run,
                    session._resume_if_unloaded,
                    router,
                    resume_params,
                    params,
                    cancelled,
                )
            except asyncio.CancelledError:
                cancelled.set()
                raise
        operation = _TURN_START_EXECUTOR.submit(
            copy_context().run,
            session._start_turn,
            thread_id,
            input_items,
            params,
            for_handle,
            router,
        )
        try:
            turn, registration = await asyncio.wrap_future(operation)
            if session is not self._session:
                if registration.created:
                    registration.cursor.close()
                raise TransportClosedError("Client closed while starting a turn")
            if for_handle:
                registration.cursor.activate_user_input()
            return turn, registration
        except asyncio.CancelledError:

            def discard_cancelled_result(
                completed: Future[tuple[TurnStartResponse, _TurnRegistration]],
            ) -> None:
                try:
                    _, registration = completed.result()
                except BaseException:
                    return
                if registration.created:
                    registration.cursor.close()

            operation.add_done_callback(discard_cancelled_result)
            raise

    async def turn_interrupt(self, thread_id: str, turn_id: str) -> TurnInterruptResponse:
        """Interrupt a turn using the wrapped sync client."""
        return await self._call_sync(self._sync.turn_interrupt, thread_id, turn_id)

    async def turn_steer(
        self,
        thread_id: str,
        expected_turn_id: str,
        input_items: list[JsonObject] | JsonObject | str,
    ) -> TurnSteerResponse:
        """Send steering input to a turn using the wrapped sync client."""
        return await self._call_sync(
            self._sync.turn_steer,
            thread_id,
            expected_turn_id,
            input_items,
        )

    async def turn_set_model(self, thread_id: str, turn_id: str, model: str) -> bool:
        """Update the active turn using the wrapped sync client."""
        return await self._call_sync(self._sync.turn_set_model, thread_id, turn_id, model)

    async def mcp_server_status_list(
        self, params: ListMcpServerStatusParams
    ) -> McpServerStatusPage:
        """Request a page of MCP server inventory off the event loop."""
        return await self._call_sync(self._sync.mcp_server_status_list, params)

    async def model_list(self, include_hidden: bool = False) -> ModelListResponse:
        """List models using the wrapped sync client."""
        return await self._call_sync(self._sync.model_list, include_hidden)

    async def request_with_retry_on_overload(
        self,
        method: str,
        params: JsonObject | None,
        *,
        response_model: type[ModelT],
        max_attempts: int = 3,
        initial_delay_s: float = 0.25,
        max_delay_s: float = 2.0,
    ) -> ModelT:
        """Stop the worker before its next attempt if the caller cancels."""
        cancelled = threading.Event()
        try:
            return await self._call_sync(
                self._sync._request_with_retry_on_overload,
                method,
                params,
                response_model=response_model,
                max_attempts=max_attempts,
                initial_delay_s=initial_delay_s,
                max_delay_s=max_delay_s,
                cancelled=cancelled,
            )
        except asyncio.CancelledError:
            cancelled.set()
            raise

    async def next_notification(self) -> Notification:
        """Wait for the next global notification without blocking the event loop."""
        session = self._sync
        notification = await session._router.next_global_notification_async()
        if session is not self._session:
            raise TransportClosedError("Client closed during request")
        return notification

    async def next_login_notification(self, login_id: str) -> Notification:
        """Wait for the next notification routed to one login attempt."""
        return await self._call_sync(self._sync.next_login_notification, login_id)

    async def next_turn_notification(self, turn_id: str) -> Notification:
        """Wait for the next notification routed to one turn."""
        return await self._sync._router.turn_subscription(turn_id).next_async()

    async def next_goal_notification(self, state: _GoalOperationState) -> Notification:
        """Wait for the next notification in a logical goal turn."""
        return await self._call_sync(self._sync.next_goal_notification, state)

    async def wait_for_login_completed(
        self,
        login_id: str,
    ) -> AccountLoginCompletedNotification:
        """Wait for the completion notification routed to one login attempt."""
        return await self._call_sync(self._sync.wait_for_login_completed, login_id)

    async def wait_for_turn_completed(self, turn_id: str) -> TurnCompletedNotification:
        """Wait for the completion notification routed to one turn."""
        registration = self._sync._router.register_turn(turn_id)
        with registration.consume_async() as subscription:
            while True:
                event = await subscription.next_async()
                if completed := _turn_completion(event, turn_id):
                    return completed

    async def stream_text(
        self,
        thread_id: str,
        text: str,
        params: V2TurnStartParams | JsonObject | None = None,
    ) -> AsyncIterator[AgentMessageDeltaNotification]:
        """Yield agent-message deltas and raise TurnFailedError if the turn fails."""
        started, registration = await self._start_turn(thread_id, text, params, for_handle=False)
        turn_id = started.turn.id
        with registration.consume_async() as subscription:
            while True:
                event = await subscription.next_async()
                if delta := _turn_delta(event, turn_id):
                    yield delta
                elif completed := _turn_completion(event, turn_id):
                    _run._raise_for_failed_turn(completed.turn)
                    break
