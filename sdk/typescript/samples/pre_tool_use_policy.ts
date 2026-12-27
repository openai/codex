import type { PreToolUseHook } from "@openai/codex-sdk";

const check: PreToolUseHook = ({ toolName, toolInput }) => {
  if (
    toolName === "Bash" &&
    toolInput &&
    typeof toolInput === "object" &&
    !Array.isArray(toolInput)
  ) {
    if (toolInput.command === "pwd") return { decision: "continue" };
    if (toolInput.command === "ls -la") {
      return { decision: "rewrite", updatedInput: { command: "ls -l" } };
    }
  }
  return { decision: "deny", reason: "This demo only allows pwd and a limited listing." };
};

export default check;
