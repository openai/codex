import { afterEach, beforeEach, expect, it, jest } from "@jest/globals";

import type { ServerNotification } from "../../../codex-rs/app-server-protocol/schema/typescript/ServerNotification";
import { AppServerGoals } from "../src/appServerGoals";

// Keep only the fields that determine which turns belong to this run.
function notification(method: ServerNotification["method"], params: object): ServerNotification {
  return { method, params: { threadId: "thread", ...params } } as ServerNotification;
}

function update(turnId: string | null, status: string) {
  return notification("thread/goal/updated", { turnId, goal: { status } });
}

function start(id: string, rootTurnId = "first") {
  return notification("turn/started", { turn: { id, rootTurnId } });
}

function complete(id: string, status = "completed") {
  return notification("turn/completed", { turn: { id, status } });
}

beforeEach(() => {
  jest.useFakeTimers();
});
afterEach(() => {
  jest.useRealTimers();
});

it("follows only this prompt's goal chain and applies early updates to the right turn", () => {
  const finish = jest.fn();
  const goals = new AppServerGoals(finish);
  goals.accept(update("first", "active"), "first");
  goals.accept(update("third", "complete"), "first");
  expect(goals.accept(complete("first"), "first")).toBe(true);
  expect(goals.waiting).toBe(true);
  expect(goals.accept(start("first"), "first")).toBe(false);
  expect(goals.accept(start("second"), "first")).toBe(true);
  expect(goals.waiting).toBe(false);
  goals.accept(complete("second"), "second");
  expect(goals.waiting).toBe(true);
  expect(goals.accept(start("third"), "second")).toBe(true);
  goals.accept(complete("third"), "third");
  expect(goals.waiting).toBe(false);
  jest.advanceTimersByTime(30_000);
  expect(finish).not.toHaveBeenCalled();
});

it.each([
  update("first", "paused"),
  notification("thread/goal/cleared", {}),
  start("unrelated", "other"),
])("stops waiting on %j without forwarding unrelated work", (event) => {
  const finish = jest.fn();
  const goals = new AppServerGoals(finish);
  goals.accept(update(null, "active"), "first");
  goals.accept(complete("first"), "first");
  expect(goals.accept(event, "first")).toBe(false);
  expect(goals.waiting).toBe(false);
  jest.advanceTimersByTime(30_000);
  expect(finish).toHaveBeenCalledTimes(1);
  expect(finish).toHaveBeenCalledWith();
});

it("does not wait after a failed turn", () => {
  const goals = new AppServerGoals(jest.fn());
  goals.accept(update("first", "active"), "first");
  goals.accept(complete("first", "failed"), "first");
  expect(goals.waiting).toBe(false);
});

it("bounds the wait for a missing turn and cancels the timeout on shutdown", () => {
  const finish = jest.fn();
  const goals = new AppServerGoals(finish);
  goals.accept(update("first", "active"), "first");
  goals.accept(complete("first"), "first");
  jest.advanceTimersByTime(29_999);
  expect(finish).not.toHaveBeenCalled();
  goals.close();
  jest.advanceTimersByTime(1);
  expect(finish).not.toHaveBeenCalled();
  goals.accept(complete("second"), "second");
  jest.advanceTimersByTime(30_000);
  expect(goals.waiting).toBe(false);
  expect(finish).toHaveBeenCalledWith(
    new Error("Timed out waiting for the next goal turn to start."),
  );
});

it("drops late events from other turns without losing early goal updates", () => {
  const goals = new AppServerGoals(jest.fn());
  const prior = { turnId: "prior" };
  for (const method of ["item/completed", "error", "thread/tokenUsage/updated"] as const) {
    expect(goals.accept(notification(method, prior), "current")).toBe(false);
  }
  expect(goals.accept(notification("item/completed", { turnId: "current" }), "current")).toBe(true);
  expect(goals.accept(notification("warning", {}), "current")).toBe(true);
  expect(goals.accept(update("next", "active"), "current")).toBe(false);
  goals.accept(complete("next"), "next");
  expect(goals.waiting).toBe(true);
  goals.close();
});

it("filters late notifications even when automatic continuation is disabled", () => {
  const goals = new AppServerGoals(jest.fn(), false);
  goals.accept(update("first", "active"), "first");
  expect(goals.accept(notification("error", { turnId: "past" }), "first")).toBe(false);
  expect(goals.accept(complete("first"), "first")).toBe(true);
  expect(goals.waiting).toBe(false);
});
