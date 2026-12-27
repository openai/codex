"""Coordinate calls to Python tools that share an application resource."""

import threading
from collections import OrderedDict
from collections.abc import Callable
from concurrent.futures import Future
from dataclasses import dataclass


@dataclass(frozen=True)
class _LockedTool:
    function: Callable[..., object]
    lock: "ToolLock"
    exclusive: bool


_ToolInput = Callable[..., object] | _LockedTool


class ToolLock:
    """Group Python tools so reads can overlap and writes run alone.

    Pass read(fn) and write(fn) to with_tools(). Reuse the same lock for all
    tools that access the same resource, even across threads or clients.
    """

    def __init__(self) -> None:
        self._mutex = threading.Lock()
        self._waiting: OrderedDict[Future[None], bool] = OrderedDict()
        self._active = 0
        self._writing = False
        self._draining = False

    def read(self, function: Callable[..., object]) -> _LockedTool:
        """Register a tool that can run alongside other readers."""
        return _LockedTool(function, self, exclusive=False)

    def write(self, function: Callable[..., object]) -> _LockedTool:
        """Register a tool that needs exclusive access."""
        return _LockedTool(function, self, exclusive=True)

    def _enqueue(self, *, exclusive: bool) -> Future[None]:
        ticket: Future[None] = Future()
        with self._mutex:
            self._waiting[ticket] = exclusive
        return ticket

    def _release(self, ticket: Future[None]) -> None:
        with self._mutex:
            if ticket.cancelled():
                self._waiting.pop(ticket, None)
            else:
                self._active -= 1
                self._writing = False
        self._drain()

    def _drain(self) -> None:
        # Admission can synchronously finish a withdrawn call and reenter here.
        # Use one drain loop and never run a callback under the mutex.
        with self._mutex:
            if self._draining:
                return
            self._draining = True
        while True:
            with self._mutex:
                writer_next = next(iter(self._waiting.values()), False)
                if not self._waiting or self._writing or (self._active and writer_next):
                    self._draining = False
                    return
                ticket, exclusive = self._waiting.popitem(last=False)
                if not ticket.set_running_or_notify_cancel():
                    continue
                self._active += 1
                self._writing = exclusive
            ticket.set_result(None)
