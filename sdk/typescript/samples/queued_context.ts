#!/usr/bin/env node

import { Codex } from "@openai/codex-sdk";

import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();

thread.queueContext("Our package supports Node.js 18.");
thread.queueContext("We publish ES modules.");

const answer = await thread.run("How should we load a JSON file?");
console.log(answer.finalResponse);
