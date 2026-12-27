import asyncio
import sys
from decimal import Decimal
from unittest.mock import Mock

import pytest
from app_server_harness import (
    AppServerHarness,
    ev_assistant_message,
    ev_completed_with_usage,
    ev_response_created,
    sse,
)

from openai_codex import AsyncCodex, Codex, CodexConfig
from openai_codex.costs import CostEstimate, CostTracker, ModelRates, track_costs
from openai_codex.errors import map_jsonrpc_error
from openai_codex.generated import v2_all as v2
from openai_codex.models import Notification

RATES = {
    "parent": ModelRates(input=Decimal(2), cached_input=Decimal(1), output=Decimal(4)),
    "child": ModelRates(input=Decimal(1), cached_input=Decimal("0.5"), output=Decimal(2)),
}


@pytest.mark.parametrize("use_async", [False, True])
def test_estimate_one_live_turn(tmp_path, use_async):
    with AppServerHarness(tmp_path) as harness:
        config = harness.app_server_config()
        config.experimental_api = False
        for n in (1, 2, 3):
            name = f"response-{n}"
            harness.responses.enqueue_sse(
                sse(
                    [
                        ev_response_created(name),
                        ev_assistant_message(name, "Hello"),
                        ev_completed_with_usage(
                            name,
                            input_tokens=100 * n,
                            cached_input_tokens=10 * n,
                            output_tokens=5 * n,
                            reasoning_output_tokens=2 * n,
                            total_tokens=105 * n,
                        ),
                    ]
                )
            )

        async def run():
            async with AsyncCodex(config) as codex:
                with track_costs(codex) as costs:
                    thread = await codex.thread_start(model="parent")
                    await thread.run("history")
                    result = await thread.run("new", model="child")
                later = await thread.run("outside")
                return costs, thread, result, later

        if use_async:
            costs, thread, result, later = asyncio.run(run())
        else:
            with Codex(config) as codex:
                with track_costs(codex) as costs:
                    thread = codex.thread_start(model="parent")
                    thread.run("history")
                    result = thread.run("new", model="child")
                later = thread.run("outside")

    assert result.usage.total.total_tokens == 315
    assert result.final_response == "Hello"
    assert costs.estimate(thread.id, result.id, rates=RATES) == CostEstimate(
        {"child": Decimal("0.000210")}
    )
    assert costs.estimate(thread.id, later.id, rates=RATES).coverage == "unknown"


def _turn(turn="root", root=None, status="inProgress"):
    return v2.Turn(id=turn, items=[], status=status, root_turn_id=root)


def _start(costs, thread="p", turn="root", root=None):
    costs._observe(v2.TurnStartedNotification(thread_id=thread, turn=_turn(turn, root)))


def _finish(costs, thread="p", turn="root"):
    costs._observe(
        v2.TurnCompletedNotification(thread_id=thread, turn=_turn(turn, status="completed"))
    )


def _usage(costs, total, last, thread="p", turn="root"):
    def tokens(n):
        return v2.TokenUsageBreakdown(
            input_tokens=100 * n,
            cached_input_tokens=10 * n,
            cache_write_input_tokens=5 * n,
            output_tokens=5 * n,
            reasoning_output_tokens=2 * n,
            total_tokens=105 * n,
        )

    usage = v2.ThreadTokenUsage(total=tokens(total), last=tokens(last))
    costs._observe(
        v2.ThreadTokenUsageUpdatedNotification(thread_id=thread, turn_id=turn, token_usage=usage)
    )


def test_restart_keeps_late_messages_out_of_the_new_estimate(monkeypatch):
    config = CodexConfig(
        launch_args_override=(sys.executable, "-c", "import sys; sys.stdin.read()")
    )
    codex = AsyncCodex(config)
    client = codex._client._sync
    started = Notification("turn/started", v2.TurnStartedNotification(thread_id="p", turn=_turn()))
    completed = Notification(
        "turn/completed",
        v2.TurnCompletedNotification(thread_id="p", turn=_turn(status="completed")),
    )
    reply = {"turn": {"id": "root", "items": [], "status": "inProgress"}}
    monkeypatch.setattr(client, "_request_raw", Mock(return_value=reply))

    with client, track_costs(codex) as original:
        old = client._router
        _usage(original, 1, 1, turn="history")
        old.route_notification(started)
        _usage(original, 2, 1)
        client.close()
        client.start()
        with track_costs(codex) as current:
            # A buffered response can finish validation after restart. Both
            # processes use the same IDs, but only the new one completes.
            client._request(
                old,
                "turn/start",
                {"threadId": "p", "model": "parent"},
                response_model=v2.TurnStartResponse,
            )
            _usage(current, 2, 1, turn="history")
            client._router.route_notification(started)
            old.route_notification(completed)
            client.request(
                "turn/start",
                {"threadId": "p", "model": "child"},
                response_model=v2.TurnStartResponse,
            )
            _usage(current, 4, 2)
            client._router.route_notification(completed)

    assert original.estimate("p", "root", rates=RATES) == CostEstimate(
        {"parent": Decimal("0.000210")}, incomplete_thread_ids={"p"}
    )
    assert current.estimate("p", "root", rates=RATES) == CostEstimate(
        {"child": Decimal("0.000210")}
    )


def test_overload_retry_observes_only_the_accepted_turn(monkeypatch):
    codex = AsyncCodex()
    client = codex._client._sync
    busy = map_jsonrpc_error(-32001, "Server overloaded; retry later.")
    reply = {"turn": {"id": "root", "items": [], "status": "inProgress"}}
    monkeypatch.setattr(client, "_request_raw", Mock(side_effect=[busy, reply]))
    with track_costs(codex) as costs:
        observe = Mock(wraps=costs._response)
        monkeypatch.setattr(costs, "_response", observe)
        params = {"threadId": "p", "model": "child"}
        response = client.request_with_retry_on_overload(
            "turn/start", params, response_model=v2.TurnStartResponse, initial_delay_s=0
        )
    observe.assert_called_once_with(response, params)


def _parent():
    costs = CostTracker()
    _usage(costs, 7, 2, turn="history")
    _start(costs)
    response = v2.TurnStartResponse(turn=_turn())
    for model in ("parent", "ignored-join"):
        costs._response(response, {"threadId": "p", "model": model})
    _usage(costs, 7, 2)
    _usage(costs, 8, 1)
    _usage(costs, 8, 1)
    return costs


def _agent_item(
    costs,
    *,
    activity=None,
    model="child",
    sender="p",
    turn="root",
    receiver="c",
    tool="spawnAgent",
):
    if activity:
        item = v2.SubAgentActivityThreadItem(
            type="subAgentActivity",
            kind=activity,
            agent_path="/root/c",
            agent_thread_id=receiver,
            model=model,
            id="spawn",
        )
    else:
        item = v2.CollabAgentToolCallThreadItem(
            type="collabAgentToolCall",
            sender_thread_id=sender,
            receiver_thread_ids=[receiver],
            tool=tool,
            status="completed",
            agents_states={receiver: {"status": "completed"}},
            model=model,
            id="spawn",
        )
    costs._observe(
        v2.ItemCompletedNotification(
            thread_id=sender, turn_id=turn, completed_at_ms=1, item=v2.ThreadItem(root=item)
        )
    )


@pytest.mark.parametrize("root", [None, "root"])
def test_new_child_is_counted_once_even_when_its_events_arrive_first(root):
    costs = _parent()
    _start(costs, "c", "child-turn", root)
    _usage(costs, 3, 3, "c", "child-turn")
    _finish(costs, "c", "child-turn")
    _agent_item(costs, activity="started" if root is not None else None)
    _agent_item(costs, activity="started" if root is not None else None)
    _usage(costs, 10, 2)
    _finish(costs)
    _start(costs, "c", "unrelated", "other")
    _usage(costs, 10, 7, "c", "unrelated")
    _finish(costs, "c", "unrelated")
    report = costs.estimate("p", "root", rates=RATES)
    assert report == CostEstimate({"parent": Decimal("0.000630"), "child": Decimal("0.000315")})
    assert report.coverage == "observed"
    assert costs.estimate("p", "root", rates={"parent": RATES["parent"]}) == CostEstimate(
        {"parent": Decimal("0.000630")}, missing_rates={"child"}
    )


def test_absent_usage_and_inherited_history_remain_incomplete():
    costs = _parent()
    _agent_item(costs)
    _start(costs, "c", "child-turn")
    _finish(costs)
    missing = CostEstimate({"parent": Decimal("0.000210")}, incomplete_thread_ids={"c"})
    assert costs.estimate("p", "root", rates=RATES) == missing
    _usage(costs, 12, 1, "c", "child-turn")
    _finish(costs, "c", "child-turn")
    report = costs.estimate("p", "root", rates=RATES)
    assert report == missing
    assert report.coverage == "partial"


@pytest.mark.parametrize("missing", [False, True])
def test_reroute_only_prices_the_matching_increment(missing):
    costs = _parent()
    reroute = v2.ModelReroutedNotification(
        thread_id="p",
        turn_id="root",
        from_model="parent",
        to_model="child",
        reason="highRiskCyberActivity",
    )
    costs._observe(reroute)
    if missing:
        _usage(costs, 8, 1)
        _finish(costs)
        assert costs.estimate("p", "root", rates=RATES) == CostEstimate(
            {"parent": Decimal("0.000210")}, incomplete_thread_ids={"p"}
        )
        return
    _usage(costs, 9, 1)
    costs._observe(reroute)
    _usage(costs, 10, 1)
    _finish(costs)
    assert costs.estimate("p", "root", rates=RATES) == CostEstimate(
        {"parent": Decimal("0.000210"), "child": Decimal("0.000105")},
        missing_model_thread_ids={"p"},
    )


def test_stale_first_snapshot_and_late_unlinked_child_are_excluded():
    costs = CostTracker()
    _start(costs)
    costs._response(
        v2.TurnStartResponse(turn=_turn()),
        {"threadId": "p", "model": "parent"},
    )
    _usage(costs, 3, 3)
    _agent_item(costs)
    _finish(costs)
    _start(costs, "c", "later")
    _usage(costs, 1, 1, "c", "later")
    _finish(costs, "c", "later")
    report = costs.estimate("p", "root", rates=RATES)
    assert report == CostEstimate(incomplete_thread_ids={"p", "c"})
    assert report.coverage == "unknown"


def test_missing_spawn_item_still_marks_child_work_with_a_matching_root():
    costs = _parent()
    _start(costs, "c", "turn", "root")
    _finish(costs)
    assert costs.estimate("p", "root", rates=RATES) == CostEstimate(
        {"parent": Decimal("0.000210")}, incomplete_thread_ids={"c"}
    )


@pytest.mark.parametrize("rate", ["-1", "Infinity", "NaN"])
def test_invalid_rates(rate):
    with pytest.raises(ValueError, match="finite and nonnegative"):
        ModelRates(input=Decimal(rate), cached_input=Decimal(1), output=Decimal(2))


def test_missing_child_model_is_never_inferred_from_parent():
    costs = _parent()
    _agent_item(costs, activity="started", model=None)
    _start(costs, "c", "turn")
    _usage(costs, 1, 1, "c", "turn")
    _finish(costs, "c", "turn")
    _finish(costs)
    assert costs.estimate("p", "root", rates=RATES) == CostEstimate(
        {"parent": Decimal("0.000210")}, missing_model_thread_ids={"c"}
    )


@pytest.mark.parametrize(
    ("tool", "starts_turn"),
    [
        ("followupTask", True),
        ("wait", False),
        ("listAgents", False),
        ("closeAgent", False),
        pytest.param("interacted", False, id="queued-message-recipient-remains-idle"),
        pytest.param("interacted", True, id="interaction-with-observed-work"),
    ],
)
def test_existing_agent_on_a_new_root(tool, starts_turn):
    costs = _parent()
    _agent_item(costs)
    _start(costs, "c", "first", "root")
    _usage(costs, 3, 3, "c", "first")
    _finish(costs, "c", "first")
    _finish(costs)

    _start(costs, "p", "later")
    if tool == "interacted":
        _agent_item(costs, turn="later", model=None, activity="interacted")
    else:
        _agent_item(costs, turn="later", model=None, tool=tool)
    expected = {"parent": Decimal("0.000210")}
    if starts_turn:
        _start(costs, "c", "second", "later")
        _usage(costs, 5, 2, "c", "second")
        _finish(costs, "c", "second")
        expected["child"] = Decimal("0.000210")
    _usage(costs, 9, 1, "p", "later")
    _finish(costs, "p", "later")
    assert costs.estimate("p", "later", rates=RATES) == CostEstimate(expected)


def test_nested_estimate_excludes_siblings_with_the_same_root():
    costs = _parent()
    _agent_item(costs)
    _start(costs, "c", "selected", "root")
    _usage(costs, 2, 2, "c", "selected")
    _agent_item(costs, sender="c", turn="selected", receiver="grandchild")
    for thread in ("grandchild", "sibling"):
        _start(costs, thread, thread, "root")
        _usage(costs, 1, 1, thread, thread)
        _finish(costs, thread, thread)
    _finish(costs, "c", "selected")
    assert costs.estimate("c", "selected", rates=RATES) == CostEstimate(
        {"child": Decimal("0.000315")}
    )


def test_nested_turns_do_not_share_a_reused_grandchild():
    costs = _parent()
    _agent_item(costs)
    for n, tool in enumerate(("spawnAgent", "followupTask"), 1):
        child, grandchild = f"c{n}", f"g{n}"
        _start(costs, "c", child, "root")
        _agent_item(costs, sender="c", turn=child, receiver="g", tool=tool)
        _start(costs, "g", grandchild, "root")
        _usage(costs, n, 1, "g", grandchild)
        _finish(costs, "g", grandchild)
        _usage(costs, n, 1, "c", child)
        _finish(costs, "c", child)
    for child in ("c1", "c2"):
        assert costs.estimate("c", child, rates=RATES) == CostEstimate(
            {"child": Decimal("0.000210")}
        )
