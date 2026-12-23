import type { FunctionTool } from "./functionTools";

export type CyberAccessProgram = "standard" | "daybreak_blue" | "daybreak_red";

export type TurnOptions = {
  /**
   * Experimental Cyber selection for this turn with the built-in OpenAI provider.
   * Omit to use server defaults.
   */
  cyberAccessProgram?: CyberAccessProgram;
  /** JSON schema describing the expected agent output. */
  outputSchema?: unknown;
  /**
   * Experimental host functions for this turn. The first turn defines the thread's
   * tool schemas. Pass callbacks again on each turn that may run them.
   */
  tools?: readonly FunctionTool[];
  /** AbortSignal to cancel the turn. */
  signal?: AbortSignal;
};
