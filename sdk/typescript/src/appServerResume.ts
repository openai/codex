import type { ThreadListParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadListParams";
import type { ThreadListResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadListResponse";
import type { ThreadTurnsListResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadTurnsListResponse";

type Request = (method: string, params: unknown) => Promise<unknown>;

// IDs returned by thread/start and thread/resume have the standard hyphenated form.
export const savedThreadId = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;

export function requireThreadId(id: string): string {
  if (typeof id !== "string" || !savedThreadId.test(id)) {
    throw new TypeError("Expected a saved thread UUID");
  }
  return id.toLowerCase();
}

// Match the UUID forms accepted by exec. A missing UUID is a resume error,
// never a reason to look up a title or silently start another conversation.
export function canonicalThreadId(value: string): string | null {
  if (/^[0-9a-f]{32}$/i.test(value)) {
    return value.toLowerCase().replace(/(.{8})(.{4})(.{4})(.{4})(.{12})/, "$1-$2-$3-$4-$5");
  }
  const id =
    value.startsWith("{") && value.endsWith("}")
      ? value.slice(1, -1)
      : value.replace(/^urn:uuid:/, "");
  return savedThreadId.test(id) ? id.toLowerCase() : null;
}

/** Like exec resume, look up non-UUID arguments by exact title in this directory. */
export async function resolveThreadId(
  value: string | null,
  cwd: string,
  request: Request,
): Promise<string | null> {
  if (!value) return null;
  const id = canonicalThreadId(value);
  if (id) return id;

  // Defaults would exclude non-interactive sessions and other providers.
  const params: ThreadListParams = {
    cwd,
    searchTerm: value,
    sortKey: "updated_at",
    limit: 100,
    modelProviders: [],
    sourceKinds: [
      "cli",
      "vscode",
      "exec",
      "appServer",
      "subAgent",
      "subAgentReview",
      "subAgentCompact",
      "subAgentThreadSpawn",
      "subAgentOther",
      "unknown",
    ],
  };
  let match: string | null = null;
  do {
    const page = (await request("thread/list", params)) as ThreadListResponse;
    // searchTerm also matches previews and substrings. A goal or image preview
    // alone must never select a conversation for the new prompt.
    for (const thread of page.data) {
      // A name can come from the legacy index or a rename before or after
      // migration. None of those fields reliably identifies the stored title.
      if (thread.name !== null) {
        if (thread.name !== value) throw ambiguousTitle();
      } else {
        const matchesTitle = (await firstMessageTitle(thread.id, request)) === value;
        // Legacy listings hide a name equal to the preview. A goal or image
        // can supply that preview before the first text message sets the title.
        if (
          thread.historyMode === "legacy" &&
          (trimTitle(thread.preview) === value) !== matchesTitle
        ) {
          throw ambiguousTitle();
        }
        if (!matchesTitle) continue;
      }
      // An opening message can collide with another title on a later page.
      if (match !== null && match !== thread.id) throw ambiguousTitle();
      match = thread.id;
    }
    params.cursor = page.nextCursor;
  } while (params.cursor);
  return match;
}

function ambiguousTitle() {
  return new Error("Ambiguous thread title. Pass the thread ID to resumeThread().");
}

// Rust's str::trim preserves a BOM and removes NEXT LINE. JavaScript does the opposite.
function trimTitle(text: string) {
  return text.match(/\P{White_Space}(?:.*\P{White_Space})?/su)?.[0] ?? "";
}

// The local store derives the initial title from the first nonempty user text.
async function firstMessageTitle(threadId: string, request: Request) {
  let cursor: string | null = null;
  do {
    const page = (await request("thread/turns/list", {
      threadId,
      cursor,
      limit: 1,
      sortDirection: "asc",
      itemsView: "full",
    })) as ThreadTurnsListResponse;
    for (const turn of page.data) {
      for (const item of turn.items) {
        if (item.type !== "userMessage") continue;
        const text = item.content
          .map((input) => (input.type === "text" ? input.text : ""))
          .join("");
        const title = trimTitle(text.replace(/^[\s\S]*?## My request for Codex:/, ""));
        if (title) return title;
      }
    }
    cursor = page.nextCursor;
  } while (cursor);
  return null;
}
