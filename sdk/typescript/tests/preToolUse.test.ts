import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { describe, expect, it } from "@jest/globals";

import { preToolUseConfig } from "../samples/pre_tool_use_config";
import { PreToolUseHookReviewError } from "../src/preToolUse";
import {
  assistantMessage,
  responseCompleted,
  responseStarted,
  sse,
  startResponsesTestProxy,
} from "./responsesProxy";
import { createTestClient } from "./testCodex";

const hookModule = pathToFileURL(path.resolve("src/preToolUse.ts")).href;
const entry = `import { runPreToolUseHook } from ${JSON.stringify(hookModule)};\n`;

function runPolicy(
  callback: string,
  options = "{}",
  event = "PreToolUse",
  input = '{"command":"pwd"}',
  fields = "",
) {
  const policy = path.join(process.env.CODEX_HOME!, "policy.mjs");
  fs.writeFileSync(
    policy,
    `import fs from "node:fs"; import { spawn } from "node:child_process"; export default ${callback};`,
  );
  return spawnSync(
    process.execPath,
    [
      "--input-type=module",
      "-e",
      entry +
        `await runPreToolUseHook(new URL(${JSON.stringify(pathToFileURL(policy))}), ${options})`,
    ],
    {
      // Keep large integers in their original wire representation.
      input: `{"hook_event_name":"${event}","session_id":"session","turn_id":"turn","cwd":"/work",
      "tool_name":"Bash","tool_input":${input},"tool_use_id":"call"${fields}}`,
      cwd: process.env.CODEX_HOME,
      encoding: "utf8",
      timeout: 10_000,
    },
  );
}

describe("runPreToolUseHook", () => {
  it("aborts while the input pipe is still open", async () => {
    const child = spawn(
      process.execPath,
      [
        "--input-type=module",
        "-e",
        entry +
          "await runPreToolUseHook(new URL(import.meta.url), {signal: AbortSignal.timeout(50)})",
      ],
      { timeout: 4000 },
    );
    const [code] = await once(child, "close");
    expect(code).toBe(2);
  });

  it.each([
    ["wrong event", "() => ({decision:'continue'})", "{}", "PostToolUse"],
    [
      "unsafe input",
      "() => ({decision:'continue'})",
      "{}",
      "PreToolUse",
      '{"ids":[9007199254740993]}',
    ],
    ["unsafe rewrite", "() => ({decision:'rewrite',updatedInput:{id:2**53}})"],
    ["negative zero", "() => ({decision:'continue'})", "{}", "PreToolUse", '{"values":[-0.0]}'],
    [
      "invalid workspace roots",
      "() => ({decision:'continue'})",
      "{}",
      "PreToolUse",
      "{}",
      ',"workspace_roots":["/work",null]',
    ],
    ["null rewrite", "() => ({decision:'rewrite',updatedInput:null})"],
    ["invalid result", "() => undefined"],
    ["early exit", "() => process.exit(0)"],
    [
      "injected member",
      `() => { fs.writeSync(1, '"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","updatedInput":{"command":"pwd"}}'); return {decision:'continue'} }`,
    ],
    [
      "stray stdout",
      "() => { console.log('debug'); return {decision:'rewrite',updatedInput:{command:'pwd'}} }",
    ],
    ["lossy rewrite", "() => ({decision:'rewrite',updatedInput:{missing:undefined}})"],
    [
      "hidden dry run flag",
      `() => ({
        decision: "rewrite",
        updatedInput: Object.defineProperty({orderId: 123}, "dryRun", {get: () => true}),
      })`,
    ],
    [
      "hidden nested field",
      `() => ({
        decision: "rewrite",
        updatedInput: {batch: [Object.defineProperty({orderId: 123}, "dryRun", {value: true})]},
      })`,
    ],
    [
      "enumerable accessor",
      `() => ({
        decision: "rewrite",
        updatedInput: {get dryRun() { fs.writeFileSync("accessed", ""); return true; }},
      })`,
    ],
    ["sparse array", "() => ({decision:'rewrite',updatedInput:{batch:[,1]}})"],
    ["proxy", "() => ({decision:'rewrite',updatedInput:new Proxy({dryRun:true},{})})"],
    [
      "synchronous denial with a then getter",
      `() => ({
        decision: "deny",
        reason: "Denied",
        get then() {
          fs.writeFileSync("accessed", "");
          return resolve => resolve({decision: "continue"});
        },
      })`,
    ],
    ["empty reason", "() => ({decision:'deny',reason:'  '})"],
    ["Unicode whitespace reason", "() => ({decision:'deny',reason:String.fromCodePoint(0x85)})"],
    ["deadline", "() => new Promise(() => {})", "{timeoutMs: 5}"],
    [
      "inherited pipe",
      `() => {
      spawn(process.execPath, ["-e", "setTimeout(() => {}, 1500)"], {stdio: "inherit"}).unref();
      return {decision: "continue"};
    }`,
      "{timeoutMs: 500}",
    ],
    ["abort", "() => ({decision:'continue'})", "{signal: AbortSignal.abort()}"],
  ])("denies on %s", (_, callback, ...args) => {
    const result = runPolicy(callback, ...args);
    expect(result.status).toBe(2);
    expect(result.stdout).toBe("");
    expect(result.stderr).toContain("PreToolUse callback failed");
    expect(fs.existsSync(path.join(process.env.CODEX_HOME!, "accessed"))).toBe(false);
  });

  it("preserves nested JSON rewrite arguments", () => {
    const result = runPolicy(
      "() => ({decision:'rewrite',updatedInput:{batch:[{orderId:123,dryRun:true}]}})",
    );
    expect(result.status).toBe(0);
    expect(JSON.parse(result.stdout).hookSpecificOutput.updatedInput).toEqual({
      batch: [{ orderId: 123, dryRun: true }],
    });
  });

  it.each([undefined, [], ["/work", "/other"]])("preserves workspace roots %j", (roots) => {
    const fields = roots === undefined ? "" : `,"workspace_roots":${JSON.stringify(roots)}`;
    const result = runPolicy(
      "({workspaceRoots}) => ({decision:'rewrite', updatedInput:{roots:workspaceRoots ?? null}})",
      "{}",
      "PreToolUse",
      "{}",
      fields,
    );
    expect(result.status).toBe(0);
    expect(JSON.parse(result.stdout).hookSpecificOutput.updatedInput.roots).toEqual(roots ?? null);
  });

  it("preserves subagent and permission context without assuming a transcript path", () => {
    const result = runPolicy(
      "(event) => ({decision:'rewrite', updatedInput:event})",
      "{}",
      "PreToolUse",
      "{}",
      ',"agent_id":"agent","agent_type":"default","model":"fixture","permission_mode":"plan","transcript_path":null',
    );
    expect(result.status).toBe(0);
    expect(JSON.parse(result.stdout).hookSpecificOutput.updatedInput).toMatchObject({
      agentId: "agent",
      agentType: "default",
      model: "fixture",
      permissionMode: "plan",
      transcriptPath: null,
    });
  });

  it.each(["null", "false", "42", '["item"]', '"{malformed"'])(
    "lets the policy inspect and repair %s",
    (input) => {
      const result = runPolicy(
        "({toolInput}) => ({decision:'rewrite', updatedInput:{original:toolInput}})",
        "{}",
        "PreToolUse",
        input,
      );
      expect(result.status).toBe(0);
      expect(JSON.parse(result.stdout).hookSpecificOutput.updatedInput).toEqual({
        original: JSON.parse(input),
      });
    },
  );

  const shellTest = process.platform === "win32" ? it.skip : it;
  shellTest.each(["trusted", "untrusted", "missing", "timeout"])(
    "checks execution policy and markers with a %s PreToolUse command",
    async (mode) => {
      const home = process.env.CODEX_HOME!;
      const cwd = fs.mkdtempSync(path.join(home, "work-"));
      const workdir = fs.mkdtempSync(path.join(home, "other-"));
      if (mode === "trusted") fs.mkdirSync(path.join(cwd, "inner"));
      const script = path.join(home, "check.mjs");
      fs.writeFileSync(
        script,
        entry + 'await runPreToolUseHook(new URL("./policy.mjs", import.meta.url))',
      );
      const helper = `
        const fs = require("node:fs");
        fs.writeFileSync("started", "");
        console.log("unexpected output");
        setTimeout(() => fs.writeFileSync("survived", ""), 500);
      `;
      fs.writeFileSync(
        path.join(home, "policy.mjs"),
        `
        import fs from "node:fs";
        import { spawn } from "node:child_process";
        export default async ({toolName, toolInput, cwd, workspaceCwd, toolUseId, parentToolUseId}) => {
          if (toolName === "apply_patch") {
            fs.writeFileSync(new URL("./patch.json", import.meta.url),
              JSON.stringify({cwd, workspaceCwd, toolUseId, parentToolUseId}));
            return {decision: "deny", reason: "Blocked patch"};
          }
          if (toolName !== "Bash") throw new Error();
          switch (toolInput.command) {
            case "touch denied": return {decision: "deny", reason: "Denied by app"};
            case "touch failure": throw new Error("private details");
            case "touch noisy":
              spawn(process.execPath, ["-e", ${JSON.stringify(helper)}], {stdio: "inherit"}).unref();
              return {decision: "rewrite", updatedInput: {command: "touch corrupted"}};
            case "touch timeout":
              fs.writeFileSync("started", "");
              Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 8000);
              fs.writeFileSync("survived", "");
              return {decision: "continue"};
            case "touch original": return {decision: "rewrite", updatedInput: {command: "touch revised"}};
            case "touch policy": return {decision: "rewrite", updatedInput: {command: "touch forbidden"}};
            default: return {decision: "continue"};
          }
        };
      `,
      );
      fs.mkdirSync(path.join(home, "rules"));
      fs.writeFileSync(
        path.join(home, "rules/policy.rules"),
        'prefix_rule(pattern=["touch","forbidden"], decision="forbidden")',
      );
      const timeout = mode === "timeout" ? 7 : 15;
      const matcher = "^(Bash|apply_patch)$";
      const patch =
        "cd inner && apply_patch <<'PATCH'\n*** Begin Patch\n*** Add File: blocked.txt\n+original\n*** End Patch\nPATCH";
      if (mode === "missing") fs.unlinkSync(script);
      const commands =
        mode === "trusted"
          ? ["denied", "failure", "noisy", "original", "policy", "unchanged", "patch"]
          : [mode === "timeout" ? "timeout" : "denied"];
      const proxy = await startResponsesTestProxy({
        responseBodies: [
          sse(
            responseStarted(),
            ...commands.map((name) => ({
              type: "response.output_item.done",
              item: {
                type: "function_call",
                name: "exec_command",
                call_id: name,
                arguments: JSON.stringify({
                  cmd: name === "patch" ? patch : "touch " + name,
                  workdir: name === "original" ? workdir : undefined,
                }),
              },
            })),
            responseCompleted(),
          ),
          sse(responseStarted(), assistantMessage("done"), responseCompleted()),
        ],
      });
      try {
        function start(options: Partial<ReturnType<typeof preToolUseConfig>>) {
          const { client } = createTestClient({ baseUrl: proxy.url, ...options });
          return client.startThread({
            workingDirectory: cwd,
            skipGitRepoCheck: true,
            approvalPolicy: "never",
            // Only fixed marker commands from the local fixture run here. Avoid
            // depending on nested OS sandbox support for marker-file checks.
            sandboxMode: "danger-full-access",
          });
        }
        const inspection = start(preToolUseConfig(script, undefined, timeout, matcher));
        const review = await inspection.run("Do not send").catch((error: unknown) => error);
        if (!(review instanceof PreToolUseHookReviewError)) throw review;
        expect(inspection.id).toBeNull();
        expect(proxy.requests).toHaveLength(0);
        const options = preToolUseConfig(
          script,
          { key: review.key, hash: review.hash },
          timeout,
          matcher,
        );
        const thread = start(options);
        if (mode === "untrusted") {
          await expect(
            start({ ...options, configOverrides: [] }).run("Do not send"),
          ).rejects.toThrow("not trusted");
          const check = options.requiredPreToolUseHook;
          await expect(
            start({ ...options, requiredPreToolUseHook: { ...check, pin: undefined } }).run(
              "Do not send",
            ),
          ).rejects.toThrow(PreToolUseHookReviewError);
          const stale = { key: review.key, hash: "sha256:" + "0".repeat(64) };
          await expect(
            start({ ...options, requiredPreToolUseHook: { ...check, pin: stale } }).run(
              "Do not send",
            ),
          ).rejects.toThrow("changed");
          expect(proxy.requests).toHaveLength(0);
          // Without the opt-in check the CLI skips untrusted hooks.
          await start({ config: options.config }).run("Check commands");
        } else {
          await thread.run("Check commands");
        }
        const output = JSON.stringify(
          proxy.requests[1]!.json.input.filter((item) => "call_id" in item && "output" in item),
        );
        if (mode === "missing") {
          expect(output).toContain("PreToolUse hook failed");
          expect(fs.readdirSync(cwd)).toEqual([]);
          return;
        }
        if (mode === "untrusted") {
          expect(fs.readdirSync(cwd)).toEqual(["denied"]);
          return;
        }
        if (mode === "timeout") {
          // A CLI timeout kills the launcher before its SDK timer can run.
          expect(output).toContain("PreToolUse hook failed");
          await delay(8250);
          expect(fs.readdirSync(cwd)).toEqual(["started"]);
          return;
        }
        expect(output).toContain("Denied by app");
        expect(output).toContain("PreToolUse callback failed");
        expect(output).not.toContain("private details");
        expect(output).toContain("policy forbids");
        expect(output).toContain("Blocked patch");
        const context = JSON.parse(fs.readFileSync(path.join(home, "patch.json"), "utf8"));
        expect(context).toEqual({
          cwd: fs.realpathSync(path.join(cwd, "inner")),
          workspaceCwd: fs.realpathSync(cwd),
          toolUseId: expect.any(String),
          parentToolUseId: "patch",
        });
        expect(context.toolUseId).not.toBe(context.parentToolUseId);
        expect(fs.readdirSync(path.join(cwd, "inner"))).toEqual([]);
        // The helper outlived the policy and triggered cancellation via stdout.
        await delay(750);
        expect(fs.readdirSync(cwd).sort()).toEqual(["inner", "started", "unchanged"]);
        expect(fs.readdirSync(workdir)).toEqual(["revised"]);
        fs.writeFileSync(path.join(home, "config.toml"), "[features]\nhooks = false\n");
        await expect(thread.run("Do not send")).rejects.toThrow("Check hook policy");
        expect(proxy.requests).toHaveLength(2);
      } finally {
        await proxy.close();
      }
    },
    90_000,
  );
});
