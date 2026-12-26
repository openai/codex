import { writeFile } from "node:fs/promises";
import path from "node:path";
import { expect, it, jest } from "@jest/globals";

import {
  appServerApiKey,
  authenticateAppServer,
  needsEnvironmentLogin,
} from "../src/appServerAuth";

it("prefers the constructor key and respects explicit environment isolation", () => {
  const inherited = jest.replaceProperty(process, "env", {
    ...process.env,
    CODEX_API_KEY: "inherited-key",
  });
  try {
    const env = { CODEX_API_KEY: "environment-key" };
    expect(appServerApiKey({ apiKey: "explicit-key", env })).toBe("explicit-key");
    expect(appServerApiKey({ env })).toBe("environment-key");
    expect(appServerApiKey({})).toBe("inherited-key");
    expect(appServerApiKey({ env: {} })).toBeUndefined();
    expect(appServerApiKey({ env: { CODEX_API_KEY: "  " } })).toBeUndefined();
  } finally {
    inherited.restore();
  }
});

it("submits the API key to the process-local credential store", async () => {
  const request = jest.fn<() => Promise<unknown>>().mockResolvedValue({ type: "apiKey" });
  const response = { config: { cli_auth_credentials_store: "ephemeral" } };
  await authenticateAppServer("test-key", request, response);
  expect(request).toHaveBeenCalledTimes(1);
  expect(request).toHaveBeenCalledWith("account/login/start", {
    type: "apiKey",
    apiKey: "test-key",
  });
});

it("does not submit a key when policy overrides in-memory storage", async () => {
  const request = jest.fn<() => Promise<unknown>>();
  const response = { config: { cli_auth_credentials_store: "file" } };
  await expect(authenticateAppServer("test-key", request, response)).rejects.toThrow("in-memory");
  expect(request).not.toHaveBeenCalled();
});

it("does not request tokens or replace an unknown identity with an environment key", async () => {
  const request = jest.fn<() => Promise<unknown>>().mockResolvedValue({
    requiresOpenaiAuth: true,
    authMethod: "future-auth-mode",
  });
  await expect(
    needsEnvironmentLogin(request, process.env.CODEX_HOME!, process.cwd()),
  ).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
  expect(request).toHaveBeenCalledWith("getAuthStatus", {
    includeToken: false,
    refreshToken: false,
  });
});

it.each([
  { account: { type: "chatgpt" }, requiresOpenaiAuth: true },
  { account: null, requiresOpenaiAuth: false },
  { account: undefined, requiresOpenaiAuth: true },
])("requires a confirmed signed-out account when the token is unavailable (%j)", async (result) => {
  const request = jest
    .fn<(method: string, params: unknown) => Promise<unknown>>()
    .mockResolvedValueOnce({ requiresOpenaiAuth: true, authMethod: null })
    .mockResolvedValueOnce(result);
  await expect(
    needsEnvironmentLogin(request, process.env.CODEX_HOME!, process.cwd()),
  ).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
  expect(request).toHaveBeenLastCalledWith("account/read", { refreshToken: false });
});

function checkUnavailableAccount(
  store: string | undefined,
  projectStore = store,
  savedStore = store,
) {
  const home = process.env.CODEX_HOME!;
  const project = path.join(home, "project");
  const saved = path.join(home, "saved");
  async function request(method: string, params: unknown) {
    switch (method) {
      case "getAuthStatus":
        return { requiresOpenaiAuth: true, authMethod: null };
      case "account/read":
        return { requiresOpenaiAuth: true, account: null };
      case "config/read": {
        const { cwd } = params as { cwd?: string };
        return {
          config: {
            cli_auth_credentials_store:
              cwd === project ? projectStore : cwd === saved ? savedStore : store,
          },
        };
      }
      default:
        throw new Error(`Unexpected request: ${method}`);
    }
  }
  return needsEnvironmentLogin(request, home, project, saved);
}

it.each(["keyring", "auto", "unknown", undefined])(
  "refuses an inherited key when both account checks report null with %s storage",
  async (store) => {
    await expect(checkUnavailableAccount(store)).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
  },
);

it.each(["file", "ephemeral"])(
  "allows an inherited key in a signed-out home with %s storage",
  async (store) => {
    await expect(checkUnavailableAccount(store)).resolves.toBe(true);
  },
);

it.each([
  ["file", "keyring"],
  ["auto", "file"],
])(
  "checks both user (%s) and project (%s) stores before accepting a key",
  async (user, project) => {
    await expect(checkUnavailableAccount(user, project)).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
  },
);

it("keeps a saved login when token refresh fails and both account checks report null", async () => {
  const home = process.env.CODEX_HOME!;
  await writeFile(path.join(home, "auth.json"), "{}");
  await expect(checkUnavailableAccount("file")).rejects.toThrow(/CODEX_API_KEY.*apiKey/);
});

it("checks a saved project's keyring before switching to an inherited key", async () => {
  await expect(checkUnavailableAccount("file", "file", "keyring")).rejects.toThrow(
    /CODEX_API_KEY.*apiKey/,
  );
});
