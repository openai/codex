"""Project the parent turn's item notifications into per-agent updates."""

from collections.abc import Iterator, Mapping
from dataclasses import dataclass, replace
from enum import Enum
from typing import TypeVar

from .generated.v2_all import (
    AgentMessageThreadItem,
    CollabAgentStatus,
    CollabAgentTool,
    CollabAgentToolCallStatus,
    CollabAgentToolCallThreadItem,
    ItemCompletedNotification,
    ItemStartedNotification,
    MessagePhase,
    SubAgentActivityKind,
    SubAgentActivityThreadItem,
    Thread,
    TurnStatus,
)
from .models import Notification, UnknownNotification


@dataclass(frozen=True, slots=True)
class SubagentMessage:
    """An assistant message read from a completed turn of a direct child."""

    turn_id: str
    item_id: str
    text: str
    phase: MessagePhase | None


@dataclass(frozen=True, slots=True)
class SubagentEvent:
    """One lifecycle observation or collaboration tool update on the parent turn.

    A tool call can finish while its target is still running. Only agent_status
    and message describe the target's reported state and result.
    """

    item_id: str
    agent_thread_id: str | None
    activity: SubAgentActivityKind | None = None
    agent_path: str | None = None
    tool: CollabAgentTool | None = None
    tool_status: CollabAgentToolCallStatus | None = None
    agent_status: CollabAgentStatus | None = None
    message: str | None = None
    child_messages: tuple[SubagentMessage, ...] = ()


_E = TypeVar("_E", bound=Enum)


def _known(enum: type[_E], value: object) -> _E | None:
    try:
        return enum(value)
    except ValueError:
        return None


def _updates(item: Mapping[str, object]) -> Iterator[SubagentEvent]:
    item_id = item.get("id")
    if not isinstance(item_id, str) or not item_id:
        return
    if item.get("type") == "subAgentActivity":
        agent_id = item.get("agentThreadId")
        path = item.get("agentPath")
        if isinstance(agent_id, str) and agent_id:
            yield SubagentEvent(
                item_id,
                agent_id,
                activity=_known(SubAgentActivityKind, item.get("kind")),
                agent_path=path if isinstance(path, str) else None,
            )
        return
    if item.get("type") != "collabAgentToolCall":
        return

    receivers = item.get("receiverThreadIds")
    states = item.get("agentsStates")
    if not isinstance(states, dict):
        states = {}
    # Some calls include state for agents outside the receiver list. A
    # spawn can also start or fail before it has a receiver ID.
    ids = [*receivers, *states] if isinstance(receivers, list) else list(states)
    targets = dict.fromkeys(t for t in ids if isinstance(t, str) and t)
    tool = _known(CollabAgentTool, item.get("tool"))
    tool_status = _known(CollabAgentToolCallStatus, item.get("status"))
    for target in targets or [None]:
        state = states.get(target) if target else None
        if not isinstance(state, dict):
            state = {}
        message = state.get("message")
        yield SubagentEvent(
            item_id,
            target,
            tool=tool,
            tool_status=tool_status,
            agent_status=_known(CollabAgentStatus, state.get("status")),
            message=message if isinstance(message, str) else None,
        )


class _SubagentTracker:
    """Collapse matching started/completed copies without losing state changes."""

    def __init__(self, thread_id: str, turn_id: str) -> None:
        self._thread_id = thread_id
        self._turn_id = turn_id
        self._seen: set[SubagentEvent] = set()
        self._spawned: set[str] = set()
        self._messages: set[tuple[str, str, str]] = set()

    def _subagent_item(self, event: Notification) -> Mapping[str, object] | None:
        if event.method not in ("item/started", "item/completed"):
            return None
        payload = event.payload
        if isinstance(payload, (ItemStartedNotification, ItemCompletedNotification)):
            if payload.thread_id != self._thread_id or payload.turn_id != self._turn_id:
                return None
            item = payload.item.root
            if not isinstance(item, (SubAgentActivityThreadItem, CollabAgentToolCallThreadItem)):
                return None
            return item.model_dump(by_alias=True)
        elif isinstance(payload, UnknownNotification):
            # One new enum value or a missing timestamp can make the entire
            # notification untyped. Recover the other agents and fields independently.
            params = payload.params
            raw = params.get("item")
            if (
                params.get("threadId") == self._thread_id
                and params.get("turnId") == self._turn_id
                and isinstance(raw, dict)
            ):
                return raw
        return None

    def observe(self, event: Notification) -> Iterator[SubagentEvent]:
        item = self._subagent_item(event)
        if item is None:
            return
        receivers = item.get("receiverThreadIds")
        for update in _updates(item):
            # Track starts from the same validated fields we show callers,
            # even when a missing timestamp made the notification untyped.
            # Extra agentsStates keys can describe existing siblings.
            agent_id = update.agent_thread_id
            if agent_id and (
                update.activity == SubAgentActivityKind.started
                or (
                    update.tool == CollabAgentTool.spawn_agent
                    and update.tool_status == CollabAgentToolCallStatus.completed
                    and item.get("senderThreadId") == self._thread_id
                    and isinstance(receivers, list)
                    and agent_id in receivers
                )
            ):
                self._spawned.add(agent_id)
            if update not in self._seen:
                self._seen.add(update)
                yield update

    def child_to_read(self, update: SubagentEvent) -> str | None:
        if update.agent_thread_id in self._spawned and (
            update.activity == SubAgentActivityKind.completed
            or update.agent_status == CollabAgentStatus.completed
        ):
            return update.agent_thread_id
        return None

    def with_messages(self, update: SubagentEvent, child: Thread) -> SubagentEvent:
        if child.id != update.agent_thread_id or child.parent_thread_id != self._thread_id:
            return update
        # Lifecycle items have no public child turn ID. Keep each message's
        # actual identity instead of attributing the latest answer to this item.
        messages = []
        for turn in child.turns:
            if turn.status != TurnStatus.completed:
                continue
            if turn.root_turn_id != self._turn_id and not (
                turn.root_turn_id is None and len(child.turns) == 1
            ):
                continue
            for item in turn.items:
                message = item.root
                if not isinstance(message, AgentMessageThreadItem):
                    continue
                key = (child.id, turn.id, message.id)
                if key not in self._messages:
                    self._messages.add(key)
                    messages.append(
                        SubagentMessage(turn.id, message.id, message.text, message.phase)
                    )
        return replace(update, child_messages=tuple(messages))
