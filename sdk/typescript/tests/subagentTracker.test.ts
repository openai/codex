import { describe, expect, it } from "@jest/globals";

import { AppServerEvents } from "../src/appServerEvents";
import { SubagentTracker, type CollabToolCallItem, type ThreadItem } from "../src/index";

const spawn: CollabToolCallItem = {
  id: "item_0",
  type: "collab_tool_call",
  tool: "spawn_agent",
  sender_thread_id: "parent",
  receiver_thread_ids: ["child"],
  prompt: "Summarize the change",
  agents_states: {},
  status: "completed",
};

describe("SubagentTracker", () => {
  it("keeps tool completion separate from agent status and parent text", () => {
    const tracker = new SubagentTracker();
    expect(tracker.update({ type: "turn.started" })).toEqual([]);
    expect(tracker.update({ ...spawn, status: "in_progress", receiver_thread_ids: [] })).toEqual([
      {
        itemId: "item_0",
        subagentThreadId: null,
        activity: "spawn_agent",
        toolStatus: "in_progress",
        agentStatus: null,
        message: null,
      },
    ]);
    const items: ThreadItem[] = [
      { ...spawn, agents_states: { child: { status: "pending_init", message: null } } },
      { id: "item_1", type: "agent_message", text: "Parent answer" },
    ];
    expect(items.flatMap((item) => tracker.update(item))).toEqual([
      {
        itemId: "item_0",
        subagentThreadId: "child",
        activity: "spawn_agent",
        toolStatus: "completed",
        agentStatus: "pending_init",
        message: null,
      },
    ]);
  });

  it.each(["failed", "interrupted"] as const)(
    "reports the %s outcome once when a spawn creates no child",
    (status) => {
      const tracker = new SubagentTracker();
      const item = { ...spawn, receiver_thread_ids: [], status };
      expect(tracker.update({ type: "item.completed", item })).toEqual([
        {
          itemId: "item_0",
          subagentThreadId: null,
          activity: "spawn_agent",
          toolStatus: status,
          agentStatus: null,
          message: null,
        },
      ]);
      expect(tracker.update(item)).toEqual([]);
    },
  );

  it.each([null, "child"])(
    "leaves an empty wait result unassigned after waiting for %s",
    (target) => {
      const tracker = new SubagentTracker();
      const wait: CollabToolCallItem = {
        ...spawn,
        tool: "wait",
        prompt: null,
        receiver_thread_ids: [],
      };
      const completed = {
        itemId: "item_0",
        subagentThreadId: null,
        activity: "wait",
        toolStatus: "completed",
        agentStatus: null,
        message: null,
      };
      const receiver_thread_ids = target ? [target] : [];
      expect(tracker.update({ ...wait, receiver_thread_ids, status: "in_progress" })).toEqual([
        { ...completed, subagentThreadId: target, toolStatus: "in_progress" },
      ]);
      expect(tracker.update(wait)).toEqual([completed]);
      expect(tracker.update(wait)).toEqual([]);
    },
  );

  it("tracks changes by agent and item, including states outside the receiver list", () => {
    const tracker = new SubagentTracker();
    const wait: CollabToolCallItem = {
      ...spawn,
      id: "item_1",
      tool: "wait",
      prompt: null,
      receiver_thread_ids: ["child", "child"],
      status: "in_progress",
    };
    const waiting = {
      itemId: "item_1",
      subagentThreadId: "child",
      activity: "wait",
      toolStatus: "in_progress",
      agentStatus: null,
      message: null,
    };
    expect(tracker.update({ type: "item.started", item: wait })).toEqual([waiting]);

    expect(
      tracker.update({ ...wait, agents_states: { child: { status: "running", message: null } } }),
    ).toEqual([{ ...waiting, agentStatus: "running" }]);

    const done: CollabToolCallItem = {
      ...wait,
      status: "completed",
      agents_states: {
        other: { status: "completed", message: "Done" },
        child: { status: "completed", message: null },
      },
    };
    const completed = { ...waiting, toolStatus: "completed", agentStatus: "completed" };
    expect(tracker.update({ type: "item.updated", item: done })).toEqual([
      completed,
      { ...completed, subagentThreadId: "other", message: "Done" },
    ]);
    done.agents_states.child = { status: "completed", message: "Done" };
    expect(tracker.update({ type: "item.completed", item: done })).toEqual([
      { ...completed, message: "Done" },
    ]);
    expect(tracker.update(done)).toEqual([]);
    expect(tracker.update({ ...done, id: "item_2" })).toEqual([
      { ...completed, itemId: "item_2", message: "Done" },
      { ...completed, itemId: "item_2", subagentThreadId: "other", message: "Done" },
    ]);
    expect(tracker.update(done)).toEqual([]);
  });

  it("keeps the child ID when App Server reports a completion without a message", () => {
    const adapter = new AppServerEvents();
    const tracker = new SubagentTracker();
    const params = {
      threadId: "parent",
      turnId: "turn",
      item: {
        type: "subAgentActivity",
        id: "activity",
        kind: "completed",
        agentThreadId: "child",
        agentPath: "/root/worker",
        model: null,
        reasoningEffort: null,
      },
    } as const;
    const events = [
      ...adapter.handle({ method: "item/started", params: { ...params, startedAtMs: 1 } }),
      ...adapter.handle({ method: "item/completed", params: { ...params, completedAtMs: 2 } }),
    ];
    expect(events.flatMap((event) => tracker.update(event))).toEqual([
      {
        itemId: "item_0",
        subagentThreadId: "child",
        activity: "completed",
        toolStatus: null,
        agentStatus: null,
        message: null,
      },
    ]);
  });

  it("reports anonymous completion once without assigning it to a known agent", () => {
    const tracker = new SubagentTracker();
    expect(tracker.update(spawn)).toEqual([
      {
        itemId: "item_0",
        subagentThreadId: "child",
        activity: "spawn_agent",
        toolStatus: "completed",
        agentStatus: null,
        message: null,
      },
    ]);
    const item: ThreadItem = { id: "item_1", type: "sub_agent_activity", kind: "completed" };
    expect(tracker.update({ type: "item.started", item })).toEqual([
      {
        itemId: "item_1",
        subagentThreadId: null,
        activity: "completed",
        toolStatus: null,
        agentStatus: null,
        message: null,
      },
    ]);
    expect(tracker.update({ type: "item.completed", item })).toEqual([]);
  });

  it("skips missing IDs and the sender while retaining errors and empty messages", () => {
    const tracker = new SubagentTracker();
    const update = {
      itemId: "item_0",
      activity: "wait",
      toolStatus: "failed",
    };
    expect(
      tracker.update({
        ...spawn,
        tool: "wait",
        status: "failed",
        receiver_thread_ids: ["", "child", "parent"],
        agents_states: {
          child: { status: "errored", message: "Tool unavailable" },
          other: { status: "completed", message: "" },
          parent: { status: "running", message: "Parent progress" },
        },
      }),
    ).toEqual([
      { ...update, subagentThreadId: "child", agentStatus: "errored", message: "Tool unavailable" },
      { ...update, subagentThreadId: "other", agentStatus: "completed", message: "" },
    ]);
  });
});
