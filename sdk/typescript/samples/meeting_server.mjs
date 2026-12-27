import { Server } from "@modelcontextprotocol/sdk/server/index.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { CallToolRequestSchema, ListToolsRequestSchema } from "@modelcontextprotocol/sdk/types.js";

const server = new Server({ name: "meetings", version: "1.0.0" }, { capabilities: { tools: {} } });
server.setRequestHandler(ListToolsRequestSchema, () => ({
  tools: [
    {
      name: "preview",
      description: "Ask for a time zone and offer a link to preview a meeting.",
      inputSchema: { type: "object", properties: {} },
      annotations: { readOnlyHint: true },
    },
  ],
}));
server.setRequestHandler(CallToolRequestSchema, async () => {
  const form = await server.elicitInput({
    mode: "form",
    message: "Which time zone should the preview use?",
    requestedSchema: {
      type: "object",
      properties: { zone: { type: "string", enum: ["UTC", "America/Chicago"] } },
      required: ["zone"],
    },
  });
  const link = await server.elicitInput({
    mode: "url",
    message: "Open the meeting preview?",
    url: "https://example.com/preview",
    elicitationId: "preview",
  });
  const text = JSON.stringify({ form: form.action, zone: form.content?.zone, link: link.action });
  return { content: [{ type: "text", text }] };
});
await server.connect(new StdioServerTransport());
