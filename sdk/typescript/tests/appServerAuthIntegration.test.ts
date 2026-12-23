import { readFile, writeFile } from "node:fs/promises";
import path from "node:path";

import { expect, it } from "@jest/globals";

import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

it.each([
  {
    source: "constructor",
    apiKey: "explicit-key",
    envKey: "environment-key",
    expected: "explicit-key",
  },
  {
    source: "environment",
    apiKey: undefined,
    envKey: "environment-key",
    expected: "environment-key",
  },
  { source: "saved", apiKey: undefined, envKey: undefined, expected: "saved-key" },
])(
  "uses the $source key without replacing the saved login",
  async ({ apiKey, envKey, expected }) => {
    const home = process.env.CODEX_HOME!;
    const authPath = path.join(home, "auth.json");
    const configPath = path.join(home, "config.toml");
    const savedLogin = JSON.stringify({ OPENAI_API_KEY: "saved-key" });
    const config = 'cli_auth_credentials_store = "file"\n';
    await writeFile(authPath, savedLogin);
    await writeFile(configPath, config);
    const proxy = await startResponsesTestProxy({
      responseBodies: [sse(responseStarted(), assistantMessage("Hi"), responseCompleted())],
    });
    const { client, cleanup } = createTestClient({
      baseUrl: proxy.url,
      apiKey,
      inheritEnv: false,
      env: {
        HOME: home,
        CODEX_HOME: home,
        ...(envKey ? { CODEX_API_KEY: envKey } : {}),
        PATH: process.env.PATH ?? "",
      },
      config: { model_provider: "openai", features: { api_key_model_discovery: false } },
    });
    try {
      const result = await client.startThread({ model: "fixture" }).run("Hello", {
        signal: AbortSignal.timeout(15000),
      });
      expect(result.finalResponse).toBe("Hi");
      expect(proxy.requests[0]?.headers.authorization).toBe(`Bearer ${expected}`);
      expect(await readFile(authPath, "utf8")).toBe(savedLogin);
      expect(await readFile(configPath, "utf8")).toBe(config);
    } finally {
      cleanup();
      await proxy.close();
    }
  },
  20000,
);
