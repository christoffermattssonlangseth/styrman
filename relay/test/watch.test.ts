import assert from "node:assert/strict";
import { test } from "node:test";

import { fireWatch, parseWatch, setWatch, WATCH, type WatchStorage } from "../src/watch.ts";

const push = { token: "a".repeat(64), env: "production", title: "Mac went quiet", body: "Stopped answering at 15:36." };

function storage() {
  const values = new Map<string, unknown>();
  const s: WatchStorage & { alarm?: number } = {
    get: async <T>(k: string) => values.get(k) as T | undefined,
    put: async (k, v) => void values.set(k, v),
    delete: async (k) => values.delete(k),
    setAlarm: async (at) => void (s.alarm = at),
    deleteAlarm: async () => void (s.alarm = undefined),
  };
  return s;
}

test("only well-formed pushes are accepted", () => {
  assert.equal(typeof parseWatch({ after_secs: 240, pushes: [push] }), "object");
  assert.deepEqual(parseWatch({ disarm: true }), { disarm: true });
  assert.equal(parseWatch({ after_secs: 5, pushes: [push] }), "bad after_secs");
  assert.equal(parseWatch({ after_secs: 240, pushes: [] }), "bad pushes");
  assert.equal(parseWatch({ after_secs: 240, pushes: [{ ...push, extra: 1 }] }), "unexpected field: extra");
});

test("each beat pushes the deadline back; disarming removes it", async () => {
  const s = storage();
  const sent: unknown[] = [];
  const req = parseWatch({ after_secs: 240, pushes: [push] });
  assert.ok(typeof req === "object");
  await setWatch(s, req, 1000);
  await setWatch(s, req, 61_000);
  assert.equal(s.alarm, 301_000);
  await setWatch(s, { disarm: true }, 62_000);
  assert.equal(s.alarm, undefined);
  await fireWatch(s, async (p) => (sent.push(p), true), 400_000);
  assert.equal(sent.length, 0);
});

test("a fired watch sends once, retries failures, and does not repeat for a while", async () => {
  const s = storage();
  const req = parseWatch({ after_secs: 240, pushes: [push] });
  assert.ok(typeof req === "object");
  await setWatch(s, req, 0);
  let tries = 0;
  for (let i = 0; i < 5; i++) await fireWatch(s, async () => (tries++, false), 240_000);
  assert.equal(tries, WATCH.retries);
  await setWatch(s, req, 300_000);
  assert.equal(s.alarm, 240_000 + WATCH.repeatMs);
});

test("a disarm during a failing delivery is not undone by the retry", async () => {
  const s = storage();
  const req = parseWatch({ after_secs: 240, pushes: [push] });
  assert.ok(typeof req === "object");
  await setWatch(s, req, 0);
  await fireWatch(s, async () => (await setWatch(s, { disarm: true }, 240_000), false), 240_000);
  let sent = 0;
  await fireWatch(s, async () => (sent++, true), 300_000);
  assert.equal(sent, 0);
});
