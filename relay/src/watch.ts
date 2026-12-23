// "Your Mac went quiet": a dead man's switch per Mac (no Workers APIs here, so it can be
// tested in Node). While agents work, the Mac keeps pushing the deadline back; if it stops,
// the alert it left behind is sent to the owner's phones.

import { parseFcm } from "./fcm.ts";
import { parsePush, type PushRequest } from "./lib.ts";

export type QuietPush = PushRequest | Exclude<ReturnType<typeof parseFcm>, string>;
export type WatchRequest = { disarm: true } | { after_secs: number; pushes: QuietPush[] };

export const WATCH = {
  minSecs: 120,
  maxSecs: 3600,
  pushes: 8,
  /** A Mac that keeps waking and dozing alerts at most this often. */
  repeatMs: 30 * 60_000,
  retries: 3,
  retryMs: 30_000,
};

export function parseWatch(v: unknown): WatchRequest | string {
  if (typeof v !== "object" || v === null) return "expected a JSON object";
  const o = v as Record<string, unknown>;
  for (const k of Object.keys(o)) if (!["disarm", "after_secs", "pushes"].includes(k)) return `unexpected field: ${k}`;
  if (o.disarm === true) return { disarm: true };
  const secs = o.after_secs;
  if (!Number.isInteger(secs) || (secs as number) < WATCH.minSecs || (secs as number) > WATCH.maxSecs) return "bad after_secs";
  if (!Array.isArray(o.pushes) || o.pushes.length < 1 || o.pushes.length > WATCH.pushes) return "bad pushes";
  const pushes: QuietPush[] = [];
  for (const item of o.pushes) {
    const p = typeof item === "object" && item !== null && "platform" in item ? parseFcm(item) : parsePush(item);
    if (typeof p === "string") return p;
    pushes.push(p);
  }
  return { after_secs: secs as number, pushes };
}

export interface WatchStorage {
  get<T>(key: string): Promise<T | undefined>;
  put(key: string, value: unknown): Promise<void>;
  delete(key: string): Promise<unknown>;
  setAlarm(at: number): Promise<void>;
  deleteAlarm(): Promise<void>;
}

interface Armed {
  pushes: QuietPush[];
  tries: number;
}

export async function setWatch(storage: WatchStorage, req: WatchRequest, now: number): Promise<void> {
  // Arming and disarming both count: a delivery still in flight is then out of date.
  await storage.put("generation", ((await storage.get<number>("generation")) ?? 0) + 1);
  if ("disarm" in req) {
    await storage.delete("watch");
    await storage.deleteAlarm();
    return;
  }
  const fired = await storage.get<number>("fired");
  await storage.put("watch", { pushes: req.pushes, tries: 0 } satisfies Armed);
  await storage.setAlarm(Math.max(now + req.after_secs * 1000, fired === undefined ? 0 : fired + WATCH.repeatMs));
}

/** The deadline passed. `send` answers false for a delivery worth trying again. */
export async function fireWatch(storage: WatchStorage, send: (p: QuietPush) => Promise<boolean>, now: number): Promise<void> {
  const armed = await storage.get<Armed>("watch");
  if (!armed) return;
  await storage.delete("watch");
  await storage.put("fired", now);
  const generation = await storage.get<number>("generation");
  const sent = await Promise.all(armed.pushes.map((p) => send(p).catch(() => false)));
  const failed = armed.pushes.filter((_, i) => !sent[i]);
  // A beat or a disarm that arrived while sending wins.
  if (!failed.length || armed.tries + 1 >= WATCH.retries) return;
  if ((await storage.get<number>("generation")) !== generation) return;
  await storage.put("watch", { pushes: failed, tries: armed.tries + 1 } satisfies Armed);
  await storage.setAlarm(now + WATCH.retryMs);
}
