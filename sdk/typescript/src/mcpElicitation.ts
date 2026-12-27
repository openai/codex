import type { McpElicitationSchema } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/McpElicitationSchema";
import type { McpServerElicitationRequestParams as Params } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/McpServerElicitationRequestParams";
import type { McpServerElicitationRequestResponse as Response } from "../../../codex-rs/app-server-protocol/schema/typescript/v2/McpServerElicitationRequestResponse";

// JSON.parse reads the protocol's bigint array bounds as numbers.
type Wire<T> = T extends bigint ? number : T extends object ? { [K in keyof T]: Wire<T[K]> } : T;
type Form = Wire<McpElicitationSchema>;
type Field = NonNullable<Form["properties"][string]>;
type Content = Record<string, string | number | boolean | string[]>;

/** Untrusted input from an MCP server. The SDK never opens the URL. */
export type McpElicitationRequest = {
  threadId: string;
  turnId: string;
  serverName: string;
  environmentId: string | null;
  message: string;
} & ({ mode: "form"; requestedSchema: Form } | { mode: "url"; url: string; elicitationId: string });

/** Only an accepted form takes content. */
export type McpElicitationResponse =
  | { action: "accept"; content?: Content }
  | { action: "decline" | "cancel"; content?: never };

export type McpElicitationHandler = (
  request: McpElicitationRequest,
  signal: AbortSignal,
) => McpElicitationResponse | Promise<McpElicitationResponse>;

function isObject(value: unknown): value is Record<string, unknown> {
  return Object.prototype.toString.call(value) === "[object Object]";
}

function isText(value: unknown): value is string {
  return typeof value === "string" && !/[\uD800-\uDFFF]/u.test(value);
}

function only(value: object, keys: string[]) {
  return Object.keys(value).every((key) => keys.includes(key));
}

function inRange(value: number | undefined, min?: number, max?: number) {
  return (
    (min === undefined || (Number.isFinite(min) && (value === undefined || value >= min))) &&
    (max === undefined || (Number.isFinite(max) && (value === undefined || value <= max))) &&
    (min === undefined || max === undefined || min <= max)
  );
}

function count(value: number | undefined, min?: number, max?: number) {
  return (
    [min, max].every((n) => n === undefined || (Number.isSafeInteger(n) && n >= 0)) &&
    inRange(value, min, max)
  );
}

function parseUri(value: string) {
  // URL normalizes some invalid input, including embedded newlines.
  if (/[\s\\\p{Cc}]|%(?![\da-f]{2})/iu.test(value)) return;
  try {
    return new URL(value);
  } catch {
    return;
  }
}

function matchesFormat(value: string | undefined, format?: string) {
  switch (format) {
    case undefined:
      return true;
    case "email": {
      if (value === undefined) return true;
      const [name, domain, ...extra] = value.split("@");
      return (
        !!name &&
        !!domain &&
        !extra.length &&
        name.split(".").every((part) => /^[a-z\d!#$%&'*+/=?^_`{|}~-]+$/iu.test(part)) &&
        domain.split(".").every((label) => /^[a-z\d](?:[a-z\d-]{0,61}[a-z\d])?$/iu.test(label))
      );
    }
    case "uri":
      return value === undefined || !!parseUri(value);
    case "date":
    case "date-time": {
      if (value === undefined) return true;
      const day = value.slice(0, 10);
      return (
        /^\d{4}-\d\d-\d\d$/u.test(day) &&
        Number.isFinite(Date.parse(day)) &&
        new Date(day).toISOString().startsWith(day) &&
        (format === "date"
          ? day === value
          : /^T(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)$/iu.test(
              value.slice(10),
            ))
      );
    }
    default:
      return false;
  }
}

function choices(options: unknown, titled: boolean) {
  if (!Array.isArray(options) || !options.length) return;
  const values = new Set<string>();
  for (const option of options) {
    if (titled && (!isObject(option) || !only(option, ["const", "title"]) || !isText(option.title)))
      return;
    const value = titled ? option.const : option;
    if (!isText(value) || values.has(value)) return;
    values.add(value);
  }
  return values;
}

// Validate the flat MCP form vocabulary, including optional fields and defaults,
// before asking the host. Unknown constraints must never weaken validation.
function validField(field: Field, value: unknown = field.default): boolean {
  const keys = ["type", "title", "description", "default"];
  if (
    (field.title !== undefined && !isText(field.title)) ||
    (field.description !== undefined && !isText(field.description))
  )
    return false;
  switch (field.type) {
    case "boolean":
      return only(field, keys) && (value === undefined || typeof value === "boolean");
    case "integer":
    case "number":
      return (
        only(field, [...keys, "minimum", "maximum"]) &&
        (value === undefined ||
          (typeof value === "number" &&
            Number.isFinite(value) &&
            (field.type === "number" || Number.isSafeInteger(value)))) &&
        inRange(value, field.minimum, field.maximum)
      );
    case "string": {
      if (value !== undefined && !isText(value)) return false;
      if ("enum" in field || "oneOf" in field) {
        const titled = "oneOf" in field;
        const options = choices(titled ? field.oneOf : field.enum, titled);
        return (
          !!options &&
          only(field, [...keys, ...(titled ? ["oneOf"] : ["enum", "enumNames"])]) &&
          (!("enumNames" in field) ||
            (Array.isArray(field.enumNames) &&
              field.enumNames.length === options.size &&
              field.enumNames.every(isText))) &&
          (value === undefined || options.has(value))
        );
      }
      return (
        only(field, [...keys, "minLength", "maxLength", "format"]) &&
        count(
          value === undefined ? undefined : [...value].length,
          field.minLength,
          field.maxLength,
        ) &&
        matchesFormat(value, field.format)
      );
    }
    case "array": {
      const { items } = field;
      if (!isObject(items) || !only(field, [...keys, "minItems", "maxItems", "items"]))
        return false;
      const options =
        "anyOf" in items
          ? only(items, ["anyOf"]) && choices(items.anyOf, true)
          : items.type === "string" && only(items, ["type", "enum"]) && choices(items.enum, false);
      return (
        !!options &&
        (value === undefined ||
          (Array.isArray(value) && [...value].every((v) => isText(v) && options.has(v)))) &&
        count(value?.length, field.minItems, field.maxItems)
      );
    }
    default:
      return false;
  }
}

function validForm(schema: Form): boolean {
  if (
    !isObject(schema) ||
    schema.type !== "object" ||
    !isObject(schema.properties) ||
    !only(schema, ["$schema", "type", "properties", "required"]) ||
    (schema.$schema !== undefined && !isText(schema.$schema))
  )
    return false;
  const { properties, required } = schema;
  if (
    required !== undefined &&
    (!Array.isArray(required) ||
      new Set(required).size !== required.length ||
      !required.every((key) => isText(key) && Object.hasOwn(properties, key)))
  )
    return false;
  for (const [name, field] of Object.entries(properties)) {
    if (!isText(name) || !isObject(field) || !validField(field)) return false;
    // A name check catches common credential prompts. Hosts still need to vet every field.
    const label = (name + " " + (field.title ?? "")).replace(/[_-]|([a-z])(?=[A-Z])/g, "$1 ");
    if (/\b(password|passphrase|secret|token|api ?key|private ?key|credit ?card)\b/i.test(label))
      return false;
  }
  return true;
}

export function cancelElicitation(params?: Params): Response {
  // Match exec's distinction between unavailable approval and user cancellation.
  const approval =
    params?.mode === "form" &&
    isObject(params._meta) &&
    params._meta.codex_approval_kind === "mcp_tool_call";
  return {
    action: "cancel",
    content: null,
    _meta: approval ? { codex_approval_cancellation_reason: "non_interactive" } : null,
  };
}

export function parseElicitation(params: Params): McpElicitationRequest | undefined {
  const { threadId, turnId, serverName, environmentId = null, message, mode, _meta } = params;
  if (
    !isText(threadId) ||
    !isText(turnId) ||
    !isText(message) ||
    !isText(serverName) ||
    !serverName ||
    (environmentId !== null && !isText(environmentId)) ||
    serverName === "codex_settings"
  )
    return;
  if (
    _meta != null &&
    (!isObject(_meta) ||
      "codex_approval_kind" in _meta ||
      _meta.codex_request_type === "approval_request" ||
      _meta.codex_strict_auto_review ||
      _meta.codex_sensitive_action ||
      (isObject(_meta._codex_apps) && "connector_auth_failure" in _meta._codex_apps))
  )
    return;
  const common = { threadId, turnId, serverName, environmentId, message };
  if (mode === "form") {
    const requestedSchema = params.requestedSchema as Form;
    if (validForm(requestedSchema)) return { ...common, mode, requestedSchema };
  } else if (mode === "url") {
    const { url, elicitationId } = params;
    if (!isText(elicitationId) || !elicitationId || !isText(url)) return;
    const target = parseUri(url);
    if (/^https:\/\//i.test(url) && target && !target.username && !target.password)
      return { ...common, mode, url, elicitationId };
  }
}

export async function answerElicitation(
  request: McpElicitationRequest,
  handler: McpElicitationHandler,
  signal: AbortSignal,
): Promise<Response> {
  if (signal.aborted) return cancelElicitation();
  try {
    const { action, content } = await handler(structuredClone(request), signal);
    if (action === "accept" && request.mode === "form" && isObject(content)) {
      const answer = structuredClone(content);
      const { properties, required } = request.requestedSchema;
      if (required?.some((key) => !Object.hasOwn(answer, key))) return cancelElicitation();
      for (const [key, value] of Object.entries(answer)) {
        const field = properties[key];
        if (
          !Object.hasOwn(properties, key) ||
          !field ||
          value === undefined ||
          !validField(field, value)
        )
          return cancelElicitation();
      }
      return { action, content: answer, _meta: null };
    }
    if (
      content === undefined &&
      (action === "decline" ||
        action === "cancel" ||
        (action === "accept" && request.mode === "url"))
    )
      return { action, content: null, _meta: null };
  } catch {
    // Never expose host exceptions or private input to the server.
  }
  return cancelElicitation();
}
