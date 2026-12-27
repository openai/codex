import type { CodexOptions } from "@openai/codex-sdk";

/** Session-only registration for a dedicated POSIX hook command. */
export function preToolUseConfig(
  script: string,
  pin?: { key: string; hash: string },
  timeoutSec = 15,
  matcher = "^Bash$",
) {
  const quote = (value: string) => "'" + value.replaceAll("'", "'\\''") + "'";
  const command = `exec ${quote(process.execPath)} ${quote(script)} --hook`;
  const hooks = [{ type: "command", command, timeout: timeoutSec, onFailure: "block" }];
  return {
    config: { hooks: { PreToolUse: [{ matcher, hooks }] } },
    configOverrides: pin
      ? [`hooks.state={${JSON.stringify(pin.key)}={trusted_hash=${JSON.stringify(pin.hash)}}}`]
      : [],
    requiredPreToolUseHook: { command, matcher, pin },
  } satisfies CodexOptions;
}
