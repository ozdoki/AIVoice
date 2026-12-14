import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { emit } from "@tauri-apps/api/event";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { listenToSession, type SessionUiEvent } from "../src/sessionEvents.ts";

const active: SessionUiEvent = {
  state: "recording", phase: "recording", mode: "polish", polish_preset: "memo", elapsed_ms: 12000,
};

async function subscribe(snapshot: () => Promise<SessionUiEvent | null>) {
  Object.defineProperty(globalThis, "window", { value: { crypto: globalThis.crypto }, configurable: true });
  mockIPC((command) => {
    assert.equal(command, "get_active_recording");
    return snapshot();
  }, { shouldMockEvents: true });
  const events: string[] = [];
  const off = await listenToSession(
    (payload) => events.push(`${payload.phase}/${payload.elapsed_ms ?? 0}`),
    (phase) => events.push(phase),
    (error) => assert.fail(String(error)),
  );
  return { events, off };
}

test.afterEach(() => {
  clearMocks();
  Reflect.deleteProperty(globalThis, "window");
});

test("late webview restores elapsed time and follows live phases", async () => {
  const { events, off } = await subscribe(async () => active);
  await setImmediate();
  await emit("session://phase-changed", { phase: "polishing" });
  assert.deepEqual(events, ["recording/12000", "polishing"]);
  off();
});

test("terminal state beats a stale startup response", async () => {
  const pending = Promise.withResolvers<SessionUiEvent>();
  const { events, off } = await subscribe(() => pending.promise);
  await emit("session://state-changed", { ...active, state: "idle", phase: "cancelled", elapsed_ms: 0 });
  pending.resolve(active);
  await setImmediate();
  assert.deepEqual(events, ["cancelled/0"]);
  off();
});

test("a phase change during restore refreshes the snapshot", async () => {
  const pending = Promise.withResolvers<SessionUiEvent>();
  let calls = 0;
  const { events, off } = await subscribe(async () => ++calls === 1 ? pending.promise : active);
  await emit("session://phase-changed", { phase: "recording" });
  pending.resolve({ ...active, phase: "preparing", elapsed_ms: 0 });
  await setImmediate();
  assert.equal(calls, 2);
  assert.deepEqual(events, ["recording/12000"]);
  off();
});

test("unmounted webview ignores pending restoration", async () => {
  const pending = Promise.withResolvers<SessionUiEvent>();
  const { events, off } = await subscribe(() => pending.promise);
  off();
  pending.resolve(active);
  await setImmediate();
  assert.deepEqual(events, []);
});
