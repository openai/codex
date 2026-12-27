import type { AgentMessageItem, ErrorItem, ReasoningItem, ThreadItem } from "./items";

/** Return the text to show, or null to hide this message. */
export type DisplayTextTransform = (
  text: string,
  context:
    | Pick<AgentMessageItem, "id" | "type" | "phase">
    | Pick<ReasoningItem, "id" | "type">
    | Pick<ErrorItem, "id" | "type" | "severity">,
) => string | null;

/**
 * Project a buffered or streamed item into display text. The transform receives
 * detached metadata. Other items have no default text and return null.
 */
export function getDisplayText(item: ThreadItem, transform?: DisplayTextTransform): string | null {
  const { id, type } = item;
  switch (type) {
    case "agent_message":
      return transform ? transform(item.text, { id, type, phase: item.phase }) : item.text;
    case "reasoning":
      return transform ? transform(item.text, { id, type }) : item.text;
    case "error":
      return transform
        ? transform(item.message, { id, type, severity: item.severity })
        : item.message;
    default:
      return null;
  }
}
