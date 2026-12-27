type ToolCall = {
  name: string;
  arguments?: Record<string, unknown> | undefined;
};

type McpClient<Result> = {
  callTool(params: ToolCall): Promise<Result>;
  close(): Promise<void>;
};

type State<Result> =
  | { status: "disabled" | "changing" }
  | { status: "enabled" | "closeFailed"; client: McpClient<Result> };

/**
 * Controls one upstream MCP connection behind an app's stable tool relay.
 * Starts disabled. The factory must return a fresh, connected client owned
 * exclusively by this instance and clean up partial connections on failure.
 */
export class ManagedMcpServer<Result> {
  private readonly connect: () => Promise<McpClient<Result>>;
  private state: State<Result> = { status: "disabled" };
  private activeCalls = 0;
  private drained?: () => void;

  constructor(connect: () => Promise<McpClient<Result>>) {
    this.connect = connect;
  }

  /** Connect unless already enabled. Overlapping lifecycle changes reject. */
  enable(): Promise<void> {
    return this.change("enable");
  }

  /** Reject new calls, drain accepted calls and close the client, if any. */
  disable(): Promise<void> {
    return this.change("disable");
  }

  /** Drain and close an enabled connection before opening its replacement. */
  reconnect(): Promise<void> {
    return this.change("reconnect");
  }

  /** Forward one tool call without retrying it or exposing the underlying client. */
  async callTool(params: ToolCall): Promise<Result> {
    if (this.state.status !== "enabled") {
      throw new Error("MCP server is unavailable");
    }

    this.activeCalls++;
    try {
      return await this.state.client.callTool(params);
    } finally {
      if (--this.activeCalls === 0) {
        this.drained?.();
        this.drained = undefined;
      }
    }
  }

  private async change(action: "enable" | "disable" | "reconnect"): Promise<void> {
    const previous = this.state;
    if (previous.status === "changing") {
      throw new Error("MCP server change already in progress");
    }
    if (previous.status === "closeFailed" && action !== "disable") {
      throw new Error("Retry disable() to close the previous MCP connection first");
    }
    if (previous.status === "disabled" && action === "reconnect") {
      throw new Error("Cannot reconnect a disabled MCP server");
    }
    if (previous.status === "enabled" && action === "enable") {
      return;
    }

    // Stop admission before awaiting or invoking any app code.
    this.state = { status: "changing" };
    if ("client" in previous) {
      if (this.activeCalls > 0) {
        await new Promise<void>((resolve) => {
          this.drained = resolve;
        });
      }
      try {
        await previous.client.close();
      } catch (error) {
        this.state = { status: "closeFailed", client: previous.client };
        throw error;
      }
    }

    try {
      this.state =
        action === "disable"
          ? { status: "disabled" }
          : { status: "enabled", client: await this.connect() };
    } catch (error) {
      this.state = { status: "disabled" };
      throw error;
    }
  }
}
