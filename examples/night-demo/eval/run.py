#!/usr/bin/env python3
"""A fake evaluation for the night-run demo: no real agent, just numbers.

Reads app/config.json (speed and care) and scores each task in --tasks, writing
one JSON line per task to --out. Seconds depend on the task's difficulty, the
app's speed and a little noise from --seed; a careless app gets hard tasks wrong.
"""
import argparse, hashlib, json, os

p = argparse.ArgumentParser()
p.add_argument("--tasks", required=True)
p.add_argument("--out", required=True)
p.add_argument("--seed", type=int, default=1)
a = p.parse_args()

here = os.path.dirname(os.path.abspath(__file__))
config = json.load(open(os.path.join(here, "..", "app", "config.json")))

def noise(task, seed):
    # Run-to-run noise: differs per task, seed and app version.
    h = hashlib.sha256(f"{task}:{seed}:{json.dumps(config, sort_keys=True)}".encode()).digest()
    return (h[0] / 255 - 0.5) * 0.2          # ±10%

with open(a.tasks) as f, open(a.out, "a") as out:
    for line in f:
        t = json.loads(line)
        secs = 40 * t["difficulty"] / config["speed"] * (1 + noise(t["id"], a.seed))
        score = 1.0 if config["care"] >= t["difficulty"] else 0.0
        out.write(json.dumps({"task": t["id"], "seed": a.seed,
                              "metrics": {"seconds": round(secs, 2), "score": score},
                              "ok": True}) + "\n")
