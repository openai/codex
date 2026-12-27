import { requireThreadId } from "./appServerResume";

/** Tags kept in memory by one Codex client. No operations access the session store. */
export class ThreadTags {
  private readonly byId = new Map<string, Set<string>>();

  /** Replace the tags on a saved thread. Pass an empty array to clear them. */
  set(id: string, tags: readonly string[]): void {
    const key = requireThreadId(id);
    if (tags.length === 0) {
      this.byId.delete(key);
    } else {
      this.byId.set(key, new Set(tags));
    }
  }

  /** Return a copy of the thread's tags in insertion order. */
  get(id: string): string[] {
    return Array.from(this.byId.get(requireThreadId(id)) ?? []);
  }

  /** Find locally tagged IDs, including any that other clients have since deleted. */
  find(tag: string): string[] {
    const ids: string[] = [];
    for (const [id, tags] of this.byId) {
      if (tags.has(tag)) {
        ids.push(id);
      }
    }
    return ids;
  }
}
