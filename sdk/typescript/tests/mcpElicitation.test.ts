import { expect, it } from "@jest/globals";

import type { McpElicitationHandler, McpElicitationRequest } from "../src";
import { answerElicitation } from "../src/mcpElicitation";

const common = {
  threadId: "t",
  turnId: "a",
  serverName: "rsvp",
  environmentId: null,
  message: "?",
};
const form: McpElicitationRequest = {
  ...common,
  mode: "form",
  requestedSchema: {
    type: "object",
    properties: {
      guests: { type: "integer", minimum: 1, maximum: 3 },
      reminder: { type: "boolean" },
      email: { type: "string", format: "email" },
      day: { type: "string", format: "date" },
      name: { type: "string", maxLength: 1 },
      slot: { type: "string", oneOf: [{ const: "am", title: "Morning" }] },
      tags: { type: "array", minItems: 1, items: { type: "string", enum: ["work", "team"] } },
    },
    required: ["guests"],
  },
};

const url = { ...common, mode: "url", url: "https://example.com", elicitationId: "id" } as const;

const signal = new AbortController().signal;
const cancelled = { action: "cancel", content: null, _meta: null };

it("sends only declared form fields and no content for an accepted URL", async () => {
  const guest = { name: "🐈", email: "guest@example.com", guests: 1, reminder: false };
  const content = { ...guest, day: "2028-02-29", slot: "am", tags: ["work", "team"] };
  const accept = () => ({ action: "accept", content, _meta: { persist: "always" } }) as const;
  expect(await answerElicitation(form, accept, signal)).toEqual({
    action: "accept",
    content,
    _meta: null,
  });
  expect(await answerElicitation(url, accept, signal)).toEqual(cancelled);
  const link = await answerElicitation(url, () => ({ action: "accept" }), signal);
  expect(link).toEqual({ action: "accept", content: null, _meta: null });
});

it("cancels invalid or failed replies without leaking data or trusting callback mutations", async () => {
  const answers: McpElicitationHandler[] = [
    () => Promise.reject(new Error("private host details")),
    () => ({ action: "accept" }),
    (request) => {
      if (request.mode === "form") request.requestedSchema.required = [];
      return { action: "accept", content: {} };
    },
  ];
  const invalid: Record<string, unknown>[] = [
    { guests: 0 },
    { guests: 4 },
    { guests: 1.5 },
    { guests: Infinity },
    { reminder: 1 },
    { email: "guest@bad/domain" },
    { day: "2027-02-29" },
    { slot: "pm" },
    { name: "ab" },
    { name: "\ud800" },
    { tags: [] },
    { tags: ["private"] },
    { password: "private" },
    { toJSON: () => ({ guests: 1, extra: "private" }) },
  ];
  for (const fields of invalid) {
    answers.push(() => ({ action: "accept", content: { guests: 1, ...fields } }));
  }
  for (const answer of answers)
    expect(await answerElicitation(form, answer, signal)).toEqual(cancelled);
});
