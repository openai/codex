import { describe, expect, it, jest } from "@jest/globals";
import { ManagedMcpServer } from "../src/index";

const lookup = { name: "lookup", arguments: { id: 7 } };

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("ManagedMcpServer", () => {
  it("toggles only the selected connection and forwards calls unchanged", async () => {
    const result = { content: [{ type: "text", text: "found" }], isError: false };
    const callTool = jest.fn(async () => result);
    const close = jest.fn(async () => {});
    const connect = jest.fn(async () => ({ callTool, close }));
    const server = new ManagedMcpServer(connect);
    const other = new ManagedMcpServer(async () => ({
      callTool: async () => "unrelated",
      close: async () => {},
    }));

    await expect(server.reconnect()).rejects.toThrow("disabled");
    await other.enable();
    await server.enable();
    await server.enable();
    await expect(server.callTool(lookup)).resolves.toBe(result);
    expect(callTool).toHaveBeenCalledWith(lookup);
    await server.disable();
    await server.disable();
    await expect(server.callTool(lookup)).rejects.toThrow("unavailable");
    await expect(other.callTool(lookup)).resolves.toBe("unrelated");
    expect(callTool).toHaveBeenCalledTimes(1);
    expect(connect).toHaveBeenCalledTimes(1);
    expect(close).toHaveBeenCalledTimes(1);

    await server.enable();
    expect(connect).toHaveBeenCalledTimes(2);
    await server.disable();
    await other.disable();
  });

  it.each(["disable", "reconnect"] as const)(
    "stops admission and drains all calls before %s closes the client",
    async (action) => {
      const first = deferred<number>();
      const second = deferred<number>();
      const closing = deferred<void>();
      const closed = deferred<void>();
      const close = jest.fn(async () => {
        closing.resolve();
        await closed.promise;
      });
      let generation = 0;
      const server = new ManagedMcpServer(async () => {
        const id = ++generation;
        return {
          callTool: async ({ name }) => {
            if (id > 1) return id;
            return name === "first" ? first.promise : second.promise;
          },
          close,
        };
      });

      await server.enable();
      const failed = server.callTool({ name: "first" });
      const pending = server.callTool({ name: "second" });
      const change = server[action]();
      await expect(server.callTool(lookup)).rejects.toThrow("unavailable");
      first.reject(new Error("call failed"));
      await expect(failed).rejects.toThrow("call failed");
      expect(close).not.toHaveBeenCalled();
      second.resolve(1);
      await expect(pending).resolves.toBe(1);
      await closing.promise;
      expect(generation).toBe(1);
      await expect(server.enable()).rejects.toThrow("in progress");
      await expect(server.callTool(lookup)).rejects.toThrow("unavailable");
      closed.resolve();
      await change;
      expect(close).toHaveBeenCalledTimes(1);
      if (action === "reconnect") {
        await expect(server.callTool(lookup)).resolves.toBe(2);
        await server.disable();
      } else {
        await expect(server.callTool(lookup)).rejects.toThrow("unavailable");
        expect(generation).toBe(1);
      }
    },
  );

  it("stays disabled if replacement fails and allows a later enable", async () => {
    const client = { callTool: async () => "ok", close: jest.fn(async () => {}) };
    const connect = jest.fn(async () => ({ ...client }));
    const server = new ManagedMcpServer(connect);
    await server.enable();
    const opening = deferred<typeof client>();
    connect.mockReturnValueOnce(opening.promise);
    const reconnect = server.reconnect();
    await expect(server.disable()).rejects.toThrow("in progress");
    await expect(server.callTool(lookup)).rejects.toThrow("unavailable");
    opening.reject(new Error("offline"));
    await expect(reconnect).rejects.toThrow("offline");
    expect(client.close).toHaveBeenCalledTimes(1);
    await expect(server.callTool(lookup)).rejects.toThrow("unavailable");
    await server.enable();
    await expect(server.callTool(lookup)).resolves.toBe("ok");
    await server.disable();
  });

  it("requires a successful close before permitting a new connection", async () => {
    const close = jest.fn(async () => {}).mockRejectedValueOnce(new Error("close failed"));
    const connect = jest.fn(async () => ({ callTool: async () => "ok", close }));
    const server = new ManagedMcpServer(connect);
    await server.enable();
    await expect(server.reconnect()).rejects.toThrow("close failed");
    await expect(server.callTool(lookup)).rejects.toThrow("unavailable");
    await expect(server.enable()).rejects.toThrow("Retry disable");
    await expect(server.reconnect()).rejects.toThrow("Retry disable");
    expect(connect).toHaveBeenCalledTimes(1);
    await server.disable();
    expect(close).toHaveBeenCalledTimes(2);
    await server.enable();
    await server.disable();
  });
});
