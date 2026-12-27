import type { ThreadEvent } from "./events";
import type { CollabToolCallItem, ThreadItem } from "./items";

type AgentState = CollabToolCallItem["agents_states"][string];
type ActivityItem = Extract<ThreadItem, { type: "sub_agent_activity" }>;

/** One observation from a parent thread, with only the fields reported for this item. */
export type SubagentUpdate = {
  /** Parent item ID, scoped to this run. */
  readonly itemId: string;
  /** The reported agent ID, or null for activity without an identified agent. */
  readonly subagentThreadId: string | null;
  /** Collaboration tool name or the kind of subagent activity. */
  readonly activity: CollabToolCallItem["tool"] | ActivityItem["kind"];
  readonly toolStatus: CollabToolCallItem["status"] | null;
  /** A tool can complete before its target does. */
  readonly agentStatus: AgentState["status"] | null;
  /** May be absent even on completion. An errored agent can supply an error message. */
  readonly message: string | null;
};

/** Create a fresh tracker for each run() or runStreamed() invocation. */
export class SubagentTracker {
  private readonly byItem = new Map<string, Map<string | null, SubagentUpdate>>();

  /** Return changes for each agent in a parent event or buffered item, in input order. */
  update(input: ThreadEvent | ThreadItem): SubagentUpdate[] {
    const item = "item" in input ? input.item : input;
    if (item.type !== "collab_tool_call" && item.type !== "sub_agent_activity") {
      return [];
    }

    let previous = this.byItem.get(item.id);
    if (!previous) {
      previous = new Map();
      this.byItem.set(item.id, previous);
    }

    // A spawn can report only a receiver, and a wait can include states for other agents.
    const call = item.type === "collab_tool_call" ? item : null;
    const states = new Map(Object.entries(call?.agents_states ?? {}));
    const ids = new Set(
      [...(call?.receiver_thread_ids ?? []), ...states.keys()].filter(
        (id) => id.trim() && id !== call?.sender_thread_id,
      ),
    );
    if (item.type === "sub_agent_activity" && item.agent_thread_id?.trim()) {
      ids.add(item.agent_thread_id);
    }

    // A wait can finish with no targets, even if its start named an agent.
    const updates: SubagentUpdate[] = [];
    for (const id of ids.size ? ids : [null]) {
      const state = id === null ? undefined : states.get(id);
      const update: SubagentUpdate = {
        itemId: item.id,
        subagentThreadId: id,
        activity: item.type === "collab_tool_call" ? item.tool : item.kind,
        toolStatus: call?.status ?? null,
        agentStatus: state?.status ?? null,
        message: state?.message ?? null,
      };
      const last = previous.get(id);
      if (
        last &&
        last.activity === update.activity &&
        last.toolStatus === update.toolStatus &&
        last.agentStatus === update.agentStatus &&
        last.message === update.message
      ) {
        continue;
      }
      previous.set(id, Object.freeze(update));
      updates.push(update);
    }
    return updates;
  }
}
