import { describe, expect, it, jest } from "@jest/globals";

import { getDisplayText, type AgentMessageItem, type DisplayTextTransform } from "../src/index";

describe("getDisplayText", () => {
  it("passes detached metadata and preserves structured output", () => {
    const item: AgentMessageItem = {
      id: "answer",
      type: "agent_message",
      phase: "final_answer",
      text: '{"answer":"original"}',
    };
    const display = getDisplayText(item, (text, context) => {
      expect(context).toEqual({ id: "answer", type: "agent_message", phase: "final_answer" });
      context.id = "edited";
      return JSON.parse(text).answer.toUpperCase();
    });

    expect(display).toBe("ORIGINAL");
    expect(item.id).toBe("answer");
    expect(getDisplayText(item)).toBe('{"answer":"original"}');
  });

  it("allows hidden or empty text and skips items without a message", () => {
    const transform = jest.fn<DisplayTextTransform>((_text, context) =>
      context.type === "error" && context.severity === "warning" ? "" : null,
    );
    expect(getDisplayText({ id: "1", type: "reasoning", text: "Thinking" }, transform)).toBeNull();
    expect(
      getDisplayText(
        { id: "2", type: "error", message: "Warning", severity: "warning" },
        transform,
      ),
    ).toBe("");
    expect(getDisplayText({ id: "3", type: "tool_call", tool: "example" }, transform)).toBeNull();
    expect(transform).toHaveBeenCalledTimes(2);
  });
});
