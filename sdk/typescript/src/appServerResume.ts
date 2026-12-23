import type { ThreadListParams } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadListParams";
import type { ThreadListResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadListResponse";
import type { ThreadTurnsListResponse } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/ThreadTurnsListResponse";

type Request = (method: string, params: unknown) => Promise<unknown>;

// Match the UUID forms accepted by exec. A missing UUID is a resume error,
// never a reason to look up a title or silently start another conversation.
function isThreadId(value: string): boolean {
  if (/^[0-9a-f]{32}$/i.test(value)) return true;
  const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;
  if (value.startsWith("{") && value.endsWith("}")) return uuid.test(value.slice(1, -1));
  return uuid.test(value.replace(/^urn:uuid:/, ""));
}

/** Like exec resume, look up non-UUID arguments by exact title in this directory. */
export async function resolveThreadId(
  value: string | null,
  cwd: string,
  request: Request,
): Promise<string | null> {
  if (!value) return null;
  if (isThreadId(value)) return value;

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
  let displayNameMatch: string | null = null;
  do {
    const page = (await request("thread/list", params)) as ThreadListResponse;
    // searchTerm also matches previews and substrings. A goal or image preview
    // alone must never select a conversation for the new prompt.
    for (const thread of page.data) {
      // A name can come from the legacy index or a rename before or after
      // migration. None of those fields reliably identifies the stored title.
      if (thread.name !== null) {
        if (thread.name !== value || displayNameMatch !== null) throw ambiguousTitle();
        // Check later pages for competing titles before resuming by name.
        displayNameMatch = thread.id;
        continue;
      }

      const matchesTitle = (await firstMessageTitle(thread.id, request)) === value;
      // Legacy listings hide a name equal to the preview. A goal or image
      // can supply that preview before the first text message sets the title.
      if (thread.historyMode === "legacy" && (thread.preview.trim() === value) !== matchesTitle) {
        throw ambiguousTitle();
      }
      if (!matchesTitle) continue;
      if (displayNameMatch !== null) throw ambiguousTitle();
      return thread.id;
    }
    params.cursor = page.nextCursor;
  } while (params.cursor);
  return displayNameMatch;
}

function ambiguousTitle() {
  return new Error("Ambiguous thread title. Pass the thread ID to resumeThread().");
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
        const title = text.replace(/^[\s\S]*?## My request for Codex:/, "").trim();
        if (title) return title;
      }
    }
    cursor = page.nextCursor;
  } while (cursor);
  return null;
}
