"""Estimate token costs from public, live App Server observations."""

from _thread import RLock
from collections.abc import Generator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
from decimal import Decimal
from typing import TYPE_CHECKING, Literal

from .generated import v2_all as v2
from .models import JsonObject

if TYPE_CHECKING:
    from .api import AsyncCodex, Codex


@dataclass(frozen=True, kw_only=True)
class ModelRates:
    """Application-supplied USD per million tokens. Cache writes use the input rate."""

    input: Decimal
    cached_input: Decimal
    output: Decimal

    def __post_init__(self) -> None:
        for rate in (self.input, self.cached_input, self.output):
            if not isinstance(rate, Decimal):
                raise TypeError("Rates must be Decimal values")
            if not rate.is_finite() or rate < 0:
                raise ValueError("Rates must be finite and nonnegative")


@dataclass
class CostEstimate:
    """Estimated spend for observed work only. Missing costs are never treated as zero."""

    by_model_usd: dict[str, Decimal] = field(default_factory=dict)
    missing_rates: set[str] = field(default_factory=set)
    missing_model_thread_ids: set[str] = field(default_factory=set)
    incomplete_thread_ids: set[str] = field(default_factory=set)

    @property
    def coverage(self) -> Literal["unknown", "partial", "observed"]:
        if not self.by_model_usd:
            return "unknown"
        if self.incomplete_thread_ids or self.missing_model_thread_ids or self.missing_rates:
            return "partial"
        return "observed"


_Counts = tuple[int, int, int]
_Key = tuple[str, str]


def _counts(tokens: v2.TokenUsageBreakdown) -> _Counts:
    # Reasoning is already in output. Cache writes are part of non-cached input.
    return (
        tokens.input_tokens - tokens.cached_input_tokens,
        tokens.cached_input_tokens,
        tokens.output_tokens,
    )


@dataclass
class _Turn:
    root: str | None
    order: int
    model: str | None
    end: int | None = None
    unverified_first: bool = False
    gap: bool = False
    required_children: set[str] = field(default_factory=set)
    interactions: set[str] = field(default_factory=set)
    spawned: dict[str, str | None] = field(default_factory=dict)
    usage: list[tuple[str | None, _Counts]] = field(default_factory=list)
    # None uses the configured model. An empty string means later requests are unknown.
    reroute: str | None = None

    def child(self, item: object, sender: str) -> None:
        if isinstance(item, v2.CollabAgentToolCallThreadItem) and item.sender_thread_id == sender:
            ids = set(item.receiver_thread_ids).union(item.agents_states)
            if item.tool == v2.CollabAgentTool.send_message:
                self.interactions.update(ids)
            elif item.tool in (
                v2.CollabAgentTool.spawn_agent,
                v2.CollabAgentTool.send_input,
                v2.CollabAgentTool.followup_task,
            ):
                self.required_children.update(ids)
            if item.tool == v2.CollabAgentTool.spawn_agent:
                for child in ids:
                    self.spawned[child] = self.spawned.get(child) or item.model
        elif isinstance(item, v2.SubAgentActivityThreadItem):
            if item.kind == v2.SubAgentActivityKind.interacted:
                # Both queue-only messages and follow-ups emit this activity.
                self.interactions.add(item.agent_thread_id)
            elif item.kind == v2.SubAgentActivityKind.started:
                self.required_children.add(item.agent_thread_id)
                self.spawned[item.agent_thread_id] = item.model or self.spawned.get(
                    item.agent_thread_id
                )


class CostTracker:
    """Live observations for one track_costs scope. No prompts or responses are retained."""

    def __init__(self, *, _lock: RLock | None = None) -> None:
        self._lock = _lock or RLock()
        self._turns: dict[_Key, _Turn] = {}
        self._models: dict[str, str] = {}
        self._requested: dict[_Key, str | None] = {}
        self._totals: dict[str, _Counts] = {}

    def _response(self, response: object, params: JsonObject | None) -> None:
        with self._lock:
            if isinstance(
                response, (v2.ThreadStartResponse, v2.ThreadResumeResponse, v2.ThreadForkResponse)
            ):
                self._models[response.thread.id] = response.model
                if isinstance(response, v2.ThreadStartResponse):
                    self._totals.setdefault(response.thread.id, (0, 0, 0))
            elif isinstance(response, v2.TurnStartResponse) and params:
                thread_id = params.get("threadId")
                model = params.get("model")
                if not isinstance(thread_id, str):
                    return
                key = (thread_id, response.turn.id)
                # Joining a running turn cannot replace its original model.
                if key not in self._requested:
                    if isinstance(model, str):
                        self._models[thread_id] = model
                    self._requested[key] = self._models.get(thread_id)
                    if key in self._turns:
                        self._turns[key].model = self._requested[key]

    def _observe(self, payload: object) -> None:
        with self._lock:
            if isinstance(payload, v2.TurnStartedNotification):
                key = (payload.thread_id, payload.turn.id)
                self._turns.setdefault(
                    key,
                    _Turn(
                        payload.turn.root_turn_id,
                        len(self._turns),
                        self._requested.get(key, self._models.get(payload.thread_id)),
                    ),
                )
            elif isinstance(payload, v2.TurnCompletedNotification):
                if turn := self._turns.get((payload.thread_id, payload.turn.id)):
                    if turn.end is None:
                        turn.end = len(self._turns)
                    for item in payload.turn.items:
                        turn.child(item.root, payload.thread_id)
            elif isinstance(payload, (v2.ItemStartedNotification, v2.ItemCompletedNotification)):
                if turn := self._turns.get((payload.thread_id, payload.turn_id)):
                    turn.child(payload.item.root, payload.thread_id)
            elif isinstance(payload, v2.ModelReroutedNotification):
                if turn := self._turns.get((payload.thread_id, payload.turn_id)):
                    if turn.reroute is None:
                        turn.reroute = payload.to_model
            elif isinstance(payload, v2.ThreadTokenUsageUpdatedNotification):
                self._usage(payload)

    def _usage(self, event: v2.ThreadTokenUsageUpdatedNotification) -> None:
        thread_id = event.thread_id
        total = _counts(event.token_usage.total)
        previous = self._totals.get(thread_id)
        if total == previous:
            return
        turn = self._turns.get((thread_id, event.turn_id))
        if turn is None:
            # Resuming can replay a historical snapshot. It is only a baseline.
            if min(total) >= 0:
                self._totals.setdefault(thread_id, total)
            return
        if turn.end is not None:
            return
        last = _counts(event.token_usage.last)
        expected = tuple(t - p for t, p in zip(total, previous or (0, 0, 0), strict=True))
        if min(expected) < 0:
            turn.gap = True
            return
        self._totals[thread_id] = total
        # Never charge a jump in cumulative counts. A child may have inherited history.
        if last != expected or not any(last):
            turn.gap = True
        else:
            if previous is None:
                turn.unverified_first = True
            turn.usage.append((turn.reroute, last))
        # Reroute is reported once per turn, not once per model request.
        if turn.reroute:
            turn.reroute = ""

    def _observations(
        self, key: _Key, result: CostEstimate
    ) -> list[tuple[str, str | None, _Counts]]:
        root = self._turns.get(key)
        if root is None:
            result.incomplete_thread_ids.add(key[0])
            return []
        rows = []
        callers: dict[str, _Turn] = {}
        expected: set[str] = set()
        included: set[str] = set()
        spawns: dict[str, tuple[_Turn, str | None]] = {}
        seen: set[str] = set()
        # Turn starts are ordered. Earlier spawns still identify the model for a
        # later follow-up, even if the child started before its spawn item arrived.
        for (thread_id, _), turn in self._turns.items():
            for child, model in turn.spawned.items():
                spawns[child] = turn, model
            parent, fallback = spawns.get(thread_id, (None, None))
            first = parent is not None and thread_id not in seen
            seen.add(thread_id)
            if turn is not root:
                if turn.order < root.order or thread_id == key[0]:
                    continue
                if turn.root != key[1]:
                    # Siblings share the original root. For a nested estimate,
                    # require an active caller on the selected branch as well.
                    caller = callers.get(thread_id)
                    if caller is None or (caller.end is not None and turn.order >= caller.end):
                        continue
                    if turn.root is None:
                        # Older runtimes only link the initial turn of a new child.
                        if caller is not parent or not first:
                            result.incomplete_thread_ids.add(thread_id)
                            continue
                    elif turn.root != root.root:
                        continue
            included.add(thread_id)
            expected.update(turn.required_children)
            for child in turn.required_children | turn.interactions:
                callers[child] = turn
            if turn.end is None or turn.gap or turn.reroute or not turn.usage:
                result.incomplete_thread_ids.add(thread_id)
            for index, (override, counts) in enumerate(turn.usage):
                # A lone historical response can have total == last. Never
                # assume zero history just because a tracker was attached.
                if index == 0 and turn.unverified_first and not first:
                    result.incomplete_thread_ids.add(thread_id)
                    continue
                model = (turn.model or fallback) if override is None else override
                rows.append((thread_id, model, counts))
        result.incomplete_thread_ids.update(expected - included)
        return rows

    def estimate(
        self, thread_id: str, turn_id: str, *, rates: Mapping[str, ModelRates]
    ) -> CostEstimate:
        """Price one physical turn and its observed descendants at supplied rates."""
        result = CostEstimate()
        with self._lock:
            rows = self._observations((thread_id, turn_id), result)
        # Keep caller-owned mappings and arithmetic off the transport's lock.
        for thread, model, (uncached, cached, output) in rows:
            if not model:
                result.missing_model_thread_ids.add(thread)
            elif (rate := rates.get(model)) is None:
                result.missing_rates.add(model)
            else:
                cost = (
                    uncached * rate.input + cached * rate.cached_input + output * rate.output
                ) / 1_000_000
                result.by_model_usd[model] = result.by_model_usd.get(model, Decimal(0)) + cost
        return result


@contextmanager
def track_costs(codex: "Codex | AsyncCodex") -> Generator[CostTracker, None, None]:
    """Observe live work on this connection until the context exits, including child threads."""
    from .api import AsyncCodex

    client = codex._client._sync if isinstance(codex, AsyncCodex) else codex._client
    with client._router.track_costs() as tracker:
        yield tracker
