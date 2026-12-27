export type ApprovalMode = "never" | "on-request" | "on-failure" | "untrusted";

export type SandboxMode = "read-only" | "workspace-write" | "danger-full-access";

export type ModelReasoningEffort =
  | "minimal"
  | "low"
  | "medium"
  | "high"
  | "xhigh"
  | "max"
  | "ultra"
  | "persistent";

export type WebSearchMode = "disabled" | "cached" | "indexed" | "live";

export type ThreadOptions = {
  model?: string;
  /** Source classification applied when this thread is first created. */
  threadSource?: string;
  sandboxMode?: SandboxMode;
  workingDirectory?: string;
  skipGitRepoCheck?: boolean;
  modelReasoningEffort?: ModelReasoningEffort;
  networkAccessEnabled?: boolean;
  webSearchMode?: WebSearchMode;
  webSearchEnabled?: boolean;
  approvalPolicy?: ApprovalMode;
  additionalDirectories?: string[];
};

export type ThreadInstructions = {
  /** Adds developer guidance alongside the model's base instructions. */
  developerInstructions?: string;
  /** Replaces the model's entire base instructions, including built-in coding guidance. */
  baseInstructions?: string;
};

export type StartThreadOptions = ThreadOptions &
  ThreadInstructions & {
    /**
     * Experimental. Start a single-use, ephemeral job with only the functions
     * passed to run() or runStreamed(). Both instructions replace inherited guidance
     * and take precedence over top-level instructions.
     */
    isolatedDynamicTools?: {
      baseInstructions: string;
      developerInstructions: string;
    };
  };
