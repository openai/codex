import { once } from "node:events";
import { types } from "node:util";

import type { PreToolUseHook } from "./preToolUse";

// This private process loads the application's policy once, without access
// to the command's protocol streams. An error or early exit denies the call.
const [event] = await once(process, "message");
const { default: hook }: { default: PreToolUseHook } = await import(process.argv[2]!);
const result = hook(event);
// Awaiting a synchronous decision would read its `then` property before validation.
const decision = types.isPromise(result) ? await result : result;
if (!isJson(decision)) {
  throw new Error("Hook decisions must contain only plain JSON data");
}
process.send!(JSON.stringify(decision));

// JSON.stringify and deep equality both ignore non-enumerable properties.
// Inspect every own key before serialization so a rewrite cannot silently
// drop a constraint (for example, dryRun) or evaluate an accessor.
function isJson(value: unknown, depth = 0): boolean {
  if (value === null || typeof value === "boolean") return true;
  if (typeof value === "number") return Number.isFinite(value) && !Object.is(value, -0);
  const unpaired = /[\uD800-\uDFFF]/u;
  if (typeof value === "string") return !unpaired.test(value);
  // Leave one container for the CLI's hookSpecificOutput envelope.
  if (typeof value !== "object" || types.isProxy(value) || depth >= 126) return false;
  if (types.isBoxedPrimitive(value) || ("toJSON" in value && !Object.hasOwn(value, "toJSON"))) {
    return false;
  }
  const array = Array.isArray(value);
  if (Object.getPrototypeOf(value) !== (array ? Array.prototype : Object.prototype)) return false;
  const keys = Reflect.ownKeys(value);
  if (array && keys.length !== value.length + 1) return false;
  return keys.every((key, index) => {
    if (array && key === "length") return true;
    if (typeof key !== "string" || unpaired.test(key) || (array && key !== String(index))) {
      return false;
    }
    const field = Object.getOwnPropertyDescriptor(value, key)!;
    return field.enumerable && Object.hasOwn(field, "value") && isJson(field.value, depth + 1);
  });
}
