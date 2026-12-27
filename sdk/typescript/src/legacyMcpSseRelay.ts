// One stdio process per legacy HTTP+SSE session. Only MCP messages belong on stdout.
import { once } from "node:events";
import http from "node:http";
import https from "node:https";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";

const maxEventLength = 8 * 1024 * 1024;
const controller = new AbortController();
const { signal } = controller;
const startup = setTimeout(fail, 10_000);

function fail() {
  if (!signal.aborted) {
    // Network errors and event data can contain credentials or session URLs.
    console.error("Legacy MCP SSE connection failed");
    process.exitCode = 1;
    controller.abort();
    process.stdin.destroy();
  }
}

async function* events(response: http.IncomingMessage) {
  const reader = response[Symbol.asyncIterator]();
  const decoder = new TextDecoder();
  let partial = "";
  let endedWithCR = false;
  let event = "";
  let data = "";
  while (true) {
    // Treat a broken connection like EOF. Never carry partial frames across attempts.
    const chunk = await reader.next().catch(() => undefined);
    if (!chunk || chunk.done) return;
    let text = decoder.decode(chunk.value, { stream: true });
    if (!text) continue;
    if (endedWithCR && text.startsWith("\n")) text = text.slice(1);
    endedWithCR = text.endsWith("\r");
    const lines = text.split(/\r\n|[\r\n]/);
    lines[0] = partial + lines[0];
    partial = lines.pop()!;
    if (partial.length > maxEventLength) throw new Error("MCP SSE line too large");
    for (const line of lines) {
      if (line.length + data.length + event.length > maxEventLength) {
        throw new Error("MCP SSE event too large");
      }
      if (!line) {
        if (data) yield { event: event || "message", data: data.slice(0, -1) };
        event = "";
        data = "";
      } else if (line.startsWith("event:") || line === "event") {
        event = line.slice(6).replace(/^ /, "");
      } else if (line.startsWith("data:") || line === "data") {
        data += line.slice(5).replace(/^ /, "") + "\n";
      }
    }
  }
}

async function relay() {
  const [, , address, name] = process.argv;
  if (!address) throw new Error("Missing MCP SSE URL");
  const url = new URL(address);
  const token = name && process.env[name];
  if (name && !token?.trim()) throw new Error("Missing bearer token");
  const headers: Record<string, string> = token ? { Authorization: `Bearer ${token}` } : {};
  const input = createInterface({ input: process.stdin });
  input.once("close", () => controller.abort());
  input.on("error", fail);
  let connected = false;
  let ready: (url: URL) => void;
  const destination = new Promise<URL>((resolve) => (ready = resolve));

  // A one-use agent avoids environment proxies, including for authenticated
  // loopback requests. Node's HTTP clients never follow redirects automatically.
  function send(target: URL, body?: string): Promise<http.IncomingMessage> {
    const client = target.protocol === "https:" ? https : http;
    return new Promise((resolve, reject) => {
      const options =
        body === undefined
          ? { method: "GET", headers: { ...headers, Accept: "text/event-stream" } }
          : { method: "POST", headers: { ...headers, "Content-Type": "application/json" } };
      const request = client.request(target, { ...options, agent: false, signal }, resolve);
      request.on("error", reject);
      request.end(body);
    });
  }

  const queued = new Set<string | number>();
  async function post(body: string, id?: string | number) {
    const target = await destination;
    // A request cancelled while waiting for an earlier ACK must never run.
    if (id !== undefined && !queued.delete(id)) return;
    // A missing acknowledgement must not stall every later message. Close the
    // session on timeout since the server may already have executed the call.
    const timeout = setTimeout(fail, 10_000);
    try {
      const response = await send(target, body);
      response.destroy();
      const status = response.statusCode ?? 0;
      if (status < 200 || status >= 300) throw new Error("MCP SSE POST failed");
    } finally {
      clearTimeout(timeout);
    }
  }

  // Preserve ordering (notably initialized before tools/list), but let cancellation
  // through even if the server hasn't acknowledged the original POST yet.
  let pending = Promise.resolve();
  input.on("line", (line) => {
    try {
      const { method, id, params } = JSON.parse(line);
      if (method === undefined) {
        // Replies to server requests use a separate ID space and may unblock a POST.
        void post(line).catch(fail);
      } else if (method === "notifications/cancelled") {
        if (!queued.delete(params.requestId)) void post(line).catch(fail);
      } else {
        if (id !== undefined) queued.add(id);
        pending = pending.then(() => post(line, id)).catch(fail);
      }
    } catch {
      fail();
    }
  });

  // A new stream may be a different session. Only retry before any POST is possible.
  for (let attempt = 0; attempt < 3; attempt++) {
    if (attempt) await delay(100 * attempt, undefined, { signal });
    const response = await send(url).catch(() => undefined);
    if (!response || [502, 503, 504].includes(response.statusCode ?? 0)) {
      response?.destroy();
      continue;
    }
    if (
      response.statusCode !== 200 ||
      !/^text\/event-stream(?:;|$)/i.test(response.headers["content-type"] ?? "")
    ) {
      response.destroy();
      throw new Error("MCP SSE request refused");
    }
    for await (const message of events(response)) {
      if (message.event === "endpoint") {
        const target = new URL(message.data, url);
        if (
          connected ||
          !message.data.trim() ||
          target.origin !== url.origin ||
          target.protocol !== url.protocol ||
          target.username ||
          target.password ||
          target.hash
        ) {
          throw new Error("Unsafe MCP SSE endpoint");
        }
        connected = true;
        clearTimeout(startup);
        ready!(target);
      } else if (message.event === "message") {
        if (!connected || JSON.parse(message.data).jsonrpc !== "2.0") {
          throw new Error("Invalid MCP message");
        }
        // Keep numeric IDs intact and frame even pretty-printed JSON as a single line.
        if (!process.stdout.write(message.data.replaceAll("\n", " ") + "\n")) {
          await once(process.stdout, "drain", { signal });
        }
      }
    }
    if (connected) break;
  }
  fail();
}

process.stdout.on("error", fail);
relay()
  .catch(fail)
  .finally(() => clearTimeout(startup));
