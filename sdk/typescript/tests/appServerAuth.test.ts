import { expect, it, jest } from "@jest/globals";

import { appServerApiKey, authenticateAppServer } from "../src/appServerAuth";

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
